//! A whole frontend in one file: read a line, send it, print what happens.
//!
//! ```text
//! cargo run -p tau-coding --example repl
//! ```
//!
//! It uses your Tau configuration and credentials, like `tau` does. Everything it knows about
//! the session it learns from events; that is all any frontend needs.

use std::io::Write;

use tau_agent::AgentEvent;
use tau_ai::AssistantMessageEvent;
use tau_coding::commands::{CommandOutcome, FrontendAction};
use tau_coding::paths::TauPaths;
use tau_coding::session::Submission;
use tau_coding::{CodingSession, PromptOptions, PromptOutcome, SessionEvent, SessionOptions};

// snippet: render
/// Show one event. Returns false when the run is over.
fn render(event: &SessionEvent) -> bool {
    match event {
        SessionEvent::Agent(AgentEvent::MessageUpdate { assistant_message_event: AssistantMessageEvent::TextDelta { delta, .. }, .. }) => {
            print!("{delta}");
            let _ = std::io::stdout().flush();
        }
        SessionEvent::Agent(AgentEvent::ToolExecutionStart { tool_name, args, .. }) => {
            println!("\n[{tool_name} {}]", serde_json::Value::Object(args.clone()));
        }
        SessionEvent::Agent(AgentEvent::ToolExecutionEnd { is_error: true, result, .. }) => {
            println!("[failed: {}]", result.text_content().trim());
        }
        SessionEvent::Agent(AgentEvent::MessageEnd { message }) => {
            if let Some(error) = message.as_assistant().and_then(|assistant| assistant.error_message.as_deref()) {
                println!("\n[error: {error}]");
            }
        }
        SessionEvent::CompactionStart { .. } => println!("\n[compacting the conversation]"),
        SessionEvent::Notice { message, .. } => println!("\n[{message}]"),
        SessionEvent::AgentSettled => {
            println!();
            return false;
        }
        _ => {}
    }
    true
}
// end snippet

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // snippet: open
    let options = SessionOptions::load(TauPaths::from_env()?, std::env::current_dir()?)?;
    let mut session = CodingSession::open(options).await?;
    let mut events = session.subscribe();
    // end snippet
    println!("{} · {}", session.model().key(), session.cwd().display());

    let mut line = String::new();
    loop {
        print!("> ");
        std::io::stdout().flush()?;
        line.clear();
        if std::io::stdin().read_line(&mut line)? == 0 {
            break;
        }
        if line.trim().is_empty() {
            continue;
        }
        // snippet: submit
        match session.submit(line.trim(), PromptOptions::default()).await {
            // A prompt started a run: follow its events until the session is idle again.
            Ok(Submission::Prompt(PromptOutcome::Started)) => {
                while let Some(event) = events.recv().await {
                    if !render(&event) {
                        break;
                    }
                }
            }
            Ok(Submission::Prompt(_)) => {}
            // A slash command: it ran in the session, or it asks something of the frontend.
            Ok(Submission::Command(CommandOutcome::Done(output))) => println!("{}", output.unwrap_or_default()),
            Ok(Submission::Command(CommandOutcome::Frontend(FrontendAction::Quit))) => break,
            Ok(Submission::Command(CommandOutcome::Frontend(FrontendAction::SwitchSession(next)))) => {
                events = next.subscribe();
                session = next;
            }
            Ok(Submission::Command(_)) => println!("(this frontend has no screen for that)"),
            // A shell command typed as !command.
            Ok(Submission::Terminal(result)) => println!("{}", result.output.trim_end()),
            Err(error) => println!("{error}"),
        }
        // end snippet
    }
    session.close().await?;
    Ok(())
}
