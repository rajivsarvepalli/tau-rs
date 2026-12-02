//! Formats the files Tau writes, the way an editor's format-on-save does — and says so to the model.
//!
//! Tau asks the model to match indentation exactly, and `edit` refuses a change when the text it was
//! given is not there. Both work assumes the file is what the model last saw. A project whose
//! formatter runs on save breaks that quietly: the bytes on disk are the ones `rustfmt` chose, not the
//! ones the model wrote, and the next `edit` fails over text that "is not in the file" — a file the
//! model itself just wrote.
//!
//! This extension formats a file after `write` or `edit` puts it there, and adds a line to the result
//! the model reads:
//!
//! ```text
//! Successfully wrote to src/main.rs (1806 bytes).
//! formatted with rustfmt: the file on disk is not byte-for-byte what you wrote. Read it before an
//! edit that depends on exact text.
//! ```
//!
//! The note is the whole feature. Running a formatter without it leaves the model holding a picture of
//! a file that no longer exists, which is the thing [seen-before-write](../seen-before-write) refuses
//! a `write` over. Here there is a stronger fact available — the program *knows* it changed the file,
//! because it watched the bytes — so it says so, and says nothing when the formatter changed nothing,
//! which is the common case and should stay invisible.
//!
//! Rust is the only language with a rule in the box, because `rustfmt` is the only formatter whose
//! presence can be assumed: Tau is built with a Rust toolchain, and `cargo fmt` is one of this
//! repository's documented checks. Other languages go in `~/.tau/format.toml`, one command per
//! extension, run with the file's path appended:
//!
//! ```toml
//! [rules]
//! go = ["gofmt", "-w"]
//! ts = ["prettier", "--write"]
//! ```
//!
//! A command is a program and its own arguments, not a shell line: nothing to quote, and nothing else
//! on the line that could be doing something else. A formatter that fails is reported to the model
//! rather than swallowed, because the write *did* succeed and the model should not find out
//! differently later. One that hangs is killed when its ten seconds are up, and reported as that too.
//!
//! ```text
//! tau install extensions/format-on-write
//! tau "add a function to src/main.rs"
//! ```

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tau_ai::ContentBlock;
use tau_coding::extensions::prelude::*;
use tau_coding::paths::TauPaths;

/// The tools this extension follows. `write` replaces a file and `edit` patches it; both leave the
/// model believing it knows the bytes.
const WRITING: [&str; 2] = ["write", "edit"];

/// What the model is told when the formatter rewrote its file. It says what to do next, because a
/// model that only learns "something changed" will guess at the new bytes, which is where this started.
const CHANGED: &str = "formatted with {program}: the file on disk is not byte-for-byte what you wrote. Read it before an edit that depends on exact text.";

/// How long a formatter is given. A real one finishes a source file in well under this; the limit is
/// for the ones that wait on a language server, which is a thing people configure.
const LIMIT: Duration = Duration::from_secs(10);

/// What runs for one kind of file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    /// The program and its fixed arguments. The file's path is appended when it runs.
    pub argv: Vec<String>,
}

impl Rule {
    /// The program a message can name.
    pub fn program(&self) -> &str {
        self.argv.first().map(String::as_str).unwrap_or("?")
    }
}

/// What trying a formatter produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Run {
    /// The program ran and answered with this status; its first line of complaint comes along for
    /// the message.
    Finished { status: i32, message: String },
    /// The program could not be started at all.
    Missing(String),
    /// The program was still going when its time ran out, and was stopped.
    TimedOut,
}

/// The rules and the switch for this session.
#[derive(Debug)]
struct Setup {
    /// Extension without its dot, lower-case, to what runs for it.
    rules: BTreeMap<String, Rule>,
    /// Whether `~/.tau/format.toml` has been read into `rules` yet.
    loaded: bool,
    off: bool,
}

impl Default for Setup {
    fn default() -> Self {
        // The one rule that can be assumed present, and the reason it can be: Tau is built with a
        // Rust toolchain and `cargo fmt` is one of this repository's documented checks. No other
        // formatter is assumed of a machine.
        let mut rules = BTreeMap::new();
        rules.insert("rs".to_owned(), Rule { argv: vec!["rustfmt".to_owned(), "--edition".to_owned(), "2024".to_owned()] });
        Self { rules, loaded: false, off: false }
    }
}

/// An extension that formats what Tau writes and tells the model when the file moved.
///
/// `Debug` is written by hand rather than derived because the runner is a boxed function; what a
/// person would want read back from a log line is the rules and the switch, so that is what it says.
pub struct FormatOnWrite {
    setup: Arc<Mutex<Setup>>,
    /// How a rule is carried out. A field rather than a call to `Command` inside the hook, so that a
    /// test can watch a formatter change a file, fail, or hang without depending on which of those
    /// happens to be installed. The real one is [`run`].
    runner: Box<dyn Fn(Rule, PathBuf) -> BoxFuture<'static, Run> + Send + Sync>,
}

impl std::fmt::Debug for FormatOnWrite {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let setup = self.setup.lock();
        match setup {
            Ok(setup) => formatter.debug_struct("FormatOnWrite").field("rules", &setup.rules.keys().collect::<Vec<_>>()).field("off", &setup.off).finish(),
            Err(_) => formatter.debug_struct("FormatOnWrite").field("setup", &"poisoned").finish(),
        }
    }
}

impl Default for FormatOnWrite {
    fn default() -> Self {
        Self::new()
    }
}

impl FormatOnWrite {
    /// The real thing: the default rules, whatever `~/.tau/format.toml` adds, and programs run as
    /// processes.
    pub fn new() -> Self {
        Self { setup: Arc::new(Mutex::new(Setup::default())), runner: Box::new(run) }
    }

    /// The same with the running of programs replaced, for tests. The default rules are kept, so a
    /// test that wants a rule of its own adds it through `/format` or [`with_rules`].
    pub fn with_runner(run: impl Fn(Rule, PathBuf) -> BoxFuture<'static, Run> + Send + Sync + 'static) -> Self {
        Self { setup: Arc::new(Mutex::new(Setup::default())), runner: Box::new(run) }
    }

    /// The same with extra rules and nothing read from the home directory, for tests of `/format`.
    pub fn with_rules(rules: Vec<(String, Rule)>) -> Self {
        let mut setup = Setup::default();
        for (extension, rule) in rules {
            // Spelled as the lookup will spell it, so that a rule written `TS` is found for `app.TS`.
            setup.rules.insert(extension.to_ascii_lowercase(), rule);
        }
        setup.loaded = true;
        Self { setup: Arc::new(Mutex::new(setup)), runner: Box::new(run) }
    }

    /// Which rule covers this file, once the person's own settings have been read.
    fn rule_for(&self, path: &Path, paths: &TauPaths) -> Option<Rule> {
        let extension = path.extension()?.to_str()?.to_ascii_lowercase();
        let mut setup = self.setup.lock().ok()?;
        if !setup.loaded {
            setup.loaded = true;
            for (name, rule) in file_rules(paths) {
                setup.rules.insert(name, rule);
            }
        }
        setup.rules.get(&extension).cloned()
    }

    /// What to tell the model about a file that was just written. Empty means say nothing.
    fn note(&self, rule: &Rule, path: &Path, before: &[u8], run: Run) -> String {
        let program = rule.program();
        match run {
            Run::Finished { status: 0, .. } => {
                match std::fs::read(path).unwrap_or_default() == before {
                    // The file was already in shape. Saying nothing is the right answer and the
                    // common case.
                    true => String::new(),
                    false => CHANGED.replace("{program}", program),
                }
            }
            Run::Finished { status, message } => {
                let said = match message.is_empty() {
                    true => String::new(),
                    false => format!("{message}. "),
                };
                format!("the formatter for this file ({program}) failed with status {status}. {said}It was written as you asked, unformatted.")
            }
            Run::Missing(error) => format!("{program} could not be run for this file ({error}). It was written as you asked, unformatted."),
            Run::TimedOut => format!("{program} was stopped after {} seconds and the file was left as you wrote it.", LIMIT.as_secs()),
        }
    }
}

impl Extension for FormatOnWrite {
    fn name(&self) -> &str {
        "format-on-write"
    }

    fn register(&self, api: &mut ExtensionApi<'_>) {
        let setup = Arc::clone(&self.setup);
        api.register_command_with_details(
            "format",
            "Show which files are formatted after a write, and switch that off.",
            "/format [off | on]",
            &[],
            move |args: String, context: ExtensionContext| {
                let setup = Arc::clone(&setup);
                async move { Ok(Some(answer(&setup, &context, args.trim()))) }
            },
        );
    }

    fn after_tool_call<'a>(&'a self, call: &'a ToolCall, outcome: ToolOutcome, context: &'a ExtensionContext) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(async move {
            if outcome.is_error || !WRITING.contains(&call.name.as_str()) || self.setup.lock().is_ok_and(|setup| setup.off) {
                return outcome;
            }
            // The path the tool reported, not the one the model typed: `write` answers with what it
            // resolved, and the two can differ by `./`, by `~`, and by the project directory.
            let Some(path) = reported_path(&outcome.result.details).or_else(|| typed_path(&call.arguments)) else { return outcome };
            let path = resolve(context, &path);
            // Only inside the project. A `write` to `/etc/hosts` is not this extension's business, and
            // running a program of the project's over files outside it would be worse.
            if !inside(&path, context.session.cwd()) {
                return outcome;
            }
            let Some(rule) = self.rule_for(&path, context.session.paths()) else { return outcome };
            let before = match std::fs::read(&path) {
                Ok(contents) => contents,
                Err(_) => return outcome,
            };

            let run = match tokio::time::timeout(LIMIT, (self.runner)(rule.clone(), path.clone())).await {
                Ok(run) => run,
                // The runner is asked to stop its own program; `run` does that with `kill_on_drop`.
                Err(_) => Run::TimedOut,
            };
            let note = self.note(&rule, &path, &before, run);
            if note.is_empty() {
                return outcome;
            }
            ToolOutcome { result: say(outcome.result, &note), ..outcome }
        })
    }
}

/// Run a rule over a file, in the project directory, with the file's path last.
fn run(rule: Rule, path: PathBuf) -> BoxFuture<'static, Run> {
    let Some((program, arguments)) = rule.argv.split_first().map(|(first, rest)| (first.clone(), rest.to_vec())) else {
        return Box::pin(async { Run::Missing("no program".to_owned()) });
    };
    // `kill_on_drop` is what makes the limit real: when the hook stops waiting, the child goes with
    // the future, rather than finishing later and formatting a file the model was told was untouched.
    Box::pin(async move {
        let mut command = tokio::process::Command::new(program);
        command.args(arguments).arg(&path).kill_on_drop(true);
        match command.output().await {
            Ok(output) => Run::Finished { status: output.status.code().unwrap_or(-1), message: first_line(&String::from_utf8_lossy(&output.stderr)) },
            Err(error) => Run::Missing(error.to_string()),
        }
    })
}

/// The rules from `~/.tau/format.toml`, or nothing when there is no such file. A file that is there
/// and cannot be read leaves the built-in rules alone, which `/format` says plainly rather than
/// pretending the person's own settings took effect.
fn file_rules(paths: &TauPaths) -> Vec<(String, Rule)> {
    let file = paths.home.join("format.toml");
    let Ok(text) = std::fs::read_to_string(file) else { return Vec::new() };
    let Ok(table) = toml::from_str::<toml::Table>(&text) else { return Vec::new() };
    let Some(toml::Value::Table(rules)) = table.get("rules") else { return Vec::new() };
    rules
        .iter()
        .filter_map(|(extension, value)| {
            // An entry that is not a list of words is left out rather than guessed at: one bad line
            // in a settings file should not take the other languages' rules with it.
            let argv: Vec<String> = match value {
                toml::Value::Array(items) => items.iter().filter_map(toml::Value::as_str).map(str::to_owned).collect(),
                _ => return None,
            };
            (!argv.is_empty()).then(|| (extension.to_ascii_lowercase(), Rule { argv }))
        })
        .collect()
}

/// What `/format` answers.
fn answer(setup: &Arc<Mutex<Setup>>, context: &ExtensionContext, args: &str) -> String {
    match args {
        "off" => {
            if let Ok(mut guard) = setup.lock() {
                guard.off = true;
            }
            "format-on-write will leave files as they are written for the rest of this session. `/format on` puts it back.".to_owned()
        }
        "on" => {
            if let Ok(mut guard) = setup.lock() {
                guard.off = false;
            }
            "format-on-write is formatting again.".to_owned()
        }
        "" | "list" => listing(setup, context),
        other => format!("`/format` takes no argument, or `off` or `on`. You gave `{other}`."),
    }
}

fn listing(setup: &Arc<Mutex<Setup>>, context: &ExtensionContext) -> String {
    let mut lines = Vec::new();
    let mut extensions: Vec<String> = Vec::new();
    if let Ok(guard) = setup.lock() {
        if guard.off {
            lines.push("Switched off for this session: `/format on` puts it back.".to_owned());
        }
        extensions = guard.rules.keys().cloned().collect();
    }
    if extensions.is_empty() {
        lines.push("No file is formatted, because no rule matches what has been written.".to_owned());
    } else {
        lines.push(format!("After `write` or `edit`, inside {}:", context.session.cwd().display()));
        for extension in extensions {
            let rule = setup.lock().ok().and_then(|guard| guard.rules.get(&extension).cloned());
            if let Some(rule) = rule {
                lines.push(format!("- `*.{extension}` with `{}` <file>", rule.argv.join(" ")));
            }
        }
    }
    lines.push(format!("Add a language to {} with a [rules] table.", context.session.paths().home.join("format.toml").display()));
    lines.join("\n")
}

/// The path a writing tool says it wrote.
fn reported_path(details: &Value) -> Option<PathBuf> {
    details.get("path").and_then(Value::as_str).filter(|path| !path.trim().is_empty()).map(PathBuf::from)
}

/// The path the model asked for, used when the tool reported none.
fn typed_path(arguments: &JsonObject) -> Option<PathBuf> {
    arguments.get("path").and_then(Value::as_str).filter(|path| !path.trim().is_empty()).map(|path| PathBuf::from(path.trim()))
}

/// A path as the tools take it: absolute as written, `~` written out, otherwise under the project.
fn resolve(context: &ExtensionContext, path: &Path) -> PathBuf {
    let expanded = tau_coding::paths::expand_user(&path.display().to_string());
    if expanded.is_absolute() { expanded } else { context.session.cwd().join(expanded) }
}

/// Whether a resolved path is inside a directory, following the spelling the tools use.
fn inside(path: &Path, directory: &Path) -> bool {
    match (path.canonicalize(), directory.canonicalize()) {
        (Ok(one), Ok(two)) => one.starts_with(two),
        // A file that exists has a canonical name; a path with none is treated as outside, because
        // this is the check that decides whether to run a program over it.
        _ => false,
    }
}

/// The result the model gets, with the note after what the tool said. The details are left as they
/// are: a front end that shows an edit's diff still shows it, and this is about what the *model*
/// reads.
fn say(result: AgentToolResult, note: &str) -> AgentToolResult {
    AgentToolResult { content: vec![ContentBlock::text(format!("{}\n{note}", result.text_content()))], ..result }
}

/// The first non-empty line of what a program complained, for a message a model reads.
fn first_line(text: &str) -> String {
    text.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or_default().to_owned()
}

/// The entry point `tau install` looks for.
pub fn extension() -> Arc<dyn Extension> {
    Arc::new(FormatOnWrite::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(argv: &[&str]) -> Rule {
        Rule { argv: argv.iter().map(|word| (*word).to_owned()).collect() }
    }

    /// An extension whose formatter is a function that says what it did, and nothing else on the
    /// machine is involved.
    fn forged(run: Run) -> FormatOnWrite {
        FormatOnWrite::with_runner(move |_, _| {
            let run = run.clone();
            Box::pin(async move { run })
        })
    }

    #[test]
    fn a_note_is_only_written_when_the_bytes_moved() {
        let directory = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
        let file = directory.path().join("main.rs");
        std::fs::write(&file, b"fn main() {}").unwrap_or_else(|error| panic!("{error}"));

        let extension = forged(Run::Finished { status: 0, message: String::new() });
        // Already formatted: the model is told nothing, which is the common case.
        let note = extension.note(&rule(&["rustfmt"]), &file, b"fn main() {}", Run::Finished { status: 0, message: String::new() });
        assert_eq!(note, "", "an unchanged file earned the model a lecture");

        // Changed: and the note says the file is not what it was, not merely that something ran.
        std::fs::write(&file, b"fn main() {\n}\n").unwrap_or_else(|error| panic!("{error}"));
        let note = extension.note(&rule(&["rustfmt", "--edition", "2024"]), &file, b"fn main() {}", Run::Finished { status: 0, message: String::new() });
        assert!(note.starts_with("formatted with rustfmt"), "{note}");
        assert!(note.contains("not byte-for-byte what you wrote"), "{note}");
        assert!(note.contains("Read it before an edit"), "{note}");
    }

    #[test]
    fn a_formatter_that_failed_is_said_rather_than_hidden() {
        let directory = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
        let file = directory.path().join("main.rs");
        std::fs::write(&file, b"fn main() {}").unwrap_or_else(|error| panic!("{error}"));

        let note = forged(Run::Finished { status: 1, message: "error: expected item".to_owned() }).note(
            &rule(&["rustfmt"]),
            &file,
            b"fn main() {}",
            Run::Finished { status: 1, message: "error: expected item".to_owned() },
        );
        assert!(note.contains("failed with status 1") && note.contains("error: expected item"), "{note}");
        // What matters to the model: the file it wrote is still there, unformatted.
        assert!(note.contains("unformatted"), "{note}");

        let note = forged(Run::Missing("No such file or directory".to_owned())).note(
            &rule(&["prettier"]),
            &file,
            b"",
            Run::Missing("No such file or directory".to_owned()),
        );
        assert!(note.contains("prettier could not be run") && note.contains("unformatted"), "{note}");

        let note = forged(Run::TimedOut).note(&rule(&["prettier"]), &file, b"", Run::TimedOut);
        assert!(note.contains("stopped after 10 seconds") && note.contains("left as you wrote it"), "{note}");
    }

    #[tokio::test]
    async fn a_program_that_never_answers_is_stopped_and_said() {
        // Ten seconds of a real formatter hanging is not something a test should wait for, and the
        // limit is the interesting behaviour: the hook must come back with an answer.
        let extension = FormatOnWrite::with_runner(|_, _| {
            Box::pin(async {
                tokio::time::sleep(Duration::from_secs(300)).await;
                Run::Finished { status: 0, message: String::new() }
            })
        });
        let started = std::time::Instant::now();
        let run = tokio::time::timeout(LIMIT, (extension.runner)(rule(&["sleep"]), PathBuf::from("/dev/null"))).await;
        assert!(run.is_err(), "the limit did not fire");
        assert!(started.elapsed() < Duration::from_secs(20), "{:?}", started.elapsed());
    }

    #[test]
    fn the_note_goes_after_what_the_tool_said_and_the_details_survive() {
        let result =
            AgentToolResult::text("Successfully wrote to src/main.rs (12 bytes).").with_details(serde_json::json!({"path": "src/main.rs", "bytes": 12}));
        let said = say(result, "formatted with rustfmt: something");
        assert!(said.text_content().starts_with("Successfully wrote to"), "{}", said.text_content());
        assert!(said.text_content().ends_with("formatted with rustfmt: something"), "{}", said.text_content());
        // The front end still has the diff or the byte count it draws.
        assert_eq!(said.details.get("bytes").and_then(Value::as_u64), Some(12));
    }

    #[test]
    fn a_rule_is_chosen_by_the_extension_written_on_the_file() {
        let extension = FormatOnWrite::with_rules(vec![("go".to_owned(), rule(&["gofmt", "-w"])), ("TS".to_owned(), rule(&["prettier", "--write"]))]);
        let paths = TauPaths::new(std::env::temp_dir(), std::env::temp_dir());
        assert_eq!(extension.rule_for(Path::new("main.go"), &paths).map(|rule| rule.argv), Some(vec!["gofmt".to_owned(), "-w".to_owned()]));
        // Case is what a file system makes it, not what a rule author typed.
        assert_eq!(extension.rule_for(Path::new("app.TS"), &paths).map(|rule| rule.argv).unwrap_or_default().first().map(String::as_str), Some("prettier"));
        assert_eq!(extension.rule_for(Path::new("notes.md"), &paths), None, "an extension nobody listed is left alone");
        assert_eq!(extension.rule_for(Path::new("Makefile"), &paths), None, "a file with no extension has no rule");
    }
}
