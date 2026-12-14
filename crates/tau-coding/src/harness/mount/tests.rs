use std::fs;

use tau_agent::{AgentTool, AgentToolResult};

use super::*;
use crate::harness::components::tests::full;
use crate::harness::is_harness_like;

fn tool(name: &str) -> AgentTool {
    AgentTool::new(name, "A tool, for what a harness can mount.", serde_json::json!({ "type": "object" }), |_arguments, _context| async {
        Ok(AgentToolResult::text("ok"))
    })
}

#[test]
fn mounting_turns_files_into_the_things_a_session_reads() {
    let root = tempfile::tempdir().unwrap();
    full(root.path());
    let mount = Mount::load(root.path()).unwrap();
    let expected_source = format!("{}/system-prompt.md", root.path().display().to_string().replace('\\', "/"));
    assert_eq!(mount.system_prompt, Some(("You are an agent.".to_owned(), expected_source)));
    let titles: Vec<&str> = mount.sections.iter().map(|section| section.title.as_deref().unwrap_or_default()).collect();
    assert_eq!(titles, ["Guardrails", "Memory", "Tool guidance", "Scripts"]);
    assert!(mount.sections[0].body.contains("Never delete a file you have not read."));
    assert!(mount.sections[1].body.contains("edge-2"));
    assert!(mount.sections[2].body.contains("Prefer `read` over `cat`."));
    assert!(mount.sections[3].body.contains("`scripts/check.sh`: Fails when the build directory is missing."));
    assert_eq!(mount.skills_dirs(), vec![root.path().join("skills")]);
    assert_eq!(mount.scripts().len(), 1);
    assert!(mount.describe().contains("B always on"));
    assert!(mount.diagnostics.is_empty(), "{:?}", mount.diagnostics);
}

#[test]
fn a_harness_that_carries_nothing_mounts_as_nothing() {
    let root = tempfile::tempdir().unwrap();
    let mount = Mount::load(root.path()).unwrap();
    assert!(mount.system_prompt.is_none() && mount.sections.is_empty() && mount.skills_dirs().is_empty());
    // Nothing to mount is not "nothing to say": the same error `tau harness validate` gives, so a
    // session and a check of the same directory agree.
    assert_eq!(mount.diagnostics.len(), 1, "{:?}", mount.diagnostics);
    assert_eq!(mount.diagnostics[0].severity, Severity::Error);
    assert!(mount.diagnostics[0].message.contains("none of the eight components"), "{:?}", mount.diagnostics);
    assert!(!is_harness_like(root.path()), "an empty directory is not the shape of a harness");
    fs::write(root.path().join("guardrails.md"), "One rule.\n").unwrap();
    assert!(is_harness_like(root.path()));
    // The scripts section is only there when there are scripts to pay for.
    let mount = Mount::load(root.path()).unwrap();
    assert_eq!(mount.sections.len(), 1);
    assert_eq!(mount.sections[0].title.as_deref(), Some("Guardrails"));
}

#[test]
fn what_a_run_cannot_mount_is_said_rather_than_left_out() {
    let root = tempfile::tempdir().unwrap();
    full(root.path());
    let names = ["keep-secrets".to_owned(), "subagents".to_owned()];
    let spelt: Vec<&str> = names.iter().map(String::as_str).collect();

    // Nothing in the run answers to `keep-secrets`, and nothing can delegate to the auditor.
    let mut mount = Mount::load(root.path()).unwrap();
    mount.check(Availability { tools: &[tool("read")], extensions: &[] });
    let messages: Vec<String> = mount.diagnostics.iter().map(|note| note.message.clone()).collect();
    assert!(messages.iter().any(|message| message.contains("`keep-secrets`") && message.contains("not in this build")), "{messages:?}");
    assert!(messages.iter().any(|message| message.contains("subagent definition") && message.contains("nothing in this run can delegate")), "{messages:?}");

    // With the extension that delegates, and the extension the plugin names, both are silent.
    let mut mounted = Mount::load(root.path()).unwrap();
    mounted.check(Availability { tools: &[tool("read"), tool("subagent")], extensions: &spelt });
    assert!(mounted.diagnostics.is_empty(), "{:?}", mounted.diagnostics);
    assert_eq!((mounted.plugins.len(), mounted.subagents.len()), (1, 1));
}
