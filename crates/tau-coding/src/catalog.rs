//! The provider catalog: which providers and models Tau knows, as data.
//!
//! The built-in catalog is a TOML file compiled into the binary. A user adds providers or
//! overrides parts of built-in ones with `[[providers]]` tables of the same shape in
//! `config.toml`. Nothing here talks to a network: the catalog only describes.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use serde_json::Value;
use tau_ai::JsonObject;
use tau_ai::providers::huggingface::validate_inference_provider;

use crate::thinking::ThinkingLevel;

const BUILTIN_CATALOG: &str = include_str!("../data/catalog.toml");
const CATALOG_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct CatalogError(pub String);

/// The family of API a provider speaks by default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum ProviderKind {
    #[serde(rename = "openai-compatible")]
    OpenAiCompatible,
    #[serde(rename = "anthropic")]
    Anthropic,
    #[serde(rename = "openai-codex")]
    OpenAiCodex,
    #[serde(rename = "google-generative-ai")]
    Google,
    #[serde(rename = "mistral-conversations")]
    Mistral,
    #[serde(rename = "bedrock")]
    Bedrock,
}

impl ProviderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiCompatible => "openai-compatible",
            Self::Anthropic => "anthropic",
            Self::OpenAiCodex => "openai-codex",
            Self::Google => "google-generative-ai",
            Self::Mistral => "mistral-conversations",
            Self::Bedrock => "bedrock",
        }
    }

    fn default_api(self) -> Api {
        match self {
            Self::OpenAiCompatible => Api::OpenAiCompletions,
            Self::Anthropic => Api::AnthropicMessages,
            Self::OpenAiCodex => Api::OpenAiCodexResponses,
            Self::Google => Api::GoogleGenerativeAi,
            Self::Mistral => Api::MistralConversations,
            Self::Bedrock => Api::BedrockConverse,
        }
    }
}

/// The wire protocol one model is served over.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum Api {
    #[serde(rename = "openai-completions")]
    OpenAiCompletions,
    #[serde(rename = "openai-responses")]
    OpenAiResponses,
    #[serde(rename = "anthropic-messages")]
    AnthropicMessages,
    #[serde(rename = "google-generative-ai")]
    GoogleGenerativeAi,
    #[serde(rename = "mistral-conversations")]
    MistralConversations,
    #[serde(rename = "openai-codex-responses")]
    OpenAiCodexResponses,
    #[serde(rename = "bedrock-converse")]
    BedrockConverse,
}

impl Api {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiCompletions => "openai-completions",
            Self::OpenAiResponses => "openai-responses",
            Self::AnthropicMessages => "anthropic-messages",
            Self::GoogleGenerativeAi => "google-generative-ai",
            Self::MistralConversations => "mistral-conversations",
            Self::OpenAiCodexResponses => "openai-codex-responses",
            Self::BedrockConverse => "bedrock-converse",
        }
    }
}

/// Prices in US dollars per million tokens.
#[derive(Debug, Clone, Copy, PartialEq, Default, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct Cost {
    #[serde(default)]
    pub input: f64,
    #[serde(default)]
    pub output: f64,
    #[serde(default, rename = "cacheRead")]
    pub cache_read: f64,
    /// The five-minute cache-write rate.
    #[serde(default, rename = "cacheWrite")]
    pub cache_write: f64,
    /// The one-hour cache-write rate, when it differs.
    #[serde(default, rename = "cacheWrite1h")]
    pub cache_write_1h: Option<f64>,
}

/// A price that applies up to an input size. The last tier has no limit.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CostTier {
    #[serde(default)]
    pub max_input_tokens: Option<u64>,
    #[serde(flatten)]
    pub cost: Cost,
}

/// What the catalog knows about one model.
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelMetadata {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub api: Option<Api>,
    #[serde(default)]
    pub base_url: Option<String>,
    /// `Some(false)` means the model has no reasoning to configure.
    #[serde(default)]
    pub reasoning: Option<bool>,
    /// `text`, `image`.
    #[serde(default)]
    pub input: Vec<String>,
    #[serde(default)]
    pub context_window: Option<u64>,
    #[serde(default)]
    pub max_tokens: Option<u64>,
    #[serde(default)]
    pub cost: Option<Cost>,
    #[serde(default)]
    pub cost_tiers: Vec<CostTier>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub compat: JsonObject,
    /// The provider's word for a thinking level, where it differs from Tau's.
    #[serde(default)]
    pub thinking_level_map: BTreeMap<String, String>,
    #[serde(default)]
    pub unsupported_thinking_levels: Vec<String>,
}

/// A provider table as written in TOML. Every field is optional so that a user table can
/// override just part of a built-in provider.
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderTable {
    pub name: String,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub kind: Option<ProviderKind>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api_key_env: Option<String>,
    #[serde(default)]
    pub credential_name: Option<String>,
    #[serde(default)]
    pub auth_methods: Option<Vec<String>>,
    #[serde(default)]
    pub models: Option<Vec<String>>,
    #[serde(default)]
    pub removed_models: Option<Vec<String>>,
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub docs_url: Option<String>,
    #[serde(default)]
    pub api: Option<Api>,
    #[serde(default)]
    pub headers: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub compat: Option<JsonObject>,
    #[serde(default)]
    pub thinking_levels: Option<Vec<String>>,
    #[serde(default)]
    pub thinking_models: Option<Vec<String>>,
    #[serde(default)]
    pub thinking_default: Option<String>,
    #[serde(default)]
    pub thinking_parameter: Option<String>,
    #[serde(default)]
    pub context_windows: Option<BTreeMap<String, u64>>,
    #[serde(default)]
    pub model_metadata: Option<BTreeMap<String, ModelMetadata>>,
    /// Longest silence tolerated while a response streams, in seconds.
    #[serde(default)]
    pub timeout_seconds: Option<f64>,
    #[serde(default)]
    pub max_retries: Option<u32>,
    #[serde(default)]
    pub max_retry_delay_seconds: Option<f64>,
    /// Hugging Face: pin a model to one inference provider (`model = "provider"`).
    #[serde(default)]
    pub inference_providers: Option<BTreeMap<String, String>>,
    /// Bedrock: the AWS region and named profile to use.
    #[serde(default)]
    pub region: Option<String>,
    #[serde(default)]
    pub aws_profile: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CatalogFile {
    schema_version: u32,
    #[serde(default)]
    providers: Vec<ProviderTable>,
}

/// A provider with everything resolved.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderEntry {
    pub name: String,
    pub display_name: String,
    pub kind: ProviderKind,
    pub base_url: String,
    pub api_key_env: Option<String>,
    pub credential_name: Option<String>,
    /// `api_key`, `oauth`, `aws`.
    pub auth_methods: Vec<String>,
    pub models: Vec<String>,
    pub default_model: Option<String>,
    pub docs_url: Option<String>,
    pub api: Api,
    pub headers: BTreeMap<String, String>,
    pub compat: JsonObject,
    /// `None` means thinking is declared per model, in its metadata.
    pub thinking_levels: Option<Vec<ThinkingLevel>>,
    pub thinking_models: Vec<String>,
    pub thinking_default: Option<ThinkingLevel>,
    /// `reasoning_effort`, `reasoning.effort` or `anthropic.thinking`.
    pub thinking_parameter: Option<String>,
    pub context_windows: BTreeMap<String, u64>,
    pub model_metadata: BTreeMap<String, ModelMetadata>,
    pub timeout_seconds: Option<f64>,
    pub max_retries: Option<u32>,
    pub max_retry_delay_seconds: Option<f64>,
    pub inference_providers: BTreeMap<String, String>,
    pub region: Option<String>,
    pub aws_profile: Option<String>,
    /// Whether the provider comes from the built-in catalog (possibly with user overrides).
    pub builtin: bool,
    pub(crate) managed_local: bool,
    removed_models: BTreeSet<String>,
    public_transport: bool,
}

fn parse_levels(values: &[String], field: &str, provider: &str) -> Result<Vec<ThinkingLevel>, CatalogError> {
    crate::thinking::parse_levels(values).map_err(|error| CatalogError(format!("provider {provider}: {field}: {error}")))
}

fn host(url: &str) -> String {
    reqwest::Url::parse(url).ok().and_then(|url| url.host_str().map(str::to_owned)).unwrap_or_default()
}

impl ProviderEntry {
    pub(crate) fn from_table(table: ProviderTable, builtin: bool) -> Result<Self, CatalogError> {
        let name = table.name.trim().to_owned();
        let fail = |message: &str| CatalogError(format!("provider {name}: {message}"));
        if name.is_empty() {
            return Err(CatalogError("a provider needs a non-empty name".to_owned()));
        }
        let kind = table.kind.ok_or_else(|| fail("kind is required (for example \"openai-compatible\")"))?;
        let base_url = table.base_url.unwrap_or_default().trim().trim_end_matches('/').to_owned();
        if base_url.is_empty() && kind != ProviderKind::Bedrock {
            return Err(fail("base_url is required"));
        }
        let thinking_levels = match &table.thinking_levels {
            Some(levels) => Some(parse_levels(levels, "thinking_levels", &name)?),
            None => None,
        };
        let thinking_default = match &table.thinking_default {
            Some(level) => Some(level.parse::<ThinkingLevel>().map_err(|error| fail(&format!("thinking_default: {error}")))?),
            None => None,
        };
        let mut entry = Self {
            display_name: table.display_name.unwrap_or_else(|| name.clone()),
            kind,
            base_url,
            api_key_env: table.api_key_env.filter(|value| !value.is_empty()),
            credential_name: table.credential_name.filter(|value| !value.is_empty()),
            auth_methods: table.auth_methods.unwrap_or_else(|| vec!["api_key".to_owned()]),
            models: table.models.unwrap_or_default(),
            default_model: table.default_model,
            docs_url: table.docs_url,
            api: table.api.unwrap_or_else(|| kind.default_api()),
            headers: table.headers.unwrap_or_default(),
            compat: table.compat.unwrap_or_default(),
            thinking_levels,
            thinking_models: table.thinking_models.unwrap_or_default(),
            thinking_default,
            thinking_parameter: table.thinking_parameter,
            context_windows: table.context_windows.unwrap_or_default(),
            model_metadata: table.model_metadata.unwrap_or_default(),
            timeout_seconds: table.timeout_seconds,
            max_retries: table.max_retries,
            max_retry_delay_seconds: table.max_retry_delay_seconds,
            inference_providers: table.inference_providers.unwrap_or_default(),
            region: table.region,
            aws_profile: table.aws_profile,
            builtin,
            managed_local: false,
            removed_models: BTreeSet::new(),
            public_transport: builtin,
            name,
        };
        entry.remove_models(table.removed_models.unwrap_or_default());
        entry.validate()?;
        Ok(entry)
    }

    /// Apply a user table to this provider: values replace, models and maps merge.
    fn overlay(&mut self, table: ProviderTable) -> Result<(), CatalogError> {
        let name = self.name.clone();
        macro_rules! replace {
            ($($field:ident),+) => { $(if let Some(value) = table.$field { self.$field = value; })+ };
        }
        macro_rules! replace_optional {
            ($($field:ident),+) => { $(if table.$field.is_some() { self.$field = table.$field; })+ };
        }
        if table.kind.is_some_and(|kind| kind != self.kind)
            || table.api.is_some_and(|api| api != self.api)
            || table.base_url.as_deref().is_some_and(|url| url.trim().trim_end_matches('/') != self.base_url)
        {
            self.public_transport = false;
        }
        replace!(display_name, kind, api);
        replace_optional!(api_key_env, credential_name, default_model, docs_url, timeout_seconds, max_retries, max_retry_delay_seconds, region, aws_profile);
        if let Some(base_url) = table.base_url {
            self.base_url = base_url.trim().trim_end_matches('/').to_owned();
        }
        if let Some(methods) = table.auth_methods {
            self.auth_methods = methods;
        }
        if let Some(mut models) = table.models {
            // The user's models come first; built-in ones follow.
            for model in std::mem::take(&mut self.models) {
                if !models.contains(&model) {
                    models.push(model);
                }
            }
            self.models = models;
        }
        self.headers.extend(table.headers.unwrap_or_default());
        self.compat.extend(table.compat.unwrap_or_default());
        // The provider-wide map is also a user override of shipped model facts.
        for (model, window) in table.context_windows.unwrap_or_default() {
            if let Some(metadata) = self.model_metadata.get_mut(&model) {
                metadata.context_window = Some(window);
            }
            self.context_windows.insert(model, window);
        }
        self.inference_providers.extend(table.inference_providers.unwrap_or_default());
        if let Some(levels) = &table.thinking_levels {
            // The thinking settings are replaced as a group.
            self.thinking_levels = Some(parse_levels(levels, "thinking_levels", &name)?);
            self.thinking_models = table.thinking_models.clone().unwrap_or_default();
            self.thinking_default = None;
            self.thinking_parameter = table.thinking_parameter.clone();
        }
        if let Some(level) = &table.thinking_default {
            self.thinking_default = Some(level.parse().map_err(|error| CatalogError(format!("provider {name}: thinking_default: {error}")))?);
        }
        for (model, incoming) in table.model_metadata.unwrap_or_default() {
            match self.model_metadata.get_mut(&model) {
                None => {
                    self.model_metadata.insert(model, incoming);
                }
                Some(existing) => {
                    let mut headers = std::mem::take(&mut existing.headers);
                    headers.extend(incoming.headers.clone());
                    let mut compat = std::mem::take(&mut existing.compat);
                    compat.extend(incoming.compat.clone());
                    let mut level_map = std::mem::take(&mut existing.thinking_level_map);
                    level_map.extend(incoming.thinking_level_map.clone());
                    let previous = std::mem::replace(existing, incoming);
                    existing.headers = headers;
                    existing.compat = compat;
                    existing.thinking_level_map = level_map;
                    // Fields the override does not name keep their built-in value.
                    macro_rules! keep {
                        ($($field:ident),+) => { $(if existing.$field.is_none() { existing.$field = previous.$field; })+ };
                    }
                    keep!(name, api, base_url, reasoning, context_window, max_tokens, cost);
                    if existing.input.is_empty() {
                        existing.input = previous.input;
                    }
                    if existing.cost_tiers.is_empty() {
                        existing.cost_tiers = previous.cost_tiers;
                    }
                    if existing.unsupported_thinking_levels.is_empty() {
                        existing.unsupported_thinking_levels = previous.unsupported_thinking_levels;
                    }
                }
            }
        }
        self.remove_models(table.removed_models.unwrap_or_default());
        self.validate()
    }

    fn remove_models(&mut self, removed: Vec<String>) {
        self.removed_models.extend(removed);
        let removed = &self.removed_models;
        if removed.is_empty() {
            return;
        }
        self.models.retain(|model| !removed.contains(model));
        self.thinking_models.retain(|model| !removed.contains(model));
        self.model_metadata.retain(|model, _| !removed.contains(model));
        self.context_windows.retain(|model, _| !removed.contains(model));
        self.inference_providers.retain(|model, _| !removed.contains(model));
        if self.default_model.as_ref().is_some_and(|model| removed.contains(model)) {
            self.default_model = self.models.first().cloned();
        }
    }

    pub(crate) fn withdrawn_model(&self, id: &str) -> bool {
        self.removed_models.contains(id)
    }

    pub(crate) fn accepts_public_models(&self) -> bool {
        self.public_transport
    }

    fn validate(&self) -> Result<(), CatalogError> {
        let fail = |message: String| Err(CatalogError(format!("provider {}: {message}", self.name)));
        if self.models.iter().any(|model| model.trim().is_empty()) {
            return fail("model names must not be empty".to_owned());
        }
        if let Some(default) = &self.default_model
            && !self.models.contains(default)
        {
            return fail(format!("default_model {default} is not listed in models"));
        }
        if !self.inference_providers.is_empty() && (self.name != "huggingface" || self.kind != ProviderKind::OpenAiCompatible) {
            return fail("inference_providers preferences are only supported for the Hugging Face provider".to_owned());
        }
        for (model, route) in &self.inference_providers {
            if !self.models.contains(model) {
                return fail(format!("inference_providers names an unknown model: {model}"));
            }
            if let Err(error) = validate_inference_provider(route) {
                return fail(format!("inference_providers for {model}: {error}"));
            }
        }
        if let Some(model) = self.thinking_models.iter().find(|model| !self.models.contains(model)) {
            return fail(format!("thinking_models names an unknown model: {model}"));
        }
        if let Some((model, _)) = self.context_windows.iter().find(|(model, _)| !self.models.contains(model)) {
            return fail(format!("context_windows names an unknown model: {model}"));
        }
        if let Some((model, _)) = self.context_windows.iter().find(|(_, window)| **window == 0) {
            return fail(format!("context window of {model} must be positive"));
        }
        if let Some(parameter) = &self.thinking_parameter
            && !matches!(parameter.as_str(), "reasoning_effort" | "reasoning.effort" | "anthropic.thinking")
        {
            return fail(format!("thinking_parameter must be \"reasoning_effort\", \"reasoning.effort\" or \"anthropic.thinking\" (got {parameter})"));
        }
        for (model, metadata) in &self.model_metadata {
            let unknown_level =
                metadata.thinking_level_map.keys().chain(&metadata.unsupported_thinking_levels).find(|level| level.parse::<ThinkingLevel>().is_err());
            if let Some(level) = unknown_level {
                return fail(format!("model {model} names an unknown thinking level: {level}"));
            }
            let tiers = &metadata.cost_tiers;
            let limits: Vec<u64> = tiers.iter().filter_map(|tier| tier.max_input_tokens).collect();
            let open_ended = tiers.last().is_some_and(|tier| tier.max_input_tokens.is_none());
            if !tiers.is_empty() && (!open_ended || limits.len() != tiers.len() - 1 || limits.windows(2).any(|pair| pair[0] >= pair[1])) {
                return fail(format!("cost_tiers of {model} need strictly increasing max_input_tokens and a final tier without a limit"));
            }
        }
        Ok(())
    }

    /// The name this provider's saved login or API key is stored under: its
    /// `credential_name`, or its own name when it has none.
    pub fn credential_key(&self) -> &str {
        self.credential_name.as_deref().unwrap_or(&self.name)
    }

    pub fn has_model(&self, model: &str) -> bool {
        self.models.iter().any(|candidate| candidate == model)
    }

    pub fn metadata(&self, model: &str) -> Option<&ModelMetadata> {
        self.model_metadata.get(model)
    }

    /// The name to show for a model.
    pub fn model_name(&self, model: &str) -> String {
        self.metadata(model).and_then(|metadata| metadata.name.clone()).unwrap_or_else(|| model.to_owned())
    }

    pub fn api_for(&self, model: &str) -> Api {
        self.metadata(model).and_then(|metadata| metadata.api).unwrap_or(self.api)
    }

    pub fn base_url_for(&self, model: &str) -> &str {
        self.metadata(model).and_then(|metadata| metadata.base_url.as_deref()).filter(|url| !url.is_empty()).unwrap_or(&self.base_url)
    }

    /// Provider headers with the model's own on top.
    pub fn headers_for(&self, model: &str) -> Vec<(String, String)> {
        let mut headers = self.headers.clone();
        if let Some(metadata) = self.metadata(model) {
            headers.extend(metadata.headers.clone());
        }
        headers.into_iter().collect()
    }

    pub fn context_window(&self, model: &str) -> Option<u64> {
        self.metadata(model).and_then(|metadata| metadata.context_window).or_else(|| self.context_windows.get(model).copied())
    }

    pub fn max_tokens(&self, model: &str) -> Option<u64> {
        self.metadata(model).and_then(|metadata| metadata.max_tokens)
    }

    pub fn supports_images(&self, model: &str) -> bool {
        self.metadata(model).is_some_and(|metadata| metadata.input.iter().any(|input| input == "image"))
    }

    /// The price for a request with `input_tokens` of prompt: the first tier that covers it,
    /// or the flat price.
    pub fn cost_for(&self, model: &str, input_tokens: u64) -> Option<Cost> {
        let metadata = self.metadata(model)?;
        metadata.cost_tiers.iter().find(|tier| tier.max_input_tokens.is_none_or(|limit| input_tokens <= limit)).map(|tier| tier.cost).or(metadata.cost)
    }

    /// Server quirks for a model: what Tau detects from the provider, then the provider's
    /// `compat`, then the model's own.
    pub fn compat_for(&self, model: &str) -> JsonObject {
        let base_url = self.base_url_for(model);
        let named = |name: &str, fragment: &str| self.name == name || base_url.contains(fragment);
        let together = named("together", "api.together.ai");
        let zai = named("zai", "api.z.ai");
        let moonshot = self.name.starts_with("moonshotai") || base_url.contains("moonshot.");
        let grok = named("xai", "api.x.ai");
        let deepseek = named("deepseek", "deepseek.com");
        let cerebras = named("cerebras", "cerebras.ai");
        let openrouter = named("openrouter", "openrouter.ai");
        let opencode = self.name.starts_with("opencode");
        let openai_api = host(base_url) == "api.openai.com";
        let anthropic_api = host(base_url) == "api.anthropic.com";
        let responses = self.api_for(model) == Api::OpenAiResponses;
        let nonstandard = cerebras || grok || together || deepseek || zai || moonshot;
        let thinking_format = if deepseek {
            "deepseek"
        } else if zai {
            "zai"
        } else if together {
            "together"
        } else if openrouter {
            "openrouter"
        } else {
            "openai"
        };
        let affinity_format = if openrouter {
            "openrouter"
        } else if opencode {
            "opencode"
        } else {
            "openai"
        };
        let mut compat = JsonObject::new();
        let mut set = |key: &str, value: Value| {
            compat.insert(key.to_owned(), value);
        };
        set("supportsStore", Value::Bool(!nonstandard));
        set("supportsReasoningEffort", Value::Bool(!(grok || zai || moonshot || together)));
        set("supportsUsageInStreaming", Value::Bool(true));
        set("maxTokensField", Value::from(if moonshot || together { "max_tokens" } else { "max_completion_tokens" }));
        set("thinkingFormat", Value::from(thinking_format));
        set("supportsLongCacheRetention", Value::Bool(!together));
        // Prompt-cache fields and affinity headers are not accepted by every gateway, so they
        // default on only where they are known to be needed or safe.
        set("supportsPromptCacheKey", Value::Bool(openai_api));
        set("sendSessionAffinityHeaders", Value::Bool((openai_api && responses) || opencode));
        set("sessionAffinityFormat", Value::from(affinity_format));
        // Only first-party Anthropic is known to accept cache_control everywhere.
        set("supportsCacheControl", Value::Bool(anthropic_api));
        set("supportsCacheControlOnTools", Value::Bool(true));
        compat.extend(self.compat.clone());
        if let Some(metadata) = self.metadata(model) {
            compat.extend(metadata.compat.clone());
        }
        compat
    }

    fn map_supports(metadata: &ModelMetadata, level: ThinkingLevel) -> bool {
        if metadata.unsupported_thinking_levels.iter().any(|name| name == level.as_str()) {
            return false;
        }
        // The two highest levels exist only where a model names them.
        metadata.thinking_level_map.contains_key(level.as_str()) || !matches!(level, ThinkingLevel::Xhigh | ThinkingLevel::Max)
    }

    /// The thinking levels a user can choose for a model. Empty when it has none to choose.
    pub fn thinking_levels(&self, model: &str) -> Vec<ThinkingLevel> {
        let metadata = self.metadata(model);
        if metadata.is_some_and(|metadata| metadata.reasoning == Some(false)) {
            return Vec::new();
        }
        let Some(provider_levels) = &self.thinking_levels else {
            return match metadata {
                Some(metadata) if metadata.reasoning == Some(true) => {
                    ThinkingLevel::ALL.into_iter().filter(|level| Self::map_supports(metadata, *level)).collect()
                }
                _ => Vec::new(),
            };
        };
        if !self.thinking_models.is_empty() && !self.thinking_models.iter().any(|candidate| candidate == model) {
            return Vec::new();
        }
        ThinkingLevel::ALL
            .into_iter()
            .filter(|level| {
                let mapped = metadata.is_some_and(|metadata| metadata.thinking_level_map.contains_key(level.as_str()));
                let declared = provider_levels.contains(level) || mapped;
                let supported = metadata.is_none_or(|metadata| {
                    let undescribed = metadata.reasoning.is_none() && metadata.thinking_level_map.is_empty() && metadata.unsupported_thinking_levels.is_empty();
                    undescribed || Self::map_supports(metadata, *level)
                });
                declared && supported
            })
            .collect()
    }

    /// The level a new session starts with for a model.
    pub fn default_thinking_level(&self, model: &str) -> Option<ThinkingLevel> {
        let levels = self.thinking_levels(model);
        self.thinking_default
            .filter(|level| levels.contains(level))
            .or_else(|| levels.contains(&ThinkingLevel::DEFAULT).then_some(ThinkingLevel::DEFAULT))
            .or_else(|| levels.first().copied())
    }

    /// The provider's own word for a thinking level, when the catalog names one.
    pub fn mapped_thinking_value(&self, model: &str, level: ThinkingLevel) -> Option<&str> {
        self.metadata(model)?.thinking_level_map.get(level.as_str()).map(String::as_str)
    }
}

/// The providers Tau can use: the built-in catalog with the user's tables applied.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Catalog {
    pub providers: Vec<ProviderEntry>,
}

/// Parse a catalog TOML document into provider tables.
pub fn parse_catalog_tables(text: &str, origin: &str) -> Result<Vec<ProviderTable>, CatalogError> {
    let file: CatalogFile = toml::from_str(text).map_err(|error| CatalogError(format!("{origin}: {error}")))?;
    if file.schema_version != CATALOG_SCHEMA_VERSION {
        return Err(CatalogError(format!("{origin}: unsupported schema_version {} (this version reads {CATALOG_SCHEMA_VERSION})", file.schema_version)));
    }
    Ok(file.providers)
}

impl Catalog {
    /// The catalog compiled into this binary.
    pub fn builtin() -> Result<Self, CatalogError> {
        let tables = parse_catalog_tables(BUILTIN_CATALOG, "built-in catalog")?;
        let providers = tables.into_iter().map(|table| ProviderEntry::from_table(table, true)).collect::<Result<Vec<_>, _>>()?;
        Ok(Self { providers })
    }

    /// Apply user tables: a table named like an existing provider overrides it; any other
    /// table adds a provider.
    pub fn with_user_tables(mut self, tables: Vec<ProviderTable>) -> Result<Self, CatalogError> {
        for table in tables {
            match self.providers.iter_mut().find(|provider| provider.name == table.name.trim()) {
                Some(existing) => existing.overlay(table)?,
                None => self.providers.push(ProviderEntry::from_table(table, false)?),
            }
        }
        Ok(self)
    }

    pub fn provider(&self, name: &str) -> Option<&ProviderEntry> {
        self.providers.iter().find(|provider| provider.name == name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tables(text: &str) -> Vec<ProviderTable> {
        parse_catalog_tables(&format!("schema_version = 1\n{text}"), "test").unwrap()
    }

    #[test]
    fn the_built_in_catalog_is_valid_and_complete() {
        let catalog = Catalog::builtin().unwrap();
        assert_eq!(catalog.providers.len(), 29);
        for provider in &catalog.providers {
            assert!(!provider.models.is_empty(), "{} has no models", provider.name);
            assert!(provider.default_model.is_some(), "{} has no default model", provider.name);
        }
        let anthropic = catalog.provider("anthropic").unwrap();
        assert_eq!(anthropic.kind, ProviderKind::Anthropic);
        assert_eq!(anthropic.api_for("claude-opus-5"), Api::AnthropicMessages);
        assert_eq!(anthropic.context_window("claude-opus-5"), Some(1_000_000));
        assert!(anthropic.supports_images("claude-haiku-4-5"));
        assert_eq!(anthropic.compat_for("claude-opus-5")["forceAdaptiveThinking"], true);
        assert_eq!(anthropic.compat_for("claude-opus-5")["supportsCacheControl"], true);
        assert_eq!(anthropic.cost_for("claude-opus-5", 10).unwrap().cache_write_1h, Some(10.0));
        assert_eq!(anthropic.auth_methods, ["api_key", "oauth"]);

        let copilot = catalog.provider("github-copilot").unwrap();
        assert_eq!(copilot.api_for("claude-sonnet-5"), Api::AnthropicMessages);
        assert_eq!(copilot.api_for("gpt-5.4"), Api::OpenAiResponses);
        assert_eq!(copilot.api_for("gpt-4.1"), Api::OpenAiCompletions);
        assert_eq!(copilot.compat_for("claude-sonnet-5")["supportsCacheControl"], false);

        let bedrock = catalog.provider("bedrock").unwrap();
        assert_eq!(bedrock.api_for("global.anthropic.claude-haiku-4-5-20251001-v1:0"), Api::BedrockConverse);
        assert!(bedrock.thinking_levels("us.amazon.nova-micro-v1:0").is_empty());
        let openrouter = catalog.provider("openrouter").unwrap();
        assert_eq!(openrouter.compat_for("auto")["thinkingFormat"], "openrouter");
        assert_eq!(openrouter.context_window("auto"), Some(2_000_000));
    }

    #[test]
    fn thinking_levels_follow_the_model() {
        let catalog = Catalog::builtin().unwrap();
        let anthropic = catalog.provider("anthropic").unwrap();
        let names = |levels: Vec<ThinkingLevel>| levels.into_iter().map(ThinkingLevel::as_str).collect::<Vec<_>>();
        assert_eq!(names(anthropic.thinking_levels("claude-haiku-4-5")), ["off", "minimal", "low", "medium", "high"]);
        assert_eq!(names(anthropic.thinking_levels("claude-opus-4-7")), ["off", "low", "medium", "high", "xhigh"]);
        assert_eq!(anthropic.mapped_thinking_value("claude-opus-5", ThinkingLevel::Xhigh), Some("max"));
        assert_eq!(anthropic.default_thinking_level("claude-opus-5"), Some(ThinkingLevel::Medium));
        let openai = catalog.provider("openai").unwrap();
        assert!(openai.thinking_levels("gpt-4.1").is_empty(), "not a reasoning model");
        assert!(openai.thinking_levels("gpt-5.4").contains(&ThinkingLevel::High));
        assert_eq!(openai.default_thinking_level("gpt-4.1"), None);
    }

    #[test]
    fn user_tables_add_providers_and_override_parts_of_built_in_ones() {
        let user = tables(
            r#"
[[providers]]
name = "local"
kind = "openai-compatible"
base_url = "http://localhost:11434/v1/"
models = ["qwen-coder"]
default_model = "qwen-coder"
[providers.context_windows]
qwen-coder = 64000

[[providers]]
name = "anthropic"
models = ["claude-next"]
removed_models = ["claude-opus-4-1"]
timeout_seconds = 300
compat = { supportsLongCacheRetention = false }
[providers.model_metadata.claude-opus-5]
max_tokens = 32000
[providers.model_metadata.claude-opus-5.compat]
extra = 1
"#,
        );
        let catalog = Catalog::builtin().unwrap().with_user_tables(user).unwrap();
        let local = catalog.provider("local").unwrap();
        assert_eq!((local.base_url.as_str(), local.builtin), ("http://localhost:11434/v1", false));
        assert_eq!(local.context_window("qwen-coder"), Some(64000));
        assert_eq!(local.api, Api::OpenAiCompletions);

        let anthropic = catalog.provider("anthropic").unwrap();
        assert_eq!(anthropic.models[0], "claude-next", "user models come first");
        assert!(anthropic.has_model("claude-sonnet-5") && !anthropic.has_model("claude-opus-4-1"));
        assert_eq!(anthropic.timeout_seconds, Some(300.0));
        assert_eq!(anthropic.max_tokens("claude-opus-5"), Some(32000));
        assert_eq!(anthropic.context_window("claude-opus-5"), Some(1_000_000), "unnamed fields keep their built-in value");
        let compat = anthropic.compat_for("claude-opus-5");
        assert_eq!(
            (&compat["supportsLongCacheRetention"], &compat["extra"], &compat["forceAdaptiveThinking"]),
            (&Value::Bool(false), &Value::from(1), &Value::Bool(true))
        );
    }

    #[test]
    fn mistakes_in_catalog_tables_fail_with_a_pointed_message() {
        let error = parse_catalog_tables("schema_version = 1\n[[providers]]\nname = \"x\"\nbase_ur = \"typo\"\n", "config.toml").unwrap_err();
        assert!(error.0.starts_with("config.toml:") && error.0.contains("base_ur"), "{}", error.0);
        let error = parse_catalog_tables("schema_version = 9\n", "f").unwrap_err();
        assert!(error.0.contains("unsupported schema_version 9"));
        let cases = [
            ("[[providers]]\nname = \"n\"\nbase_url = \"http://x\"\n", "kind is required"),
            ("[[providers]]\nname = \"n\"\nkind = \"openai-compatible\"\n", "base_url is required"),
            (
                "[[providers]]\nname = \"n\"\nkind = \"anthropic\"\nbase_url = \"http://x\"\nmodels = [\"a\"]\ndefault_model = \"b\"\n",
                "default_model b is not listed in models",
            ),
            (
                "[[providers]]\nname = \"n\"\nkind = \"anthropic\"\nbase_url = \"http://x\"\nmodels = [\"a\"]\nthinking_levels = [\"extreme\"]\n",
                "Unknown thinking mode: extreme",
            ),
            (
                "[[providers]]\nname = \"n\"\nkind = \"anthropic\"\nbase_url = \"http://x\"\nmodels = [\"a\"]\n[providers.context_windows]\nb = 5\n",
                "context_windows names an unknown model: b",
            ),
        ];
        for (text, expected) in cases {
            let error = Catalog::default().with_user_tables(tables(text)).unwrap_err();
            assert!(error.0.contains(expected), "{} should contain {expected}", error.0);
        }
    }
}
