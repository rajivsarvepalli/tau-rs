//! Plan mode: work out what to do before doing any of it.
//!
//! A coding agent's first answer to an unfamiliar problem is sometimes an edit. Better: read
//! around, say what you would change, let a person agree. `/plan` makes that the rule for a
//! while.
//!
//! While plan mode is on:
//!
//! - `write` and `edit` are held back, with a reason the model reads: name the change you would
//!   make and let the person decide.
//! - a command the model asks `bash` to run is *allowed and announced* — a notice with the
//!   command, so the person sees it while there is still time to interrupt. Working out what a
//!   project does often means running something.
//! - everything else works: `read`, searching, skills, prompt templates, model switches.
//!
//! Turning it on and off says so in the conversation, as a message the model reads on its next
//! request and the session file keeps. A mode the model cannot see is a mode the model keeps
//! trying to work around.
//!
//! What it is not: a sandbox. `bash` can write a file, and an extension's own tool can change
//! anything it likes. Plan mode holds back the two tools whose whole job is changing a file, and
//! announces the one that could do it indirectly; the person is still the gate. For holding
//! commands back, install [permission-gate](../permission-gate/src/lib.rs) beside this.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tau_coding::extensions::prelude::*;

/// The two tools whose only purpose is to change a file.
const MUTATING_TOOLS: [&str; 2] = ["write", "edit"];

/// What the model reads when a call is held back. It says what to do instead, because a refusal
/// without an alternative gets the same call again.
const BLOCKED: &str = "Plan mode is on, so nothing is written or edited. Say what you would \
                       change, in the plan: the file, the place in it, and the text. The person \
                       turns plan mode off with /plan off when the plan is agreed.";

/// The extension. One instance per session, and the mode is its state: `/reload` rebuilds what
/// is registered, not what the person switched.
/// One line above the input while planning, and nothing at all otherwise: a widget that draws
/// "planning is off" every frame would be noise that trains the person to ignore the strip.
struct PlanWidget {
    on: Arc<AtomicBool>,
}

impl Widget for PlanWidget {
    fn render(&self, view: &WidgetView) -> Option<String> {
        if !self.on.load(Ordering::SeqCst) {
            return None;
        }
        // The running flag is the difference between "planning" and "planning, right now", which is
        // the one thing the strip cannot be told by looking at the transcript.
        let verb = if view.running { "writing the plan" } else { "read-only: no files will change" };
        Some(format!("plan mode on -- {verb}"))
    }
}

struct PlanModeExtension {
    on: Arc<AtomicBool>,
}

impl Extension for PlanModeExtension {
    fn name(&self) -> &str {
        "plan-mode"
    }

    fn register(&self, api: &mut ExtensionApi<'_>) {
        // The mode is worth seeing without asking. It changes what the model is allowed to do, so
        // the question "am I in plan mode?" should not need a command to answer -- and a state that
        // only shows up when checked is a state that gets forgotten mid-task.
        api.register_widget(PlanWidget { on: Arc::clone(&self.on) });
        let on = Arc::clone(&self.on);
        api.register_command_with_details(
            "plan",
            "Work out a plan without changing files: /plan turns it over, /plan off leaves it.",
            "/plan [on|off]",
            &[],
            move |arguments: String, context: ExtensionContext| {
                let on = on.clone();
                async move {
                    let asked = arguments.trim().to_ascii_lowercase();
                    // A word that is not on or off is not a typo to guess about: `/plan xy`
                    // turning the mode off would be a surprise, and turning it on worse.
                    let wanted = match asked.as_str() {
                        "" => !on.load(Ordering::SeqCst),
                        "on" | "yes" => true,
                        "off" | "no" => false,
                        other => {
                            return Err(format!("`{other}` is neither on nor off. /plan toggles it; /plan on and /plan off say which."));
                        }
                    };
                    on.store(wanted, Ordering::SeqCst);
                    let now = wanted;
                    let status = if now {
                        "Plan mode is on: `write` and `edit` are held back, and a command asked of `bash` is announced before it runs."
                    } else {
                        "Plan mode is off: files change as they did before."
                    };
                    context.set_status("plan", if now { Some("plan mode") } else { None });
                    // The model has to see the mode, not just the person: a message in the
                    // conversation is how it learns that the rules changed mid-session.
                    let notice = if now { BLOCKED } else { "Plan mode is off. `write` and `edit` work again." };
                    if let Err(error) = context.session.send_custom_message("plan_mode", notice, true, json!({ "planMode": now }), false).await {
                        context.notify(format!("The mode changed, but the conversation could not be told: {error}"), NoticeLevel::Warning);
                    }
                    Ok(Some(format!("{status} (/plan toggles, /plan off leaves it.)")))
                }
            },
        );
    }

    fn before_tool_call<'a>(&'a self, call: &'a ToolCall, context: &'a ExtensionContext) -> BoxFuture<'a, ToolGate> {
        if !self.on.load(Ordering::SeqCst) {
            return Box::pin(async { ToolGate::Allow });
        }
        if MUTATING_TOOLS.contains(&call.name.as_str()) {
            return Box::pin(async { ToolGate::Block(BLOCKED.to_owned()) });
        }
        if call.name == "bash" {
            // Not held back: finding out what a project does often means running something. But
            // the person sees the command while there is still time to stop it.
            let command = call.arguments.get("command").and_then(Value::as_str).unwrap_or("").to_owned();
            return Box::pin(async move {
                context.notify(format!("Plan mode: running `{command}`"), NoticeLevel::Info);
                ToolGate::Allow
            });
        }
        Box::pin(async { ToolGate::Allow })
    }

    fn on_event<'a>(&'a self, event: &'a SessionEvent, context: &'a ExtensionContext) -> BoxFuture<'a, ()> {
        // A session that starts up with the mode already on -- a resumed one, or a reload --
        // still owes its status line to the frontend.
        if matches!(event, SessionEvent::SessionStart { .. }) && self.on.load(Ordering::SeqCst) {
            context.set_status("plan", Some("plan mode"));
        }
        Box::pin(async {})
    }
}

/// The entry point `tau install` looks for.
pub fn extension() -> Arc<dyn Extension> {
    Arc::new(PlanModeExtension { on: Arc::new(AtomicBool::new(false)) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tau_coding::commands::CommandOutcome;
    use tau_coding::testing::ScriptedSession;
    use tau_coding::testing::fake::FakeTurn;

    /// What a command line answered with. A command that refuses a word answers too: the refusal
    /// is the text, with the frontends' marker in front of it.
    async fn command(session: &tau_coding::CodingSession, line: &str) -> String {
        match session.run_command(line).await.unwrap() {
            CommandOutcome::Done(text) => text.unwrap_or_default(),
            other => panic!("{line} is not a command that answers: {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_write_is_held_back_and_says_what_to_do_instead() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![FakeTurn::tool_call("write", json!({"path": "made.txt", "content": "by the model"})), FakeTurn::text("here is the plan")];
        // The model cannot type /plan; a command handler is the person's. So the test is the
        // person: it turns the mode on, then asks for a run that would write.
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        command(&scripted.session, "/plan").await;
        scripted.ask("write the file").await?;
        assert!(!scripted.cwd.join("made.txt").exists(), "plan mode let a write through");
        let results = scripted.tool_results();
        let held = results.iter().find(|(text, _)| text.contains("Plan mode is on")).expect("the blocked call says why");
        assert!(held.1, "a held-back call is an error result the model reads");
        assert!(held.0.contains("the file, the place in it, and the text"), "{}", held.0);
        assert_eq!(results.len(), 1, "only the write was asked for: {results:?}");
        Ok(())
    }

    #[tokio::test]
    async fn reading_still_works_and_a_command_is_announced() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![
            FakeTurn::tool_call("read", json!({"path": "notes.md"})),
            FakeTurn::tool_call("bash", json!({"command": "echo what is planned", "description": "a command that only reports"})),
            FakeTurn::text("I would change two files"),
        ];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        std::fs::write(scripted.cwd.join("notes.md"), "the plan so far\n")?;
        command(&scripted.session, "/plan on").await;
        let events = scripted.ask("what should change here").await?;
        let results = scripted.tool_results();
        assert!(results[0].0.contains("the plan so far"), "{}", results[0].0);
        assert!(!results[1].1, "the command ran: {}", results[1].0);

        let notices: Vec<&str> = events
            .iter()
            .filter_map(|event| match event {
                SessionEvent::Notice { message, .. } => Some(message.as_str()),
                _ => None,
            })
            .collect();
        assert!(notices.iter().any(|notice| notice.contains("Plan mode: running `echo what is planned`")), "{notices:?}");
        Ok(())
    }

    #[tokio::test]
    async fn the_widget_shows_the_mode_without_being_asked() {
        // The strip is the part a person sees without typing, so its two states are the whole test:
        // one line while planning, and nothing at all when not.
        let widget = PlanWidget { on: Arc::new(AtomicBool::new(true)) };
        let view = tau_coding::extensions::WidgetView {
            cwd: "/work".into(),
            model: "fake/model".into(),
            running: false,
            message_count: 0,
            session_name: None,
            input_tokens: 0,
            output_tokens: 0,
            estimated_cost: None,
            turn_count: 0,
        };
        assert_eq!(widget.render(&view).as_deref(), Some("plan mode on -- read-only: no files will change"));

        let busy = tau_coding::extensions::WidgetView { running: true, ..view.clone() };
        assert_eq!(widget.render(&busy).as_deref(), Some("plan mode on -- writing the plan"));

        widget.on.store(false, Ordering::SeqCst);
        assert_eq!(widget.render(&view), None, "a widget drew a mode that is off");
    }

    #[tokio::test]
    async fn turning_the_mode_over_with_the_command_changes_what_the_widget_says() -> Result<(), Box<dyn std::error::Error>> {
        // The widget and the command must read one piece of state, not two that can disagree --
        // which is what sharing the `Arc<AtomicBool>` is for.
        let scripted = ScriptedSession::open(vec![FakeTurn::text("planned")], vec![extension()]).await?;
        let session = &scripted.session;
        let opinions = session.draw_opinions();
        let idle = opinions.widget_lines(&session.widget_view());
        assert!(idle.is_empty(), "{idle:?}");

        command(session, "/plan on").await;
        let on = session.draw_opinions().widget_lines(&session.widget_view());
        assert_eq!(on, ["plan mode on -- read-only: no files will change"], "{on:?}");

        command(session, "/plan off").await;
        assert!(session.draw_opinions().widget_lines(&session.widget_view()).is_empty(), "the widget outlived the mode");
        Ok(())
    }

    #[tokio::test]
    async fn the_model_is_told_in_the_conversation_when_the_mode_changes() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![FakeTurn::text("planned"), FakeTurn::text("written")];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        scripted.ask("what would you do").await?;
        let before = format!("{:?}", scripted.provider.requests());
        assert!(!before.contains("Plan mode is on"), "the mode was never turned on");

        command(&scripted.session, "/plan on").await;
        scripted.ask("and now").await?;
        let after = format!("{:?}", scripted.provider.requests());
        assert!(after.contains("Plan mode is on, so nothing is written or edited"), "the model was not told: {after}");

        command(&scripted.session, "/plan off").await;
        assert!(command(&scripted.session, "/plan off").await.contains("off"), "turning it off twice says so");
        Ok(())
    }

    #[tokio::test]
    async fn the_word_says_which_way_and_a_stray_word_changes_nothing() -> Result<(), Box<dyn std::error::Error>> {
        let scripted = ScriptedSession::open(vec![FakeTurn::text("ok")], vec![extension()]).await?;
        assert!(command(&scripted.session, "/plan on").await.starts_with("Plan mode is on:"));
        assert!(command(&scripted.session, "/plan off").await.starts_with("Plan mode is off:"));
        // A bare /plan flips it, and says which way.
        let toggled = command(&scripted.session, "/plan").await;
        assert!(toggled.starts_with("Plan mode is on:"), "{toggled}");
        assert!(command(&scripted.session, "/plan").await.starts_with("Plan mode is off:"));

        let answer = command(&scripted.session, "/plan maybe").await;
        assert!(answer.contains("neither on nor off") && answer.contains("/plan toggles"), "{answer}");

        // A word that meant nothing is refused before anything is stored: the conversation is
        // left exactly as it was, which is the only promise a refusal has to keep.
        let told = |scripted: &ScriptedSession| scripted.session.messages().iter().filter(|message| message.text().contains("Plan mode is")).count();
        let before = told(&scripted);
        assert_eq!(before, 4, "on, off, on, off");
        command(&scripted.session, "/plan nonsense").await;
        assert_eq!(told(&scripted), before, "a refusal adds nothing to the conversation");
        Ok(())
    }

    #[tokio::test]
    async fn a_reload_keeps_the_mode_the_person_put_it_in() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![FakeTurn::tool_call("write", json!({"path": "x.txt", "content": "x"})), FakeTurn::text("ok")];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        command(&scripted.session, "/plan on").await;
        // A reload rebuilds what is registered; the mode a person switched is not one of them.
        scripted.session.reload().await?;
        scripted.session.reload().await?;
        scripted.ask("write it").await?;
        assert!(!scripted.cwd.join("x.txt").exists(), "the reload forgot the mode the person set");
        assert!(scripted.tool_results()[0].0.contains("Plan mode is on"), "{}", scripted.tool_results()[0].0);
        Ok(())
    }

    #[tokio::test]
    async fn a_status_line_says_the_mode_to_the_frontend() -> Result<(), Box<dyn std::error::Error>> {
        let scripted = ScriptedSession::open(Vec::new(), vec![extension()]).await?;
        // The status line is an event, so this reads what a frontend would be shown.
        let mut watcher = scripted.session.subscribe();
        let seen = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            command(&scripted.session, "/plan on").await;
            loop {
                match watcher.recv().await {
                    Some(SessionEvent::Status { source, key, text }) if source == "plan-mode" && key == "plan" => return Ok(text),
                    Some(_) => {}
                    None => return Err("the event stream ended".to_owned()),
                }
            }
        })
        .await
        .map_err(|_| "no status line came".to_owned())?;
        assert_eq!(seen.ok().flatten().as_deref(), Some("plan mode"), "no status line reached the frontend");
        Ok(())
    }
}
