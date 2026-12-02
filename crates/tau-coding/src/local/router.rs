//! A client of the server's documented model-list and router interfaces.

use std::collections::HashSet;
use std::time::Duration;

use reqwest::{Client, Method, RequestBuilder, StatusCode};
use serde_json::{Value, json};
use tau_ai::CancellationToken;

use super::{Endpoint, LocalError, LocalModel, ModelStatus, Operation, Snapshot, bearer, clean_text};

const MAX_BYTES: usize = 4 * 1024 * 1024;
const ROUTER_BUILDS: std::ops::RangeInclusive<u32> = 9688..=10595;

#[derive(Debug)]
pub(super) struct Server {
    endpoint: Endpoint,
    client: Client,
}

impl Server {
    pub(super) fn new(endpoint: Endpoint, key: Option<&str>) -> Result<Self, LocalError> {
        let mut builder = client_builder().timeout(Duration::from_secs(10));
        if let Some(key) = key {
            let mut headers = reqwest::header::HeaderMap::new();
            headers.insert(reqwest::header::AUTHORIZATION, bearer(key)?);
            builder = builder.default_headers(headers);
        }
        let client = builder.build().map_err(|_| LocalError::new("Could not start the local model HTTP client."))?;
        Ok(Self { endpoint, client })
    }

    fn request(&self, method: Method, route: &str) -> RequestBuilder {
        self.client.request(method, format!("{}{route}", self.endpoint.root())).header(reqwest::header::ACCEPT, "application/json")
    }

    pub(super) async fn snapshot(&self, signal: &CancellationToken) -> Result<Snapshot, LocalError> {
        let started = super::timestamp();
        let (status, properties) = send(self.request(Method::GET, "/props"), signal).await?;
        let properties = match status {
            StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED => Value::Null,
            _ => expect_ok(status, properties, "reading llama.cpp properties")?,
        };
        let router = properties.get("role").and_then(Value::as_str) == Some("router");
        let build = if router { parse_build(&properties) } else { None };
        let managed = build.is_some_and(|build| ROUTER_BUILDS.contains(&build));
        let route = if managed { "/models" } else { "/v1/models" };
        let (status, data) = send(self.request(Method::GET, route), signal).await?;
        let models = models(&expect_ok(status, data, "listing models")?, &properties, router, managed)?;
        Ok(Snapshot::new(self.endpoint.clone(), router, build, managed, models, started))
    }

    pub(super) async fn mutate(&self, operation: Operation, target: &str, signal: &CancellationToken) -> Result<(), LocalError> {
        let before = self.snapshot(signal).await?;
        if !before.managed {
            return Err(LocalError::new("Model management needs llama.cpp router mode on builds b9688 through b10595."));
        }
        let row = before.models.iter().find(|row| row.id == target);
        let allowed = match operation {
            Operation::Load => row.is_some_and(|row| matches!(row.status, ModelStatus::Unloaded | ModelStatus::Failed)),
            Operation::Unload => row.is_some_and(|row| matches!(row.status, ModelStatus::Loaded | ModelStatus::Sleeping)),
            Operation::CancelDownload => row.is_some_and(|row| row.status == ModelStatus::Downloading),
            Operation::Download => row.is_none_or(|row| row.status == ModelStatus::Failed),
        };
        if !allowed {
            let state = row.map_or("not listed", |row| row.status.as_str());
            return Err(LocalError::new(format!("The model is {state}. Refresh before trying that operation.")));
        }
        let route = match operation {
            Operation::Load => "/models/load",
            Operation::Unload | Operation::CancelDownload => "/models/unload",
            Operation::Download => "/models",
        };
        if signal.is_cancelled() {
            return Err(LocalError::new("The operation was cancelled before sending it."));
        }
        let unknown = |why| LocalError::new(format!("{why} The outcome is unknown. Refresh the server status before trying again."));
        let (status, data) = send(self.request(Method::POST, route).json(&json!({"model": target})), signal).await.map_err(unknown)?;
        let accepted = expect_ok(status, data, "requesting the router operation").map_err(unknown)?;
        if accepted.get("success").and_then(Value::as_bool) != Some(true) {
            return Err(LocalError::new("llama.cpp did not acknowledge the operation. Refresh its status before trying again."));
        }
        Ok(())
    }
}

// No redirects (even between ports of the same host) or retries of requests. The auth
// header belongs only to the endpoint whose exact action the user confirmed.
pub(super) fn client_builder() -> reqwest::ClientBuilder {
    tau_ai::http::install_crypto_provider();
    let loopback = [std::net::SocketAddr::from(([127, 0, 0, 1], 0)), std::net::SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, 0))];
    Client::builder()
        .no_proxy()
        .resolve_to_addrs("localhost", &loopback)
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .user_agent(concat!("tau/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(3))
}

pub(super) async fn send(request: RequestBuilder, signal: &CancellationToken) -> Result<(StatusCode, Value), LocalError> {
    let transport = |error| LocalError::new(tau_ai::http::transport_message(error));
    let exchange = async {
        let mut response = request.send().await.map_err(transport)?;
        let status = response.status();
        if !status.is_success() {
            // A failure body may echo the endpoint, parameters or a header. Don't show it.
            return Ok((status, Value::Null));
        }
        let too_large = || LocalError::new("The server response exceeds 4 MiB.");
        if response.content_length().is_some_and(|length| length > MAX_BYTES as u64) {
            return Err(too_large());
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(transport)? {
            if chunk.len() > MAX_BYTES - bytes.len() {
                return Err(too_large());
            }
            bytes.extend_from_slice(&chunk);
        }
        let data = serde_json::from_slice(&bytes).map_err(|_| LocalError::new("The server did not return a complete JSON response."))?;
        Ok((status, data))
    };
    tokio::select! {
        biased;
        () = signal.cancelled() => Err(LocalError::new("Stopped waiting for the server.")),
        result = exchange => result,
    }
}

pub(super) fn expect_ok(status: StatusCode, data: Value, action: &str) -> Result<Value, LocalError> {
    if !status.is_success() {
        let reason = if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) { " Check the API key for this service." } else { "" };
        return Err(LocalError::new(format!("HTTP {} while {action}.{reason}", status.as_u16())));
    }
    Ok(data)
}

fn parse_build(properties: &Value) -> Option<u32> {
    properties.get("build_info")?.as_str()?.strip_prefix('b')?.split('-').next()?.parse().ok()
}

fn vision(row: &Value) -> Option<bool> {
    let types = row
        .get("architecture")
        .and_then(|value| value.get("input_modalities"))
        .or_else(|| row.get("input_modalities"))
        .or_else(|| row.get("modalities"))?
        .as_array()?;
    (!types.is_empty() && types.iter().all(|kind| matches!(kind.as_str(), Some("text" | "image" | "audio" | "video"))))
        .then(|| types.iter().any(|kind| kind == "image"))
}

fn context(value: &Value, fields: &[&str]) -> Option<u64> {
    fields.iter().find_map(|name| value.get(name).and_then(Value::as_u64).filter(|n| (1..=100_000_000).contains(n)))
}

fn models(payload: &Value, properties: &Value, router: bool, managed: bool) -> Result<Vec<LocalModel>, LocalError> {
    let rows = payload.get("data").and_then(Value::as_array).ok_or_else(|| LocalError::new("The server returned no model list."))?;
    if rows.len() > 2000 {
        return Err(LocalError::new("The local model list is too large."));
    }
    let single = !router && rows.len() == 1;
    let mut seen = HashSet::new();
    rows.iter()
        .map(|row| {
            let id = row
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| clean_text(id, 512) && id.trim() == *id)
                .ok_or_else(|| LocalError::new("The server returned a model without a usable ID."))?;
            if !seen.insert(id) {
                return Err(LocalError::new("The server returned a duplicate model ID."));
            }
            let opts = row.get("status").unwrap_or(&Value::Null);
            let status = if router { ModelStatus::reported(opts) } else { ModelStatus::Ready };
            if managed && status == ModelStatus::Unknown {
                return Err(LocalError::new("The router returned an unknown model status. No management operation is safe for this list."));
            }
            let name = ["name", "display_name"].iter().find_map(|key| row.get(key).and_then(Value::as_str).filter(|name| clean_text(name, 320)));
            let context_window = context(row, &["context_window", "context_length"])
                .or_else(|| if single { context(properties.get("default_generation_settings")?, &["n_ctx"]) } else { None });
            let images = vision(row).or_else(|| if single { properties.get("modalities")?.get("vision")?.as_bool() } else { None }).unwrap_or(false);
            let transfer = opts.get("progress").and_then(Value::as_object).and_then(|progress| {
                let (mut have, mut total) = (0_u64, 0_u64);
                for row in progress.values() {
                    if let (Some(done), Some(size)) = (row.get("done").and_then(Value::as_u64), row.get("total").and_then(Value::as_u64)) {
                        have = have.saturating_add(done.min(size));
                        total = total.saturating_add(size);
                    }
                }
                (total > 0).then_some([have, total])
            });
            Ok(LocalModel { id: id.to_owned(), name: name.map(str::to_owned), context_window, images, status, transfer })
        })
        .collect()
}
