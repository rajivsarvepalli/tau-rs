//! One extension, three shapes: a tool, prompt text, and a status line.
//!
//! This is what an extension *is*: a `register` for the things the model can call and the text every
//! request carries, and an `on_event` for the things that follow the session instead. The three shapes
//! used to live in three crates, which made them look like three products. They are not products — no
//! one installs a `hello` tool — they are the API's smallest worked example, and one file is the right
//! size for that.
//!
//! Read it alongside [the extension guide](../../../../docs/guides/extensions.md), which quotes this
//! file whole. The shapes here are deliberately independent: an extension that only adds a tool never
//! needs `on_event`, and one that only adds prompt text never needs a tool.
//!
//! Try it:
//!
//! ```text
//! tau install extensions/examples/shapes
//! tau "greet Ada with the hello tool"
//! ```

use std::sync::atomic::{AtomicUsize, Ordering};

use tau_coding::extensions::prelude::*;

/// Standing instructions. A project's own belong in its `AGENTS.md`; an extension's follow you into
/// every project, which is also why a harness is usually the better home for them — a harness is
/// versioned with the work, and this is not.
const PROCEDURE: &str = "Read the complete diff before editing.\n\n\
Run the relevant checks before reporting success: `cargo test`, and `cargo clippy --all-targets`.";

#[derive(Default)]
struct Shapes {
    turns: AtomicUsize,
}

impl Extension for Shapes {
    fn name(&self) -> &str {
        "shapes"
    }

    fn register(&self, api: &mut ExtensionApi<'_>) {
        // A tool. Its name and description go into the prompt of every session whether or not the
        // model calls it, which is the whole cost of a demo tool and the reason this one is a demo.
        let parameters = json!({
            "type": "object",
            "properties": {"who": {"type": "string", "description": "Who to greet"}},
        });
        let tool = AgentTool::new("hello", "Greet someone by name.", parameters, |arguments: JsonObject, _context: ToolContext| async move {
            let who = arguments.get("who").and_then(Value::as_str).unwrap_or("world");
            Ok(AgentToolResult::text(format!("Hello, {who}!")))
        });
        api.register_tool(tool.with_prompt_snippet("Greet someone by name."));

        // Prompt text: a section with a heading, and one line in the guidelines.
        api.add_prompt_section(Some("Review procedure"), PROCEDURE);
        api.add_prompt_guideline("Say which checks you ran and what they printed; never report a check you did not run.");
    }

    // A status line. Extensions never draw: they publish a status under a key, and a frontend that has
    // a place for it shows it. With no frontend listening, this is a counter nobody reads.
    fn on_event<'a>(&'a self, event: &'a SessionEvent, context: &'a ExtensionContext) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            match event {
                SessionEvent::SessionStart { .. } => {
                    self.turns.store(0, Ordering::SeqCst);
                    context.set_status("turns", Some("0 completed turns"));
                }
                SessionEvent::Agent(AgentEvent::TurnEnd { .. }) => {
                    let turns = self.turns.fetch_add(1, Ordering::SeqCst) + 1;
                    context.set_status("turns", Some(&format!("{turns} completed turns")));
                }
                SessionEvent::SessionShutdown => context.set_status("turns", None),
                _ => {}
            }
        })
    }
}

/// The entry point `tau install` looks for.
pub fn extension() -> Arc<dyn Extension> {
    Arc::new(Shapes::default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tau_coding::testing::ScriptedSession;
    use tau_coding::testing::fake::FakeTurn;

    #[tokio::test]
    async fn the_model_can_call_the_tool() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![FakeTurn::tool_call("hello", json!({"who": "Ada"})), FakeTurn::text("Done.")];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        assert!(scripted.session.system_prompt().text.contains("hello: Greet someone by name."));
        scripted.ask("greet Ada").await?;
        assert_eq!(scripted.tool_results(), [("Hello, Ada!".to_owned(), false)]);
        Ok(())
    }

    #[tokio::test]
    async fn the_prompt_text_arrives_with_its_source_named() -> Result<(), Box<dyn std::error::Error>> {
        let scripted = ScriptedSession::open(Vec::new(), vec![extension()]).await?;
        let prompt = scripted.session.system_prompt();
        assert!(prompt.text.contains("Review procedure") && prompt.text.contains("cargo clippy --all-targets"));
        assert!(prompt.text.contains("never report a check you did not run"));
        assert!(prompt.sources.iter().any(|source| source.source == "extension shapes"));
        Ok(())
    }

    #[tokio::test]
    async fn the_status_counts_turns() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![FakeTurn::tool_call("bash", json!({"command": "true", "description": "Checking"})), FakeTurn::text("ok")];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        let events = scripted.ask("go").await?;
        let statuses: Vec<&str> = events
            .iter()
            .filter_map(|event| match event {
                SessionEvent::Status { source, key, text: Some(text) } if source == "shapes" && key == "turns" => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(statuses, ["1 completed turns", "2 completed turns"]);
        Ok(())
    }
}
