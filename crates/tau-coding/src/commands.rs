//! Slash commands: their names and help, and what running one asks of a frontend.
//!
//! The session runs the commands itself (see `CodingSession::run_command`). A frontend only
//! gets involved for the things that need a screen: pickers, themes, the clipboard, logins.

use std::path::PathBuf;
use std::str::FromStr;

use crate::paths::expand_user;
use crate::session::CodingSession;

/// A built-in slash command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandSpec {
    /// Without the leading slash.
    pub name: &'static str,
    pub usage: &'static str,
    pub description: &'static str,
    pub aliases: &'static [&'static str],
    /// Extra words a completion menu matches.
    pub search_terms: &'static [&'static str],
}

const fn spec(name: &'static str, usage: &'static str, description: &'static str) -> CommandSpec {
    CommandSpec { name, usage, description, aliases: &[], search_terms: &[] }
}

const fn spec_with(
    name: &'static str,
    usage: &'static str,
    description: &'static str,
    aliases: &'static [&'static str],
    search_terms: &'static [&'static str],
) -> CommandSpec {
    CommandSpec { name, usage, description, aliases, search_terms }
}

/// Every built-in command, in the order `/help` lists them.
pub const BUILTIN_COMMANDS: &[CommandSpec] = &[
    spec_with("help", "/help", "List the commands.", &["?"], &["commands"]),
    spec_with("new", "/new", "Start a new session.", &[], &["clear", "reset"]),
    spec_with("resume", "/resume [id or name]", "Resume a previous session.", &[], &["history", "previous", "sessions"]),
    spec_with("tree", "/tree", "Go back to an earlier point of this session.", &[], &["branch", "history", "fork"]),
    spec_with(
        "retry",
        "/retry [what to do differently]",
        "Ask the last thing again, from just before it. The answer you rejected stays in the tree.",
        &[],
        &["again", "regenerate", "redo"],
    ),
    spec_with(
        "later",
        "/later [prompt|run [n]|clear]",
        "Hand a prompt in now and run it when the session is quiet; without text, list what waits.",
        &["queue"],
        &["follow-up", "backlog", "todo"],
    ),
    spec_with("fork", "/fork", "Copy this conversation into a new session and continue there.", &[], &["copy", "duplicate"]),
    spec_with("label", "/label [text]", "Bookmark this point of the conversation; without text, remove the bookmark.", &[], &["bookmark", "mark"]),
    spec_with("name", "/name <new name>", "Rename the current session.", &[], &["rename", "title"]),
    spec("compact", "/compact [instructions]", "Summarize older context to free room."),
    spec("export", "/export [--format html|jsonl|md] [--include-jsonl] [--include-system] [destination]", "Export the current session."),
    spec_with("session", "/session", "Show session info and statistics.", &["status"], &["info", "stats", "usage", "cost"]),
    spec_with("system", "/system", "Show the active system prompt and where each part comes from.", &[], &["prompt", "instructions"]),
    spec_with("context", "/context [browse]", "Show the project instruction files in use.", &[], &["agents.md"]),
    spec_with("resources", "/resources", "Show loaded skills, prompt templates and diagnostics.", &[], &["diagnostics"]),
    spec_with(
        "harness",
        "/harness [DIR | diff DIR]",
        "Show the mounted harness, or one you name: every component, what it costs, what is wrong with it.",
        &[],
        &["components", "guardrails", "plugins", "skills", "subagents", "scripts", "validate"],
    ),
    spec("reload", "/reload", "Reload skills, prompt templates, instructions and extensions."),
    spec("model", "/model [provider/model]", "Choose the active model."),
    spec("local", "/local [action]", "Discover, choose, or manage models on a local llama.cpp server."),
    spec_with("favorites", "/favorites", "Choose the models that Ctrl+P cycles through.", &["scoped-models"], &["scope", "quick", "cycle"]),
    spec_with("thinking", "/thinking [level]", "Show or set the thinking level.", &["think"], &["reasoning", "effort"]),
    spec_with("tools", "/tools", "Browse the tools available to the agent.", &[], &["capabilities"]),
    spec_with("skills", "/skills", "Browse and insert a skill.", &[], &["picker"]),
    spec("skill", "/skill:<name> [request]", "Expand a skill into your prompt."),
    spec_with("prompts", "/prompts", "Choose a prompt template.", &[], &["templates"]),
    spec_with("theme", "/theme [name]", "Show or set the theme.", &[], &["light", "dark", "contrast", "colors"]),
    spec_with("sidebar", "/sidebar", "Show or hide the sidebar.", &[], &["toggle", "panel"]),
    spec_with("hotkeys", "/hotkeys", "Show keyboard shortcuts.", &[], &["keys", "shortcuts", "bindings"]),
    spec_with("find", "/find <words>", "Search this conversation, and go to the thing that said it.", &[], &["search", "transcript", "jump", "scroll back"]),
    spec("copy", "/copy [n]", "Copy an answer to the clipboard: the last one, or the nth counting back."),
    spec_with(
        "edit",
        "/edit <template> [arguments]",
        "Expand a prompt template and put it in the input to edit, instead of sending it.",
        &[],
        &["compose", "draft"],
    ),
    spec_with("trust", "/trust [yes|no|forget]", "Show or change whether this project's own files are loaded.", &[], &["project"]),
    spec("login", "/login [provider]", "Connect a provider with a login or an API key."),
    spec("logout", "/logout [provider]", "Remove the saved credentials of a provider."),
    spec_with("quit", "/quit", "Exit Tau.", &["exit"], &[]),
];

fn normalize_name(name: &str) -> String {
    name.trim().trim_start_matches('/').to_lowercase()
}

impl CommandSpec {
    /// Whether `/help` advertises anything to put after this command — a `[placeholder]` or a
    /// `<required>` word. Every command that reads its arguments says so in its usage, which is what
    /// lets the session refuse a word a command has no way to use (see
    /// [`CodingSession::run_command`](crate::CodingSession::run_command)) rather than drop it.
    pub fn takes_arguments(&self) -> bool {
        self.usage.contains(['[', '<'])
    }
}

/// The built-in command with this name or alias.
pub fn find_builtin(name: &str) -> Option<&'static CommandSpec> {
    let name = normalize_name(name);
    BUILTIN_COMMANDS.iter().find(|command| command.name == name || command.aliases.contains(&name.as_str()))
}

/// Every name and alias a built-in command answers to. Prompt templates cannot use these.
pub fn reserved_command_names() -> Vec<&'static str> {
    BUILTIN_COMMANDS.iter().flat_map(|command| std::iter::once(command.name).chain(command.aliases.iter().copied())).collect()
}

/// A slash command split into its name and the rest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCommand {
    /// Lowercase, without the slash.
    pub name: String,
    pub args: String,
}

/// Split `/name args`. `None` for text that is not a slash command.
pub fn parse_command(text: &str) -> Option<ParsedCommand> {
    let rest = text.trim().strip_prefix('/')?;
    let (name, args) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    let name = normalize_name(name);
    (!name.is_empty()).then(|| ParsedCommand { name, args: args.trim().to_owned() })
}

/// A shell command typed into the prompt: `!command` or `!!command`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalCommand {
    pub command: String,
    /// `!` shows the output to the model on its next turn; `!!` keeps it out of the context.
    pub add_to_context: bool,
}

pub fn parse_terminal_command(text: &str) -> Option<TerminalCommand> {
    let text = text.trim();
    let (rest, add_to_context) = match text.strip_prefix("!!") {
        Some(rest) => (rest, false),
        None => (text.strip_prefix('!')?, true),
    };
    let command = rest.trim();
    (!command.is_empty()).then(|| TerminalCommand { command: command.to_owned(), add_to_context })
}

/// The formats a session can be exported in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExportFormat {
    #[default]
    Html,
    Jsonl,
    Markdown,
}

impl ExportFormat {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Html => "html",
            Self::Jsonl => "jsonl",
            Self::Markdown => "md",
        }
    }
}

impl FromStr for ExportFormat {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, String> {
        match value.trim().to_lowercase().as_str() {
            "html" => Ok(Self::Html),
            "jsonl" | "json" => Ok(Self::Jsonl),
            "md" | "markdown" => Ok(Self::Markdown),
            other => Err(format!("Unknown export format: {other}. Use html, jsonl or md.")),
        }
    }
}

const EXPORT_USAGE: &str = "Usage: /export [--format html|jsonl|md] [--include-jsonl] [--include-system] [destination]";

/// Attachments that must be explicitly requested for HTML exports.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HtmlExportOptions {
    pub include_jsonl: bool,
    pub include_system: bool,
}

impl HtmlExportOptions {
    pub(crate) fn check_format(self, format: ExportFormat) -> Result<(), String> {
        if format != ExportFormat::Html && (self.include_jsonl || self.include_system) {
            return Err("--include-jsonl and --include-system are only for HTML exports.".to_owned());
        }
        Ok(())
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ExportRequest {
    pub format: Option<ExportFormat>,
    pub destination: Option<PathBuf>,
    pub html: HtmlExportOptions,
}

/// Parse the arguments of `/export`. A destination's extension chooses the format when no
/// format is given.
pub fn parse_export_args(args: &str) -> Result<ExportRequest, String> {
    let mut request = ExportRequest::default();
    let ExportRequest { format, destination, html } = &mut request;
    let mut parts = args.split_whitespace();
    while let Some(part) = parts.next() {
        if part == "--format" {
            *format = Some(parts.next().ok_or(EXPORT_USAGE)?.parse()?);
        } else if let Some(value) = part.strip_prefix("--format=") {
            *format = Some(value.parse()?);
        } else if part == "--include-jsonl" {
            html.include_jsonl = true;
        } else if part == "--include-system" {
            html.include_system = true;
        } else if part.starts_with('-') {
            return Err(format!("Unknown export option: {part}"));
        } else if destination.is_none() {
            *destination = Some(expand_user(part));
        } else {
            return Err(EXPORT_USAGE.to_owned());
        }
    }
    if format.is_none() {
        *format = destination.as_ref().and_then(|path| path.extension()).and_then(|extension| extension.to_str()?.parse().ok());
    }
    html.check_format(format.unwrap_or_default())?;
    Ok(request)
}

/// A list a frontend lets the user choose from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Picker {
    Sessions,
    Tree,
    Models,
    Local,
    Favorites,
    Skills,
    Prompts,
    Tools,
    Instructions,
    Themes,
    Login,
    Logout,
}

/// Something only a frontend can do.
#[derive(Debug, Clone)]
pub enum FrontendAction {
    Quit,
    Open(Picker),
    /// Run the login flow of a provider. `method` is `oauth` or `api_key` when the user said.
    Login {
        provider: String,
        method: Option<String>,
    },
    Local(crate::local::LocalCommand),
    SetTheme(String),
    ToggleSidebar,
    ShowHotkeys,
    /// Put this text on the clipboard. `said` travels with it because only the command knows which
    /// answer this is: a frontend that guessed would say "the last answer" over one from three back.
    Copy {
        text: String,
        said: String,
    },
    /// Search what this frontend has already drawn, and go to the thing that said it. The words are
    /// handed over rather than a list of matches, because only the frontend has the transcript: the
    /// session knows the messages, and the interface knows the lines they were drawn into.
    Find(String),
    /// The conversation moved somewhere the frontend did not ask it to, so rebuild what is on screen
    /// from the session. `/retry` answers this way: it goes back before the last question, and the
    /// transcript -- built from events as they arrived -- has already drawn the branch that was
    /// left and cannot un-draw it on its own. The text, when there is one, is what to say about the
    /// move afterwards: a screen that changes underneath someone needs a reason with it.
    Resync(Option<String>),
    /// Put this text in the thing being typed, and leave it there: the person sends it, after
    /// changing it if they want. This is what a prompt template marked `edit: true` does with its
    /// expansion, and what `/edit` does with any template's.
    Compose(String),
    /// The command opened another session: use it from now on. The old one is closed.
    SwitchSession(CodingSession),
}

/// What running a line of input as a command came to.
#[derive(Debug, Clone)]
pub enum CommandOutcome {
    /// The text is not a command: send it to the agent.
    NotACommand,
    /// The command ran. Show the text, if there is any.
    Done(Option<String>),
    /// The frontend has to finish the job.
    Frontend(FrontendAction),
}

impl CommandOutcome {
    pub fn message(text: impl Into<String>) -> Self {
        Self::Done(Some(text.into()))
    }
}

/// The text of `/help`.
pub fn help_text(extension_commands: &[(String, String)]) -> String {
    let mut lines = vec!["Commands:".to_owned()];
    let width = BUILTIN_COMMANDS.iter().map(|command| command.usage.len()).chain(extension_commands.iter().map(|(usage, _)| usage.len())).max();
    let width = width.unwrap_or(0);
    lines.extend(BUILTIN_COMMANDS.iter().map(|command| format!("  {:width$}  {}", command.usage, command.description)));
    if !extension_commands.is_empty() {
        lines.push(String::new());
        lines.push("From extensions:".to_owned());
        lines.extend(extension_commands.iter().map(|(usage, description)| format!("  {usage:width$}  {description}")));
    }
    lines.push(String::new());
    lines.push("Also: !command runs a shell command and shows the output to the model; !!command keeps it private.".to_owned());
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_are_found_by_name_or_alias_and_names_are_unique() {
        assert_eq!(find_builtin("/EXIT").map(|command| command.name), Some("quit"));
        assert_eq!(find_builtin("think").map(|command| command.name), Some("thinking"));
        assert_eq!(find_builtin("scoped-models").map(|command| command.name), Some("favorites"));
        assert!(find_builtin("nope").is_none());
        let mut names = reserved_command_names();
        let total = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), total, "a name or alias is used twice");
    }

    #[test]
    fn input_is_split_into_command_and_arguments() {
        assert_eq!(parse_command("  /Model  openai/gpt-5 "), Some(ParsedCommand { name: "model".into(), args: "openai/gpt-5".into() }));
        assert_eq!(parse_command("/skill:review the diff").map(|command| command.name), Some("skill:review".into()));
        assert_eq!(parse_command("not a command"), None);
        assert_eq!(parse_command("/"), None);
        assert_eq!(parse_terminal_command("! git status"), Some(TerminalCommand { command: "git status".into(), add_to_context: true }));
        assert_eq!(parse_terminal_command("!!ls"), Some(TerminalCommand { command: "ls".into(), add_to_context: false }));
        assert_eq!(parse_terminal_command("!"), None);
        assert_eq!(parse_terminal_command("hello!"), None);
    }

    #[test]
    fn export_arguments_choose_a_format_and_a_destination() {
        assert_eq!(parse_export_args("").unwrap(), ExportRequest::default());
        let jsonl = parse_export_args("--format jsonl out.txt").unwrap();
        assert_eq!((jsonl.format, jsonl.destination), (Some(ExportFormat::Jsonl), Some(PathBuf::from("out.txt"))));
        let markdown = parse_export_args("notes.md").unwrap();
        assert_eq!((markdown.format, markdown.destination), (Some(ExportFormat::Markdown), Some(PathBuf::from("notes.md"))));
        let html = parse_export_args("--format=html --include-jsonl --include-system").unwrap();
        assert_eq!(html.format, Some(ExportFormat::Html));
        assert!(html.html.include_jsonl && html.html.include_system);
        assert!(parse_export_args("--include-system out.md").is_err());
        assert!(parse_export_args("--format").is_err());
        assert!(parse_export_args("--format pdf").is_err());
        assert!(parse_export_args("--verbose").is_err());
        assert!(parse_export_args("a b").is_err());
    }

    #[test]
    fn help_lists_every_command_once() {
        let help = help_text(&[("/deploy".into(), "Ship it.".into())]);
        for command in BUILTIN_COMMANDS {
            assert_eq!(help.matches(&format!("  {} ", command.usage)).count(), 1, "{}", command.name);
        }
        assert!(help.contains("From extensions:\n  /deploy"));
    }
}
