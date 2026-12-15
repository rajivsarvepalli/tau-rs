//! The transcript: the conversation as it appears on screen.
//!
//! It is built only from session events and from the messages of a session, the same data
//! every other frontend gets. An assistant message that is still streaming is rebuilt from
//! its latest snapshot on every update, so what is shown can never drift from what was said.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use tau_agent::{AgentEvent, AgentMessage, CustomMessage};
use tau_ai::{AssistantContent, AssistantMessage, StopReason, ToolResultMessage};
use tau_coding::compaction::CompactionReason;
use tau_coding::events::{NoticeLevel, SessionEvent};
use tau_coding::render::tool_call_title;
use tau_coding::stats::format_tokens;

use crate::markdown::render_markdown;
use crate::theme::Theme;
use crate::wrap::{wrap_exact, wrap_spans};

/// Lines of tool output shown before it is expanded.
const COLLAPSED_OUTPUT_LINES: usize = 6;
/// Lines of tool output shown at most, expanded.
const EXPANDED_OUTPUT_LINES: usize = 400;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolState {
    /// Called by the model, not started yet.
    Pending,
    Running,
    Done,
    Failed,
}

/// One thing in the transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    User {
        text: String,
        images: usize,
    },
    Thinking {
        text: String,
    },
    Assistant {
        text: String,
    },
    /// The response ended in an error, or was stopped.
    Failure {
        text: String,
        aborted: bool,
    },
    /// The headline over the calls one answer made together. See [`Item::Tool`].
    ///
    /// A model that reads three files asks for all three in one response, and five separate rows
    /// say five separate things happened. The calls keep their own rows — each has its own state,
    /// its own output, and its own place in the fold — but the group they belong to is said once.
    ToolGroup {
        /// How many calls the answer made. The count is the headline; the rows below it are the list.
        count: usize,
        /// The tool names, with the repeats counted: `read ×2, bash`.
        summary: String,
    },
    Tool {
        id: String,
        name: String,
        title: String,
        state: ToolState,
        output: String,
        /// The structured payload the tool attached, for a renderer that draws shapes rather than
        /// lines. `Value::Null` when the tool attached nothing.
        details: serde_json::Value,
        /// True when the tool ended the run with this result. It is the answer, so it is drawn as one
        /// rather than folded into a six-line tool row nobody asked to see.
        submitted: bool,
        /// Whether this call sits under a [`ToolGroup`](Self::ToolGroup) headline, which indents it.
        /// A call on its own needs no parent: a headline over one row is noise.
        grouped: bool,
    },
    /// A shell command the user ran.
    Shell {
        command: String,
        output: String,
        exit_code: Option<i32>,
        cancelled: bool,
        private: bool,
    },
    Note {
        level: NoticeLevel,
        text: String,
    },
    /// A compaction or branch summary: a title, and the summary behind it.
    Summary {
        title: String,
        text: String,
    },
    Custom {
        label: String,
        text: String,
    },
}

/// One thing `/find` matched.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Found {
    /// The item that says it. A jump goes to the line this starts on, which is only known once the
    /// frame has been laid out, and which changes when the window is resized — the item does not.
    pub(crate) item: usize,
    /// What kind of thing said it: `you`, `answer`, `tool output`, `thinking`. The words being inside
    /// a test's failure rather than in an answer is the difference between an answer and a clue.
    pub(crate) kind: String,
    /// One line of where they were said, with the words inside it rather than the start of it.
    pub(crate) excerpt: String,
}

/// Where the words were said, as one line that holds them.
///
/// The line holding the *first word* is quoted, not the start of the item: a two-hundred-line tool
/// output reported by its first ninety characters is a row about something else, and the person has
/// to open it to find out. When the words do not share a line — a phrase matched across a line
/// break — the whole of it is collapsed to one line rather than pretending a line was chosen.
fn excerpt_with(text: &str, word: &str) -> String {
    const CHARS: usize = 110;
    let collapse = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let chosen = text.lines().map(collapse).find(|line| line.to_lowercase().contains(word)).unwrap_or_else(|| collapse(text));
    if chosen.chars().count() <= CHARS {
        return chosen;
    }
    // Cut around the word, marking both ends: the match has to survive the cut, and a row that reads
    // as a whole line when it is not would be a small lie told many times.
    let at = chosen.to_lowercase().find(word).unwrap_or(0);
    let start = chosen[..at].chars().count();
    let chars: Vec<char> = chosen.chars().collect();
    let from = start.saturating_sub(CHARS / 3).min(chars.len().saturating_sub(1));
    let to = (from + CHARS).min(chars.len());
    let mut cut: String = chars[from..to].iter().collect();
    if from > 0 {
        cut.insert(0, '…');
    }
    if to < chars.len() {
        cut.push('…');
    }
    cut
}

/// Renderers with no opinions, for the tests in this file that build a context by hand. A frame
/// with no session builds `Renderers::default()` where it needs one, which keeps this out of a
/// build that is not testing.
#[cfg(test)]
static NO_RENDERERS: std::sync::LazyLock<Renderers> = std::sync::LazyLock::new(Renderers::default);

/// What rendering depends on besides the items.
///
/// `Debug` by hand, because the renderers are closures: what a diagnosis needs is the size of the
/// frame and the fold state, and the renderers have nothing to print.
pub struct RenderContext<'a> {
    pub width: usize,
    pub theme: &'a Theme,
    pub show_thinking: bool,
    /// Show tool output and summaries in full.
    pub expanded: bool,
    /// What the session's extensions asked to draw. Asked again on every frame, so that a result an
    /// extension shortens and the whole of it under Ctrl+O are the same extension's answer told
    /// twice, rather than one stored and one invented.
    pub renderers: &'a Renderers,
}

impl std::fmt::Debug for RenderContext<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RenderContext")
            .field("width", &self.width)
            .field("theme", &self.theme.name.as_str())
            .field("show_thinking", &self.show_thinking)
            .field("expanded", &self.expanded)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct CacheKey {
    width: usize,
    theme: String,
    show_thinking: bool,
    expanded: bool,
}

/// How a custom message wants to be shown, if an extension said.
pub type CustomRenderer<'a> = &'a dyn Fn(&CustomMessage) -> Option<String>;

/// What the front end asks when it wants something drawn the way an extension said.
///
/// Three questions, because an extension can redraw three different things: a custom message, a
/// tool's call line, and a tool's result. Every one answers `None` for "no opinion", and Tau draws
/// its own line. They travel together so that one frame cannot ask one session about messages and a
/// different session about tools.
///
/// The closures are owned rather than borrowed because the answer is wanted at three points of a
/// draw, and a struct of borrowed closures turns each of them into a lifetime puzzle. It is not
/// `Clone`, which is why a frame builds one and passes it down instead of every layer making its
/// own.
/// The three shapes an answer can take. Named because the boxes get long enough that reading the
/// struct is harder than reading these.
type MessageFn = dyn Fn(&CustomMessage) -> Option<String> + Send + Sync;
type CallFn = dyn Fn(&str, &tau_ai::JsonObject, &str, &std::path::Path) -> Option<String> + Send + Sync;
/// What a tool returned, and what to do with it. `details` is the structured payload the tool
/// attached (`Value::Null` for most tools), and `submitted` says the tool ended the run with this
/// result — the answer rather than a step towards it.
type ResultFn = dyn Fn(&str, &str, &serde_json::Value, bool, bool, bool) -> Option<String> + Send + Sync;

pub struct Renderers {
    message: Box<MessageFn>,
    tool_call: Box<CallFn>,
    tool_result: Box<ResultFn>,
}

impl std::fmt::Debug for Renderers {
    /// What an extension asked to draw is a closure, so there is nothing to print but the fact
    /// that one is installed. `/resources` reports the tools by name from the registry instead.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Renderers").finish_non_exhaustive()
    }
}

impl Default for Renderers {
    /// Nothing has an opinion about anything: what a test draws with, and what the interface uses
    /// before a session is open.
    fn default() -> Self {
        Self { message: Box::new(|_| None), tool_call: Box::new(|_, _, _, _| None), tool_result: Box::new(|_, _, _, _, _, _| None) }
    }
}

impl Renderers {
    pub fn message(&self, message: &CustomMessage) -> Option<String> {
        (self.message)(message)
    }

    pub fn tool_call(&self, name: &str, arguments: &tau_ai::JsonObject, title: &str, cwd: &std::path::Path) -> Option<String> {
        (self.tool_call)(name, arguments, title, cwd)
    }

    pub fn tool_result(&self, name: &str, text: &str, details: &serde_json::Value, submitted: bool, is_error: bool, expanded: bool) -> Option<String> {
        (self.tool_result)(name, text, details, submitted, is_error, expanded)
    }
}

impl Renderers {
    /// Ask the session's own extensions, which is the only honest source for it.
    ///
    /// `expanded` is the person's Ctrl+O state, handed to the message renderer the way the
    /// transcript's own fold uses it, so an extension's summary and a built-in one open together.
    pub fn for_session(session: &tau_coding::CodingSession, expanded: bool) -> Self {
        let opinions = session.draw_opinions();
        // Three clones of a struct of `Arc`s, one per closure that needs it.
        Self {
            message: Box::new({
                let opinions = opinions.clone();
                move |message| opinions.message(message, expanded)
            }),
            tool_call: Box::new({
                let opinions = opinions.clone();
                move |name, arguments, title, cwd| opinions.call(name, arguments, title, cwd)
            }),
            tool_result: Box::new(move |name, text, details, submitted, is_error, expand| opinions.result(name, text, details, submitted, is_error, expand)),
        }
    }
}

#[derive(Debug, Default)]
pub struct Transcript {
    items: Vec<Item>,
    /// The rendered lines of each item, for the current key.
    cache: Vec<Option<Vec<Line<'static>>>>,
    key: CacheKey,
    /// The line each item starts at, and the total, once rendered.
    offsets: Vec<usize>,
    total: usize,
    /// Where the items of the response being streamed begin.
    streaming_from: Option<usize>,
    cwd: PathBuf,
}

fn output_lines(text: &str, style: Style, ctx: &RenderContext<'_>, hint: &str) -> Vec<Line<'static>> {
    let text = text.trim_end();
    if text.is_empty() {
        return Vec::new();
    }
    let gutter = [Span::styled("  │ ".to_owned(), Style::new().fg(ctx.theme.border))];
    let all: Vec<&str> = text.lines().collect();
    let limit = if ctx.expanded { EXPANDED_OUTPUT_LINES } else { COLLAPSED_OUTPUT_LINES };
    let shown = all.len().min(limit);
    let mut lines = wrap_exact(&all[..shown].join("\n"), style, ctx.width, &gutter);
    if all.len() > shown {
        let note = if ctx.expanded { format!("… {} more lines", all.len() - shown) } else { format!("… {} more lines ({hint})", all.len() - shown) };
        lines.push(Line::from(vec![gutter[0].clone(), Span::styled(note, Style::new().fg(ctx.theme.muted).add_modifier(Modifier::ITALIC))]));
    }
    lines
}

fn prefixed(text: &str, marker: &str, marker_style: Style, style: Style, width: usize) -> Vec<Line<'static>> {
    let first = [Span::styled(marker.to_owned(), marker_style)];
    let rest = [Span::raw(" ".repeat(crate::wrap::width_of(marker)))];
    let mut lines = Vec::new();
    for (index, paragraph) in text.split('\n').enumerate() {
        let prefix: &[Span<'static>] = if index == 0 { &first } else { &rest };
        lines.extend(wrap_spans(&[Span::styled(paragraph.to_owned(), style)], width, prefix, &rest));
    }
    lines
}

impl Item {
    fn render(&self, ctx: &RenderContext<'_>) -> Vec<Line<'static>> {
        let theme = ctx.theme;
        let muted = Style::new().fg(theme.muted);
        match self {
            Self::User { text, images } => {
                let style = Style::new().fg(theme.user).add_modifier(Modifier::BOLD);
                let mut lines = prefixed(text, "› ", style, Style::new().fg(theme.user), ctx.width);
                if *images > 0 {
                    lines.push(Line::from(Span::styled(format!("  [{images} image(s) attached]"), muted)));
                }
                lines
            }
            Self::Thinking { text } if ctx.show_thinking => {
                let style = Style::new().fg(theme.thinking).add_modifier(Modifier::ITALIC);
                prefixed(text.trim(), "∴ ", style, style, ctx.width)
            }
            Self::Thinking { text } => {
                let count = text.trim().lines().count().max(1);
                vec![Line::from(Span::styled(format!("∴ thinking ({count} lines hidden, Ctrl+T shows them)"), Style::new().fg(theme.thinking)))]
            }
            Self::Assistant { text } => render_markdown(text, ctx.width, theme),
            Self::Failure { aborted: true, .. } => vec![Line::from(Span::styled("■ Stopped".to_owned(), muted))],
            Self::Failure { text, .. } => prefixed(text, "✗ ", Style::new().fg(theme.error), Style::new().fg(theme.error), ctx.width),
            Self::ToolGroup { count, summary } => {
                let plural = if *count == 1 { "" } else { "s" };
                vec![Line::from(Span::styled(format!("┌ {count} tool call{plural} · {summary}"), Style::new().fg(theme.muted).add_modifier(Modifier::ITALIC)))]
            }
            Self::Tool { name, title, state, output, details, submitted, grouped, .. } => {
                let failed = *state == ToolState::Failed;
                let drawn = ctx.renderers.tool_result(name, output, details, *submitted, failed, ctx.expanded);
                let output = drawn.as_deref().unwrap_or(output);
                let (mark, color) = match state {
                    ToolState::Pending => ("○ ", theme.muted),
                    ToolState::Running => ("● ", theme.accent),
                    ToolState::Done => ("✓ ", theme.success),
                    ToolState::Failed => ("✗ ", theme.error),
                };
                // Under a headline the row gives up its own left margin to the group's `└`.
                let mark = if *grouped { format!("└ {mark}") } else { mark.to_owned() };
                let mut lines = prefixed(title, &mark, Style::new().fg(color), Style::new().fg(theme.tool), ctx.width);
                if *submitted && !failed {
                    // The run ended on this result, so it is the answer to what was asked. A tool row
                    // folds at six lines on the theory that a tool's output is a step towards an
                    // answer and rarely worth reading; that theory is wrong here, and folding it would
                    // hide the only thing the person asked for. Drawn the way an assistant's reply is,
                    // at full length, with the call line above it kept so it is still visible that a
                    // tool produced this rather than the model typing it.
                    lines.extend(render_markdown(output, ctx.width, theme));
                    return lines;
                }
                let style = if failed { Style::new().fg(theme.error) } else { muted };
                lines.extend(output_lines(output, style, ctx, "Ctrl+O shows all"));
                lines
            }
            Self::Shell { command, output, exit_code, cancelled, private } => {
                let mut lines = prefixed(command, "$ ", Style::new().fg(theme.accent), Style::new().fg(theme.text), ctx.width);
                lines.extend(output_lines(output, muted, ctx, "Ctrl+O shows all"));
                let mut notes = Vec::new();
                if *cancelled {
                    notes.push("cancelled".to_owned());
                } else if let Some(code) = exit_code.filter(|code| *code != 0) {
                    notes.push(format!("exit code {code}"));
                }
                if *private {
                    notes.push("not shown to the model".to_owned());
                }
                if !notes.is_empty() {
                    lines.push(Line::from(Span::styled(format!("  ({})", notes.join(", ")), muted)));
                }
                lines
            }
            Self::Note { level, text } => {
                let color = match level {
                    NoticeLevel::Info => theme.muted,
                    NoticeLevel::Warning => theme.warning,
                    NoticeLevel::Error => theme.error,
                };
                prefixed(text, "· ", Style::new().fg(color), Style::new().fg(color), ctx.width)
            }
            Self::Summary { title, text } => {
                let mut lines = prefixed(title, "≡ ", Style::new().fg(theme.accent), muted, ctx.width);
                if ctx.expanded {
                    let inner = render_markdown(text, ctx.width.saturating_sub(2), theme);
                    lines.extend(inner.into_iter().map(|mut line| {
                        if !line.spans.is_empty() {
                            line.spans.insert(0, Span::raw("  ".to_owned()));
                        }
                        line
                    }));
                } else {
                    lines.push(Line::from(Span::styled("  (Ctrl+O shows the summary)".to_owned(), muted.add_modifier(Modifier::ITALIC))));
                }
                lines
            }
            Self::Custom { label, text } => {
                let mut lines = vec![Line::from(Span::styled(label.clone(), Style::new().fg(theme.accent).add_modifier(Modifier::BOLD)))];
                lines.extend(render_markdown(text, ctx.width, theme));
                lines
            }
        }
    }

    /// Whether an empty line separates this item from the one before it. Tool calls of one
    /// turn stay together.
    /// What a person would call this kind of item, and the text to search in it.
    ///
    /// Everything the transcript holds is searched, thinking and tool output included, because the
    /// question `/find` answers is "where did this come up" and not "where did the model say it out
    /// loud". The kind comes back with the match so the row can say which it was: the words inside a
    /// test's failure output are a different answer from the words in an answer.
    fn said(&self) -> Option<(&'static str, &str)> {
        match self {
            Self::User { text, .. } => Some(("you", text)),
            Self::Thinking { text } => Some(("thinking", text)),
            Self::Assistant { text } => Some(("answer", text)),
            Self::Failure { text, .. } => Some(("failed answer", text)),
            Self::ToolGroup { summary, .. } => Some(("tools asked for", summary)),
            // A call that has answered is searched by its output, which is the part nobody can read
            // once it has scrolled past; before that, by the title it was drawn under.
            Self::Tool { title, output, .. } => match output.trim().is_empty() {
                true => Some(("tool call", title.as_str())),
                false => Some(("tool output", output.as_str())),
            },
            Self::Shell { command, output, private, .. } => match (output.trim().is_empty(), private) {
                (true, _) => Some(("command", command.as_str())),
                (false, true) => Some(("command output, kept out of the model's context", output.as_str())),
                (false, false) => Some(("command output", output.as_str())),
            },
            Self::Note { text, .. } => Some(("notice", text)),
            Self::Summary { title, text } => match text.trim().is_empty() {
                true => Some(("summary", title.as_str())),
                false => Some(("summary", text.as_str())),
            },
            Self::Custom { label, text } => match text.trim().is_empty() {
                true => Some(("extension", label.as_str())),
                false => Some(("extension", text.as_str())),
            },
        }
    }

    fn gap_after(&self, next: &Item) -> bool {
        // A headline and the calls under it, and the calls with each other, are one block.
        let together = matches!(self, Self::Tool { .. } | Self::ToolGroup { .. }) && matches!(next, Self::Tool { .. });
        !together
    }
}

/// The names of a group's tools, with the repeats counted: `read ×2, bash`.
///
/// First-appearance order, so the headline reads in the order the calls were made.
fn summarize<'a>(names: impl Iterator<Item = &'a str>) -> String {
    let mut order: Vec<&str> = Vec::new();
    let mut counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for name in names {
        *counts.entry(name).or_insert(0) += 1;
        if !order.contains(&name) {
            order.push(name);
        }
    }
    order
        .into_iter()
        .map(|name| match counts[name] {
            1 => name.to_owned(),
            times => format!("{name} ×{times}"),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

impl Transcript {
    pub fn new(cwd: &Path) -> Self {
        Self { cwd: cwd.to_path_buf(), ..Self::default() }
    }

    pub fn items(&self) -> &[Item] {
        &self.items
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    fn push(&mut self, item: Item) {
        self.items.push(item);
        self.cache.push(None);
    }

    fn truncate(&mut self, len: usize) {
        self.items.truncate(len);
        self.cache.truncate(len);
    }

    fn touch(&mut self, index: usize) {
        if let Some(slot) = self.cache.get_mut(index) {
            *slot = None;
        }
    }

    /// Something to tell the user that is not part of the conversation.
    pub fn note(&mut self, level: NoticeLevel, text: impl Into<String>) {
        self.push(Item::Note { level, text: text.into() });
    }

    fn assistant_items(&self, message: &AssistantMessage, custom: &Renderers) -> Vec<Item> {
        // The calls of one answer are a run: a model that reads three files asks for all three
        // together, and they belong to one another. A run of two or more gets a headline; a run of
        // one does not, because a heading over a single row says nothing the row does not say.
        let mut items = Vec::new();
        let mut run: Vec<Item> = Vec::new();
        for block in &message.content {
            match block {
                AssistantContent::Text(text) if !text.text.trim().is_empty() => {
                    Self::close_run(&mut run, &mut items);
                    items.push(Item::Assistant { text: text.text.clone() });
                }
                AssistantContent::Thinking(thinking) if !thinking.thinking.trim().is_empty() => {
                    Self::close_run(&mut run, &mut items);
                    items.push(Item::Thinking { text: thinking.thinking.clone() });
                }
                AssistantContent::ToolCall(call) => run.push(Item::Tool {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    title: self.call_title(&call.name, &call.arguments, custom),
                    state: ToolState::Pending,
                    output: String::new(),
                    details: serde_json::Value::Null,
                    submitted: false,
                    grouped: false,
                }),
                _ => {}
            }
        }
        Self::close_run(&mut run, &mut items);
        match (message.stop_reason, &message.error_message) {
            (StopReason::Aborted, _) => items.push(Item::Failure { text: String::new(), aborted: true }),
            (StopReason::Error, error) => items.push(Item::Failure { text: error.clone().unwrap_or_else(|| "The request failed.".to_owned()), aborted: false }),
            _ => {}
        }
        items
    }

    /// The line under a tool's mark: what an extension asked for, or what Tau would draw.
    ///
    /// Asked once, when the call first goes on screen, rather than on every frame: a call's line
    /// does not change when the person opens a fold, and asking again would let an extension's
    /// answer flicker between frames.
    fn call_title(&self, name: &str, arguments: &tau_ai::JsonObject, custom: &Renderers) -> String {
        let ours = tool_call_title(name, arguments, Some(&self.cwd));
        // The panic guard is inside `DrawOpinions`, where every front end meets it the same way.
        custom.tool_call(name, arguments, &ours, &self.cwd).unwrap_or(ours)
    }

    /// Put a finished run of calls under its headline, or leave a lone call as it was.
    fn close_run(run: &mut Vec<Item>, items: &mut Vec<Item>) {
        if run.len() < 2 {
            items.append(run);
            return;
        }
        let names = run.iter().map(|item| match item {
            Item::Tool { name, .. } => name.as_str(),
            _ => "",
        });
        let count = run.len();
        items.push(Item::ToolGroup { count, summary: summarize(names) });
        // The rows are built without knowing they would be grouped, so the flag goes on here.
        for item in run.drain(..) {
            match item {
                Item::Tool { id, name, title, state, output, details, submitted, .. } => {
                    items.push(Item::Tool { id, name, title, state, output, details, submitted, grouped: true })
                }
                other => items.push(other),
            }
        }
    }

    /// Replace what is shown of the response being streamed with its latest snapshot.
    fn show_response(&mut self, message: &AssistantMessage, custom: &Renderers) {
        let from = self.streaming_from.unwrap_or(self.items.len());
        self.truncate(from);
        for item in self.assistant_items(message, custom) {
            self.push(item);
        }
    }

    /// The newest tool call with this id.
    fn tool_mut(&mut self, id: &str) -> Option<(usize, &mut Item)> {
        self.items.iter_mut().enumerate().rev().find(|(_, item)| matches!(item, Item::Tool { id: found, .. } if found == id))
    }

    fn finish_tool(&mut self, id: &str, name: &str, text: String, details: serde_json::Value, submitted: bool, failed: bool) {
        let state = if failed { ToolState::Failed } else { ToolState::Done };
        match self.tool_mut(id) {
            Some((index, Item::Tool { state: current, output, details: slot, submitted: flag, .. })) => {
                *current = state;
                *output = text;
                *slot = details;
                *flag = submitted && !failed;
                self.touch(index);
            }
            // A result whose call is not on screen still has to be seen.
            _ => self.push(Item::Tool {
                id: id.to_owned(),
                name: name.to_owned(),
                title: name.to_owned(),
                state,
                output: text,
                details,
                submitted: submitted && !failed,
                grouped: false,
            }),
        }
    }

    fn tool_result(&mut self, result: &ToolResultMessage) {
        // The execution events already showed a live result; history only has this message.
        let already = matches!(self.tool_mut(&result.tool_call_id), Some((_, Item::Tool { state: ToolState::Done | ToolState::Failed, .. })));
        if !already {
            self.finish_tool(&result.tool_call_id, &result.tool_name, result.text(), result.details.clone(), false, result.is_error);
        }
    }

    fn message(&mut self, message: &AgentMessage, custom: &Renderers) {
        match message {
            AgentMessage::User(user) => self.push(Item::User { text: user.text(), images: user.content.images().len() }),
            AgentMessage::Assistant(assistant) => {
                self.show_response(assistant, custom);
                self.streaming_from = None;
            }
            AgentMessage::ToolResult(result) => self.tool_result(result),
            AgentMessage::BashExecution(bash) => self.push(Item::Shell {
                command: bash.command.clone(),
                output: bash.output.clone(),
                exit_code: bash.exit_code,
                cancelled: bash.cancelled,
                private: bash.exclude_from_context,
            }),
            AgentMessage::Custom(message) if message.display => {
                let text = custom.message(message).unwrap_or_else(|| message.content.text());
                self.push(Item::Custom { label: message.custom_type.clone(), text });
            }
            AgentMessage::Custom(_) => {}
            AgentMessage::BranchSummary(summary) => {
                self.push(Item::Summary { title: "Summary of a branch you came back from".to_owned(), text: summary.summary.clone() })
            }
            AgentMessage::CompactionSummary(summary) => {
                let title = format!("Earlier conversation, compacted (was about {} tokens)", format_tokens(summary.tokens_before));
                self.push(Item::Summary { title, text: summary.summary.clone() });
            }
        }
    }

    /// Show the messages of a session: after opening, resuming or going back in it.
    pub fn load(&mut self, messages: &[Arc<AgentMessage>], custom: &Renderers) {
        self.truncate(0);
        self.streaming_from = None;
        for message in messages {
            self.message(message, custom);
        }
    }

    /// Update the transcript from one session event.
    pub fn apply(&mut self, event: &SessionEvent, custom: &Renderers) {
        match event {
            SessionEvent::Agent(event) => match event {
                AgentEvent::MessageStart { message } if message.as_assistant().is_some() => self.streaming_from = Some(self.items.len()),
                AgentEvent::MessageUpdate { message, .. } => self.show_response(message, custom),
                AgentEvent::MessageEnd { message } => self.message(message, custom),
                AgentEvent::ToolExecutionStart { tool_call_id, .. } => {
                    if let Some((index, Item::Tool { state, .. })) = self.tool_mut(tool_call_id) {
                        *state = ToolState::Running;
                        self.touch(index);
                    }
                }
                AgentEvent::ToolExecutionUpdate { tool_call_id, partial_result, .. } => {
                    if let Some((index, Item::Tool { output, .. })) = self.tool_mut(tool_call_id) {
                        *output = partial_result.text_content();
                        self.touch(index);
                    }
                }
                AgentEvent::ToolExecutionEnd { tool_call_id, tool_name, result, is_error } => {
                    self.finish_tool(tool_call_id, tool_name, result.text_content(), result.details.clone(), result.terminate, *is_error);
                }
                // The message says it all: which attempt, after what, and in how long.
                AgentEvent::ProviderRetry { message, .. } => self.note(NoticeLevel::Warning, message.clone()),
                _ => {}
            },
            SessionEvent::CompactionStart { reason } => {
                let why = match reason {
                    CompactionReason::Manual => "Compacting the conversation…",
                    CompactionReason::Threshold => "The context is nearly full: compacting the conversation…",
                    CompactionReason::Overflow => "The request did not fit the model's context: compacting the conversation…",
                };
                self.note(NoticeLevel::Info, why);
            }
            SessionEvent::CompactionEnd { result: Some(result), .. } => {
                let title = format!(
                    "Compacted {} entries: about {} tokens before, {} after",
                    result.replaced_entry_count,
                    format_tokens(result.tokens_before),
                    format_tokens(result.estimated_tokens_after)
                );
                self.push(Item::Summary { title, text: result.summary.clone() });
            }
            SessionEvent::CompactionEnd { error_message: Some(error), .. } => self.note(NoticeLevel::Error, format!("Compaction failed: {error}")),
            SessionEvent::AutoRetryStart { .. } => self.note(NoticeLevel::Info, "Trying the request again…"),
            SessionEvent::Notice { level, message, source } => {
                let text = match source {
                    Some(source) => format!("{source}: {message}"),
                    None => message.clone(),
                };
                self.note(*level, text);
            }
            _ => {}
        }
    }

    /// The items whose own text says every word of `words`, in the order they were said.
    ///
    /// Asked of the items and not of the rendered lines: rendering depends on the width of the frame
    /// and on what is folded, so a search of drawn text would find different things in a narrow
    /// window than in a wide one, and would miss whatever a collapsed tool output is not showing.
    /// This is a search of the conversation, and each answer carries the item that said it, which is
    /// what a jump needs — the line an item starts on moves when the frame is resized; the item does
    /// not.
    pub(crate) fn says(&self, words: &[String], limit: usize) -> Vec<Found> {
        if words.is_empty() {
            return Vec::new();
        }
        let mut found = Vec::new();
        for (index, item) in self.items.iter().enumerate() {
            let Some((kind, text)) = item.said() else { continue };
            let lower = text.to_lowercase();
            if !words.iter().all(|word| lower.contains(word)) {
                continue;
            }
            found.push(Found { item: index, kind: kind.to_owned(), excerpt: excerpt_with(text, &words[0]) });
            if found.len() == limit {
                break;
            }
        }
        found
    }

    /// The line an item starts on. [`layout`](Self::layout) has to have run for this frame, which it
    /// has: nothing can be found that was never drawn.
    pub(crate) fn offset_of(&self, item: usize) -> usize {
        self.offsets.get(item).copied().unwrap_or_else(|| self.total.saturating_sub(1))
    }

    /// Render what changed and return the height of the whole transcript in lines.
    pub fn layout(&mut self, ctx: &RenderContext<'_>) -> usize {
        let key = CacheKey { width: ctx.width, theme: ctx.theme.name.clone(), show_thinking: ctx.show_thinking, expanded: ctx.expanded };
        if key != self.key {
            self.cache.iter_mut().for_each(|slot| *slot = None);
            self.key = key;
        }
        self.offsets.clear();
        let mut line = 0;
        for index in 0..self.items.len() {
            if index > 0 && self.items[index - 1].gap_after(&self.items[index]) {
                line += 1;
            }
            self.offsets.push(line);
            let lines = self.cache[index].get_or_insert_with(|| self.items[index].render(ctx));
            line += lines.len();
        }
        self.total = line;
        line
    }

    /// The lines from `start`, at most `count` of them. Call [`layout`](Self::layout) first.
    pub fn window(&self, start: usize, count: usize) -> Vec<Line<'static>> {
        let end = (start + count).min(self.total);
        let mut lines = Vec::with_capacity(count);
        let first = self.offsets.partition_point(|offset| *offset <= start).saturating_sub(1);
        let mut line = start;
        for index in first..self.items.len() {
            if line >= end {
                break;
            }
            let item_start = self.offsets[index];
            // The empty line between two items.
            while line < item_start && line < end {
                lines.push(Line::default());
                line += 1;
            }
            let Some(rendered) = &self.cache[index] else { continue };
            let skip = line.saturating_sub(item_start);
            for rendered_line in rendered.iter().skip(skip) {
                if line >= end {
                    break;
                }
                lines.push(rendered_line.clone());
                line += 1;
            }
        }
        lines
    }

    /// The text of the transcript as rendered, for tests.
    pub fn text(&mut self, ctx: &RenderContext<'_>) -> Vec<String> {
        let total = self.layout(ctx);
        self.window(0, total).iter().map(crate::wrap::plain).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tau_agent::AgentToolResult;
    use tau_ai::{ContentBlock, TextContent, ThinkingContent, ToolCall};

    fn ctx(theme: &Theme, width: usize) -> RenderContext<'_> {
        RenderContext { width, theme, show_thinking: false, expanded: false, renderers: &NO_RENDERERS }
    }

    fn response(text: &str, calls: &[(&str, &str, serde_json::Value)]) -> AssistantMessage {
        let mut message = AssistantMessage::from_text("");
        message.content = vec![AssistantContent::Thinking(ThinkingContent::new("first\nsecond")), AssistantContent::Text(TextContent::new(text))];
        for (id, name, arguments) in calls {
            message.content.push(AssistantContent::ToolCall(ToolCall::new(*id, *name, arguments.as_object().cloned().unwrap())));
        }
        message
    }

    fn end(message: AgentMessage) -> SessionEvent {
        SessionEvent::Agent(AgentEvent::MessageEnd { message: Arc::new(message) })
    }

    /// What the transcript holds, with the tool calls' ids and whether each is under a headline.
    fn calls(transcript: &Transcript) -> Vec<(String, bool)> {
        transcript
            .items()
            .iter()
            .filter_map(|item| match item {
                Item::Tool { id, grouped, .. } => Some((id.clone(), *grouped)),
                _ => None,
            })
            .collect()
    }

    fn groups(transcript: &Transcript) -> Vec<(usize, String)> {
        transcript
            .items()
            .iter()
            .filter_map(|item| match item {
                Item::ToolGroup { count, summary } => Some((*count, summary.clone())),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_calls_of_one_answer_are_grouped_under_one_headline() {
        let theme = Theme::ansi();
        let mut transcript = Transcript::new(Path::new("/work"));
        let answer = response(
            "reading three",
            &[
                ("c1", "read", serde_json::json!({"path": "/work/a.rs"})),
                ("c2", "read", serde_json::json!({"path": "/work/b.rs"})),
                ("c3", "bash", serde_json::json!({"command": "ls"})),
            ],
        );
        transcript.apply(&end(AgentMessage::Assistant(answer)), &Renderers::default());

        assert_eq!(groups(&transcript), vec![(3, "read ×2, bash".to_owned())], "one headline for one answer's calls, repeats counted");
        assert_eq!(calls(&transcript), vec![("c1".into(), true), ("c2".into(), true), ("c3".into(), true)], "every call is under it");
        // The headline is one line, and the rows that follow it belong to it: no blank between.
        let text = transcript.text(&ctx(&theme, 60));
        assert_eq!(text[4..6], ["┌ 3 tool calls · read ×2, bash", "└ ○ read a.rs"], "{text:?}");
    }

    #[test]
    fn one_call_alone_gets_no_headline() {
        let mut transcript = Transcript::new(Path::new("/work"));
        let answer = response("one look", &[("c1", "read", serde_json::json!({"path": "/work/a.rs"}))]);
        transcript.apply(&end(AgentMessage::Assistant(answer)), &Renderers::default());
        assert!(groups(&transcript).is_empty(), "a heading over a single row says nothing the row does not");
        assert_eq!(calls(&transcript), vec![("c1".into(), false)], "and the row keeps its own left margin");
    }

    #[test]
    fn text_between_two_calls_makes_two_groups_of_one_and_neither_is_headed() {
        // A model that says something between two calls is doing two things, not one. Only
        // consecutive calls are one group, so neither of these gets a headline.
        let mut transcript = Transcript::new(Path::new("/work"));
        let mut answer = AssistantMessage::from_text("");
        answer.content = vec![
            AssistantContent::ToolCall(ToolCall::new("c1", "read", serde_json::json!({"path": "/work/a.rs"}).as_object().unwrap().clone())),
            AssistantContent::Text(TextContent::new("that showed X, so")),
            AssistantContent::ToolCall(ToolCall::new("c2", "read", serde_json::json!({"path": "/work/b.rs"}).as_object().unwrap().clone())),
        ];
        transcript.apply(&end(AgentMessage::Assistant(answer)), &Renderers::default());
        assert!(groups(&transcript).is_empty(), "two calls with prose between them are two things happening");
        assert_eq!(calls(&transcript), vec![("c1".into(), false), ("c2".into(), false)]);
    }

    #[test]
    fn the_headline_counts_the_calls_that_have_arrived_so_far() {
        // While an answer streams, its calls arrive one at a time, and the streaming region is
        // replaced wholesale by each snapshot. So the headline is whatever the answer holds *at that
        // moment*: a line that said "2 calls" and then grew a third would be a claim about what the
        // model was going to do, and it would be wrong.
        let theme = Theme::ansi();
        let mut transcript = Transcript::new(Path::new("/work"));
        let one = response("working", &[("c1", "read", serde_json::json!({"path": "/work/a.rs"}))]);
        let start = SessionEvent::Agent(AgentEvent::MessageStart { message: Arc::new(AgentMessage::Assistant(one.clone())) });
        transcript.apply(&start, &Renderers::default());
        assert!(groups(&transcript).is_empty(), "one call so far is not a group");

        let update = |message: &Arc<AssistantMessage>| {
            let delta = tau_ai::AssistantMessageEvent::TextDelta { content_index: 1, delta: String::new(), partial: Arc::clone(message) };
            SessionEvent::Agent(AgentEvent::MessageUpdate { message: Arc::clone(message), assistant_message_event: delta })
        };
        let two =
            Arc::new(response("working", &[("c1", "read", serde_json::json!({"path": "/work/a.rs"})), ("c2", "bash", serde_json::json!({"command": "ls"}))]));
        transcript.apply(&update(&two), &Renderers::default());
        assert_eq!(groups(&transcript), vec![(2, "read, bash".to_owned())], "the second call makes it a group");
        assert_eq!(calls(&transcript), vec![("c1".into(), true), ("c2".into(), true)], "the first row moved under the headline, and is still one row");

        // A result finds its own call through the headline.
        transcript.apply(
            &SessionEvent::Agent(AgentEvent::ToolExecutionEnd {
                tool_call_id: "c1".into(),
                tool_name: "read".into(),
                result: AgentToolResult::text("done"),
                is_error: false,
            }),
            &Renderers::default(),
        );
        assert!(matches!(
            transcript.items().iter().find(|i| matches!(i, Item::Tool { id, .. } if id == "c1")),
            Some(Item::Tool { state: ToolState::Done, .. })
        ));
        let text = transcript.text(&ctx(&theme, 60));
        assert!(text.iter().any(|line| line.starts_with("└ ✓")), "the finished call keeps its own mark: {text:?}");
    }

    #[test]
    fn an_answer_a_tool_submits_is_not_folded_like_a_tool_row() {
        // Eight lines of answer: an ordinary tool result would show six and say "Ctrl+O shows all".
        let answer = (1..=8).map(|line| format!("Answer line {line}.")).collect::<Vec<_>>().join("\n");
        let theme = Theme::ansi();
        let mut transcript = Transcript::new(Path::new("/work"));
        transcript.apply(&end(AgentMessage::user("summarise this")), &Renderers::default());
        transcript.apply(
            &SessionEvent::Agent(AgentEvent::ToolExecutionStart { tool_call_id: "s1".into(), tool_name: "structured_output".into(), args: Default::default() }),
            &Renderers::default(),
        );
        transcript.apply(
            &SessionEvent::Agent(AgentEvent::ToolExecutionEnd {
                tool_call_id: "s1".into(),
                tool_name: "structured_output".into(),
                result: AgentToolResult::text(answer.clone()).with_details(serde_json::json!({"headline": "Answer"})).terminating(),
                is_error: false,
            }),
            &Renderers::default(),
        );

        let shown = transcript.text(&ctx(&theme, 60));
        assert!(shown.iter().any(|line| line.contains("Answer line 8.")), "the whole answer has to be on screen: {shown:?}");
        assert!(!shown.iter().any(|line| line.contains("Ctrl+O shows all")), "a submitted answer is not a foldable tool row: {shown:?}");
        assert!(matches!(transcript.items().iter().find(|item| matches!(item, Item::Tool { id, .. } if id == "s1")), Some(Item::Tool { submitted: true, .. })));

        // The same result without the flag is still an ordinary tool row, still folded: this is about
        // what the tool said it was, not about long output in general.
        let mut ordinary = Transcript::new(Path::new("/work"));
        ordinary.apply(&end(AgentMessage::user("go")), &Renderers::default());
        ordinary.finish_tool("c9", "bash", answer, serde_json::Value::Null, false, false);
        let lines = ordinary.text(&ctx(&theme, 60));
        assert!(lines.iter().any(|line| line.contains("Ctrl+O shows all")), "the fold still works where it belongs: {lines:?}");
        assert!(!lines.iter().any(|line| line.contains("Answer line 8.")), "six lines, not eight: {lines:?}");
    }

    #[test]
    fn a_renderer_sees_the_payload_and_knows_an_answer_when_it_draws_one() {
        // What `details` and `submitted` are for: the thing that draws a result is given the
        // structured payload and told whether this result *is* the answer, instead of only its
        // flattened text. Built here rather than through a session so tau-tui does not need the
        // `testing` feature for one assertion.
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let recorder = seen.clone();
        let renderers = Renderers {
            message: Box::new(|_| None),
            tool_call: Box::new(|_, _, _, _| None),
            tool_result: Box::new(move |name, _text, details, submitted, _is_error, _expanded| {
                let items = details.get("actionItems").and_then(serde_json::Value::as_array).map(Vec::len).unwrap_or_default();
                recorder.lock().unwrap().push(format!("{name}/{submitted}/{items}"));
                Some(format!("{} ▸ {items} next steps", details.get("headline").and_then(serde_json::Value::as_str).unwrap_or("?")))
            }),
        };
        let theme = Theme::ansi();
        let mut transcript = Transcript::new(Path::new("/work"));
        transcript.apply(
            &SessionEvent::Agent(AgentEvent::ToolExecutionEnd {
                tool_call_id: "s1".into(),
                tool_name: "structured_output".into(),
                result: AgentToolResult::text("Headline here\n\nThe summary.")
                    .with_details(serde_json::json!({"headline": "Headline here", "actionItems": ["a", "b"]}))
                    .terminating(),
                is_error: false,
            }),
            &renderers,
        );
        // A hand-built context uses the no-op renderers, so this one asks the real ones.
        let view = RenderContext { width: 60, theme: &theme, show_thinking: false, expanded: false, renderers: &renderers };
        let shown = transcript.text(&view);
        assert_eq!(*seen.lock().unwrap(), ["structured_output/true/2"], "the renderer was told what this result is");
        assert!(shown.iter().any(|line| line.contains("Headline here ▸ 2 next steps")), "the renderer's own shape was not drawn: {shown:?}");
        assert!(!shown.iter().any(|line| line.contains("The summary.")), "and it replaced the flattened text: {shown:?}");
    }

    #[test]
    fn a_run_appears_as_it_happens() {
        let theme = Theme::ansi();
        let mut transcript = Transcript::new(Path::new("/work"));
        transcript.apply(&end(AgentMessage::user("list the files")), &Renderers::default());

        // The response streams: each update replaces what is shown of it.
        let first = Arc::new(response("Look", &[]));
        let start = SessionEvent::Agent(AgentEvent::MessageStart { message: Arc::new(AgentMessage::Assistant((*first).clone())) });
        transcript.apply(&start, &Renderers::default());
        let update = |message: &Arc<AssistantMessage>| {
            let delta = tau_ai::AssistantMessageEvent::TextDelta { content_index: 1, delta: String::new(), partial: Arc::clone(message) };
            SessionEvent::Agent(AgentEvent::MessageUpdate { message: Arc::clone(message), assistant_message_event: delta })
        };
        transcript.apply(&update(&first), &Renderers::default());
        transcript.apply(&update(&Arc::new(response("Looking **now**.", &[]))), &Renderers::default());
        assert_eq!(transcript.text(&ctx(&theme, 60)), ["› list the files", "", "∴ thinking (2 lines hidden, Ctrl+T shows them)", "", "Looking now."]);

        let done =
            response("Looking **now**.", &[("c1", "bash", serde_json::json!({"command": "ls"})), ("c2", "read", serde_json::json!({"path": "/work/a.rs"}))]);
        transcript.apply(&end(AgentMessage::Assistant(done)), &Renderers::default());
        let event = |event: AgentEvent| SessionEvent::Agent(event);
        transcript.apply(
            &event(AgentEvent::ToolExecutionStart { tool_call_id: "c1".into(), tool_name: "bash".into(), args: Default::default() }),
            &Renderers::default(),
        );
        // By id, not by index: the two calls of this answer now sit under a headline.
        let call = |id: &str| transcript.items().iter().find(|item| matches!(item, Item::Tool { id: found, .. } if found == id));
        assert!(matches!(call("c1"), Some(Item::Tool { state: ToolState::Running, .. })), "the running call is marked as it starts");
        let output = (1..=9).map(|line| format!("file{line}")).collect::<Vec<_>>().join("\n");
        transcript.apply(
            &event(AgentEvent::ToolExecutionEnd {
                tool_call_id: "c1".into(),
                tool_name: "bash".into(),
                result: AgentToolResult::text(output),
                is_error: false,
            }),
            &Renderers::default(),
        );
        // The saved result message arrives after the live one and changes nothing.
        transcript
            .apply(&end(AgentMessage::ToolResult(ToolResultMessage::new("c1", "bash", vec![ContentBlock::text("ignored")], false))), &Renderers::default());
        transcript
            .apply(&end(AgentMessage::ToolResult(ToolResultMessage::new("c2", "read", vec![ContentBlock::text("no such file")], true))), &Renderers::default());

        let text = transcript.text(&ctx(&theme, 60));
        assert_eq!(
            text[4..],
            [
                "Looking now.",
                "",
                // The two calls of this one answer are said to be a group once, above them.
                "┌ 2 tool calls · bash, read",
                "└ ✓ $ ls",
                "  │ file1",
                "  │ file2",
                "  │ file3",
                "  │ file4",
                "  │ file5",
                "  │ file6",
                "  │ … 3 more lines (Ctrl+O shows all)",
                "└ ✗ read a.rs",
                "  │ no such file",
            ]
        );
        let expanded = RenderContext { expanded: true, show_thinking: true, ..ctx(&theme, 60) };
        let text = transcript.text(&expanded);
        assert!(text.contains(&"  │ file9".to_owned()));
        assert_eq!(text[2..4], ["∴ first", "  second"]);
    }

    #[test]
    fn history_loads_the_same_way_events_arrive() {
        let theme = Theme::ansi();
        let mut failed = AssistantMessage::failure("m", StopReason::Error, "rate limited");
        failed.content.clear();
        let messages: Vec<Arc<AgentMessage>> = vec![
            Arc::new(AgentMessage::user("hi")),
            Arc::new(AgentMessage::Assistant(response("Running it.", &[("c1", "bash", serde_json::json!({"command": "true"}))]))),
            Arc::new(AgentMessage::ToolResult(ToolResultMessage::new("c1", "bash", vec![ContentBlock::text("(no output)")], false))),
            Arc::new(AgentMessage::BashExecution(tau_agent::BashExecutionMessage {
                command: "git status".into(),
                output: "clean".into(),
                exit_code: Some(1),
                cancelled: false,
                truncated: false,
                full_output_path: None,
                timestamp: 0,
                exclude_from_context: true,
            })),
            Arc::new(AgentMessage::Assistant(failed)),
            Arc::new(AgentMessage::Assistant(AssistantMessage::failure("m", StopReason::Aborted, "Operation aborted"))),
        ];
        let mut transcript = Transcript::new(Path::new("/work"));
        transcript.load(&messages, &Renderers::default());
        let text = transcript.text(&ctx(&theme, 60));
        assert_eq!(
            text,
            [
                "› hi",
                "",
                "∴ thinking (2 lines hidden, Ctrl+T shows them)",
                "",
                "Running it.",
                "",
                "✓ $ true",
                "  │ (no output)",
                "",
                "$ git status",
                "  │ clean",
                "  (exit code 1, not shown to the model)",
                "",
                "✗ rate limited",
                "",
                "■ Stopped",
            ]
        );
        // Loading again replaces, it does not append.
        transcript.load(&messages[..1], &Renderers::default());
        assert_eq!(transcript.items().len(), 1);
    }

    #[test]
    fn a_window_is_any_slice_of_the_rendered_lines() {
        let theme = Theme::ansi();
        let mut transcript = Transcript::new(Path::new("/"));
        for index in 0..5 {
            transcript.apply(&end(AgentMessage::user(format!("message {index}"))), &Renderers::default());
        }
        let context = ctx(&theme, 40);
        let total = transcript.layout(&context);
        assert_eq!(total, 9);
        let all: Vec<String> = transcript.window(0, total).iter().map(crate::wrap::plain).collect();
        for start in 0..total {
            for count in 0..=total {
                let window: Vec<String> = transcript.window(start, count).iter().map(crate::wrap::plain).collect();
                let end = (start + count).min(total);
                assert_eq!(window, all[start..end], "start {start} count {count}");
            }
        }
        // A narrower screen is laid out again.
        assert!(transcript.layout(&ctx(&theme, 6)) > total);
    }

    #[test]
    fn notices_compactions_and_retries_are_part_of_the_picture() {
        let theme = Theme::ansi();
        let mut transcript = Transcript::new(Path::new("/"));
        transcript.apply(&SessionEvent::CompactionStart { reason: CompactionReason::Threshold }, &Renderers::default());
        let result = tau_coding::events::CompactionResult {
            summary: "## Goal\nship it".into(),
            first_kept_entry_id: None,
            tokens_before: 91_000,
            estimated_tokens_after: 12_300,
            replaced_entry_count: 40,
        };
        transcript.apply(
            &SessionEvent::CompactionEnd { reason: CompactionReason::Threshold, result: Some(result), aborted: false, will_retry: false, error_message: None },
            &Renderers::default(),
        );
        transcript.apply(&SessionEvent::Notice { level: NoticeLevel::Warning, message: "careful".into(), source: Some("guard".into()) }, &Renderers::default());
        // A retry as the provider layer words it.
        let tau_ai::AssistantMessageEvent::Retry { attempt, max_attempts, delay_ms, message } =
            tau_ai::RetryPolicy::default().event(0, std::time::Duration::from_millis(1500), "HTTP 529")
        else {
            panic!("not a retry")
        };
        transcript.apply(&SessionEvent::Agent(AgentEvent::ProviderRetry { attempt, max_attempts, delay_ms, message }), &Renderers::default());
        let text = transcript.text(&RenderContext { expanded: true, ..ctx(&theme, 70) });
        assert_eq!(
            text,
            [
                "· The context is nearly full: compacting the conversation…",
                "",
                "≡ Compacted 40 entries: about 91.0k tokens before, 12.3k after",
                "  Goal",
                "",
                "  ship it",
                "",
                "· guard: careful",
                "",
                "· Retrying provider request 2/3 after HTTP 529 in 1.5s.",
            ]
        );
    }

    #[test]
    fn an_excerpt_is_the_line_that_said_it_and_not_the_start_of_the_item() {
        // A tool output of two hundred lines reported as "the first ninety characters" is a row
        // about something else, and the person would have to open it to find out.
        let text = (0..200).map(|index| format!("filler line {index}")).collect::<Vec<_>>().join("\n")
            + "\nthe vault schedule is rotated on the first of each month\nand more after it";
        assert_eq!(excerpt_with(&text, "rotated"), "the vault schedule is rotated on the first of each month");
        // A long line that holds the words is cut around them, with the cut marked at both ends so
        // nobody reads it as the whole line.
        let long = format!("{} needle {}", "wall ".repeat(80), "and the rest of a very long line of output indeed".repeat(3));
        let cut = excerpt_with(&long, "needle");
        assert!(cut.contains("needle"), "{cut}");
        assert!(cut.starts_with('…') && cut.ends_with('…'), "the cut is shown: {cut}");
        // The first line stands in for text that has no line holding the word: a phrase matched
        // across lines has nowhere to point.
        assert_eq!(excerpt_with("one\ntwo", "one two"), "one two");
        assert_eq!(excerpt_with("  spaced   out  ", "spaced"), "spaced out");
    }
}
