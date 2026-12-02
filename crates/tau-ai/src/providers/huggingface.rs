//! Session affinity for the first-party Hugging Face inference router.

use std::sync::{Arc, Mutex};

use reqwest::header::HeaderMap;
use serde_json::{Value, json};

use crate::message::{AssistantMessage, AssistantMessageDiagnostic, JsonObject};
use crate::provider::StreamRequest;

pub const ROUTER_BASE_URL: &str = "https://router.huggingface.co/v1";
const ROUTE_HEADER: &str = "x-inference-provider";
const CHECKPOINT: &str = "huggingface_route";

pub fn validate_inference_provider(value: &str) -> Result<&str, &'static str> {
    let normalized = value.trim();
    if !normalized.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        || !normalized.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return Err("Hugging Face inference provider must contain only letters, numbers, '.', '_', or '-'");
    }
    if matches!(normalized, "fastest" | "cheapest" | "preferred") {
        return Err("Hugging Face inference provider must be explicit, not a routing policy");
    }
    Ok(normalized)
}

#[derive(Debug, Default)]
struct Pin {
    route: Option<String>,
    revision: u64,
}

/// One logical model in one session. Clones share the pin; a new session does not.
#[derive(Debug, Clone)]
pub struct HuggingFaceRoute {
    model: String,
    session_id: String,
    pin: Arc<Mutex<Pin>>,
}

impl HuggingFaceRoute {
    pub fn new(model: &str, session_id: &str, restored: Option<&str>) -> Self {
        let route = Self { model: model.to_owned(), session_id: session_id.to_owned(), pin: Arc::default() };
        route.restore(restored);
        route
    }

    pub fn restore(&self, restored: Option<&str>) {
        let mut pin = self.pin.lock().unwrap_or_else(|error| error.into_inner());
        pin.route = restored.and_then(|route| validate_inference_provider(route).ok()).map(str::to_owned);
        pin.revision += 1;
    }

    pub(crate) fn checkpoint(&self, message: &mut AssistantMessage) {
        let pin = self.pin.lock().unwrap_or_else(|error| error.into_inner());
        let details: JsonObject = [("sessionId".into(), json!(self.session_id)), ("route".into(), json!(pin.route))].into_iter().collect();
        message.diagnostics.get_or_insert_with(Vec::new).push(AssistantMessageDiagnostic::new(CHECKPOINT, Some(details)));
    }

    pub(crate) fn begin(&self, request: &StreamRequest) -> Option<RouteAttempt> {
        if self.session_id.is_empty()
            || request.session_id.as_deref() != Some(self.session_id.as_str())
            || request.model != self.model
            || request.wire_model.is_some()
            || request.model.contains(':')
        {
            return None;
        }
        let pin = self.pin.lock().unwrap_or_else(|error| error.into_inner());
        Some(RouteAttempt { routes: self.clone(), revision: pin.revision, pinned: pin.route.clone() })
    }
}

/// A checkpoint belongs to the automatic router, not to the raw response-provider diagnostic
/// (which can also come from a fixed route or a custom host).
pub fn route_checkpoint<'a>(message: &'a AssistantMessage, session_id: &str) -> Option<Option<&'a str>> {
    message.diagnostics.as_ref()?.iter().rev().find_map(|diagnostic| {
        if diagnostic.kind != CHECKPOINT {
            return None;
        }
        let details = diagnostic.details.as_ref()?;
        if details.get("sessionId")?.as_str()? != session_id {
            return None;
        }
        match details.get("route")? {
            Value::Null => Some(None),
            Value::String(route) => validate_inference_provider(route).ok().map(Some),
            _ => None,
        }
    })
}

pub(crate) struct RouteAttempt {
    pub routes: HuggingFaceRoute,
    revision: u64,
    pub pinned: Option<String>,
}

impl RouteAttempt {
    pub fn failover(&mut self) {
        let mut pin = self.routes.pin.lock().unwrap_or_else(|error| error.into_inner());
        // A concurrent request may already have recovered, or the session may have changed branch.
        if self.revision == pin.revision {
            pin.route = None;
            pin.revision += 1;
            self.revision = pin.revision;
        }
        self.pinned = None;
    }

    pub fn observe(&self, headers: &HeaderMap) {
        if self.pinned.is_some() {
            return;
        }
        let headers = headers.get_all(ROUTE_HEADER);
        let mut values = headers.iter();
        let Some(route) = values.next().and_then(|value| value.to_str().ok()).and_then(|value| validate_inference_provider(value).ok()) else {
            return;
        };
        if values.next().is_some() {
            return;
        }
        let mut pin = self.routes.pin.lock().unwrap_or_else(|error| error.into_inner());
        if self.revision == pin.revision && pin.route.is_none() {
            pin.route = Some(route.to_owned());
            pin.revision += 1;
        }
    }
}

pub(crate) fn permanent_error_detail(body: &str) -> bool {
    let detail = body.to_ascii_lowercase();
    crate::retry::is_quota_exhausted(&detail)
        || [
            "invalid_api_key",
            "invalid api key",
            "invalid token",
            "authentication_error",
            "authentication failed",
            "unauthorized",
            "permission_denied",
            "invalid_request_error",
            "validation_error",
            "context_length_exceeded",
            "context length",
            "context window",
            "bad tool schema",
            "invalid tool schema",
            "model_not_found",
        ]
        .into_iter()
        .any(|marker| detail.contains(marker))
}
