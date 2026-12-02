//! A list of steps the model keeps while it works, and a person can see.
//!
//! The gap this fills is not the model's — a capable model tracks four steps in its head. It is
//! the space between the model and the person: when a job takes twenty tool calls, "are we nearly
//! there, and what is left" has no answer unless the steps are written somewhere both of them can
//! read. So they are written in the session, and shown in the status line.
//!
//! ```text
//! /tasks
//!   [x] find where the lock is taken
//!   [>] move the write behind the lock        ← the model is here
//!   [ ] test the recovery from a half-written file
//! 1 of 3 done, 1 open.
//! ```
//!
//! The list is stored as the session's own data — a `Custom` entry, which is never part of the
//! model's context — and read back from the conversation as it now stands. So a session resumed
//! next week still knows its list, and a branch that was abandoned does not put a stale one back.
//!
//! What this deliberately is not: a work queue, a dependency graph, or a substitute for a plan.
//! It is a checklist with one item marked as in progress, held to a length that fits on a screen,
//! because a list of forty steps tells the model nothing it did not already know and tells the
//! person less.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tau_coding::extensions::prelude::*;

/// What the tool is called, and the type its entries are stored under. One name, because it is
/// one thing seen from the tool's side and from the session's.
const TASKS: &str = "tasks";
/// A list longer than this is not a checklist. The model is told the limit rather than truncated.
const MAX_TASKS: usize = 12;
/// One step, in a few words. Longer and it is a paragraph, which belongs in the conversation.
const MAX_TEXT_CHARS: usize = 120;

/// Where a step stands. A step with no status is one that has not been started, which is the
/// only sensible reading of a bare item.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Status {
    #[default]
    Pending,
    Doing,
    Done,
}

impl Status {
    fn marker(self) -> &'static str {
        match self {
            Self::Pending => "[ ]",
            Self::Doing => "[>]",
            Self::Done => "[x]",
        }
    }
}

/// One step.
///
/// Read back from the session as well as written to it, so it ignores a field it does not know:
/// a list written by a newer Tau should still be a list, and the alternative is that the checklist
/// of a session someone resumes next month silently reads as empty. What the *model sends* is
/// checked strictly — see [`TasksArguments`] — because a mistake there is worth correcting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Task {
    text: String,
    #[serde(default)]
    status: Status,
}

/// What the model sent, with anything it did not name refused: a wrong field is a misunderstanding
/// worth telling it about, which is not true of a stored list.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TasksArguments {
    items: Vec<Task>,
}

/// The list as it is kept, with the checks that matter applied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TaskList {
    /// The steps, in the order they will be done.
    items: Vec<Task>,
}

impl TaskList {
    fn open(&self) -> usize {
        self.items.iter().filter(|task| task.status != Status::Done).count()
    }

    fn done(&self) -> usize {
        self.items.len() - self.open()
    }

    /// The list as the model and the person read it. The marker is first so the eye finds where
    /// the work is; the count is last so it is the thing left in mind.
    fn render(&self) -> String {
        if self.items.is_empty() {
            return "No steps are being kept. Send the whole list to `tasks` to start one.".to_owned();
        }
        let mut lines = Vec::with_capacity(self.items.len() + 1);
        for task in &self.items {
            lines.push(format!("  {} {}", task.status.marker(), task.text));
        }
        let (done, open) = (self.done(), self.open());
        lines.push(match open {
            0 => format!("{done} of {done} done. Nothing is open."),
            1 => format!("{done} of {} done, 1 open.", self.items.len()),
            open => format!("{done} of {} done, {open} open.", self.items.len()),
        });
        lines.join("\n")
    }
}

/// What the tool accepted or refused, and why. An error here is the model's instruction, so it
/// says what to send instead of only what was wrong.
///
/// The length limits are also in the tool's schema, which refuses an oversized call before this
/// runs. Both are kept on purpose: the schema is what a well-behaved model meets, and this is what
/// a caller that assembled arguments some other way meets, and the two must not disagree.
fn checked(items: Vec<Task>) -> Result<TaskList, ToolError> {
    if items.len() > MAX_TASKS {
        return Err(ToolError::new(format!(
            "{TASKS} holds up to {MAX_TASKS} steps and {} were sent. Keep the list to what a person can read at once; send the steps of the part you are on.",
            items.len()
        )));
    }
    let mut doing = 0;
    let mut items = items;
    for task in &mut items {
        task.text = task.text.split_whitespace().collect::<Vec<_>>().join(" ");
        if task.text.is_empty() {
            return Err(ToolError::new(format!("{TASKS} got a step with no words in it. Each step says one thing that will be true when it is done.")));
        }
        if task.text.chars().count() > MAX_TEXT_CHARS {
            return Err(ToolError::new(format!(
                "The step \"{short}\" is {} characters; a step is at most {MAX_TEXT_CHARS}. Put the detail in your answer, not in the list.",
                task.text.chars().count(),
                short = task.text.chars().take(40).collect::<String>()
            )));
        }
        doing += usize::from(task.status == Status::Doing);
    }
    if doing > 1 {
        return Err(ToolError::new(format!("{TASKS} has {doing} steps marked doing. One at a time: the point of the mark is where the work is now.")));
    }
    Ok(TaskList { items })
}

/// The list a set of stored entries holds now: the last one written, if it reads as a list.
///
/// Takes the values rather than a session so that the same reading is used by the command, the
/// status line, and a test that has the session from the other side.
fn stored(entries: Vec<Value>) -> Option<TaskList> {
    entries.into_iter().last().and_then(|data| serde_json::from_value(data).ok())
}

/// The list the session is holding now, if any.
fn current(session: &ExtensionSession) -> Option<TaskList> {
    stored(session.custom_entries(TASKS))
}

struct TasksExtension;

impl Extension for TasksExtension {
    fn name(&self) -> &str {
        TASKS
    }

    fn register(&self, api: &mut ExtensionApi<'_>) {
        api.add_prompt_guideline(&format!(
            "When a job has several separate steps, keep the list of them with the `{TASKS}` tool: send the whole list each time, mark one step `doing` while you are on it and `done` when it is finished. \
             Skip it for anything you can finish in a couple of calls."
        ));

        let handle = api.session();
        api.register_tool(
            AgentTool::typed(
                TASKS,
                "Keep the list of steps for the work in progress, so the person can see how far it has got. \
                 Send the WHOLE list every time: it replaces what is there, and an empty list clears it. \
                 Mark at most one step `doing`. Each step is one short thing that will be true when it is done.",
                json!({
                    "type": "object",
                    "properties": {
                        "items": {
                            "type": "array",
                            "maxItems": MAX_TASKS,
                            "description": "Every step, in the order it will be done.",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "text": {"type": "string", "description": "The step, in a few words."},
                                    "status": {"type": "string", "enum": ["pending", "doing", "done"], "description": "Where it stands. Default `pending`."},
                                },
                                "required": ["text"],
                            },
                        },
                    },
                    "required": ["items"],
                }),
                move |arguments: TasksArguments, _context: ToolContext| {
                    let handle = handle.clone();
                    async move {
                        let list = checked(arguments.items)?;
                        let Some(session) = handle.get() else {
                            return Err(ToolError::new(format!("{TASKS} has no session to keep its list in. The session is closing.")));
                        };
                        // Saved before anything is said: an answer that promised the list is kept
                        // and then failed to keep it is worse than the error.
                        session
                            .append_custom_entry(TASKS, serde_json::to_value(&list).map_err(|error| ToolError::new(error.to_string()))?)
                            .await
                            .map_err(|error| ToolError::new(format!("The step list could not be saved in the session: {error}")))?;
                        Ok(AgentToolResult::text(list.render()).with_details(serde_json::to_value(&list).unwrap_or(Value::Null)))
                    }
                },
            )
            .with_label(TASKS),
        );

        api.register_command_with_details(
            "tasks",
            "The steps being kept for this session: /tasks shows them.",
            "/tasks",
            &[],
            move |_arguments: String, context: ExtensionContext| async move {
                Ok(Some(match current(&context.session) {
                    Some(list) => list.render(),
                    None => "No steps are being kept. The model starts a list with the `tasks` tool when a job has several steps.".to_owned(),
                }))
            },
        );
    }

    fn on_event<'a>(&'a self, event: &'a SessionEvent, context: &'a ExtensionContext) -> BoxFuture<'a, ()> {
        // A status line is not saved with the session, so a resumed session, and one that has been
        // reloaded, has to be told what its list says.
        if matches!(event, SessionEvent::SessionStart { .. }) {
            let text = match current(&context.session) {
                Some(list) if !list.items.is_empty() => Some(format!("{}/{} steps", list.done(), list.items.len())),
                _ => None,
            };
            context.set_status(TASKS, text.as_deref());
        }
        Box::pin(async {})
    }

    fn after_tool_call<'a>(&'a self, call: &'a ToolCall, outcome: ToolOutcome, context: &'a ExtensionContext) -> BoxFuture<'a, ToolOutcome> {
        if call.name == TASKS {
            let text = match &outcome.result.details {
                Value::Null => None,
                details => serde_json::from_value::<TaskList>(details.clone())
                    .ok()
                    .filter(|list| !list.items.is_empty())
                    .map(|list| format!("{}/{} steps", list.done(), list.items.len())),
            };
            context.set_status(TASKS, text.as_deref());
        }
        Box::pin(async move { outcome })
    }
}

/// The entry point `tau install` looks for.
pub fn extension() -> Arc<dyn Extension> {
    Arc::new(TasksExtension)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tau_coding::commands::CommandOutcome;
    use tau_coding::testing::ScriptedSession;
    use tau_coding::testing::fake::FakeTurn;

    fn task(text: &str, status: Status) -> Value {
        json!({"text": text, "status": status})
    }

    /// The first step of the list the session is holding, owned so it outlives the read.
    fn first_step(session: &CodingSession) -> Option<String> {
        stored(session.custom_data(TASKS)).and_then(|list| list.items.first().map(|task| task.text.clone()))
    }

    /// What the model's `tasks` call answered with.
    fn answer(scripted: &ScriptedSession) -> String {
        scripted.tool_results().last().expect("the model called the tool").0.clone()
    }

    async fn command(session: &CodingSession, line: &str) -> String {
        match session.run_command(line).await.unwrap() {
            CommandOutcome::Done(text) => text.unwrap_or_default(),
            other => panic!("{line} is not a command that answers: {other:?}"),
        }
    }

    #[tokio::test]
    async fn the_list_is_kept_and_says_where_the_work_is() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![FakeTurn::tool_call(
            TASKS,
            json!({"items": [task("find the lock", Status::Done), task("move the write", Status::Doing), task("test recovery", Status::Pending)]}),
        )];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        scripted.ask("start the job").await?;

        let said = answer(&scripted);
        assert!(said.contains("[x] find the lock"), "{said}");
        assert!(said.contains("[>] move the write"), "the eye has to find where the work is: {said}");
        assert!(said.contains("[ ] test recovery"), "{said}");
        assert!(said.contains("1 of 3 done, 2 open"), "the count is the last thing: {said}");
        assert!(!said.contains("←"), "the marker in the documentation is a drawing, not the answer");

        // The same list is in the session, which is what makes it survive.
        let kept = stored(scripted.session.custom_data(TASKS)).expect("the list was not saved");
        assert_eq!(kept.items.len(), 3);
        assert_eq!(kept.items[1].status, Status::Doing);
        Ok(())
    }

    #[tokio::test]
    async fn a_second_call_replaces_the_list_and_the_history_stays_in_the_file() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![
            FakeTurn::tool_call(TASKS, json!({"items": [task("one", Status::Doing)]})),
            FakeTurn::tool_call(TASKS, json!({"items": [task("one", Status::Done), task("two", Status::Doing)]})),
            FakeTurn::text("done with both"),
        ];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        scripted.ask("work through it").await?;

        assert_eq!(answer(&scripted), "  [x] one\n  [>] two\n1 of 2 done, 1 open.");
        // Both lists are in the session — the file is append-only — and the current one is the
        // later one. The history is there for a person reading the file, not for the state.
        let kept = scripted.session.custom_data(TASKS);
        assert_eq!(kept.len(), 2, "both lists are in the file; the state is the later one");
        assert_eq!(stored(kept).map(|list| list.items.len()), Some(2));
        Ok(())
    }

    #[tokio::test]
    async fn the_list_outlives_the_turn_it_was_written_in() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![FakeTurn::tool_call(TASKS, json!({"items": [task("the open step", Status::Doing)]}))];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        scripted.ask("start").await?;

        // What a session opened next week does: read the file and register again.
        scripted.session.reload().await?;
        let shown = command(&scripted.session, "/tasks").await;
        assert!(shown.contains("[>] the open step"), "the list did not survive the reload: {shown}");
        assert!(shown.contains("0 of 1 done, 1 open"), "{shown}");
        Ok(())
    }

    #[tokio::test]
    async fn the_status_line_follows_the_list() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![
            FakeTurn::tool_call(TASKS, json!({"items": [task("a", Status::Done), task("b", Status::Doing)]})),
            FakeTurn::tool_call(TASKS, json!({"items": []})),
            FakeTurn::text("finished"),
        ];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        let events = scripted.ask("keep a list").await?;
        let statuses: Vec<Option<&str>> = events
            .iter()
            .filter_map(|event| match event {
                SessionEvent::Status { source, key, text } if source == TASKS && key == TASKS => Some(text.as_deref()),
                _ => None,
            })
            .collect();
        assert_eq!(statuses, [Some("1/2 steps"), None], "an empty list leaves no status behind: {statuses:?}");
        Ok(())
    }

    #[tokio::test]
    async fn a_list_with_two_steps_in_progress_is_refused_and_changes_nothing() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![
            FakeTurn::tool_call(TASKS, json!({"items": [task("the real step", Status::Doing)]})),
            // Two `doing`: the point of the mark is where the work is, and there is one place.
            FakeTurn::tool_call(TASKS, json!({"items": [task("a", Status::Doing), task("b", Status::Doing)]})),
            FakeTurn::text("one at a time, then"),
        ];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        scripted.ask("keep it straight").await?;

        let refused = scripted.tool_results().last().expect("two results").0.clone();
        assert!(refused.contains("One at a time"), "{refused}");
        assert!(scripted.tool_results().last().is_some_and(|(_, failed)| *failed), "a refusal is an error the model reads");
        assert_eq!(
            stored(scripted.session.custom_data(TASKS)).map(|list| list.render()),
            Some("  [>] the real step\n0 of 1 done, 1 open.".to_owned()),
            "the refused list did not reach the session"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_step_too_long_or_a_list_too_long_is_answered_with_its_own_rule() -> Result<(), Box<dyn std::error::Error>> {
        let long = "w".repeat(MAX_TEXT_CHARS + 1);
        let many: Vec<Value> = (0..=MAX_TASKS).map(|index| task(&format!("step {index}"), Status::Pending)).collect();
        let turns = vec![
            FakeTurn::tool_call(TASKS, json!({"items": [{"text": long}]})),
            FakeTurn::tool_call(TASKS, json!({"items": []})),
            FakeTurn::tool_call(TASKS, json!({"items": many})),
            FakeTurn::text("shorter and fewer, then"),
        ];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        scripted.ask("try it badly").await?;

        let results = scripted.tool_results();
        assert!(results[0].0.contains(&format!("at most {MAX_TEXT_CHARS}")), "{}", results[0].0);
        assert!(results[0].0.contains("Put the detail in your answer"), "a refusal says what to do instead");
        assert!(results[1].0.contains("No steps are being kept"), "{}", results[1].0);
        // The schema refuses the long list before the tool runs, and names the same limit. Which
        // layer answers is less important than the answer being the same either way.
        assert!(results[2].1 && results[2].0.contains(&MAX_TASKS.to_string()), "{}", results[2].0);
        Ok(())
    }

    #[tokio::test]
    async fn the_model_is_told_when_to_use_it_and_when_not() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![FakeTurn::text("no list needed")];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        scripted.ask("what is 2 plus 2").await?;

        let request = format!("{:?}", scripted.provider.requests());
        assert!(request.contains("keep the list of them with the `tasks` tool"), "the guideline is not in the request: {request}");
        assert!(request.contains("Skip it for anything you can finish in a couple of calls"), "the guideline that never says when not to is a tax: {request}");
        Ok(())
    }

    #[tokio::test]
    async fn a_list_kept_on_a_branch_that_was_left_behind_does_not_come_back() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![
            FakeTurn::tool_call(TASKS, json!({"items": [task("the first way", Status::Doing)]})),
            FakeTurn::text("on the first way"),
            FakeTurn::tool_call(TASKS, json!({"items": [task("the second way", Status::Doing)]})),
            FakeTurn::text("on the second way"),
        ];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        scripted.ask("go").await?;
        scripted.ask("go on").await?;
        assert_eq!(first_step(&scripted.session).as_deref(), Some("the second way"));

        // Go back to the second prompt, which leaves the branch taken after it behind. The
        // conversation is now the one where the first list was the last one written.
        let last_prompt = scripted
            .session
            .line()
            .iter()
            .rev()
            .find(|entry| matches!(&entry.kind, EntryKind::Message { message } if message.role() == "user"))
            .expect("a session with two prompts")
            .id
            .clone();
        scripted.session.branch_to(&last_prompt, false, None, false).await?;

        assert_eq!(first_step(&scripted.session).as_deref(), Some("the first way"), "the state of a conversation the person left is not the state of this one");
        assert!(scripted.session.entries().len() > scripted.session.line().len(), "the file keeps what was abandoned; the line does not");
        assert!(command(&scripted.session, "/tasks").await.contains("the first way"));
        Ok(())
    }

    #[tokio::test]
    async fn a_list_written_with_a_field_this_version_does_not_know_is_still_a_list() -> Result<(), Box<dyn std::error::Error>> {
        // What a session written by a newer Tau reads as here. The stored form is not checked
        // strictly on purpose: the alternative is a checklist that silently disappears on resume,
        // and a person would have no way to find out why.
        let turns = vec![FakeTurn::text("nothing to keep")];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        scripted.session.append_custom_entry(TASKS, json!({"items": [{"text": "a step from later", "status": "doing", "owner": "someone"}]})).await?;
        assert_eq!(first_step(&scripted.session).as_deref(), Some("a step from later"));
        assert!(command(&scripted.session, "/tasks").await.contains("a step from later"));
        Ok(())
    }

    #[tokio::test]
    async fn a_command_with_nothing_kept_says_so_rather_than_printing_nothing() -> Result<(), Box<dyn std::error::Error>> {
        let scripted = ScriptedSession::open(vec![FakeTurn::text("hello")], vec![extension()]).await?;
        let shown = command(&scripted.session, "/tasks").await;
        assert!(shown.contains("No steps are being kept"), "{shown}");
        assert!(shown.contains("The model starts a list with the `tasks` tool"), "an empty answer teaches nothing: {shown}");
        Ok(())
    }
}
