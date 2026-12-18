//! The documentation, checked against the code where the two can drift apart.
//!
//! "Documentation follows implementation" is one of Tau's rules. These tests hold the docs to
//! it: every command, setting and event is documented, every example of configuration is
//! valid, the code the guides quote is code that compiles and runs, and every link leads
//! somewhere.

#![allow(clippy::unwrap_used)]

use std::path::{Path, PathBuf};

use serde_json::json;
use tau_coding::catalog::Catalog;
use tau_coding::commands::{BUILTIN_COMMANDS, CommandOutcome, find_builtin};
use tau_coding::config::{Config, SETTINGS, TUI_SETTINGS};
use tau_coding::testing::ScriptedSession;
use tau_coding::testing::fake::{FakeProvider, FakeTurn};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap()
}

fn read(relative: &str) -> String {
    let path = root().join(relative);
    std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// The fenced code blocks of a Markdown document written in `language`.
fn code_blocks(markdown: &str, language: &str) -> Vec<String> {
    let opening = format!("```{language}");
    let mut blocks = Vec::new();
    let mut current: Option<String> = None;
    for line in markdown.lines() {
        match &mut current {
            Some(block) if line.trim() == "```" => {
                blocks.push(std::mem::take(block));
                current = None;
            }
            Some(block) => {
                block.push_str(line);
                block.push('\n');
            }
            None if line.trim() == opening => current = Some(String::new()),
            None => {}
        }
    }
    blocks
}

/// A Markdown document without its fenced code blocks.
fn prose(markdown: &str) -> String {
    let mut inside = false;
    let mut text = String::new();
    for line in markdown.lines() {
        if line.trim_start().starts_with("```") {
            inside = !inside;
        } else if !inside {
            text.push_str(line);
            text.push('\n');
        }
    }
    text
}

/// The words written in backticks in a piece of text.
fn backticked(text: &str) -> Vec<&str> {
    text.split('`').skip(1).step_by(2).collect()
}

/// The names serde lists when it meets a field or variant it does not know.
fn expected_names(error: &str) -> Vec<String> {
    let listed = error.split("expected one of").nth(1).unwrap_or_else(|| panic!("no list of names in: {error}"));
    backticked(listed.lines().next().unwrap()).into_iter().map(str::to_owned).collect()
}

/// The string literals of the `kind()` function of an event type. The function is an
/// exhaustive match, so the compiler keeps this list complete.
fn kinds_in(source: &str) -> Vec<String> {
    let body = source.split("pub fn kind(&self) -> &'static str {").nth(1).unwrap();
    let body = body.split("\n    }\n").next().unwrap();
    body.lines().filter(|line| line.contains("=>")).flat_map(|line| line.split('"').skip(1).step_by(2)).map(str::to_owned).collect()
}

/// The regions of a source file between `// snippet: <name>` and `// end snippet`.
fn snippets(source: &str) -> Vec<(String, Vec<String>)> {
    let mut found = Vec::new();
    let mut current: Option<(String, Vec<String>)> = None;
    for line in source.lines() {
        let trimmed = line.trim();
        if let Some(name) = trimmed.strip_prefix("// snippet: ") {
            current = Some((name.to_owned(), Vec::new()));
        } else if trimmed == "// end snippet" {
            found.extend(current.take());
        } else if let Some((_, lines)) = &mut current {
            lines.push(trimmed.to_owned());
        }
    }
    found
}

/// Whether a document has these lines one after another, whatever their indentation.
fn has_lines(document: &str, lines: &[String]) -> bool {
    let document: Vec<&str> = document.lines().map(str::trim).collect();
    !lines.is_empty() && document.windows(lines.len()).any(|window| window.iter().zip(lines).all(|(found, wanted)| *found == wanted.trim()))
}

/// The anchors of a Markdown document's headings, made the way GitHub makes them: lowercase,
/// spaces to hyphens, punctuation dropped.
fn anchors(markdown: &str) -> Vec<String> {
    prose(markdown)
        .lines()
        .filter(|line| line.starts_with('#'))
        .map(|line| {
            let title = line.trim_start_matches('#').trim().to_lowercase();
            title.chars().filter(|ch| ch.is_alphanumeric() || matches!(ch, ' ' | '-' | '_')).map(|ch| if ch == ' ' { '-' } else { ch }).collect()
        })
        .collect()
}

fn markdown_files() -> Vec<PathBuf> {
    fn walk(directory: &Path, found: &mut Vec<PathBuf>) {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(directory).unwrap().map(|entry| entry.unwrap().path()).collect();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                walk(&path, found);
            } else if path.extension().is_some_and(|extension| extension == "md") {
                found.push(path);
            }
        }
    }
    let mut found = vec![root().join("README.md")];
    walk(&root().join("docs"), &mut found);
    walk(&root().join("dev-notes"), &mut found);
    found
}

#[test]
fn the_reference_lists_every_slash_command_and_no_other() {
    let reference = read("docs/reference/slash-commands.md");
    for command in BUILTIN_COMMANDS {
        // A `|` inside a table cell is written `\|`.
        let usage = command.usage.replace('|', "\\|");
        assert!(reference.contains(&format!("`{usage}`")), "{} is missing from the slash command reference", command.usage);
        for alias in command.aliases {
            assert!(reference.contains(&format!("`/{alias}`")), "the alias /{alias} is missing from the slash command reference");
        }
    }
    for row in reference.lines().filter(|line| line.starts_with("| `/")) {
        let usage = backticked(row)[0];
        let name = usage[1..].split([' ', ':']).next().unwrap();
        assert!(name.starts_with('<') || find_builtin(name).is_some(), "the reference lists {usage}, which is not a command");
    }
}

#[test]
fn every_setting_is_documented() {
    let reference = read("docs/reference/configuration.md");
    for setting in SETTINGS.iter().chain(&TUI_SETTINGS) {
        let written = match *setting {
            "tui" => "[tui]".to_owned(),
            "providers" => "[[providers]]".to_owned(),
            "keybindings" => "[tui.keybindings]".to_owned(),
            name => format!("`{name}`"),
        };
        assert!(reference.contains(&written), "the setting {setting} is missing from the configuration reference");
    }
    // serde names the keys of a table when it meets one it does not know.
    let provider_keys = expected_names(&Config::parse("[[providers]]\nname = \"x\"\nno_such_key = 1\n", "docs").unwrap_err().0);
    let model_keys = expected_names(&Config::parse("[[providers]]\nname = \"x\"\n[providers.model_metadata.m]\nno_such_key = 1\n", "docs").unwrap_err().0);
    assert!(provider_keys.len() > 20 && model_keys.len() > 10, "{provider_keys:?} {model_keys:?}");
    for key in provider_keys.iter().chain(&model_keys) {
        assert!(reference.contains(&format!("`{key}`")), "the provider key {key} is missing from the configuration reference");
    }
}

#[test]
fn every_configuration_example_is_valid() {
    let documents = [
        "docs/reference/configuration.md",
        "docs/reference/keybindings.md",
        "docs/guides/providers-and-models.md",
        "docs/guides/context.md",
        "docs/guides/tui.md",
        "docs/guides/themes.md",
    ];
    let mut examples = 0;
    for document in documents {
        // The examples of one page build on each other, as a reader's file would.
        let mut catalog = Catalog::builtin().unwrap();
        for block in code_blocks(&read(document), "toml").into_iter().filter(|block| !block.contains("[colors]")) {
            let (config, diagnostics) = Config::parse(&block, document).unwrap_or_else(|error| panic!("{}\nin {document}:\n{block}", error.0));
            assert!(diagnostics.is_empty(), "{diagnostics:?}\nin {document}:\n{block}");
            catalog = catalog.with_user_tables(config.providers.clone()).unwrap_or_else(|error| panic!("{}\nin {document}:\n{block}", error.0));
            if let Some(model) = &config.default_model {
                let provider = catalog.provider(config.default_provider.as_deref().unwrap()).unwrap();
                assert!(provider.has_model(model), "{document} uses the model {model}, which {} does not have", provider.name);
            }
            examples += 1;
        }
    }
    assert!(examples >= 12, "only {examples} configuration examples were found");
}

#[test]
fn the_reference_lists_every_event() {
    let reference = read("docs/reference/events.md");
    let session_kinds = kinds_in(&read("crates/tau-coding/src/events.rs"));
    let agent_kinds = kinds_in(&read("crates/tau-agent/src/event.rs"));
    assert!(session_kinds.len() >= 15 && agent_kinds.len() >= 11, "{session_kinds:?} {agent_kinds:?}");
    for kind in session_kinds.iter().chain(&agent_kinds) {
        assert!(reference.contains(&format!("`{kind}`")), "the event {kind} is missing from the events reference");
    }
    // The steps of a streaming response. `start`, `done`, `error` and `retry` reach a session's
    // consumers as message_start, message_end and provider_retry.
    let error = serde_json::from_value::<tau_ai::AssistantMessageEvent>(json!({"type": "no_such_step"})).unwrap_err().to_string();
    let steps: Vec<String> = expected_names(&error).into_iter().filter(|step| !["start", "done", "error", "retry"].contains(&step.as_str())).collect();
    assert_eq!(steps.len(), 9, "{steps:?}");
    for step in steps {
        assert!(reference.contains(&format!("`{step}`")), "the step {step} is missing from the events reference");
    }
}

/// The code fragments the extension guide shows, as part of a real extension.
mod guide {
    use tau_coding::extensions::prelude::*;

    pub struct Fragments;

    impl Extension for Fragments {
        fn name(&self) -> &str {
            "fragments"
        }

        fn register(&self, api: &mut ExtensionApi<'_>) {
            // snippet: command
            api.register_command("standup", "Summarize today's work.", |args: String, context: ExtensionContext| async move {
                let turns = context.session.stats().turn_count;
                Ok(Some(format!("{turns} turns so far. {args}")))
            });
            // end snippet
        }

        // snippet: block
        fn before_tool_call<'a>(&'a self, call: &'a ToolCall, _context: &'a ExtensionContext) -> BoxFuture<'a, ToolGate> {
            Box::pin(async move {
                let path = call.arguments.get("path").and_then(|path| path.as_str()).unwrap_or_default();
                if path.starts_with("secrets/") { ToolGate::Block("secrets/ is off limits.".to_owned()) } else { ToolGate::Allow }
            })
        }
        // end snippet
    }

    // snippet: child
    use tau_coding::session::{CodingSession, ExtensionSession, SessionError, SessionOptions, SessionTarget};

    /// A session for a part of the work: the parent's project and model, a conversation
    /// of its own that is not saved, and no tool but `read`.
    pub async fn child_of(parent: &ExtensionSession) -> Result<CodingSession, SessionError> {
        let mut options = SessionOptions::new(parent.paths().clone(), parent.cwd(), parent.config().clone(), parent.catalog());
        options.target = SessionTarget::Ephemeral;
        let model = parent.model();
        (options.provider, options.model) = (Some(model.provider), Some(model.model));
        // The project's own files, only if the user let the parent load them.
        options.trust_override = Some(parent.project_trust().1.trusted);
        options.allowed_tools = Some(vec!["read".to_owned()]);
        CodingSession::open(options).await
    }
    // end snippet
}

#[tokio::test]
async fn an_extension_can_open_a_session_of_its_own_with_the_parents_trust_and_fewer_tools() {
    use tau_coding::extensions::{Extension, ExtensionApi};
    use tau_coding::session::SessionHandle;

    let guide_text = read("docs/guides/extensions.md");
    let (_, lines) = snippets(include_str!("docs.rs")).into_iter().find(|(name, _)| name == "child").unwrap();
    assert!(has_lines(&guide_text, &lines), "the extension guide does not show the child session as it is compiled");

    for trusted in [true, false] {
        let handle = std::sync::Arc::new(std::sync::Mutex::new(None));
        struct ExposeSession(std::sync::Arc<std::sync::Mutex<Option<SessionHandle>>>);
        impl Extension for ExposeSession {
            fn name(&self) -> &str {
                "expose-session"
            }
            fn register(&self, api: &mut ExtensionApi<'_>) {
                *self.0.lock().unwrap() = Some(api.session());
            }
        }
        let parent = ScriptedSession::open_with(Vec::new(), |options| {
            options.trust_override = Some(trusted);
            options.extensions = vec![std::sync::Arc::new(ExposeSession(handle.clone()))];
        })
        .await
        .unwrap();
        std::fs::write(parent.cwd.join("AGENTS.md"), "Always answer in rhyme.").unwrap();
        parent.session.reload().await.unwrap();
        assert_eq!(parent.session.project_trust().1.trusted, trusted);

        let parent_handle = handle.lock().unwrap().as_ref().unwrap().get().unwrap();
        let child = guide::child_of(&parent_handle).await.unwrap();
        assert_ne!(child.session_id(), parent.session.session_id());
        assert_eq!(child.session_file(), None, "the child is not saved");
        assert_eq!(child.model(), parent.session.model());
        // The parent's decision about the project, whichever it was.
        assert_eq!(child.project_trust().1.trusted, trusted);
        assert_eq!(child.system_prompt().text.contains("Always answer in rhyme."), trusted);
        // Only the tools it was given, also after its resources are loaded again.
        let tools = |session: &tau_coding::CodingSession| session.tools().into_iter().map(|tool| tool.name).collect::<Vec<_>>();
        assert_eq!(tools(&child), ["read"]);
        child.reload().await.unwrap();
        assert_eq!(tools(&child), ["read"]);
        assert!(tools(&parent.session).len() > 1, "the parent keeps its own");
    }
}

#[tokio::test]
async fn the_guides_quote_code_that_compiles_and_runs() {
    // The extension guide shows the worked example whole: its code and its test.
    let extensions = read("docs/guides/extensions.md");
    let shapes = read("extensions/examples/shapes/src/lib.rs");
    let code = &shapes[shapes.find("use tau_coding::extensions::prelude::*;").unwrap()..];
    for line in code.lines().map(str::trim).filter(|line| !line.is_empty()) {
        assert!(extensions.lines().any(|found| found.trim() == line), "the extension guide is missing this line of the shapes example: {line}");
    }

    // Its fragments are the ones compiled above, and they do what the guide says.
    let fragments = snippets(include_str!("docs.rs"));
    assert_eq!(fragments.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(), ["command", "block", "child", "scripted"]);
    for (name, lines) in fragments.iter().filter(|(name, _)| name != "scripted") {
        assert!(has_lines(&extensions, lines), "the extension guide does not show the fragment '{name}' as it is compiled");
    }
    let turns = vec![FakeTurn::tool_call("read", json!({"path": "secrets/key.pem"})), FakeTurn::text("ok")];
    let scripted = ScriptedSession::open(turns, vec![std::sync::Arc::new(guide::Fragments)]).await.unwrap();
    let CommandOutcome::Done(Some(output)) = scripted.session.run_command("/standup now").await.unwrap() else { panic!("no output") };
    assert_eq!(output, "0 turns so far. now");
    scripted.ask("read the key").await.unwrap();
    assert_eq!(scripted.tool_results(), [("secrets/ is off limits.".to_owned(), true)]);

    // The frontend guide is made of pieces of the compiled example.
    let frontend = read("docs/internals/custom-frontend.md");
    let example = snippets(&read("crates/tau-coding/examples/repl.rs"));
    assert_eq!(example.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(), ["render", "open", "submit"]);
    for (name, lines) in &example {
        assert!(has_lines(&frontend, lines), "the frontend guide does not show '{name}' as it is in examples/repl.rs");
    }

    // The harness example of the README and of the agent loop page is tau-agent's own
    // documentation example, which is compiled.
    let library = read("crates/tau-agent/src/lib.rs");
    let example: Vec<String> = library
        .lines()
        .filter_map(|line| line.strip_prefix("//! "))
        .skip_while(|line| !line.starts_with("let harness"))
        .take_while(|line| !line.starts_with('#') && !line.starts_with("```"))
        .map(str::to_owned)
        .collect();
    assert_eq!(example.len(), 5, "{example:?}");
    for document in ["README.md", "docs/internals/agent-loop.md"] {
        assert!(has_lines(&read(document), &example), "{document} does not show the harness example as it is compiled");
    }

    // The provider trait is quoted as it is declared.
    let declared = "fn stream(&self, request: StreamRequest, signal: CancellationToken) -> EventStream;";
    assert!(read("crates/tau-ai/src/provider.rs").contains(declared));
    assert!(read("docs/internals/architecture.md").contains(declared));
}

#[tokio::test]
async fn the_testing_page_shows_a_test_that_passes_and_the_script_format_as_it_is() {
    let page = read("docs/internals/testing.md");
    // snippet: scripted
    let turns = vec![FakeTurn::tool_call("write", json!({"path": "notes.txt", "content": "remember"})), FakeTurn::text("Saved.")];
    let scripted = ScriptedSession::open(turns, Vec::new()).await.unwrap();
    let events = scripted.ask("save a note").await.unwrap();
    assert_eq!(std::fs::read_to_string(scripted.cwd.join("notes.txt")).unwrap(), "remember");
    assert_eq!(events.last().unwrap().kind(), "agent_settled");
    assert_eq!(scripted.provider.requests().len(), 2);
    // end snippet
    let (_, lines) = snippets(include_str!("docs.rs")).into_iter().find(|(name, _)| name == "scripted").unwrap();
    assert!(has_lines(&page, &lines), "the testing page does not show the scripted session test as it is compiled");

    // The answers the page builds in Rust are answers.
    let built = [
        FakeTurn::text("All done."),
        FakeTurn::tool_call("read", json!({"path": "README.md"})),
        FakeTurn::text("Let me look.").with_tool_call("bash", json!({"command": "ls"})),
        FakeTurn::error("overloaded"),
        FakeTurn::hang(),
    ];
    for line in ["FakeTurn::text(\"All done.\")", "FakeTurn::error(\"overloaded\")", "FakeTurn::hang()"] {
        assert!(page.contains(line), "the testing page does not show {line}");
    }
    assert_eq!(built.len(), 5);

    // The script format: every field is described, and the example is a script.
    let unknown = |script: &str| expected_names(&FakeProvider::from_json(script).unwrap_err().to_string());
    let fields = unknown(r#"[{"noSuchField": 1}]"#);
    let call_fields = unknown(r#"[{"toolCalls": [{"name": "x", "noSuchField": 1}]}]"#);
    assert!(fields.len() >= 8 && call_fields.len() == 3, "{fields:?} {call_fields:?}");
    for field in fields.iter().chain(&call_fields) {
        assert!(page.contains(&format!("`{field}`")), "the testing page does not describe the script field {field}");
    }
    let usage: tau_ai::Usage = serde_json::from_value(json!({"input": 1, "output": 2, "cacheRead": 3, "cacheWrite": 4, "totalTokens": 10})).unwrap();
    assert_eq!((usage.input, usage.output, usage.cache_read, usage.cache_write, usage.total_tokens), (1, 2, 3, 4, 10));
    for field in ["input", "output", "cacheRead", "cacheWrite", "totalTokens"] {
        assert!(page.contains(&format!("`{field}`")), "the testing page does not name the usage field {field}");
    }
    let scripts = code_blocks(&page, "json");
    assert_eq!(scripts.len(), 1);
    assert_eq!(FakeProvider::from_json(&scripts[0]).unwrap().remaining(), 2);
}

#[test]
fn the_pages_the_agent_is_pointed_to_exist() {
    use tau_coding::system_prompt::{DOCUMENTATION_PAGES, DocsPaths};
    let docs = DocsPaths::in_source_tree(&root()).expect("this is a Tau source tree");
    assert!(docs.readme.is_file());
    for page in DOCUMENTATION_PAGES {
        assert!(docs.docs.join(page).is_file(), "the system prompt points the agent to {page}, which does not exist");
    }
    assert!(docs.examples.join("examples/shapes/src/lib.rs").is_file(), "the example extensions are where the prompt says");
    assert_eq!(DocsPaths::in_source_tree(&root().join("crates")), None, "a directory without a README and docs is not one");
}

/// A half-resolved merge conflict is valid prose to every tool in this chain: it compiles, it
/// passes the docs tests, and it reads like a mistake until somebody notices. `git add -A` after
/// a rebase that did not finish is how one gets in, and it has happened here.
#[test]
fn no_tracked_file_contains_a_merge_conflict_marker() {
    let listing = std::process::Command::new("git").args(["grep", "-l", "-E", r"^(<<<<<<< |=======$|>>>>>>> )", "--", "."]).current_dir(root()).output();
    // No git (a source tarball, or a test run outside a repository) means no claim either way.
    let Ok(output) = listing else { return };
    if !output.status.success() && output.stdout.is_empty() {
        return; // `git grep` exits 1 when nothing matches, which is the pass.
    }
    let found = String::from_utf8_lossy(&output.stdout).lines().map(str::to_owned).collect::<Vec<_>>();
    assert!(found.is_empty(), "these files contain merge-conflict markers: {found:?}");
}

/// Every example crate under `extensions/`, at either depth: the features, and the three demos under
/// `examples/` that show one API shape each. Both walkers below have to descend, or a demo would stop
/// being checked the moment it moved — the entry-point test has caught a real bug before.
fn example_crates() -> Vec<std::path::PathBuf> {
    let mut crates = Vec::new();
    for entry in std::fs::read_dir(root().join("extensions")).expect("extensions/ is next to the docs that count it") {
        let directory = entry.ok().unwrap().path();
        if !directory.is_dir() {
            continue;
        }
        if directory.file_name().is_some_and(|name| name == "examples") {
            // The demos are one level down, and count as examples just the same.
            crates.extend(
                std::fs::read_dir(&directory)
                    .expect("extensions/examples/ is a directory")
                    .filter_map(|nested| nested.ok())
                    .map(|nested| nested.path())
                    .filter(|nested| nested.is_dir()),
            );
        } else if directory.join("Cargo.toml").is_file() {
            crates.push(directory);
        }
    }
    crates.sort();
    crates
}

/// How many examples there are, said in the words each page uses.
///
/// Three documents count the examples in `extensions/`, and a new extension has to be written into
/// all three. Every one of those counts was wrong at some point in this repository's history, and no
/// other test noticed, because the numbers only ever have to agree with a directory listing that no
/// test reads.
#[test]
fn every_example_extension_exports_the_entry_point_install_needs() {
    // `tau install` compiles a host that calls `the_crate::extension()` for each installed crate.
    // An extension that does not export it builds fine inside this workspace -- nothing here ever
    // compiles the host -- and fails only when someone tries to install it. `git-context` shipped
    // that way: it was in the tree, in the docs, and in the count, and could not be installed.
    let mut missing = Vec::new();
    for directory in example_crates() {
        let lib = directory.join("src/lib.rs");
        if !lib.is_file() {
            continue;
        }
        let text = std::fs::read_to_string(&lib).unwrap_or_else(|error| panic!("{}: {error}", lib.display()));
        if !text.contains("pub fn extension()") {
            missing.push(directory.file_name().unwrap().to_string_lossy().into_owned());
        }
    }
    assert!(missing.is_empty(), "these extensions cannot be installed by `tau install`, because they export no entry point: {missing:?}");
}

/// How many examples there are, said in the words each page uses.
///
/// Three documents count the examples in `extensions/`, and a new extension has to be written into
/// all three. Every one of those counts was wrong at some point in this repository's history, and no
/// other test noticed, because the numbers only ever have to agree with a directory listing that no
/// test reads.
#[test]
fn the_three_counts_of_the_examples_all_match_the_directory() {
    let words = [
        "zero",
        "one",
        "two",
        "three",
        "four",
        "five",
        "six",
        "seven",
        "eight",
        "nine",
        "ten",
        "eleven",
        "twelve",
        "thirteen",
        "fourteen",
        "fifteen",
        "sixteen",
        "seventeen",
        "eighteen",
        "nineteen",
        "twenty",
        "twenty-one",
        "twenty-two",
        "twenty-three",
        "twenty-four",
        "twenty-five",
        "twenty-six",
        "twenty-seven",
        "twenty-eight",
        "twenty-nine",
        "thirty",
    ];
    // Two numbers, because the tree has two kinds of example: the features at the top level, and the
    // three demos under `examples/` that are written to be read and not installed. Pages that count
    // one kind must agree with that kind's directory, so neither number can drift alone.
    let all = example_crates();
    let features =
        all.iter().filter(|directory| directory.parent().and_then(|parent| parent.file_name().map(|name| name == "extensions")).unwrap_or(false)).count();
    let total = all.len();
    assert!(features > 0 && total > features, "the split between features and demos is what the pages count: {features} and {total}");
    assert!(total < words.len(), "the spelled numbers need extending past {total}");
    let spelled_total = words[total];
    let spelled_features = words[features];

    let readme = read("README.md");
    assert!(
        readme.to_lowercase().contains(&format!("{spelled_total} worked examples")),
        "README.md does not say {spelled_total} worked examples are in extensions/"
    );

    let guide = read("docs/guides/extensions.md");
    let capitalised = format!("{} extensions are in", spelled_features[..1].to_uppercase() + &spelled_features[1..]);
    assert!(guide.contains(&capitalised), "the extension guide does not say {features} extensions are in extensions/: {capitalised}");

    let upstream = read("docs/upstream.md");
    assert!(upstream.to_lowercase().contains(&format!("of the {spelled_total} examples")), "upstream.md does not say six of the {spelled_total} examples");

    // The guide lists the examples by name as well. Some are named by a link and some in the opening
    // sentence, which describes the first six by what they are rather than by their directory, so
    // either counts — but a directory the guide mentions in neither way is a count bumped without
    // saying what was added.
    for directory in &all {
        let name = directory.file_name().unwrap().to_string_lossy().into_owned();
        let linked = guide.contains(&format!("../../extensions/{name}/src/lib.rs"))
            || guide.contains(&format!("../../extensions/examples/{name}/src/lib.rs"))
            || guide.contains(&format!("`{name}`"));
        assert!(linked, "{name} is counted but the guide never names it");
    }
}

#[test]
fn every_link_leads_somewhere_and_the_readme_links_every_page() {
    let readme = read("README.md");
    let files = markdown_files();
    assert!(files.len() > 20, "only {} Markdown files were found", files.len());
    for file in &files {
        let text = prose(&std::fs::read_to_string(file).unwrap());
        for target in text.split("](").skip(1).map(|rest| rest.split(')').next().unwrap()) {
            if target.contains("://") || target.starts_with("mailto:") {
                continue;
            }
            let (path, anchor) = target.split_once('#').unwrap_or((target, ""));
            let source = file.strip_prefix(root()).unwrap().display();
            let resolved = if path.is_empty() { file.clone() } else { file.parent().unwrap().join(path) };
            assert!(resolved.exists(), "{source} links to {target}, which does not exist");
            // A link into a page names a heading that is there.
            if !anchor.is_empty() && resolved.extension().is_some_and(|extension| extension == "md") {
                let headings = anchors(&std::fs::read_to_string(&resolved).unwrap());
                assert!(headings.iter().any(|heading| heading == anchor), "{source} links to {target}, and that page has no such heading: {headings:?}");
            }
        }
        let relative = file.strip_prefix(root()).unwrap().display().to_string();
        if relative.starts_with("docs/") {
            assert!(readme.contains(&format!("]({relative})")), "the README does not link {relative}");
        }
    }
}

#[test]
fn the_documented_figures_are_the_ones_in_the_code() {
    use tau_coding::context_window::CompactionBudget;
    // The table of the context guide.
    let guide = read("docs/guides/context.md");
    for (window, threshold, kept) in [(200_000, "183,616", "20,000"), (32_000, "25,600", "12,800"), (8_192, "6,554", "3,277")] {
        let budget = CompactionBudget::for_window(window).unwrap();
        let commas = |value: u64| {
            let digits = value.to_string();
            let mut out = String::new();
            for (index, digit) in digits.chars().enumerate() {
                if index > 0 && (digits.len() - index).is_multiple_of(3) {
                    out.push(',');
                }
                out.push(digit);
            }
            out
        };
        assert_eq!((commas(budget.threshold).as_str(), commas(budget.keep_recent).as_str()), (threshold, kept), "window {window}");
        assert!(guide.contains(threshold) && guide.contains(kept), "the context guide does not show {threshold} and {kept}");
    }
    // The limits of the tools reference.
    let tools = read("docs/reference/tools.md");
    assert_eq!(tau_coding::tools::truncate::DEFAULT_MAX_OUTPUT_LINES, 2_000);
    assert_eq!(tau_coding::tools::truncate::DEFAULT_MAX_OUTPUT_BYTES, 50 * 1024);
    assert!(tools.contains("2,000 lines or 50 KB"));
    assert_eq!((tau_coding::tools::image::MAX_IMAGE_DIMENSION, tau_coding::tools::image::MAX_IMAGE_BYTES), (2_000, 5 * 1024 * 1024));
    assert!(tools.contains("2,000 pixels on a side or 5 MB"));
    // The longest wait the `bash` tool will run. It is in its schema, which the parity fixture
    // holds to the Python version's words, so the reference page is where the number is said.
    assert_eq!(tau_coding::tools::bash::MAX_TIMEOUT, std::time::Duration::from_secs(86_400));
    assert!(tools.contains("the most it can ask for is a day"), "the tools reference does not say the bound");
    // How long the session waits for an extension and for a name.
    assert_eq!((tau_coding::session::SETTLED_GRACE.as_secs(), tau_coding::session::NAMING_GRACE.as_secs()), (3, 20));
    assert!(read("docs/guides/extensions.md").contains("An extension has three seconds for `agent_settled`"));
    assert!(read("docs/guides/sessions.md").contains("not there 20 seconds after the answer"));
}

/// The cells of the rows of a Markdown table whose first cell is one name in backticks.
/// The row that heads a table is not one of them.
fn rows_by_name(section: &str) -> Vec<(String, Vec<String>)> {
    let lines: Vec<&str> = section.lines().collect();
    let heads_a_table = |index: usize| lines.get(index + 1).is_some_and(|next| next.starts_with("|---"));
    let mut rows = Vec::new();
    for (_, line) in lines.iter().enumerate().filter(|(index, line)| line.starts_with("| `") && !heads_a_table(*index)) {
        let cells: Vec<String> = line.trim_matches('|').split('|').map(|cell| cell.trim().to_owned()).collect();
        let name = backticked(&cells[0]).first().map(|name| (*name).to_owned()).unwrap_or_default();
        rows.push((name, cells));
    }
    rows
}

#[test]
fn the_files_reference_describes_the_files_as_they_are() {
    use std::sync::Arc;
    use tau_agent::AgentMessage;
    use tau_agent::session::{EntryKind, SESSION_FORMAT_VERSION, SessionEntry, SessionHeader};
    use tau_ai::{Usage, UserContent};
    use tau_coding::fsutil::FileLock;
    use tau_coding::paths::TauPaths;
    use tau_coding::trust::{TrustDecision, TrustStore};

    let reference = read("docs/reference/files.md");
    let text = prose(&reference);
    let names: Vec<&str> = backticked(&text);
    let named = |name: &str| names.contains(&name);

    // What Tau keeps in its home is listed under the name the code gives it.
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().canonicalize().unwrap().join(".tau");
    let paths = TauPaths::new(&home, home.with_file_name(".agents"));
    // What a file is called *in the page*, which spells paths with `/` the way every path in the
    // documentation does, and the way the code writes them on two of the three platforms. On the
    // third, `display` answers with `\`, and the same file would read as a name that is not
    // documented. The comparison is about names, not about spellings.
    let inside = |path: PathBuf| path.strip_prefix(&home).unwrap().display().to_string().replace(['\\'], "/");
    for file in [
        paths.config_file(),
        paths.state_file(),
        paths.credentials_file(),
        paths.trust_file(),
        paths.models_cache_file(),
        paths.local_models_file(),
        tau_coding::diagnostics::log_path(&paths),
    ] {
        assert!(named(&inside(file.clone())), "{} is not in the files reference", file.display());
    }
    for folder in [paths.sessions_dir(), paths.extensions_dir(), paths.user_themes_dir()] {
        assert!(names.iter().any(|name| name.split('/').next() == Some(inside(folder.clone()).as_str())), "{} is not in the files reference", folder.display());
    }

    // The lock files have the names the page gives them.
    std::fs::create_dir_all(&home).unwrap();
    for file in [paths.state_file(), paths.credentials_file(), paths.models_cache_file(), paths.local_models_file()] {
        drop(FileLock::acquire(&file).unwrap());
    }
    TrustStore::new(paths.trust_file()).set(&home, TrustDecision::Trusted).unwrap();
    let mut locks: Vec<String> = std::fs::read_dir(&home)
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".lock"))
        .collect();
    locks.sort();
    assert_eq!(locks, [".credentials.json.lock", ".local-models.json.lock", ".public-models.json.lock", ".state.json.lock", "trust.json.lock"]);
    for lock in &locks {
        assert!(named(lock), "{lock} is not in the files reference");
    }
    // A session's own lock file, beside the session.
    let sessions = home.join("sessions/some-project");
    let storage = tau_agent::session::JsonlSessionStorage::new(sessions.join("0b6d.jsonl"), None);
    let first = SessionEntry::new(None, EntryKind::Message { message: Arc::new(AgentMessage::user("hi")) });
    let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
    runtime.block_on(tau_agent::session::SessionStorage::append(&storage, &[first])).unwrap();
    let mut beside: Vec<String> = std::fs::read_dir(&sessions).unwrap().flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()).collect();
    beside.sort();
    assert_eq!(beside, [".0b6d.jsonl.lock", "0b6d.jsonl"]);
    assert!(named(".<session id>.jsonl.lock"));
    // Two more are taken where a test of the documentation cannot easily go; their names
    // are read from the code that takes them.
    assert!(read("crates/tau-coding/src/session/mod.rs").contains(".join(\"chosen-ids\")") && named("sessions/.chosen-ids.lock"));
    assert!(read("crates/tau-coding/src/provider_runtime.rs").contains("format!(\"oauth-{safe_name}\")") && named(".oauth-<login>.lock"));

    // The two example lines are a header and an entry.
    let examples = code_blocks(&reference, "json");
    assert_eq!(examples.len(), 2);
    let header: SessionHeader = serde_json::from_str(&examples[0]).unwrap();
    assert_eq!(header.version, SESSION_FORMAT_VERSION);
    let entry: SessionEntry = serde_json::from_str(&examples[1]).unwrap();
    assert!(matches!(entry.kind, EntryKind::Message { .. }));

    // Every entry type has a row, with the fields an entry of that type can have.
    let some = |text: &str| Some(text.to_owned());
    let samples = [
        EntryKind::Message { message: Arc::new(AgentMessage::user("hi")) },
        EntryKind::CustomMessage { custom_type: "note".to_owned(), content: UserContent::Text("x".to_owned()), display: true, details: json!({"a": 1}) },
        EntryKind::ModelChange { provider: some("p"), model: "m".to_owned() },
        EntryKind::ThinkingLevelChange { thinking_level: some("high") },
        EntryKind::Compaction {
            summary: "s".to_owned(),
            first_kept_entry_id: some("e"),
            tokens_before: Some(1),
            usage: Some(Usage::default()),
            provider: some("p"),
            model: some("m"),
            response_provider: some("r"),
            replaces_entry_ids: None,
        },
        EntryKind::BranchSummary {
            summary: "s".to_owned(),
            from_id: some("e"),
            usage: Some(Usage::default()),
            provider: some("p"),
            model: some("m"),
            response_provider: some("r"),
        },
        EntryKind::Label { target_id: "e".to_owned(), label: some("l") },
        EntryKind::SessionInfo { name: some("n"), cwd: some("/x"), created_at: Some(1) },
        EntryKind::Custom { custom_type: "t".to_owned(), data: json!({"a": 1}) },
    ];
    let section = reference.split("## Session files").nth(1).unwrap();
    let rows = rows_by_name(section);
    let unknown = serde_json::from_value::<EntryKind>(json!({"type": "no_such_type"})).unwrap_err().to_string();
    let types = expected_names(&unknown);
    assert!(types.len() >= samples.len(), "{types:?}");
    let mut sampled = Vec::new();
    for sample in samples {
        let written = serde_json::to_value(SessionEntry::new(None, sample)).unwrap();
        let object = written.as_object().unwrap();
        let name = object["type"].as_str().unwrap().to_owned();
        let (_, cells) =
            rows.iter().find(|(row, cells)| *row == name && cells.len() == 3).unwrap_or_else(|| panic!("the files reference has no row for {name}"));
        let fields: Vec<&str> = object.keys().map(String::as_str).filter(|key| !["id", "parentId", "timestamp", "type"].contains(key)).collect();
        let listed = backticked(&cells[1]);
        let mentioned = backticked(&cells[2]);
        for field in &fields {
            assert!(listed.contains(field) || mentioned.contains(field), "the row for {name} does not have the field {field}");
        }
        for field in &listed {
            assert!(fields.contains(field), "the row for {name} lists {field}, which such an entry never has");
        }
        sampled.push(name);
    }
    for name in &types {
        // `leaf` is only read from old files; the page says so in its text.
        assert!(sampled.contains(name) || (name == "leaf" && named("leaf")), "the entry type {name} is not in the files reference");
    }
    for (name, cells) in rows.iter().filter(|(_, cells)| cells.len() == 3) {
        assert!(types.contains(name), "{name} is in the files reference ({cells:?}) but is not an entry type");
    }
    // The fields every entry has.
    let common = rows_by_name(section).into_iter().filter(|(_, cells)| cells.len() == 2).map(|(name, _)| name).collect::<Vec<_>>();
    assert_eq!(common, ["id", "parentId", "timestamp", "type"]);
}

/// The code spans of one line: every run of text between two runs of the same number of
/// backticks, which is how Markdown delimits them. `backticked`, which splits on single
/// backticks, cannot see a span delimited by two of them, and a span that shows a reader the
/// source of a link is exactly the thing worth finding.
fn code_spans(line: &str) -> Vec<String> {
    let mut spans = Vec::new();
    let bytes: Vec<char> = line.chars().collect();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != '`' {
            index += 1;
            continue;
        }
        let mut length = 0;
        while index + length < bytes.len() && bytes[index + length] == '`' {
            length += 1;
        }
        let opening = index;
        let mut search = index + length;
        let mut closed = None;
        while search < bytes.len() {
            if bytes[search] == '`' {
                let mut run = 0;
                while search + run < bytes.len() && bytes[search + run] == '`' {
                    run += 1;
                }
                if run == length {
                    closed = Some(search);
                    break;
                }
                search += run;
                continue;
            }
            search += 1;
        }
        match closed {
            Some(end) => {
                spans.push(bytes[opening + length..end].iter().collect());
                index = end + length;
            }
            // An unclosed run is not a span; whatever follows is prose.
            None => index += length,
        }
    }
    spans
}

/// The shape of a Markdown page: a heading that starts on the line after a paragraph, a run of
/// blank lines wide enough to look like a hole where a section used to be, and a link written
/// inside a code span are all invisible to every tool in this chain. They render, they pass every
/// other test here, and the reader gets a page with a link that is literal text and a section whose
/// headings sit on top of each other.
///
/// This found three in one pass: a `[search](…)` wrapped in backticks, so it never became a link;
/// and a `## When saving fails` whose own text had been orphaned under a subsection that a later
/// edit had inserted above it, which is how a page ends up answering a question nobody asked.
#[test]
fn the_documents_are_markdown_that_renders_as_written() {
    let mut problems: Vec<String> = Vec::new();
    for file in markdown_files() {
        let source = std::fs::read_to_string(&file).unwrap();
        let relative = file.strip_prefix(root()).unwrap().display().to_string();
        let mut inside_fence = false;
        let mut blanks = 0;
        for (number, line) in source.lines().enumerate() {
            let number = number + 1;
            if line.trim_start().starts_with("```") {
                inside_fence = !inside_fence;
                blanks = 0;
                continue;
            }
            if inside_fence {
                continue;
            }
            if line.trim().is_empty() {
                blanks += 1;
                if blanks == 3 {
                    problems.push(format!("{relative}:{number}: three blank lines in a row"));
                }
                continue;
            }
            // A heading with a paragraph above it: valid CommonMark, and the sign of a section
            // that was inserted without the blank line its neighbours have.
            if line.starts_with('#') && number > 1 && !source.lines().nth(number - 2).unwrap_or("").trim().is_empty() {
                problems.push(format!("{relative}:{number}: heading {line:?} starts with no blank line above it"));
            }
            // A link inside one code span is text, not a link. `backticked` takes every other
            // run between backticks, which is exactly the span a reader would see as code.
            for span in code_spans(line) {
                if span.contains("](") && span.contains('[') {
                    problems.push(format!("{relative}:{number}: a link is inside a code span: {span:?}"));
                }
            }
            blanks = 0;
        }
    }
    assert!(problems.is_empty(), "these documents need a blank line or a link let out of its backticks:\n{}", problems.join("\n"));
}

/// Every environment variable the program reads is a variable the documentation names.
///
/// A variable is a name the person has to know. When it is read by a call three crates away, the
/// documentation can go silent about it, and a silent variable is one nobody can use. Two were
/// found this way the day this check was written: the host an account login binds its callback to,
/// which is the difference between a login that finishes and one that sits waiting inside WSL2 or a
/// container, and the browser the `browser` example starts.
///
/// What it cannot see is a name assembled at runtime. The proxy variables are held in a table of
/// `(names, scope)` pairs and iterated, and the home directory is read through a `cfg!` that picks
/// `HOME` or `USERPROFILE`; both are listed in the references by hand, next to the ones this walk
/// proves.
#[test]
fn every_variable_tau_reads_is_a_variable_the_documents_name() {
    let mut reads: Vec<(String, String)> = Vec::new();
    // Every package of the workspace: `crates/*` and `extensions/*`, each with a `src`.
    let mut stack: Vec<PathBuf> = Vec::new();
    for group in ["crates", "extensions"] {
        let Ok(entries) = std::fs::read_dir(root().join(group)) else { continue };
        for entry in entries.flatten() {
            let source = entry.path().join("src");
            if source.is_dir() {
                stack.push(source);
            }
        }
    }
    while let Some(directory) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            // A `tests` module, or a `tests.rs`, is not code the program runs.
            if path.is_dir() {
                if !path.file_name().is_some_and(|name| name == "tests") {
                    stack.push(path);
                }
                continue;
            }
            if path.extension().is_none_or(|extension| extension != "rs") || path.file_name().is_some_and(|name| name == "tests.rs") {
                continue;
            }
            let file = path.strip_prefix(root()).unwrap().display().to_string();
            let mut source = std::fs::read_to_string(&path).unwrap();
            // The workspace keeps an inline test module last, so cutting there is enough.
            if let Some(start) = source.find("#[cfg(test)]") {
                source.truncate(start);
            }
            // `dotted` tells a read from a write: the same `env("` that opens `env("AWS_PROFILE")`,
            // the credential chain's own helper, also opens `.env("CARGO_TARGET_DIR", target)` on a
            // `Command`, which hands a variable to a child rather than asking for one.
            let named = |source: &str, pattern: &str, dotted: bool, reads: &mut Vec<(String, String)>| {
                let mut from = 0;
                while let Some(found) = source[from..].find(pattern) {
                    let preceded_by_dot = source[..found].ends_with('.') || source[..found].ends_with(':');
                    let start = from + found + pattern.len();
                    let Some(end) = source[start..].find('"') else { break };
                    let name = &source[start..start + end];
                    let counted = preceded_by_dot == dotted;
                    if counted && !name.is_empty() && name.chars().all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_') {
                        reads.push((name.to_owned(), file.to_string()));
                    }
                    from = start + end + 1;
                }
            };
            for (pattern, dotted) in [("env::var(\"", true), ("env::var_os(\"", true), ("env(\"", false), ("home_file(\"", false)] {
                named(&source, pattern, dotted, &mut reads);
            }
            // A name held in a constant is read through the constant.
            for line in source.lines().filter(|line| line.contains("_ENV:") && line.contains('"')) {
                let Some(start) = line.find('"') else { continue };
                let Some(end) = line[start + 1..].find('"') else { continue };
                reads.push((line[start + 1..start + 1 + end].to_owned(), file.clone()));
            }
        }
    }

    let mut names: Vec<(String, Vec<String>)> = Vec::new();
    for (name, file) in reads {
        match names.iter_mut().find(|(found, _)| *found == name) {
            Some((_, files)) => {
                if !files.contains(&file) {
                    files.push(file);
                }
            }
            None => names.push((name, vec![file])),
        }
    }
    names.sort();
    assert!(names.len() > 10, "only {} variables were found in the code: the walk is broken", names.len());

    let documents: String = markdown_files().iter().map(|file| std::fs::read_to_string(file).unwrap()).collect::<Vec<_>>().join("\n");
    // A name inside a longer one is not that name: `HOME` appears in `TAU_HOME`, and only the
    // second of the two is read by `paths.rs`.
    let named = |name: &str| {
        documents.match_indices(name).any(|(at, _)| {
            let before = documents[..at].chars().next_back();
            let after = documents[at + name.len()..].chars().next();
            !before.is_some_and(|ch| ch.is_ascii_uppercase() || ch == '_' || ch.is_ascii_digit())
                && !after.is_some_and(|ch| ch.is_ascii_uppercase() || ch == '_' || ch.is_ascii_digit())
        })
    };
    let missing: Vec<String> = names.iter().filter(|(name, _)| !named(name)).map(|(name, files)| format!("{name}, read by {}", files.join(", "))).collect();
    assert!(missing.is_empty(), "these environment variables are read by the program and named by no document:\n{}", missing.join("\n"));
}
