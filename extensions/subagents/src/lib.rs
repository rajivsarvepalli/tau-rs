//! Subagents: one question, answered in a context of its own.
//!
//! The context is the expensive thing about a session. Asking "how does the retry loop actually
//! work" in the middle of a refactor means forty reads and greps about code that is not what the
//! rest of the day is about, sitting in the context until it is compacted away. This adds an
//! `subagent` tool that asks a *second* session — same model, same directory, its own context — and
//! hands back only what it concluded. The trail is discarded, which is the whole point.
//!
//! The child is a clean room, deliberately:
//!
//! - it is **not saved**. `SessionTarget::Ephemeral`, so nothing appears in the lists and there is
//!   nothing to clean up afterwards;
//! - it sees **no project instruction files, no skills, no memory, and no other extensions**. Its
//!   task string is its whole brief, which is what makes its cost predictable before it starts;
//! - it **cannot start a subagent of its own**: the tool list it is given contains no `subagent`,
//!   so a question cannot turn into a tree of questions nobody asked for;
//! - it has **no interface to talk to**. Nothing it does can stop and ask the person a question,
//!   because a tool call waiting on a prompt nobody can see is a deadlock, not a question.
//!
//! By default it may `read` files and run `bash`; it cannot `edit` or `write`. That is the shape of
//! the request people mean by "go and find out". `tools` names what it may use, and the answer says
//! which of those it was actually given.
//!
//! Two bounds travel with every call: `maxTurns` (the same bound `--max-turns` puts on a run) and
//! `timeoutSeconds`. Hitting either is reported as itself, with whatever the child had found by
//! then, rather than as an error — a partial answer that says it is partial is worth more than a
//! failure that says nothing.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use tau_ai::CancellationToken;
use tau_coding::extensions::prelude::*;
use tau_coding::session::{PromptOptions, SessionOptions, SessionTarget};
use tau_coding::state::ModelRef;
use tau_coding::stats::{format_cost, format_tokens};

/// What the model calls, and what the answer is labelled with.
const TOOL: &str = "subagent";
/// The entry type each run is saved as, and the tool name it shares.
const ENTRY: &str = "subagent";
/// The command that reads the runs back. Plural, because it lists them; the tool asks for one.
const COMMAND: &str = "subagents";

/// What a child may use when the caller says nothing: it can look, and it can run what it needs to
/// find out, and it cannot change a file it was only asked about.
const DEFAULT_TOOLS: [&str; 2] = ["read", "bash"];
/// A question that needs more than this many model requests was not one question.
const DEFAULT_TURNS: u32 = 24;
const MAX_TURNS: u32 = 60;
const DEFAULT_SECONDS: u64 = 300;
const MAX_SECONDS: u64 = 1800;
/// How long a stopped child is given to come to rest on its own before the answer is written
/// without it. The run is cancelled first; this is patience, not a timeout.
const CLOSE_GRACE: Duration = Duration::from_secs(10);

/// What the child is told about itself.
///
/// This is *appended* to the ordinary system prompt rather than replacing it: the base prompt is
/// what makes the model use `read` and `bash` properly, and a subagent that cannot use its tools
/// well answers less, not more, honestly.
const BRIEF: &str = "You are a subagent: one question, answered once, in a context of your own. \
                     You cannot see the conversation that asked you, nothing you do is saved \
                     afterwards, and nobody is there to answer a question, so the answer has to \
                     carry everything that matters. Be concrete and short: cite `path:line` for \
                     what you found, say what you did not check, and say what you are unsure of \
                     instead of guessing. The task below is your whole brief: this session loads no \
                     project instructions, skills or memory for you.";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Arguments {
    /// The question, as the child will read it. It sees nothing else, so this carries the context.
    task: String,
    /// The tools the child may use. Defaults to `read` and `bash`.
    #[serde(default)]
    tools: Option<Vec<String>>,
    #[serde(default)]
    max_turns: Option<u32>,
    #[serde(default)]
    timeout_seconds: Option<u64>,
}

#[derive(Default)]
struct SubagentExtension;

impl Extension for SubagentExtension {
    fn name(&self) -> &str {
        TOOL
    }

    fn register(&self, api: &mut ExtensionApi<'_>) {
        let handle = api.session();
        api.register_tool(
            AgentTool::typed(
                TOOL,
                "Ask one question of a second session that has its own context, and get back what \
                 it concluded. Use it when the *answer* is what you need and the forty files read on \
                 the way there are not: surveying an unfamiliar area, checking a claim against the \
                 code, or looking at a second candidate solution while you keep working. The child \
                 sees nothing but `task` — no conversation, no project instructions, no skills, no \
                 memory — so write the question as a complete brief. It cannot change files unless \
                 `tools` says it may, and it cannot start a child of its own. Its work is not \
                 saved; only its answer reaches you.",
                json!({
                    "type": "object",
                    "properties": {
                        "task": {
                            "type": "string",
                            "description": "The question, with everything needed to answer it: what to look at, what a good answer looks like, and how short it should be."
                        },
                        "tools": {
                            "type": "array",
                            "items": {"type": "string"},
                            "description": "What the child may use, by name: `read`, `bash`, `edit`, `write`, or a tool another extension added. Default `read` and `bash` — it can look, not change."
                        },
                        "maxTurns": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": MAX_TURNS,
                            "description": "Most model requests the child may make. Default 24."
                        },
                        "timeoutSeconds": {
                            "type": "integer",
                            "minimum": 1,
                            "description": "Wall-clock limit on the child. Default 300, at most 1800. Running out is reported with what it had found."
                        },
                    },
                    "required": ["task"],
                }),
                move |arguments: Arguments, context: ToolContext| {
                    let handle = handle.clone();
                    async move { ask(handle, arguments, &context.signal).await }
                },
            )
            .with_label(TOOL)
            .with_prompt_snippet("Ask one question of a second session with its own context; only its answer comes back.")
            .with_prompt_guidelines([
                "Use subagent for a question whose answer you need and whose working would not: surveying code you will not change, or checking one claim while you keep going.",
                "Write the task as a complete brief. The child sees no conversation, no project instructions and no memory.",
            ]),
        );

        api.register_tool_renderer(TOOL, SubagentRenderer);
        api.register_command_with_details(
            COMMAND,
            "What this session asked a second session, and what each question cost.",
            "/subagents",
            &[],
            move |arguments: String, context: ExtensionContext| async move { Ok(Some(report(&context.session, arguments.trim()))) },
        );
    }
}

/// What the person sees in the transcript for one child's call and its answer.
///
/// Public so its own tests can build the views and ask it what it would draw; `tau install` needs
/// only [`extension`].
#[derive(Debug)]
pub struct SubagentRenderer;

impl ToolRenderer for SubagentRenderer {
    /// The question, quoted, with the bounds that will bite. The model's own line shows the tool
    /// name; what a person scanning the transcript wants is *which* question this was and whether it
    /// was told to stop early.
    fn render_call(&self, call: &ToolCallView) -> Option<String> {
        let task = call.arguments.get("task").and_then(Value::as_str)?;
        let mut line = format!("{TOOL} {}", quoted(ellipsis(task, 70)));
        if let Some(tools) = call.arguments.get("tools").and_then(Value::as_array).filter(|tools| !tools.is_empty()) {
            let names: Vec<&str> = tools.iter().filter_map(Value::as_str).collect();
            line.push_str(&format!(" · {}", names.join(", ")));
        }
        if let Some(seconds) = call.arguments.get("timeoutSeconds").and_then(Value::as_u64) {
            line.push_str(&format!(" · {seconds}s limit"));
        }
        if let Some(turns) = call.arguments.get("maxTurns").and_then(Value::as_u64) {
            line.push_str(&format!(" · {turns} turns"));
        }
        Some(line)
    }

    /// The header the answer carries, and the start of it. The whole text is still what the model
    /// was sent, and opening the fold shows every line of it.
    fn render_result(&self, result: &ToolResultView) -> Option<String> {
        if result.expanded {
            return None;
        }
        // A refusal is short and every word of it is the point. Folding it into a summary would hide
        // exactly what the parent has to change.
        if result.is_error {
            return None;
        }
        let mut lines = result.text.lines().filter(|line| !line.trim().is_empty());
        let header = lines.next()?;
        match lines.next() {
            Some(start) => Some(format!("{header}\n  → {}", ellipsis(start, 120))),
            None => Some(header.to_owned()),
        }
    }
}

/// What `/subagents` answers.
fn report(session: &ExtensionSession, arguments: &str) -> String {
    if !arguments.is_empty() {
        return format!("/subagents takes no arguments. It lists what this session asked of a second session.\n{USAGE_NOTE}");
    }
    let runs: Vec<Run> = session.custom_entries(ENTRY).into_iter().filter_map(|entry| serde_json::from_value(entry).ok()).collect();
    if runs.is_empty() {
        return "No subagent has been asked anything in this session. The model asks one with the `subagent` tool; `/hotkeys` and `/tools` show whether it has it.".to_owned();
    }
    let mut lines = vec![format!("Subagents asked in this session: {}", runs.len())];
    for (index, run) in runs.iter().enumerate() {
        lines.push(format!("  {}. {} · {} · {} · {}", index + 1, run.outcome, quoted(ellipsis(&run.task, 60)), run.model, run.figures()));
        if !run.not_given.is_empty() {
            lines.push(format!("     not given to the child: {}", run.not_given.join(", ")));
        }
        if !run.closed_cleanly {
            lines.push("     it did not come to rest when it was closed; the figures may be short.".to_owned());
        }
    }
    // The totals follow the same rule as everywhere else in Tau: an unpriced answer takes the cost
    // off the line rather than being counted as free.
    let unpriced = runs.iter().any(|run| run.estimated_cost.is_none());
    let totals = Run {
        task: String::new(),
        outcome: "total".to_owned(),
        model: String::new(),
        responses: runs.iter().map(|run| run.responses).sum(),
        tool_calls: runs.iter().map(|run| run.tool_calls).sum(),
        input_tokens: runs.iter().map(|run| run.input_tokens).sum(),
        output_tokens: runs.iter().map(|run| run.output_tokens).sum(),
        estimated_cost: match unpriced {
            true => None,
            false => Some(runs.iter().filter_map(|run| run.estimated_cost).sum()),
        },
        limit_seconds: 0,
        limit_turns: 0,
        tools: Vec::new(),
        not_given: Vec::new(),
        closed_cleanly: true,
    };
    lines.push(format!("  total: {}", totals.figures()));
    lines.push(String::new());
    lines.push(USAGE_NOTE.to_owned());
    lines.join("\n")
}

/// The sentence that says where these numbers are, and where they are not.
const USAGE_NOTE: &str = "A child's own session is not saved: this is what the session you are in kept about it. `/session` totals this conversation's own answers, so these figures are not in it; `tau usage` reads the session files and adds them in.";

/// A phrase cut to fit one line, on a character boundary, with the cut marked.
fn ellipsis(text: &str, limit: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= limit {
        return collapsed;
    }
    let cut: String = collapsed.chars().take(limit).collect();
    format!("{cut}…")
}

/// Quotes a phrase that may already hold quotes of its own.
fn quoted(text: String) -> String {
    let fence = "\"";
    if text.contains(fence) {
        return format!("‘{text}’");
    }
    format!("{fence}{text}{fence}")
}

/// What one child's run asked, cost, and ended as.
///
/// It is both the tool's `details` and a custom entry in the *parent's* session, which is the only
/// place a child's spend is written down anywhere. The child is never saved, and Tau's own totals are
/// read out of a session file, so without this a day of questions asked elsewhere would be invisible
/// in `/session`, in the sidebar, and in any cost total that reads the files — a cost the person
/// paid with no record of it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct Run {
    /// The brief the child was given, so `tau sessions --query` and `/recall` can find the question
    /// again even though the session that answered it no longer exists.
    task: String,
    outcome: String,
    model: String,
    responses: u64,
    tool_calls: u64,
    input_tokens: u64,
    output_tokens: u64,
    /// US dollars, or `None` when the model has no price in the catalog. `None` is never read as 0.
    estimated_cost: Option<f64>,
    limit_seconds: u64,
    limit_turns: u32,
    tools: Vec<String>,
    not_given: Vec<String>,
    /// Whether the child came to rest when it was closed. A child that did not is dropped with a run
    /// still inside it, which is worth knowing when the figures look short.
    closed_cleanly: bool,
}

impl Run {
    /// The figures as one line, for `/subagents` and for a collapsed transcript.
    fn figures(&self) -> String {
        let cost = self.estimated_cost.map(format_cost).unwrap_or_else(|| "cost unknown".to_owned());
        format!(
            "{} responses, {} tool calls, {} in / {} out ({cost})",
            self.responses,
            self.tool_calls,
            format_tokens(self.input_tokens),
            format_tokens(self.output_tokens)
        )
    }
}

/// Why an answer-less child stopped, said as part of the "(nothing to report)" line.
fn child_stop_note(note: &Option<String>) -> String {
    note.as_deref().filter(|note| !note.trim().is_empty()).map(|note| format!(" {note}.")).unwrap_or_default()
}

/// How a child's run ended.
enum Ending {
    Settled,
    TimedOut(u64),
    Stopped,
    /// The child could not be asked at all: the session was closed, or the prompt was refused.
    Failed(String),
}

/// Open a child, ask it, and write down what came of it.
async fn ask(handle: SessionHandle, arguments: Arguments, signal: &CancellationToken) -> Result<AgentToolResult, ToolError> {
    let task = arguments.task.trim();
    if task.is_empty() {
        return Err(ToolError::new("`task` is the question the child is given, and it is empty."));
    }
    let parent = handle.get().ok_or_else(|| ToolError::new("The session is closing; a subagent cannot be started in it."))?;
    let seconds = arguments.timeout_seconds.unwrap_or(DEFAULT_SECONDS).clamp(1, MAX_SECONDS);
    let turns = arguments.max_turns.unwrap_or(DEFAULT_TURNS).clamp(1, MAX_TURNS);
    let asked = arguments.tools.filter(|tools| !tools.is_empty()).unwrap_or_else(|| DEFAULT_TOOLS.into_iter().map(str::to_owned).collect());
    // A child gets the tools built into Tau and nothing else, whatever was asked. Extensions are not
    // loaded into it, so a tool from one does not exist for it to have; and `subagent` itself is
    // never in the list it is given, which is what keeps one question from becoming a tree of
    // sessions nobody asked for. What was asked for and not given is said in the answer rather than
    // quietly dropped, because the parent is the one that has to decide whether to rephrase.
    let built_in = tau_coding::tools::built_in_tool_names();
    let (given, refused): (Vec<String>, Vec<String>) = asked.into_iter().partition(|name| built_in.contains(&name.as_str()));
    if given.is_empty() {
        return Err(ToolError::new(format!(
            "A subagent can be given only the tools built into Tau — {}. Nothing in that request can be, and a child with no tools is not the question you meant to ask.",
            built_in.join(", ")
        )));
    }

    let mut options = SessionOptions::new(parent.paths().clone(), parent.cwd().to_path_buf(), parent.config().clone(), parent.catalog());
    // The child answers through the same provider the person is talking to, including a provider
    // the session was handed rather than one it built from the catalog: without that the child of a
    // session pointed at a scripted or proxied provider would go to the network instead.
    options.provider_override = parent.provider_override();
    let model = parent.model();
    options.provider = Some(model.provider.clone());
    options.model = Some(model.model.clone());
    options.target = SessionTarget::Ephemeral;
    options.allowed_tools = Some(given.clone());
    options.max_turns = Some(turns);
    options.skills_enabled = false;
    options.context_files_enabled = false;
    options.extensions = Vec::new();
    options.append_system_prompt = Some(BRIEF.to_owned());

    let child = CodingSession::open(options).await.map_err(|error| ToolError::new(format!("The subagent could not start: {error}")))?;
    let mut events = child.subscribe();
    let ending = match child.prompt(task, PromptOptions::default()).await {
        Ok(_) => tokio::select! {
            _ = events.until_settled() => Ending::Settled,
            () = tokio::time::sleep(Duration::from_secs(seconds)) => Ending::TimedOut(seconds),
            _ = signal.cancelled() => Ending::Stopped,
        },
        Err(error) => Ending::Failed(error.to_string()),
    };
    // A child that was told to stop still has to be told, and given a moment to put its tool call
    // down. Waiting past that is waiting for something that has already decided not to come.
    if !matches!(ending, Ending::Settled) {
        child.cancel();
        let _ = tokio::time::timeout(CLOSE_GRACE, events.until_settled()).await;
    }
    let stats = child.stats();
    // The last thing the child said *as the model*. A tool result or its own question read back is
    // not an answer, and the newest message is usually one of those when the run was cut short.
    let mut answer = None;
    let mut stop_note = None;
    for message in child.messages().into_iter().rev() {
        if let AgentMessage::Assistant(reply) = message.as_ref() {
            if !reply.text().trim().is_empty() {
                answer = Some(reply.text());
            }
            // The reason a bounded run ended, when it ended that way: `max_turns` and a failed
            // request both say so on the message, and that is what the parent needs to ask again
            // with different bounds.
            if reply.stop_reason == tau_ai::StopReason::Error || reply.stop_reason == tau_ai::StopReason::Aborted {
                stop_note = reply.error_message.clone();
            }
            break;
        }
    }
    let closed = tokio::time::timeout(CLOSE_GRACE, child.close()).await.is_ok();

    let outcome = match &ending {
        Ending::Settled => "answered",
        Ending::TimedOut(_) => "ran out of time",
        Ending::Stopped => "was stopped",
        Ending::Failed(_) => "did not run",
    };
    let cost = stats.estimated_cost.map(format_cost).unwrap_or_else(|| "cost unknown".to_owned());
    let header = format!(
        "Subagent on {} {outcome} in {} responses, {} tool calls, {} in / {} out ({cost}).",
        model.key(),
        stats.assistant_message_count,
        stats.tool_call_count,
        format_tokens(stats.input_tokens),
        format_tokens(stats.output_tokens),
    );
    // Why it stopped is part of the answer, because what it *means* depends on it: an answer that
    // ran out of time may be a half-answer, and one that did not run at all is not evidence.
    let why = match &ending {
        Ending::TimedOut(seconds) => {
            Some(format!("It reached its {seconds}-second limit, so this may be a part of what it would have said. What it had found so far is above."))
        }
        Ending::Stopped => Some("The person stopped the run, so the child was cancelled.".to_owned()),
        Ending::Failed(error) => Some(format!("It did not run: {error}")),
        Ending::Settled => None,
    };
    let body = answer.unwrap_or_else(|| {
        // A child that stopped on a limit has the reason written on its last message; the parent
        // cannot do anything about "nothing to report", but it can raise the limit.
        let why = child_stop_note(&stop_note);
        format!("(nothing to report: {outcome}){why}")
    });
    // A child that never ran has nothing to put under its header; saying so once is enough.
    let mut text = match &ending {
        Ending::Failed(_) => header,
        _ => format!("{header}\n\n{body}"),
    };
    if let Some(why) = why {
        text.push_str(&format!("\n\n{why}"));
    }
    if !refused.is_empty() {
        // Said last, because it is the thing to change on the next call.
        text.push_str(&format!(
            "\n\nNot given to the child: {}. A subagent can use only the tools built into Tau ({}); an extension's tools are not loaded into it.",
            refused.join(", "),
            built_in.join(", ")
        ));
    }
    let run = Run {
        task: task.to_owned(),
        outcome: outcome.to_owned(),
        model: ModelRef::key(&model),
        responses: stats.assistant_message_count,
        tool_calls: stats.tool_call_count,
        input_tokens: stats.input_tokens,
        output_tokens: stats.output_tokens,
        estimated_cost: stats.estimated_cost,
        limit_seconds: seconds,
        limit_turns: turns,
        tools: given,
        not_given: refused,
        closed_cleanly: closed,
    };
    // Written into the parent's session before the answer is handed over: the figures are of no use
    // afterwards if nothing keeps them, and the answer is the part the parent already has.
    if let Err(error) = parent.append_custom_entry(ENTRY, serde_json::to_value(&run).map_err(|error| ToolError::new(error.to_string()))?).await {
        text.push_str(&format!("\n\n(The record of this run could not be saved, so /subagents will not show it: {error})"));
    }
    let details = serde_json::to_value(&run).unwrap_or(Value::Null);
    Ok(AgentToolResult::text(text).with_details(details))
}

pub fn extension() -> Arc<dyn Extension> {
    Arc::new(SubagentExtension)
}
