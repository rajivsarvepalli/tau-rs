//! The request loop every HTTP adapter shares.
//!
//! An adapter supplies a request factory and a parser. The driver sends the request, retries
//! transient failures while nothing has streamed yet, feeds the body to the parser, and always
//! ends the stream with exactly one terminal event.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use reqwest::header::CONTENT_TYPE;
use serde_json::Value;

use crate::builder::{BlockMode, StreamBuilder};
use crate::event::{AssistantMessageEvent as Event, DoneReason};
use crate::eventstream::{Frame, FrameDecoder};
use crate::http::{self, Body, Chunk, Sent, SseBody, SseNext, http_error_detail, truncate_chars};
use crate::message::{JsonObject, Usage};
use crate::provider::{BoxFuture, CancellationToken, EventStream, ProviderError};
use crate::providers::HttpSettings;
use crate::providers::huggingface::{RouteAttempt, permanent_error_detail};
use crate::retry::{MAX_RETRY_AFTER, should_retry_status, sleep_unless_cancelled};
use crate::sse::SseEvent;

const MAX_ERROR_BODY_CHARS: usize = 4000;
const MAX_RETRY_REASON_CHARS: usize = 80;

/// How the response body is framed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wire {
    Sse,
    /// AWS `application/vnd.amazon.eventstream` frames.
    EventStream,
}

/// One unit of a streamed body.
#[derive(Debug)]
pub enum WireEvent {
    Sse(SseEvent),
    Frame(Frame),
}

/// What a parser concluded from one wire event, or from the end of the body.
#[derive(Debug)]
pub enum Outcome {
    Continue,
    Complete { reason: DoneReason, usage: Usage },
    Failed { message: String, details: Option<JsonObject>, retryable: bool },
}

impl Outcome {
    pub fn failed(message: impl Into<String>) -> Self {
        Self::Failed { message: message.into(), details: None, retryable: false }
    }

    pub fn retryable(message: impl Into<String>) -> Self {
        Self::Failed { message: message.into(), details: None, retryable: true }
    }

    /// The outcome for a body that ended before the API's terminal marker.
    pub fn ended_early() -> Self {
        Self::retryable("Provider stream ended before the response completed")
    }
}

/// Translates one API's streamed events into builder calls.
pub trait StreamParser: Send {
    fn event(&mut self, event: WireEvent, builder: &mut StreamBuilder, out: &mut Vec<Event>) -> Outcome;

    /// The body ended. Return `Complete` only when the API's terminal marker was seen.
    fn end(&mut self, builder: &mut StreamBuilder, out: &mut Vec<Event>) -> Outcome {
        let _ = (builder, out);
        Outcome::ended_early()
    }
}

/// Builds one attempt's request: resolves auth, signs, sets headers and body.
pub type RequestFactory = Arc<dyn Fn() -> BoxFuture<'static, Result<reqwest::RequestBuilder, ProviderError>> + Send + Sync>;

/// Everything the driver needs for one streamed response.
#[allow(missing_debug_implementations)]
pub struct Call<P> {
    pub settings: Arc<HttpSettings>,
    pub api: &'static str,
    /// Tau's model id, recorded on the response.
    pub model: String,
    pub mode: BlockMode,
    pub wire: Wire,
    pub request: RequestFactory,
    pub parser: Box<dyn Fn() -> P + Send + Sync>,
}

struct Failure {
    message: String,
    details: JsonObject,
    retryable: bool,
    retry_after: Option<Duration>,
    reason: String,
}

impl Failure {
    fn new(message: String, details: Option<JsonObject>, retryable: bool, reason: String) -> Self {
        Self { message, details: details.unwrap_or_default(), retryable, retry_after: None, reason }
    }
}

/// Run one streamed response to its terminal event.
pub fn run<P: StreamParser + 'static>(call: Call<P>, signal: CancellationToken) -> EventStream {
    run_inner(call, signal, None)
}

pub(crate) struct HuggingFaceCall {
    pub route: Option<RouteAttempt>,
    /// Sends the learned pin. The ordinary factory remains unsuffixed for a possible failover.
    pub pinned_request: Option<RequestFactory>,
}

pub(crate) fn run_huggingface<P: StreamParser + 'static>(call: Call<P>, signal: CancellationToken, routing: HuggingFaceCall) -> EventStream {
    run_inner(call, signal, Some(routing))
}

fn run_inner<P: StreamParser + 'static>(call: Call<P>, signal: CancellationToken, mut hf: Option<HuggingFaceCall>) -> EventStream {
    Box::pin(async_stream::stream! {
        let Call { settings, api, model, mode, wire, request, parser } = call;
        let retry = settings.retry;
        let mut builder = StreamBuilder::new(api, &settings.provider, &model, mode);
        let mut out: Vec<Event> = Vec::new();
        let mut attempt: u32 = 0;
        loop {
            let factory = hf.as_ref().and_then(|hf| hf.pinned_request.as_ref()).unwrap_or(&request);
            let mut reroute = None;
            let request_builder = match factory().await {
                Ok(request) => request,
                Err(error) => {
                    builder.fail(error.to_string(), None, &mut out);
                    for event in out { yield event; }
                    return;
                }
            };
            let failure = match http::send(request_builder, &signal).await {
                Sent::Cancelled => {
                    builder.abort(&mut out);
                    for event in out { yield event; }
                    return;
                }
                Sent::Transport(message) => {
                    Failure::new(message, None, true, "network error".to_owned())
                }
                Sent::Status(failure) => {
                    let message = http::http_error_message(
                        &settings.display_name, failure.status, &failure.body, Some(&model),
                    );
                    let mut details = JsonObject::new();
                    details.insert("statusCode".into(), Value::from(failure.status));
                    details.insert("body".into(), Value::from(truncate_chars(&failure.body, MAX_ERROR_BODY_CHARS)));
                    let too_long = failure.retry_after.is_some_and(|wait| wait > MAX_RETRY_AFTER);
                    let retryable = should_retry_status(failure.status, &failure.body)
                        && !too_long
                        && !(hf.is_some() && permanent_error_detail(&failure.body));
                    if retryable {
                        reroute = hf.as_ref().and_then(|hf| hf.route.as_ref()).and_then(|route| route.pinned.clone());
                    }
                    let mut failed = Failure::new(message, Some(details), retryable, format!("HTTP {}", failure.status));
                    failed.retry_after = failure.retry_after;
                    failed
                }
                Sent::Ok(response) => {
                    settings.observe_headers(response.headers());
                    builder.set_response_provider(settings.response_provider(response.headers()));
                    let route_headers = (response.status().is_success() && hf.as_ref().is_some_and(|hf| hf.route.is_some()))
                        .then(|| response.headers().clone());
                    let content_type = response
                        .headers()
                        .get(CONTENT_TYPE)
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_ascii_lowercase();
                    if wire == Wire::Sse && content_type.starts_with("application/json") {
                        let body = tokio::select! {
                            biased;
                            () = signal.cancelled() => None,
                            body = response.text() => Some(body.unwrap_or_default()),
                        };
                        let Some(body) = body else {
                            builder.abort(&mut out);
                            for event in out { yield event; }
                            return;
                        };
                        let message = format!(
                            "{} returned a JSON response instead of an event stream: {}",
                            settings.display_name, http_error_detail(&body),
                        );
                        let mut details = JsonObject::new();
                        details.insert("body".into(), Value::from(truncate_chars(&body, MAX_ERROR_BODY_CHARS)));
                        Failure::new(message, Some(details), false, "invalid response".to_owned())
                    } else {
                        builder.start(&mut out);
                        for event in out.drain(..) { yield event; }
                        let mut parser = parser();
                        let outcome = match wire {
                            Wire::Sse => {
                                let mut body = SseBody::new(Body::new(response));
                                loop {
                                    match body.next(&signal).await {
                                        SseNext::Event(event) => {
                                            let outcome = parser.event(WireEvent::Sse(event), &mut builder, &mut out);
                                            for event in out.drain(..) { yield event; }
                                            if !matches!(outcome, Outcome::Continue) { break outcome; }
                                        }
                                        SseNext::End => {
                                            let outcome = parser.end(&mut builder, &mut out);
                                            for event in out.drain(..) { yield event; }
                                            break outcome;
                                        }
                                        SseNext::Failed(message) => {
                                            break Outcome::retryable(format!("Provider stream interrupted: {message}"));
                                        }
                                        SseNext::Malformed(message) => break Outcome::failed(message),
                                        SseNext::Cancelled => {
                                            builder.abort(&mut out);
                                            for event in out { yield event; }
                                            return;
                                        }
                                    }
                                }
                            }
                            Wire::EventStream => {
                                let mut body = Body::new(response);
                                let mut decoder = FrameDecoder::new();
                                let mut frames: VecDeque<Frame> = VecDeque::new();
                                loop {
                                    if let Some(frame) = frames.pop_front() {
                                        let outcome = parser.event(WireEvent::Frame(frame), &mut builder, &mut out);
                                        for event in out.drain(..) { yield event; }
                                        if !matches!(outcome, Outcome::Continue) { break outcome; }
                                        continue;
                                    }
                                    match body.next(&signal).await {
                                        Chunk::Data(bytes) => match decoder.feed(&bytes) {
                                            Ok(decoded) => frames.extend(decoded),
                                            Err(error) => break Outcome::failed(error.to_string()),
                                        },
                                        Chunk::End => {
                                            let outcome = parser.end(&mut builder, &mut out);
                                            for event in out.drain(..) { yield event; }
                                            break outcome;
                                        }
                                        Chunk::Failed(message) => {
                                            break Outcome::retryable(format!("Provider stream interrupted: {message}"));
                                        }
                                        Chunk::Cancelled => {
                                            builder.abort(&mut out);
                                            for event in out { yield event; }
                                            return;
                                        }
                                    }
                                }
                            }
                        };
                        match outcome {
                            Outcome::Complete { reason, usage } => {
                                if let (Some(headers), Some(route)) = (route_headers, hf.as_ref().and_then(|hf| hf.route.as_ref())) {
                                    route.observe(&headers);
                                }
                                builder.finish(reason, usage, &mut out);
                                for event in out { yield event; }
                                return;
                            }
                            Outcome::Failed { message, details, retryable } => {
                                let reason = truncate_chars(&message, MAX_RETRY_REASON_CHARS);
                                let retryable = retryable && !(hf.is_some() && (permanent_error_detail(&message)
                                    || details.as_ref().is_some_and(|details| permanent_error_detail(&Value::Object(details.clone()).to_string()))));
                                Failure::new(message, details, retryable, reason)
                            }
                            Outcome::Continue => Failure::new(
                                "Provider stream ended before the response completed".to_owned(),
                                None, true, "an incomplete stream".to_owned(),
                            ),
                        }
                    }
                }
            };

            if failure.retryable && !builder.has_output() && retry.allows(attempt) {
                let delay = retry.delay(attempt, failure.retry_after);
                let reason = reroute.as_ref().map(|route| format!("{} from Hugging Face route {route}; rerouting automatically", failure.reason));
                yield retry.event(attempt, delay, reason.as_deref().unwrap_or(&failure.reason));
                if !sleep_unless_cancelled(delay, &signal).await {
                    builder.abort(&mut out);
                    for event in out { yield event; }
                    return;
                }
                if reroute.is_some()
                    && let Some(hf) = hf.as_mut()
                    && let Some(route) = hf.route.as_mut()
                {
                    route.failover();
                    hf.pinned_request = None;
                }
                attempt += 1;
                continue;
            }
            let mut details = failure.details;
            details.insert("attempts".into(), Value::from(attempt + 1));
            builder.fail(failure.message, Some(details), &mut out);
            for event in out { yield event; }
            return;
        }
    })
}

/// Lowercased haystack checks for in-stream errors that are worth retrying.
pub fn is_transient_stream_error(code: Option<&str>, message: Option<&str>) -> bool {
    const MARKERS: [&str; 9] =
        ["overloaded", "service_unavailable", "temporarily_unavailable", "rate_limit", "internal_error", "server_error", "api_error", "timeout", "throttl"];
    let haystack = [code, message].into_iter().flatten().collect::<Vec<_>>().join(" ").to_lowercase();
    !haystack.is_empty() && !crate::retry::is_quota_exhausted(&haystack) && MARKERS.iter().any(|marker| haystack.contains(marker))
}
