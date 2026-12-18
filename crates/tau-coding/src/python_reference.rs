//! What this version has in common with the Python version, word for word, held to that
//! version's source.
//!
//! `tests/fixtures/python_reference.json` is made from a checkout of the Python version by
//! `tests/fixtures/python_reference.py`, which reads its source files and runs none of
//! them. The tests here compare this version with it: the prompts, the four tools as the
//! model sees them, the names of the slash commands and of the RPC commands, and the
//! provider catalog. When one of them fails, either the text here was changed, and
//! `docs/upstream.md` has to say so, or the fixture was made from another release.

use std::path::Path;
use std::sync::Arc;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tau_agent::{AgentMessage, AgentTool, AgentToolResult, BranchSummaryMessage, CompactionSummaryMessage, ToolContext, convert_to_llm};
use tau_ai::JsonObject;
use tau_ai::convert::hex;

use crate::catalog::Catalog;
use crate::commands::BUILTIN_COMMANDS;
use crate::compaction::{BRANCH_SUMMARY_PREAMBLE, SUMMARIZATION_SYSTEM_PROMPT, branch_prompt, compaction_prompt};
use crate::context_files::ContextFile;
use crate::session::run::{SESSION_NAME_SYSTEM_PROMPT, session_name_request};
use crate::skills::Skill;
use crate::system_prompt::{DocsPaths, SystemPromptOptions, build_system_prompt, collect_guidelines};
use crate::tools::{ToolEnv, coding_tools};

fn reference() -> Value {
    serde_json::from_str(include_str!("../tests/fixtures/python_reference.json")).unwrap_or_else(|error| panic!("{error}"))
}

fn text<'a>(value: &'a Value, what: &str) -> &'a str {
    value.as_str().unwrap_or_else(|| panic!("the fixture has no text for {what}"))
}

fn texts(value: &Value) -> Vec<&str> {
    value.as_array().map(|items| items.iter().filter_map(Value::as_str).collect()).unwrap_or_default()
}

#[test]
fn the_fixture_is_of_the_release_the_differences_page_names() {
    let source = &reference()["source"];
    let page = include_str!("../../../docs/upstream.md");
    let (release, commit) = (text(&source["release"], "release"), text(&source["commit"], "commit"));
    assert!(page.contains(&format!("release {release} of the Python version (commit `{}`)", &commit[..7])), "{release} {commit}");
}

#[test]
fn the_requests_for_summaries_and_names_are_the_python_versions() {
    let reference = reference();
    let prompts = &reference["prompts"];
    let of = |name: &str| text(&prompts[name], name).to_owned();

    // One system prompt for both kinds of summary, as there: its two constants are one text.
    assert_eq!(SUMMARIZATION_SYSTEM_PROMPT, of("summarizationSystem"));
    assert_eq!(SUMMARIZATION_SYSTEM_PROMPT, of("branchSummarySystem"));

    // The instructions stand after the conversation, and are that version's to the letter.
    let asked = compaction_prompt(None, &[], None, 10_000);
    assert_eq!(asked.strip_prefix("<conversation>\n(no messages)\n</conversation>\n\n"), Some(of("summarization").as_str()));
    let updated = compaction_prompt(Some("EARLIER"), &[], Some("  the tests  "), 10_000);
    let after = "<conversation>\n(no messages)\n</conversation>\n\n<previous-summary>\nEARLIER\n</previous-summary>\n\n";
    assert_eq!(updated.strip_prefix(after), Some(format!("{}\n\nAdditional focus: the tests", of("updateSummarization")).as_str()));
    let branch = branch_prompt(&[], None, false, 10_000);
    assert_eq!(branch.strip_prefix("<conversation>\n(no messages)\n</conversation>\n\n"), Some(of("branchSummary").as_str()));
    assert!(branch_prompt(&[], Some("the tests"), false, 10_000).ends_with(&format!("{}\n\nAdditional focus: the tests", of("branchSummary"))));
    assert!(branch_prompt(&[], Some("only this"), true, 10_000).ends_with("</conversation>\n\nonly this"));
    assert_eq!(BRANCH_SUMMARY_PREAMBLE, of("branchSummaryPreamble"));

    assert_eq!(SESSION_NAME_SYSTEM_PROMPT, of("sessionNameSystem"));
    assert_eq!(session_name_request("FIRST MESSAGE"), of("sessionNameRequest"));

    // How a summary reads to the model.
    let summaries = [
        Arc::new(AgentMessage::CompactionSummary(CompactionSummaryMessage { summary: "SUMMARY".into(), tokens_before: 0, timestamp: 1 })),
        Arc::new(AgentMessage::BranchSummary(BranchSummaryMessage { summary: "SUMMARY".into(), from_id: String::new(), timestamp: 1 })),
    ];
    let read: Vec<String> = convert_to_llm(&summaries).iter().map(|message| message.text()).collect();
    assert_eq!(read, [of("compactionSummaryForModel"), of("branchSummaryForModel")]);
}

/// A text of the Python version with its values put in: `{name}` stands where one goes.
fn filled(template: &str, values: &[(&str, &str)]) -> String {
    values.iter().fold(template.to_owned(), |text, (name, value)| text.replace(&format!("{{{name}}}"), value))
}

/// What the Python version's `escape` does to a text that goes between tags.
fn escaped(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

#[test]
fn the_system_prompt_is_the_python_versions_but_for_the_paragraph_about_the_documentation() {
    let reference = reference();
    let theirs = &reference["prompts"]["systemPrompt"];
    let of = |name: &str| text(&theirs[name], name).to_owned();
    let parts = texts(&theirs["parts"]);
    assert_eq!(parts.len(), 3, "{parts:?}");

    // A session with everything a prompt can have: the four tools, two files of project
    // instructions, and three skills, one without a description and one the model is not
    // told about.
    let tools = coding_tools(&ToolEnv::new("/work"));
    let context_files = [
        ContextFile { path: "/home/ada/.tau/AGENTS.md".into(), content: "Be brief.".to_owned() },
        ContextFile { path: "/work/A&B/AGENTS.md".into(), content: "Indent with <tab>.".to_owned() },
    ];
    let skill = |name: &str, description: Option<&str>, hidden: bool| Skill {
        name: name.to_owned(),
        path: format!("/skills/{name}/SKILL.md").into(),
        content: String::new(),
        description: description.map(str::to_owned),
        disable_model_invocation: hidden,
    };
    let skills = [skill("review", Some("Review a <change>"), false), skill("hidden", Some("Not listed"), true), skill("deploy", None, false)];
    let options = SystemPromptOptions {
        cwd: Path::new("/work"),
        tools: &tools,
        skills: &skills,
        context_files: &context_files,
        current_date: "2026-11-30",
        ..SystemPromptOptions::default()
    };
    let ours = build_system_prompt(&options).text;

    // The same prompt, put together from the Python version's texts in its order.
    let their_tools: Vec<&Value> = reference["tools"].as_array().into_iter().flatten().collect();
    let tool_lines: Vec<String> = their_tools
        .iter()
        .map(|tool| filled(&of("toolLine"), &[("tool.name", text(&tool["name"], "name")), ("tool.prompt_snippet", text(&tool["promptSnippet"], "snippet"))]))
        .collect();
    // Bash and no tool for looking around: the first of the two guidelines about bash. Then
    // what each tool says, then the general ones. None is said twice.
    let mut guidelines = vec![texts(&theirs["bashGuidelines"])[0]];
    guidelines.extend(their_tools.iter().flat_map(|tool| texts(&tool["promptGuidelines"])));
    guidelines.extend(texts(&theirs["generalGuidelines"]));
    let mut said = std::collections::HashSet::new();
    guidelines.retain(|guideline| said.insert(*guideline));
    assert_eq!(texts(&theirs["generalGuidelines"]).len(), 9);
    let guideline_lines: Vec<String> = guidelines.iter().map(|guideline| filled(&of("guidelineLine"), &[("guideline", guideline)])).collect();
    let head = format!("{}{}{}{}", parts[0], tool_lines.join("\n"), parts[1], guideline_lines.join("\n"));

    let instructions = &theirs["projectInstructions"];
    let context: String = context_files
        .iter()
        .enumerate()
        .map(|(place, file)| {
            let prefix = if place == 0 { text(&instructions["first"], "first") } else { "" };
            let suffix = text(&instructions[if place + 1 == context_files.len() { "last" } else { "between" }], "suffix");
            let path = escaped(&file.path.display().to_string());
            let values =
                [("prefix", prefix), ("escape(context_file.path)", path.as_str()), ("context_file.content", file.content.as_str()), ("suffix", suffix)];
            filled(text(&instructions["each"], "each"), &values)
        })
        .collect();
    let listed = &theirs["skills"];
    let shown = [&skills[2], &skills[0]];
    let skill_list: String = shown
        .iter()
        .enumerate()
        .map(|(place, skill)| {
            let before = text(&listed[if place == 0 { "first" } else { "between" }], "before");
            let after = if place + 1 == shown.len() { text(&listed["last"], "last") } else { "" };
            let description = escaped(skill.description.as_deref().unwrap_or(text(&listed["noDescription"], "noDescription")));
            let (name, location) = (escaped(&skill.name), escaped(&skill.path.display().to_string()));
            let values = [("escape(skill.name)", name.as_str()), ("escape(description)", description.as_str()), ("escape(str(skill.path))", location.as_str())];
            let lines: Vec<String> = texts(&listed["lines"]).iter().map(|line| filled(line, &values)).collect();
            format!("{before}{}{after}", lines.join("\n"))
        })
        .collect();
    let date = filled(&of("date"), &[("current_date.isoformat()", "2026-11-30")]);
    let tail = format!("{context}{skill_list}{date}{}", filled(&of("workingDirectory"), &[("cwd", "/work")]));
    assert_eq!(ours, format!("{head}{tail}"));

    // With Tau's documentation on the machine, the paragraph about it stands where the
    // Python version's stands: after the third fixed part. The paragraph itself is this
    // version's, which docs/upstream.md says.
    let docs = DocsPaths { readme: "/tau/README.md".into(), docs: "/tau/docs".into(), examples: "/tau/extensions".into() };
    let with_docs = build_system_prompt(&SystemPromptOptions { docs: Some(&docs), ..options }).text;
    let paragraph = with_docs.strip_prefix(&format!("{head}{}", parts[2])).and_then(|rest| rest.strip_suffix(&tail)).unwrap_or_else(|| panic!("{with_docs}"));
    assert!(paragraph.starts_with("Tau documentation (read only when the user asks about Tau itself") && !paragraph.contains("\n\n"), "{paragraph}");

    // Without tools the list says so. With a tool for looking around, the other guideline
    // about bash is the first one.
    let bare = build_system_prompt(&SystemPromptOptions { cwd: Path::new("/work"), current_date: "2026-11-30", ..SystemPromptOptions::default() }).text;
    assert!(bare.starts_with(&format!("{}{}{}", parts[0], of("noTools"), parts[1])), "{bare}");
    let grep =
        AgentTool::new(
            "grep",
            "Search.",
            json!({"type": "object"}),
            |_arguments: JsonObject, _context: ToolContext| async move { Ok(AgentToolResult::text("")) },
        );
    let mut with_grep = tools.clone();
    with_grep.push(grep);
    assert_eq!(collect_guidelines(&with_grep, &[])[0], texts(&theirs["bashGuidelines"])[1]);
}

/// A schema without the bounds this version adds, and those bounds as `argument key=value`.
fn without_bounds(schema: &Value, at: &str, bounds: &mut Vec<String>) -> Value {
    match schema {
        Value::Object(fields) => {
            let mut plain = serde_json::Map::new();
            for (key, value) in fields {
                if ["minimum", "minItems", "minLength", "exclusiveMinimum", "maximum", "maxItems", "maxLength", "exclusiveMaximum"].contains(&key.as_str()) {
                    bounds.push(format!("{at} {key}={value}"));
                } else {
                    // The name of an argument is the last key before its schema.
                    let below = if at.ends_with("properties") || at.is_empty() { key.clone() } else { format!("{at}.{key}") };
                    plain.insert(key.clone(), without_bounds(value, if key == "properties" { "properties" } else { &below }, bounds));
                }
            }
            Value::Object(plain)
        }
        other => other.clone(),
    }
}

/// Remove from `schema` any argument not in `reference`, recording each dropped name. This
/// version's added arguments (a way to feed a command its input) are kept out of the compared
/// schema and re-listed by the test as documented divergences.
fn without_added_arguments(schema: &Value, reference: &Value, found: &mut Vec<String>) -> Value {
    let mut schema = schema.clone();
    if let (Some(fields), Some(theirs)) = (schema.get_mut("properties").and_then(Value::as_object_mut), reference.get("properties").and_then(Value::as_object))
    {
        let extra: Vec<String> = fields.keys().filter(|name| !theirs.contains_key(name.as_str())).cloned().collect();
        for name in &extra {
            fields.remove(name);
            found.push(name.clone());
        }
    }
    schema
}

#[test]
fn the_four_tools_read_to_the_model_as_the_python_versions_do() {
    let reference = reference();
    let tools = coding_tools(&ToolEnv::new("/work"));
    let theirs = reference["tools"].as_array().cloned().unwrap_or_default();
    assert_eq!(tools.iter().map(|tool| tool.name.as_str()).collect::<Vec<_>>(), theirs.iter().map(|tool| text(&tool["name"], "name")).collect::<Vec<_>>());
    let mut bounds = Vec::new();
    let mut added_arguments = Vec::new();
    for (tool, theirs) in tools.iter().zip(&theirs) {
        assert_eq!(tool.description, text(&theirs["description"], "description"), "{}", tool.name);
        assert_eq!(tool.prompt_snippet.as_deref(), theirs["promptSnippet"].as_str(), "{}", tool.name);
        assert_eq!(tool.prompt_guidelines, texts(&theirs["promptGuidelines"]), "{}", tool.name);
        let mut added = Vec::new();
        let mut dropped = Vec::new();
        let schema = without_added_arguments(&Value::Object(tool.parameters.clone()), &theirs["inputSchema"], &mut dropped);
        for name in dropped {
            added_arguments.push(format!("{} adds {name}", tool.name));
        }
        let plain = without_bounds(&schema, "", &mut added);
        assert_eq!(plain, theirs["inputSchema"], "the arguments of {}", tool.name);
        bounds.extend(added.into_iter().map(|bound| format!("{} {bound}", tool.name)));
    }
    // What this version's schemas say beyond that: the bounds and the added arguments that
    // docs/upstream.md lists.
    bounds.sort();
    assert_eq!(
        bounds,
        [
            "bash command minLength=1",
            "bash timeout exclusiveMinimum=0",
            "bash timeout maximum=86400",
            "edit edits minItems=1",
            "read limit minimum=1",
            "read offset minimum=0"
        ]
    );
    added_arguments.sort();
    assert_eq!(added_arguments, ["bash adds input"]);
    // The page as running text: a sentence may be broken over two lines there.
    let page = include_str!("../../../docs/upstream.md").split_whitespace().collect::<Vec<_>>().join(" ");
    for said in [
        "an offset of at least 0",
        "a limit of at least 1",
        "at least one edit",
        "a command that is not empty",
        "a timeout above 0",
        "a timeout of at most a day",
        "an input argument",
    ] {
        assert!(page.contains(said), "docs/upstream.md does not list the bound: {said}");
    }
}

#[test]
fn the_slash_and_rpc_commands_are_the_python_versions_and_the_page_names_the_rest() {
    let reference = reference();
    // The page as running text: a sentence may be broken over two lines there.
    let page = include_str!("../../../docs/upstream.md").split_whitespace().collect::<Vec<_>>().join(" ");

    let mut theirs: Vec<&str> = Vec::new();
    for command in reference["slashCommands"].as_array().into_iter().flatten() {
        theirs.push(text(&command["name"], "name"));
        theirs.extend(texts(&command["aliases"]));
    }
    let ours: Vec<&str> = BUILTIN_COMMANDS.iter().flat_map(|command| std::iter::once(command.name).chain(command.aliases.iter().copied())).collect();
    let missing: Vec<&&str> = theirs.iter().filter(|name| !ours.contains(name)).collect();
    assert!(missing.is_empty(), "missing Python slash commands: {missing:?}");
    // The other way round: a name that is only here is one the page gives.
    let mut only_here: Vec<&str> = ours.iter().copied().filter(|name| !theirs.contains(name)).collect();
    only_here.sort_unstable();
    assert_eq!(
        only_here,
        [
            "?",
            "context",
            "copy",
            "edit",
            "favorites",
            "find",
            "fork",
            "harness",
            "help",
            "label",
            "later",
            "queue",
            "resources",
            "retry",
            "status",
            "think",
            "thinking",
            "trust"
        ]
    );
    for name in &only_here {
        assert!(page.contains(&format!("`/{name}`")), "docs/upstream.md does not name /{name}, which only this version has");
    }

    let ours = crate::rpc::command_names();
    let theirs = texts(&reference["rpcCommands"]);
    assert_eq!(theirs.len(), 27);
    let missing: Vec<&&str> = theirs.iter().filter(|name| !ours.iter().any(|ours| ours == *name)).collect();
    assert!(missing.is_empty(), "RPC commands of the Python version that are not here: {missing:?}");
    let mut only_here: Vec<&str> = ours.iter().map(String::as_str).filter(|name| !theirs.contains(name)).collect();
    only_here.sort_unstable();
    assert_eq!(only_here, ["branch", "export", "extension_ui_response", "reload", "run_command", "set_label"]);
    for name in &only_here {
        assert!(page.contains(&format!("`{name}`")), "docs/upstream.md does not name the RPC command {name}, which only this version has");
    }
}

/// The fixture is what the script makes of the Python version's source. This needs that
/// source and Python, so it runs only when asked for:
///
/// ```text
/// TAU_PYTHON_SOURCE=/path/to/tau cargo test -p tau-coding --lib -- --ignored the_fixture_is_what_the_script
/// ```
#[test]
#[ignore = "needs a checkout of the Python version in TAU_PYTHON_SOURCE, and python3"]
fn the_fixture_is_what_the_script_makes_of_the_python_versions_source() {
    let source = std::env::var_os("TAU_PYTHON_SOURCE").unwrap_or_else(|| panic!("set TAU_PYTHON_SOURCE to a checkout of huggingface/tau"));
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/python_reference.py");
    let made = std::process::Command::new("python3").arg(script).arg(source).output().unwrap_or_else(|error| panic!("python3: {error}"));
    assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
    assert_eq!(String::from_utf8_lossy(&made.stdout), include_str!("../tests/fixtures/python_reference.json"));
}

#[test]
fn the_catalog_is_the_python_versions_with_bedrock_added() {
    let reference = reference();
    let ours = include_str!("../data/catalog.toml");
    // Everything from the first setting to where the Bedrock section begins.
    let start = ours.find("schema_version").unwrap_or_else(|| panic!("the catalog has no schema_version"));
    let end = ours.find("\n[[providers]]\nname = \"bedrock\"").unwrap_or_else(|| panic!("the catalog has no Bedrock section"));
    let digest = hex(&Sha256::digest(&ours.as_bytes()[start..end]));
    assert_eq!(digest, text(&reference["catalog"]["bodySha256"], "the catalog's digest"), "the catalog is no longer the Python version's data");
    let providers = Catalog::builtin().map(|catalog| catalog.providers.len()).unwrap_or_default();
    assert_eq!(json!(providers), json!(reference["catalog"]["providers"].as_u64().unwrap_or_default() + 1), "its providers, and Bedrock");
    // Bedrock is the last section, and the only one that is not from there.
    assert!(!ours[end + 1..].trim_start_matches("[[providers]]").contains("[[providers]]"));
}
