//! The agent harness on its own: a prompt in, events out.
//!
//! ```text
//! cargo run -p tau-agent --example harness
//! ```
//!
//! The model here is scripted, so this runs without a network. Put a real provider from
//! `tau_ai::providers` in its place and nothing else changes.

use std::sync::Arc;

use futures_util::StreamExt;
use serde_json::json;
use tau_agent::{AgentEvent, AgentHarness, AgentHarnessConfig, AgentMessage, AgentTool, AgentToolResult, ToolContext};
use tau_ai::JsonObject;
use tau_ai::providers::fake::{FakeProvider, FakeTurn};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // The model calls the tool, then answers.
    let provider = Arc::new(FakeProvider::new([
        FakeTurn::tool_call("word_count", json!({"text": "small layers beat magic"})),
        FakeTurn::text("That sentence has four words."),
    ]));

    // A tool is a name, a description, a JSON schema and an async function.
    let parameters = json!({"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]});
    let word_count = AgentTool::new("word_count", "Count the words of a text.", parameters, |arguments: JsonObject, _context: ToolContext| async move {
        let words = arguments.get("text").and_then(|text| text.as_str()).unwrap_or_default().split_whitespace().count();
        Ok(AgentToolResult::text(words.to_string()))
    });

    let config = AgentHarnessConfig::new(provider, "scripted-model", "You are a helpful assistant.").with_tools(vec![word_count]);
    let harness = AgentHarness::new(config);

    // Everything a frontend knows about a run, it learns from these events.
    let mut events = harness.prompt(AgentMessage::user("How many words are in 'small layers beat magic'?"))?;
    while let Some(event) = events.next().await {
        match &event {
            AgentEvent::ToolExecutionStart { tool_name, args, .. } => println!("tool call    {tool_name} {}", serde_json::to_string(args)?),
            AgentEvent::ToolExecutionEnd { result, .. } => println!("tool result  {}", result.text_content()),
            AgentEvent::MessageEnd { message } if message.as_assistant().is_some() && !message.text().is_empty() => println!("assistant    {}", message.text()),
            _ => {}
        }
    }
    println!("{} messages in the transcript", harness.messages().len());
    Ok(())
}
