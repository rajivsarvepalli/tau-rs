//! A status line that follows the session's events: here, how many turns have finished.
//!
//! Extensions never draw. They publish a status under a key; a frontend that has a place
//! for it (the sidebar of the terminal interface) shows it, and the others ignore it.

use std::sync::atomic::{AtomicUsize, Ordering};

use tau_coding::extensions::prelude::*;

#[derive(Default)]
struct TurnCounter {
    turns: AtomicUsize,
}

impl Extension for TurnCounter {
    fn name(&self) -> &str {
        "sidebar-status"
    }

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
    Arc::new(TurnCounter::default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tau_coding::testing::ScriptedSession;
    use tau_coding::testing::fake::FakeTurn;

    #[tokio::test]
    async fn the_status_counts_turns() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![FakeTurn::tool_call("bash", json!({"command": "true", "description": "Checking"})), FakeTurn::text("ok")];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        let events = scripted.ask("go").await?;
        let statuses: Vec<&str> = events
            .iter()
            .filter_map(|event| match event {
                SessionEvent::Status { source, key, text: Some(text) } if source == "sidebar-status" && key == "turns" => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(statuses, ["1 completed turns", "2 completed turns"]);
        Ok(())
    }
}
