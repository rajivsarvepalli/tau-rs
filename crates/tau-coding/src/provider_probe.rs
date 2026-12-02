//! What a server says about the models it serves, read from its own model list.
//!
//! An OpenAI-compatible endpoint usually lists its models at `/v1/models`, and the servers people
//! run themselves say there whether a model reasons, which effort words it takes, and how much
//! context it was loaded with. Tau asks only when the user tells it to: `tau login` questions a
//! server as it is added, `tau models PROVIDER --probe` asks again afterwards. Nothing here runs at
//! startup, so an endpoint that is not listening costs one failed request in a command asked for.

use std::collections::BTreeMap;
use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use reqwest::Url;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::Value;
use tau_ai::{CancellationToken, http};

use crate::catalog::{Api, ProviderEntry};
use crate::thinking::ThinkingLevel;

/// The effort word the OpenAI API uses for a model that should not reason. Tau sends it when a
/// level is `off`, because leaving the field out means "use the server's own default".
pub const OFF_EFFORT: &str = "none";

/// The levels offered for a model that says it reasons but names no levels: the words the OpenAI
/// Chat Completions API documents, sent as `reasoning_effort`.
pub const STANDARD_LEVELS: [ThinkingLevel; 4] = [ThinkingLevel::Minimal, ThinkingLevel::Low, ThinkingLevel::Medium, ThinkingLevel::High];

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const READ_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_BYTES: usize = 4 * 1024 * 1024;
const MAX_ROWS: usize = 2000;
const MAX_WORD: usize = 32;

/// Why a server could not be asked, and what would help.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct ProbeError {
    message: String,
    /// The server refused for want of a key, so asking for one and trying again can work.
    needs_key: bool,
}

impl ProbeError {
    fn failed(message: impl Into<String>) -> Self {
        Self { message: message.into(), needs_key: false }
    }

    pub fn needs_key(&self) -> bool {
        self.needs_key
    }
}

/// One model as its own server describes it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ModelFacts {
    pub id: String,
    pub context_window: Option<u64>,
    pub images: bool,
    /// The levels the server names, in Tau's order. Empty when it does not reason, or says nothing
    /// about reasoning.
    pub levels: Vec<ThinkingLevel>,
    /// The word the server takes for each level, keyed by Tau's level name.
    pub level_words: BTreeMap<String, String>,
    /// The level the server uses when a request asks for none.
    pub default_level: Option<ThinkingLevel>,
}

impl ModelFacts {
    pub fn reasons(&self) -> bool {
        !self.levels.is_empty()
    }

    /// The levels of a set of models, in Tau's order, as one provider-wide list.
    pub fn union(models: &[ModelFacts]) -> Vec<ThinkingLevel> {
        ThinkingLevel::ALL.into_iter().filter(|level| models.iter().any(|model| model.levels.contains(level))).collect()
    }

    pub fn level_names(&self) -> Vec<String> {
        self.levels.iter().map(|level| level.as_str().to_owned()).collect()
    }
}

/// Ask one provider where its models were configured from: its own base URL and headers, plus the
/// key the caller resolved. A provider whose protocol is not OpenAI-compatible is not asked.
pub async fn probe_entry(entry: &ProviderEntry, api_key: Option<&str>, signal: &CancellationToken) -> Result<Vec<ModelFacts>, ProbeError> {
    if !matches!(entry.api, Api::OpenAiCompletions | Api::OpenAiResponses | Api::OpenAiCodexResponses) {
        return Err(ProbeError::failed(format!(
            "{} does not speak the OpenAI model-list protocol, so Tau cannot ask it about its models.",
            entry.display_name
        )));
    }
    let headers: Vec<(String, String)> = entry.headers.iter().map(|(name, value)| (name.clone(), value.clone())).collect();
    probe(&entry.base_url, api_key, &headers, signal).await
}

/// `GET {base_url}/models`, where `base_url` is the endpoint Tau sends chat requests to. A base URL
/// with or without its `/v1` both work; the reply is read with [`parse_models`].
pub async fn probe(base_url: &str, api_key: Option<&str>, headers: &[(String, String)], signal: &CancellationToken) -> Result<Vec<ModelFacts>, ProbeError> {
    let url = list_url(base_url)?;
    let host = url.host_str().unwrap_or("the server").to_owned();
    let client = client(&url)?;
    let mut request = client.get(url).header(reqwest::header::ACCEPT, "application/json");
    if let Some(key) = api_key.map(str::trim).filter(|key| !key.is_empty()) {
        request = request.header(reqwest::header::AUTHORIZATION, bearer(key)?);
    }
    if !headers.is_empty() {
        request = request.headers(header_map(headers)?);
    }
    match http::send(request, signal).await {
        http::Sent::Cancelled => Err(ProbeError::failed(format!("stopped before {host} answered."))),
        http::Sent::Transport(message) => Err(ProbeError::failed(format!("could not reach {host}: {message}"))),
        http::Sent::Status(status) if matches!(status.status, 401 | 403) => {
            Err(ProbeError { message: format!("{host} wants an API key before it lists its models."), needs_key: true })
        }
        http::Sent::Status(status) => Err(ProbeError::failed(format!("{host} answered {} when Tau asked for its models.", status.status))),
        http::Sent::Ok(response) => {
            let body = bytes(response, signal).await?;
            let payload: Value = serde_json::from_slice(&body).map_err(|_| ProbeError::failed(format!("{host} returned something that is not JSON.")))?;
            Ok(parse_models(&payload))
        }
    }
}

/// The models a `/v1/models` response lists. A row Tau cannot read is skipped rather than
/// hiding the rows around it.
pub fn parse_models(payload: &Value) -> Vec<ModelFacts> {
    let Some(rows) = payload.get("data").and_then(Value::as_array) else { return Vec::new() };
    rows.iter()
        .take(MAX_ROWS)
        .filter_map(|row| {
            let id = row.get("id").and_then(Value::as_str).map(str::trim).filter(|id| (1..=512).contains(&id.len()) && !id.chars().any(char::is_control))?;
            Some(ModelFacts { id: id.to_owned(), context_window: context(row), images: vision(row), ..reasoning(row) })
        })
        .collect()
}

/// A level's word as the server spells it, or `None` for a word Tau has no name for.
fn level(word: &str) -> Option<ThinkingLevel> {
    word.trim().parse::<ThinkingLevel>().ok()
}

/// The words a row names as efforts it takes, in the order it names them. Servers disagree about
/// the field: LM Studio and MLX-family endpoints list them, vLLM-style ones map them.
fn advertised_words(row: &Value) -> Vec<String> {
    let mut words: Vec<String> = Vec::new();
    let mut push = |word: &str| {
        let word = word.trim().to_ascii_lowercase();
        if !word.is_empty() && word.len() <= MAX_WORD && !word.chars().any(char::is_control) && !words.contains(&word) {
            words.push(word);
        }
    };
    for key in ["reasoning_efforts", "supported_reasoning_efforts", "reasoning_levels"] {
        if let Some(list) = row.get(key).and_then(Value::as_array) {
            for word in list.iter().filter_map(Value::as_str) {
                push(word);
            }
        }
    }
    for key in ["reasoning_effort_values", "reasoning_effort_budgets"] {
        if let Some(map) = row.get(key).and_then(Value::as_object) {
            for word in map.keys() {
                push(word);
            }
        }
    }
    words
}

/// The word a server takes for a level it names in a map of its own, when it has one. A word with
/// punctuation in it is not an effort word and is left alone.
fn mapped_word(row: &Value, word: &str) -> Option<String> {
    ["reasoning_effort_values", "reasoning_values"]
        .iter()
        .filter_map(|key| row.get(*key).and_then(Value::as_object))
        .find_map(|map| map.get(word).and_then(Value::as_str))
        .map(str::trim)
        .filter(|value| {
            (1..=MAX_WORD).contains(&value.len()) && value.chars().all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '-' | '_' | '.'))
        })
        .map(str::to_owned)
}

/// What a row says about reasoning: the levels, the word for each, and the default.
fn reasoning(row: &Value) -> ModelFacts {
    let words = if says_no_reasoning(row) { Vec::new() } else { advertised_words(row) };
    let mut levels: Vec<ThinkingLevel> = Vec::new();
    let mut level_words: BTreeMap<String, String> = BTreeMap::new();
    if words.is_empty() && !says_no_reasoning(row) {
        // A model that only says it reasons gets the words the OpenAI API documents.
        if reasons_without_levels(row) {
            levels = ThinkingLevel::ALL.into_iter().filter(|level| *level != ThinkingLevel::Off && STANDARD_LEVELS.contains(level)).collect();
            for level in &levels {
                level_words.insert(level.as_str().to_owned(), level.as_str().to_owned());
            }
            level_words.insert(ThinkingLevel::Off.as_str().to_owned(), OFF_EFFORT.to_owned());
            levels.insert(0, ThinkingLevel::Off);
        }
    } else {
        for word in &words {
            let Some(found) = level(word) else { continue };
            if levels.contains(&found) {
                continue;
            }
            let sent = mapped_word(row, word).unwrap_or_else(|| if found == ThinkingLevel::Off { OFF_EFFORT.to_owned() } else { word.clone() });
            levels.push(found);
            level_words.insert(found.as_str().to_owned(), sent);
        }
        levels.sort_by_key(|level| ThinkingLevel::ALL.iter().position(|candidate| candidate == level).unwrap_or(usize::MAX));
    }
    let default_level = ["default_reasoning_effort", "default_reasoning_level", "reasoning_effort_default"]
        .iter()
        .filter_map(|key| row.get(*key).and_then(Value::as_str))
        .find_map(level)
        .filter(|level| levels.contains(level));
    ModelFacts { id: String::new(), context_window: None, images: false, levels, level_words, default_level }
}

/// Whether a row rules reasoning out. A server that says a model does not reason is believed even
/// when the row also carries a leftover list of efforts.
fn says_no_reasoning(row: &Value) -> bool {
    ["reasoning", "supports_reasoning", "reasoning_supported"].iter().any(|key| row.get(*key).and_then(Value::as_bool) == Some(false))
}

/// Whether a row says the model reasons without naming the levels it takes.
fn reasons_without_levels(row: &Value) -> bool {
    let explicit = ["reasoning", "supports_reasoning", "reasoning_supported"].iter().find_map(|key| row.get(*key).and_then(Value::as_bool));
    if explicit.is_some() {
        return explicit == Some(true);
    }
    let flags = ["capabilities", "supported_features", "tags"].iter().find_map(|key| row.get(*key).and_then(Value::as_array));
    flags.is_some_and(|list| {
        list.iter().filter_map(Value::as_str).any(|word| matches!(word.trim().to_ascii_lowercase().as_str(), "reasoning" | "reasoner" | "thinking" | "think"))
    })
}

/// The context a model was loaded with, from any of the names servers use for it.
fn context(row: &Value) -> Option<u64> {
    let named = ["context_window", "context_length", "max_model_len"];
    let direct = named.iter().find_map(|key| row.get(*key).and_then(Value::as_u64));
    let nested = named.iter().find_map(|key| row.get("meta").and_then(|meta| meta.get(*key)).and_then(Value::as_u64));
    direct.or(nested).filter(|size| (1..=100_000_000).contains(size))
}

/// Whether the model takes images.
fn vision(row: &Value) -> bool {
    let modalities = ["input_modalities", "modalities"]
        .iter()
        .find_map(|key| row.get(key).and_then(Value::as_array))
        .or_else(|| row.get("architecture").and_then(|architecture| architecture.get("input_modalities")).and_then(Value::as_array));
    modalities.is_some_and(|list| list.iter().filter_map(Value::as_str).any(|kind| kind.eq_ignore_ascii_case("image")))
}

/// The URL of the model list for a chat endpoint. Plain HTTP is accepted only for a server on
/// this machine, the same rule as when a provider is added.
fn list_url(base_url: &str) -> Result<Url, ProbeError> {
    let invalid = || ProbeError::failed("Enter a valid server URL, for example http://localhost:11434/v1.");
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.is_empty() || trimmed.len() > 2048 {
        return Err(invalid());
    }
    let root = trimmed.strip_suffix("/v1").unwrap_or(trimmed).trim_end_matches('/');
    let url = Url::parse(&format!("{root}/v1/models")).map_err(|_| invalid())?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ProbeError::failed("The server URL cannot contain credentials."));
    }
    let loopback = url.host_str().is_some_and(|host| host == "localhost" || host.trim_matches(['[', ']']).parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback()));
    if url.scheme() != "https" && !(url.scheme() == "http" && loopback) {
        return Err(ProbeError::failed("Tau asks a server about its models over HTTPS, or over plain HTTP only to a server on this machine."));
    }
    Ok(url)
}

/// A client for a list request: no redirects, no retries, and no proxy for a local server, which
/// a proxy environment variable would otherwise send through another machine.
fn client(url: &Url) -> Result<reqwest::Client, ProbeError> {
    let failed = || ProbeError::failed("Could not start the HTTP client for the model list.");
    http::install_crypto_provider();
    let loopback = url.host_str().is_some_and(|host| host == "localhost" || host.trim_matches(['[', ']']).parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback()));
    let mut builder = reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("tau/", env!("CARGO_PKG_VERSION")));
    if loopback {
        let addrs = [SocketAddr::from(([127, 0, 0, 1], 0)), SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, 0))];
        builder = builder.no_proxy().resolve_to_addrs("localhost", &addrs);
    }
    builder.build().map_err(|_| failed())
}

fn bearer(key: &str) -> Result<HeaderValue, ProbeError> {
    let mut value = HeaderValue::from_str(&format!("Bearer {key}")).map_err(|_| ProbeError::failed("The API key cannot be used as a header."))?;
    value.set_sensitive(true);
    Ok(value)
}

fn header_map(headers: &[(String, String)]) -> Result<HeaderMap, ProbeError> {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        let (Ok(name), Ok(value)) = (HeaderName::try_from(name.as_str()), HeaderValue::from_str(value)) else { continue };
        map.insert(name, value);
    }
    Ok(map)
}

/// A response body with a size limit and a way out.
async fn bytes(response: reqwest::Response, signal: &CancellationToken) -> Result<Vec<u8>, ProbeError> {
    let too_large = || ProbeError::failed("The server's model list is larger than 4 MiB.");
    if response.content_length().is_some_and(|length| length > MAX_BYTES as u64) {
        return Err(too_large());
    }
    let mut response = response;
    let mut bytes: Vec<u8> = Vec::new();
    loop {
        let chunk = tokio::select! {
            biased;
            () = signal.cancelled() => return Err(ProbeError::failed("Stopped while reading the model list.")),
            chunk = response.chunk() => chunk,
        };
        match chunk.map_err(|error| ProbeError::failed(tau_ai::http::transport_message(error)))? {
            Some(chunk) => {
                if chunk.len() > MAX_BYTES - bytes.len() {
                    return Err(too_large());
                }
                bytes.extend_from_slice(&chunk);
            }
            None => return Ok(bytes),
        }
    }
}

/// The lines to add to a provider's `[[providers]]` table in `config.toml` for these facts. A table
/// in that file belongs to the user and Tau never rewrites it, so the answer to a question is text
/// to paste rather than an edit.
pub fn config_snippet(models: &[ModelFacts]) -> String {
    use std::fmt::Write;
    let union = ModelFacts::union(models);
    let names: Vec<&str> = union.iter().map(|level| level.as_str()).collect();
    let mut text = format!("thinking_levels = {names:?}\n");
    if let Some(default) = models.iter().find_map(|model| model.default_level) {
        let _ = writeln!(text, "thinking_default = \"{default}\"");
    }
    for model in models {
        let _ = writeln!(text, "\n[providers.model_metadata.\"{}\"]", model.id);
        let _ = writeln!(text, "reasoning = {}", model.reasons());
        if let Some(window) = model.context_window {
            let _ = writeln!(text, "context_window = {window}");
        }
        let _ = writeln!(text, "input = {:?}", if model.images { ["text", "image"].as_slice() } else { ["text"].as_slice() });
        let words: Vec<String> = model
            .levels
            .iter()
            .map(|level| format!("{level} = \"{}\"", model.level_words.get(level.as_str()).map(String::as_str).unwrap_or(level.as_str())))
            .collect();
        if !words.is_empty() {
            let _ = writeln!(text, "thinking_level_map = {{{}}}", words.join(", "));
        }
        let missing: Vec<&str> = union.iter().filter(|level| !model.levels.contains(level)).map(|level| level.as_str()).collect();
        if !missing.is_empty() {
            let _ = writeln!(text, "unsupported_thinking_levels = {missing:?}");
        }
    }
    text
}

impl fmt::Display for ModelFacts {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.id)?;
        if let Some(window) = self.context_window {
            write!(formatter, "  {window} ctx")?;
        }
        if self.levels.is_empty() {
            return write!(formatter, "  no thinking levels");
        }
        let names: Vec<&str> = self.levels.iter().map(|level| level.as_str()).collect();
        write!(formatter, "  thinking {}", names.join(","))?;
        if let Some(default) = self.default_level {
            write!(formatter, " (default {default})")?;
        }
        if self.images {
            write!(formatter, "  images")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The first model of a response, which is what every test here lists.
    fn facts(json: &str) -> ModelFacts {
        parse_models(&serde_json::from_str::<Value>(json).unwrap()).remove(0)
    }

    #[test]
    fn a_local_server_that_lists_efforts_answers_for_itself() {
        // A real row, as served by an MLX endpoint on this machine.
        let model = facts(
            r#"{"data":[{"id":"qwen-sushi","object":"model","owned_by":"sushi","context_length":974848,
             "capabilities":["chat","tool_use","vision","reasoning"],
             "reasoning_efforts":["off","low","medium","xhigh"],
             "reasoning_effort_budgets":{"low":2048,"medium":8192},
             "reasoning_effort_values":{"low":"low","medium":"medium","xhigh":"xhigh"},
             "default_reasoning_effort":"medium","input_modalities":["text","image"]}]}"#,
        );
        assert_eq!(model.id, "qwen-sushi");
        assert_eq!(model.levels, [ThinkingLevel::Off, ThinkingLevel::Low, ThinkingLevel::Medium, ThinkingLevel::Xhigh]);
        // "off" is what the server lists; the OpenAI word for it is what a request must carry.
        assert_eq!(model.level_words["off"], "none");
        assert_eq!(model.level_words["xhigh"], "xhigh");
        assert_eq!(model.default_level, Some(ThinkingLevel::Medium));
        assert_eq!(model.context_window, Some(974848));
        assert!(model.images);
    }

    #[test]
    fn a_model_that_only_says_it_reasons_gets_the_documented_words() {
        let model = facts(r#"{"data":[{"id":"a","capabilities":["reasoning"]},{"id":"b","capabilities":["chat"]}]}"#);
        assert_eq!(model.levels, [ThinkingLevel::Off, ThinkingLevel::Minimal, ThinkingLevel::Low, ThinkingLevel::Medium, ThinkingLevel::High]);
        assert_eq!(model.level_words["low"], "low");
        assert_eq!(ModelFacts::union(std::slice::from_ref(&model)), model.levels);
        let quiet = facts(r#"{"data":[{"id":"b","capabilities":["chat"]}]}"#);
        assert!(!quiet.reasons());
    }

    #[test]
    fn a_served_row_that_says_it_does_not_reason_is_believed() {
        let model = facts(r#"{"data":[{"id":"a","reasoning":false,"reasoning_efforts":["low"]}]}"#);
        assert!(model.levels.is_empty(), "an explicit false outranks a leftover list");
    }

    #[test]
    fn unknown_words_and_unknown_shapes_are_left_out() {
        let model = facts(r#"{"data":[{"id":"a","reasoning_efforts":["low","ultra","low",""],"reasoning_effort_values":{"low":"LOW!"}}]}"#);
        assert_eq!(model.levels, [ThinkingLevel::Low]);
        assert_eq!(model.level_words["low"], "low");
        assert!(facts(r#"{"data":[{"id":"a","default_reasoning_effort":"ultra","reasoning_efforts":["low"]}]}"#).default_level.is_none());
        assert_eq!(parse_models(&serde_json::json!({"models": ["a"]})).len(), 0, "a list in another shape reads as no models");
        assert_eq!(parse_models(&serde_json::json!({"data": [{"name": "no id"}, {"id": "ok"}]})).len(), 1);
        assert_eq!(facts(r#"{"data":[{"id":"a","reasoning":true,"max_model_len":32000}]}"#).context_window, Some(32000));
    }

    #[test]
    fn a_list_url_is_the_servers_own_and_only_loopback_over_http() {
        assert_eq!(list_url("http://localhost:12345/v1").unwrap().as_str(), "http://localhost:12345/v1/models");
        assert_eq!(list_url("https://gateway.example.com/api/v1/").unwrap().as_str(), "https://gateway.example.com/api/v1/models");
        assert_eq!(list_url("https://gateway.example.com").unwrap().as_str(), "https://gateway.example.com/v1/models");
        assert!(list_url("http://example.com/v1").is_err(), "plain HTTP to another machine is refused");
        assert!(list_url("http://localhost:1/v1/models").is_ok(), "a doubled /v1 is normalized away");
        assert!(list_url("").is_err());
    }

    #[test]
    fn the_snippet_is_a_table_the_catalog_accepts() {
        let models = vec![
            facts(
                r#"{"data":[{"id":"reasoning-model","reasoning_efforts":["off","low","xhigh"],"reasoning_effort_values":{"xhigh":"xhigh"},"default_reasoning_effort":"low","context_length":262144}]}"#,
            ),
            facts(r#"{"data":[{"id":"plain-model","reasoning":false}]}"#),
        ];
        let text = format!(
            "[[providers]]\nname = \"local\"\nkind = \"openai-compatible\"\nbase_url = \"http://localhost:1/v1\"\nmodels = [\"reasoning-model\", \"plain-model\"]\n{}",
            config_snippet(&models)
        );
        let (config, diagnostics) = crate::config::Config::parse(&text, "test").unwrap();
        assert!(diagnostics.is_empty(), "{diagnostics:?}\n{text}");
        let catalog = crate::catalog::Catalog::default().with_user_tables(config.providers).unwrap();
        let entry = catalog.provider("local").unwrap();
        assert_eq!(entry.thinking_levels("reasoning-model").iter().map(|level| level.as_str()).collect::<Vec<_>>(), ["off", "low", "xhigh"]);
        assert_eq!(entry.default_thinking_level("reasoning-model"), Some(ThinkingLevel::Low));
        assert_eq!(entry.mapped_thinking_value("reasoning-model", ThinkingLevel::Off), Some("none"));
        assert!(entry.thinking_levels("plain-model").is_empty(), "a model the server says nothing about still has none");
    }
}
