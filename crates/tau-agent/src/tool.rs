//! Tools: a name, a description, a JSON Schema for the arguments, and an async function.
//!
//! There is no framework here. A tool is an ordinary function that receives validated arguments
//! and a [`ToolContext`], and returns a structured [`AgentToolResult`] or an error message.

use std::fmt;
use std::future::Future;
use std::sync::Arc;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tau_ai::json::RAW_ARGUMENTS_KEY;
use tau_ai::{BoxFuture, CancellationToken, ContentBlock, JsonObject, ToolSpec};

use crate::panic_payload::discard_panic;
use crate::schema::validate_arguments;

const MAX_ECHOED_ARGUMENT_CHARS: usize = 2000;

/// What a tool returns: content for the model and optional structured details for frontends.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentToolResult {
    #[serde(default)]
    pub content: Vec<ContentBlock>,
    /// Structured data for frontends, such as an edit's diff. Never sent to the model.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub details: Value,
    /// Names of tools this call made available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added_tool_names: Option<Vec<String>>,
    /// Ask the loop not to call the model again. Honoured only when every result of the batch
    /// sets it. Not persisted.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub terminate: bool,
}

impl AgentToolResult {
    /// A result with one text block.
    pub fn text(text: impl Into<String>) -> Self {
        let text = text.into();
        let content = if text.is_empty() { Vec::new() } else { vec![ContentBlock::text(text)] };
        Self { content, ..Self::default() }
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = details;
        self
    }

    pub fn terminating(mut self) -> Self {
        self.terminate = true;
        self
    }

    /// The text blocks joined.
    pub fn text_content(&self) -> String {
        tau_ai::message::blocks_text(&self.content)
    }
}

/// A tool failure. The message is what the model reads; `details` is for frontends.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("{message}")]
pub struct ToolError {
    pub message: String,
    /// Structured data about the failure, such as a command's exit code.
    pub details: Value,
}

impl ToolError {
    pub fn new(message: impl Into<String>) -> Self {
        Self { message: message.into(), details: Value::Null }
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = details;
        self
    }
}

impl From<String> for ToolError {
    fn from(message: String) -> Self {
        Self::new(message)
    }
}

impl From<&str> for ToolError {
    fn from(message: &str) -> Self {
        Self::new(message)
    }
}

impl From<std::io::Error> for ToolError {
    fn from(error: std::io::Error) -> Self {
        Self::new(error.to_string())
    }
}

pub type ToolResult = Result<AgentToolResult, ToolError>;

type UpdateSink = Arc<dyn Fn(AgentToolResult) + Send + Sync>;

/// What a running tool knows about its call.
#[derive(Clone)]
pub struct ToolContext {
    pub tool_call_id: String,
    /// Cancelled when the user aborts. A tool should stop promptly and say what it had done.
    pub signal: CancellationToken,
    updates: Option<UpdateSink>,
}

impl fmt::Debug for ToolContext {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("ToolContext").field("tool_call_id", &self.tool_call_id).finish_non_exhaustive()
    }
}

impl ToolContext {
    pub fn new(tool_call_id: impl Into<String>, signal: CancellationToken) -> Self {
        Self { tool_call_id: tool_call_id.into(), signal, updates: None }
    }

    /// Receive the tool's progress updates.
    pub fn with_updates(mut self, sink: impl Fn(AgentToolResult) + Send + Sync + 'static) -> Self {
        self.updates = Some(Arc::new(sink));
        self
    }

    /// Report progress. Frontends see it at once as a `tool_execution_update` event.
    pub fn update(&self, partial: AgentToolResult) {
        if let Some(sink) = &self.updates {
            sink(partial);
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.signal.is_cancelled()
    }
}

/// The function behind a tool.
pub trait ToolExecutor: Send + Sync {
    fn execute(&self, arguments: JsonObject, context: ToolContext) -> BoxFuture<'_, ToolResult>;
}

impl<F, Fut> ToolExecutor for F
where
    F: Fn(JsonObject, ToolContext) -> Fut + Send + Sync,
    Fut: Future<Output = ToolResult> + Send + 'static,
{
    fn execute(&self, arguments: JsonObject, context: ToolContext) -> BoxFuture<'_, ToolResult> {
        Box::pin(self(arguments, context))
    }
}

/// Whether a tool may run next to other tools of the same assistant message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolExecutionMode {
    #[default]
    Parallel,
    /// Run the whole batch one call at a time (for tools that ask the user something).
    Sequential,
}

type ArgumentPreparer = Arc<dyn Fn(JsonObject) -> JsonObject + Send + Sync>;

/// A tool the agent can call.
#[derive(Clone)]
pub struct AgentTool {
    pub name: String,
    /// A short human-readable name for frontends.
    pub label: String,
    pub description: String,
    /// JSON Schema of the arguments object.
    pub parameters: JsonObject,
    pub execution_mode: ToolExecutionMode,
    /// One line for the system prompt's tool list.
    pub prompt_snippet: Option<String>,
    /// Usage guidance for the system prompt.
    pub prompt_guidelines: Vec<String>,
    prepare_arguments: Option<ArgumentPreparer>,
    executor: Arc<dyn ToolExecutor>,
}

impl fmt::Debug for AgentTool {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("AgentTool").field("name", &self.name).field("execution_mode", &self.execution_mode).finish_non_exhaustive()
    }
}

/// The schema as providers accept it: an object schema that lists its properties. A tool
/// without arguments can pass `json!({})`.
fn schema_object(parameters: Value) -> JsonObject {
    let mut object = match parameters {
        Value::Object(object) => object,
        _ => JsonObject::new(),
    };
    if !object.contains_key("type") {
        object.insert("type".into(), Value::from("object"));
    }
    if object["type"] == "object" && !object.contains_key("properties") {
        object.insert("properties".into(), Value::Object(JsonObject::new()));
    }
    object
}

impl AgentTool {
    /// A tool whose function receives the arguments as a JSON object.
    ///
    /// `parameters` is the JSON Schema of the arguments, usually written with `json!`.
    pub fn new(name: impl Into<String>, description: impl Into<String>, parameters: Value, executor: impl ToolExecutor + 'static) -> Self {
        let name = name.into();
        Self {
            label: name.clone(),
            name,
            description: description.into(),
            parameters: schema_object(parameters),
            execution_mode: ToolExecutionMode::Parallel,
            prompt_snippet: None,
            prompt_guidelines: Vec::new(),
            prepare_arguments: None,
            executor: Arc::new(executor),
        }
    }

    /// A tool whose function receives the arguments as its own deserialized type.
    pub fn typed<A, F, Fut>(name: impl Into<String>, description: impl Into<String>, parameters: Value, run: F) -> Self
    where
        A: DeserializeOwned + Send + 'static,
        F: Fn(A, ToolContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ToolResult> + Send + 'static,
    {
        Self::new(name, description, parameters, move |arguments: JsonObject, context: ToolContext| {
            let started = serde_json::from_value::<A>(Value::Object(arguments)).map(|arguments| run(arguments, context));
            async move {
                match started {
                    Ok(future) => future.await,
                    Err(error) => Err(ToolError::new(format!("Invalid arguments: {error}"))),
                }
            }
        })
    }

    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = label.into();
        self
    }

    pub fn sequential(mut self) -> Self {
        self.execution_mode = ToolExecutionMode::Sequential;
        self
    }

    pub fn with_prompt_snippet(mut self, snippet: impl Into<String>) -> Self {
        self.prompt_snippet = Some(snippet.into());
        self
    }

    pub fn with_prompt_guidelines<I, S>(mut self, guidelines: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.prompt_guidelines = guidelines.into_iter().map(Into::into).collect();
        self
    }

    /// Normalize raw arguments before validation, for example to accept an older shape.
    pub fn with_argument_preparer(mut self, prepare: impl Fn(JsonObject) -> JsonObject + Send + Sync + 'static) -> Self {
        self.prepare_arguments = Some(Arc::new(prepare));
        self
    }

    /// What a model is told about this tool.
    pub fn spec(&self) -> ToolSpec {
        ToolSpec { name: self.name.clone(), description: self.description.clone(), parameters: self.parameters.clone() }
    }

    /// Check raw model arguments. Returns the arguments to execute with, or a message that
    /// tells the model exactly what to fix.
    pub fn check_arguments(&self, arguments: &JsonObject) -> Result<JsonObject, String> {
        if let Some(Value::String(raw)) = arguments.get(RAW_ARGUMENTS_KEY).filter(|_| arguments.len() == 1) {
            let shown: String = raw.chars().take(MAX_ECHOED_ARGUMENT_CHARS).collect();
            return Err(format!(
                "The arguments for tool \"{}\" were not a valid JSON object, so the tool did not run. \
                 The response may have been cut off. Send the call again with complete JSON.\n\nReceived:\n{shown}",
                self.name
            ));
        }
        let arguments = match &self.prepare_arguments {
            // The preparer is the tool author's code. If it panics, this call fails and the run goes on.
            Some(prepare) => std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| prepare(arguments.clone()))).map_err(|panic| {
                discard_panic(panic);
                format!("Tool \"{}\" crashed while preparing its arguments, so it did not run.", self.name)
            })?,
            None => arguments.clone(),
        };
        let echoed = arguments.clone();
        validate_arguments(&self.parameters, arguments).map_err(|problems| {
            let list: String = problems.iter().map(|problem| format!("- {problem}\n")).collect();
            let received = serde_json::to_string_pretty(&echoed).unwrap_or_default();
            let received: String = received.chars().take(MAX_ECHOED_ARGUMENT_CHARS).collect();
            format!("Invalid arguments for tool \"{}\", so the tool did not run:\n{list}\nReceived arguments:\n{received}", self.name)
        })
    }

    /// Run the tool with already-checked arguments.
    pub async fn execute(&self, arguments: JsonObject, context: ToolContext) -> ToolResult {
        self.executor.execute(arguments, context).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[derive(Deserialize)]
    struct EchoArgs {
        text: String,
        #[serde(default)]
        times: Option<u32>,
    }

    fn echo() -> AgentTool {
        AgentTool::typed(
            "echo",
            "Repeat text.",
            json!({
                "type": "object",
                "properties": {"text": {"type": "string"}, "times": {"type": "integer", "minimum": 1}},
                "required": ["text"],
            }),
            |arguments: EchoArgs, context: ToolContext| async move {
                context.update(AgentToolResult::text("working"));
                Ok(AgentToolResult::text(arguments.text.repeat(arguments.times.unwrap_or(1) as usize)))
            },
        )
    }

    fn object(value: Value) -> JsonObject {
        value.as_object().cloned().unwrap()
    }

    #[tokio::test]
    async fn typed_tools_receive_checked_arguments_and_report_updates() {
        let tool = echo();
        let arguments = tool.check_arguments(&object(json!({"text": "ab", "times": "2"}))).unwrap();
        let updates = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&updates);
        let context = ToolContext::new("c1", CancellationToken::new()).with_updates(move |partial| sink.lock().unwrap().push(partial.text_content()));
        let result = tool.execute(arguments, context).await.unwrap();
        assert_eq!(result.text_content(), "abab");
        assert_eq!(*updates.lock().unwrap(), ["working"]);
        assert_eq!(tool.spec().name, "echo");
    }

    #[test]
    fn invalid_arguments_explain_what_to_fix() {
        let tool = echo();
        let message = tool.check_arguments(&object(json!({"times": 0}))).unwrap_err();
        assert!(
            message
                .starts_with("Invalid arguments for tool \"echo\", so the tool did not run:\n- text: missing required property\n- times: must be at least 1\n"),
            "{message}"
        );
        assert!(message.contains("Received arguments:\n{\n  \"times\": 0\n}"));
        let message = tool.check_arguments(&object(json!({RAW_ARGUMENTS_KEY: "{\"text\": \"cut"}))).unwrap_err();
        assert!(message.contains("were not a valid JSON object"), "{message}");
        assert!(message.ends_with("{\"text\": \"cut"));
    }

    #[test]
    fn a_preparer_that_panics_fails_the_call_and_nothing_else() {
        let tool = echo().with_argument_preparer(|_arguments: JsonObject| -> JsonObject { panic!("the preparer broke") });
        let message = tool.check_arguments(&object(json!({"text": "a"}))).unwrap_err();
        assert_eq!(message, "Tool \"echo\" crashed while preparing its arguments, so it did not run.");
    }

    #[test]
    fn a_schema_always_says_it_is_an_object_with_properties() {
        let tool = |parameters: Value| AgentTool::new("t", "d", parameters, |_: JsonObject, _: ToolContext| async { Ok(AgentToolResult::text("ok")) });
        let bare = json!({"type": "object", "properties": {}});
        assert_eq!(Value::Object(tool(json!({})).parameters), bare);
        assert_eq!(Value::Object(tool(Value::Null).parameters), bare);
        assert_eq!(Value::Object(tool(json!({"properties": {"a": {"type": "string"}}})).parameters)["type"], "object");
        assert_eq!(echo().parameters["required"], json!(["text"]), "a complete schema is kept as written");
    }

    #[test]
    fn results_serialize_without_runtime_only_fields_when_unset() {
        let result = AgentToolResult::text("ok");
        assert_eq!(serde_json::to_value(&result).unwrap(), json!({"content": [{"type": "text", "text": "ok"}]}));
        let value = serde_json::to_value(AgentToolResult::text("done").terminating().with_details(json!({"n": 1}))).unwrap();
        assert_eq!(value["terminate"], true);
        assert_eq!(value["details"]["n"], 1);
    }
}
