//! A whole coding session without a model: scripted answers, real tools, a real session file.
//!
//! ```text
//! cargo run -p tau-coding --example session --features testing
//! ```

use serde_json::json;
use tau_agent::AgentEvent;
use tau_coding::SessionEvent;
use tau_coding::testing::ScriptedSession;
use tau_coding::testing::fake::FakeTurn;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let turns = vec![
        FakeTurn::tool_call("write", json!({"path": "hello.txt", "content": "Hello from Tau.\n"})),
        FakeTurn::tool_call("bash", json!({"command": "cat hello.txt", "description": "Reading the file back"})),
        FakeTurn::text("I wrote hello.txt and read it back."),
    ];
    let scripted = ScriptedSession::open(turns, Vec::new()).await?;

    for event in scripted.ask("Write a greeting to hello.txt and show it to me.").await? {
        match &event {
            SessionEvent::Agent(AgentEvent::ToolExecutionStart { tool_name, .. }) => println!("tool       {tool_name}"),
            SessionEvent::Agent(AgentEvent::ToolExecutionEnd { result, .. }) => println!("result     {}", result.text_content().trim()),
            SessionEvent::Agent(AgentEvent::MessageEnd { message }) if message.as_assistant().is_some() && !message.text().is_empty() => {
                println!("assistant  {}", message.text());
            }
            SessionEvent::AgentSettled => println!("settled"),
            _ => {}
        }
    }

    // The session is on disk, and the session knows what it cost and how full its context is.
    let session = &scripted.session;
    println!("\nsession file: {}", session.session_file().map(|path| path.display().to_string()).unwrap_or_default());
    println!("{}", session.status_text());
    Ok(())
}
