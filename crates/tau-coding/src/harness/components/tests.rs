use std::fs;
use std::path::Path;

use super::*;

fn write_file(root: &Path, path: &str, text: &str) {
    let target = root.join(path);
    fs::create_dir_all(target.parent().unwrap()).unwrap();
    fs::write(target, text).unwrap();
}

/// A harness with one of every kind of component, small enough to read in one go. The
/// mount tests build their fixture from here, so the two suites agree about what a
/// well-formed harness is.
pub(crate) fn full(root: &Path) -> Harness {
    write_file(root, "system-prompt.md", "You are an agent.\n");
    write_file(root, "guardrails.md", "Never delete a file you have not read.\n");
    write_file(root, "memory.md", "- the deploy target is `edge-2`\n");
    write_file(root, "tool-guidance.md", "Prefer `read` over `cat`.\n");
    write_file(root, "skills/deploy/SKILL.md", "---\ndescription: Ship a build to the target\n---\n# Deploy\n1. Run `scripts/check.sh`.\n");
    write_file(
        root,
        "subagents/auditor/AGENT.md",
        "---\ndescription: Read the diff and say what is wrong with it\ntools: read, bash\nmax-turns: 8\n---\nLook at the change.\n",
    );
    write_file(root, "scripts/check.sh", "#!/bin/sh\n# Fails when the build directory is missing.\ntest -d build\n");
    write_file(root, "plugin/keep-secrets.md", "---\nextension: keep-secrets\ndescription: Refuse to read a private file\n---\n");
    Harness::open(root).unwrap()
}

/// The same eight components, named the way Table 5 of the paper names them. Shared with the
/// mount tests, so the two suites agree about what an upstream-shaped tree is.
pub(crate) fn write_upstream_tree(root: &Path) {
    write_file(root, "systemprompt.md", "You are an agent.\n");
    write_file(root, "guardrails.md", "Never delete a file you have not read.\n");
    write_file(root, "LongTermMEMORY.md", "- the deploy target is `edge-2`\n");
    write_file(root, "tool_descriptions/tool_guidance.md", "Prefer `read` over `cat`.\n");
    write_file(root, "skills/deploy/SKILL.md", "---\ndescription: Ship a build to the target\n---\n# Deploy\n1. Run `scripts/check.py`.\n");
    write_file(root, "sub_agents/auditor/AGENT.md", "---\ndescription: Read the diff and say what is wrong with it\n---\nLook at the change.\n");
    write_file(root, "scripts/check.py", "#!/usr/bin/env python3\nraise SystemExit(0)\n");
    write_file(root, "plugin/tracing.ts", "export default { name: \"tracing\" };\n");
}

#[test]
fn a_harness_written_in_the_papers_spelling_mounts() {
    // Table 5 names `systemprompt.md`, `LongTermMEMORY.md`, `tool_descriptions/tool_guidance.md`,
    // `sub_agents/<n>/AGENT.md` and `plugin/<name>.ts`. A directory of those files is the same eight
    // components — the released trees from that work, and anything an OpenCode or AHE harness already
    // has, should mount here rather than validate as an empty directory.
    let root = tempfile::tempdir().unwrap();
    write_upstream_tree(root.path());
    let harness = Harness::open(root.path()).unwrap();

    let kinds: Vec<ComponentKind> = harness.components().iter().map(|component| component.kind).collect();
    assert_eq!(
        kinds,
        [
            ComponentKind::SystemPrompt,
            ComponentKind::Guardrails,
            ComponentKind::Memory,
            ComponentKind::ToolGuidance,
            ComponentKind::Skill,
            ComponentKind::Subagent,
            ComponentKind::Script,
            ComponentKind::Plugin,
        ],
        "all eight, from the upstream names"
    );
    let errors: Vec<String> = harness.validate().into_iter().filter(|note| note.severity == Severity::Error).map(|note| note.format()).collect();
    assert!(errors.is_empty(), "an upstream tree is not invalid: {errors:?}");
    assert!(harness.components().iter().any(|component| component.path == "tool_descriptions/tool_guidance.md"), "nested path recorded as written");
    assert!(harness.components().iter().any(|component| component.path == "sub_agents/auditor/AGENT.md"));
    assert!(harness.of_kind(ComponentKind::Memory).iter().any(|component| component.path == "LongTermMEMORY.md"));

    // The always-on cost counts the nested tool text too, or the number the diff is built on lies.
    let cost = harness.cost();
    assert!(cost.always_on_bytes > 0, "{cost:?}");
    assert_eq!(harness.always_on().len(), 4, "four files are in context on every request");
}

#[test]
fn a_plugin_that_is_code_is_said_to_be_inert_rather_than_asked_for_front_matter() {
    // Demanding `extension:` from a TypeScript file is a rule about a format that never carried one. The
    // truthful report is that Tau compiles extensions in, so this file changes nothing when the harness
    // mounts — a warning, because the harness still runs, and not an error, because nothing is broken.
    let root = tempfile::tempdir().unwrap();
    write_upstream_tree(root.path());
    let harness = Harness::open(root.path()).unwrap();
    let notes = harness.validate();
    assert!(
        notes
            .iter()
            .any(|note| note.severity == Severity::Warning && note.message.contains("tracing.ts") && note.message.contains("loads extensions at build time")),
        "{:?}",
        notes.iter().map(|note| note.format()).collect::<Vec<_>>()
    );
    assert!(!notes.iter().any(|note| note.message.contains("tracing.ts names no extension")), "the old error is gone");

    // A Markdown plugin that names nothing is still an error: that one was meant to name an extension.
    write_file(root.path(), "plugin/forgotten.md", "---\ndescription: middleware\n---\n");
    let errors: Vec<String> =
        Harness::open(root.path()).unwrap().validate().into_iter().filter(|note| note.severity == Severity::Error).map(|note| note.format()).collect();
    assert!(errors.iter().any(|error| error.contains("forgotten.md names no extension")), "{errors:?}");
}

#[test]
fn two_names_for_one_component_is_reported_and_the_canonical_one_wins() {
    // Accepting an alias means a tree can carry both spellings, usually by accident of copying. Reading
    // them as two components would double the always-on cost and hand the model the same rule twice;
    // picking one silently would hide which. So: use Tau's spelling, and say so.
    let root = tempfile::tempdir().unwrap();
    write_file(root.path(), "system-prompt.md", "Canonical.\n");
    write_file(root.path(), "systemprompt.md", "Upstream.\n");
    let harness = Harness::open(root.path()).unwrap();
    assert_eq!(harness.of_kind(ComponentKind::SystemPrompt).len(), 1, "one system prompt, whichever way it is spelt");
    assert_eq!(harness.text("system-prompt.md").unwrap(), "Canonical.\n");
    let warnings: Vec<String> = harness.validate().into_iter().filter(|note| note.severity == Severity::Warning).map(|note| note.format()).collect();
    assert!(warnings.iter().any(|warning| warning.contains("the other ignored")), "{warnings:?}");
}

#[test]
fn init_writes_taus_own_spelling_not_the_alias() {
    // Aliases are accepted, not adopted: a harness `init` writes has to be readable by a person who
    // learned Tau's names, and the guide documents those.
    let root = tempfile::tempdir().unwrap();
    let created = Harness::init(&root.path().join("harness")).unwrap();
    let names: Vec<String> = created.components().iter().map(|component| component.path.clone()).collect();
    assert!(names.contains(&"system-prompt.md".to_owned()) && !names.iter().any(|name| name.contains("systemprompt")), "{names:?}");
    assert!(names.contains(&"memory.md".to_owned()), "{names:?}");
}

#[test]
fn a_directory_of_components_is_read_as_one_harness() {
    let root = tempfile::tempdir().unwrap();
    let harness = full(root.path());
    let kinds: Vec<ComponentKind> = harness.components().iter().map(|component| component.kind).collect();
    assert_eq!(
        kinds,
        [
            ComponentKind::SystemPrompt,
            ComponentKind::Guardrails,
            ComponentKind::Memory,
            ComponentKind::ToolGuidance,
            ComponentKind::Skill,
            ComponentKind::Subagent,
            ComponentKind::Script,
            ComponentKind::Plugin,
        ],
        "the eight components are not all found: {kinds:?}"
    );
    assert_eq!(harness.of_kind(ComponentKind::Skill)[0].name.as_deref(), Some("deploy"));
    assert_eq!(harness.of_kind(ComponentKind::Script)[0].description.as_deref(), Some("Fails when the build directory is missing."));
    // A plugin is named by the file without its `.md`, the way a skill is named by its directory:
    // `plugin/keep-secrets.md` *is* the keep-secrets plugin, and the extension it mounts has the
    // same name.
    assert_eq!(harness.of_kind(ComponentKind::Plugin)[0].name.as_deref(), Some("keep-secrets"));
    assert_eq!(harness.plugins()[0].name, "keep-secrets");
    assert!(harness.problems().is_empty(), "a well-formed harness reports: {:?}", harness.problems());
}

#[test]
fn the_always_on_files_are_what_every_request_pays_for() {
    let root = tempfile::tempdir().unwrap();
    let harness = full(root.path());
    let cost = harness.cost();
    let expected: u64 =
        ["system-prompt.md", "guardrails.md", "memory.md", "tool-guidance.md"].iter().map(|name| fs::metadata(root.path().join(name)).unwrap().len()).sum();
    assert_eq!(cost.always_on_bytes, expected);
    assert_eq!(cost.always_on_files, 4);
    assert_eq!((cost.on_demand, cost.own_context, cost.in_loop), (1, 1, 1));
    // A skill, a script, a subagent and a plugin cost nothing until they are used.
    assert!(cost.format().contains("1 on demand"));
}

#[test]
fn a_name_spelt_the_other_way_is_found_and_said_out_loud() {
    let root = tempfile::tempdir().unwrap();
    write_file(root.path(), "MEMORY.md", "- a fact\n");
    let harness = Harness::open(root.path()).unwrap();
    assert_eq!(harness.of_kind(ComponentKind::Memory).len(), 1, "the memory component was not read");
    assert_eq!(harness.memory().as_deref(), Some("- a fact"));
    let note = harness.problems().iter().find(|note| note.message.contains("case-sensitive"));
    assert!(note.is_some(), "a case-sensitive file system would not find this file, and nothing says so");
}

#[test]
fn a_file_that_is_not_a_component_is_reported_not_mounted() {
    let root = tempfile::tempdir().unwrap();
    write_file(root.path(), "README.md", "Some prose about the folder.\n");
    write_file(root.path(), "notes/loose.md", "Nothing reads this.\n");
    let harness = Harness::open(root.path()).unwrap();
    assert!(harness.components().is_empty());
    assert_eq!(harness.problems().len(), 2, "{:?}", harness.problems());
    assert!(harness.problems().iter().all(|note| note.message.contains("not one of the eight components")));
}

#[test]
fn a_skill_without_its_file_is_a_directory_that_does_not_exist() {
    let root = tempfile::tempdir().unwrap();
    write_file(root.path(), "skills/deploy/notes.md", "There is no SKILL.md here.\n");
    write_file(root.path(), "skills/loose.md", "A skill is a directory.\n");
    let harness = Harness::open(root.path()).unwrap();
    assert!(harness.of_kind(ComponentKind::Skill).is_empty());
    assert_eq!(harness.problems().len(), 2, "{:?}", harness.problems());
}

#[test]
fn an_empty_harness_is_a_harness_with_nothing_in_it() {
    let root = tempfile::tempdir().unwrap();
    let harness = Harness::open(root.path()).unwrap();
    assert!(harness.components().is_empty());
    assert_eq!(harness.cost(), Cost::default());
    assert!(harness.system_prompt().is_none());
    // Empty is not benign: it is the reading a mistyped directory gives.
    let notes = harness.validate();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert_eq!(notes[0].severity, Severity::Error);
    assert!(notes[0].message.contains("none of the eight components"), "{}", notes[0].message);
    assert_eq!(harness.label(), root.path().file_name().unwrap().to_string_lossy());
}

#[test]
fn opening_says_which_directory_was_not_a_harness() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("a-file.md");
    fs::write(&file, "x").unwrap();
    assert!(Harness::open(root.path().join("nope")).unwrap_err().0.contains("no harness at"));
    assert!(Harness::open(&file).unwrap_err().0.contains("is not a directory"));
}

#[test]
fn a_component_bigger_than_text_is_data() {
    let root = tempfile::tempdir().unwrap();
    let big = "x".repeat(MAX_COMPONENT_BYTES as usize + 10);
    write_file(root.path(), "guardrails.md", &big);
    let harness = Harness::open(root.path()).unwrap();
    assert_eq!(harness.of_kind(ComponentKind::Guardrails).len(), 1, "the component is still listed");
    assert_eq!(harness.components()[0].bytes, big.len() as u64);
    assert!(harness.guardrails().is_none(), "the placeholder is not the harness's text");
    assert!(harness.problems().iter().any(|note| note.message.contains("carried as data")), "{:?}", harness.problems());
}

#[test]
fn a_copy_is_the_same_harness_in_a_different_place() {
    let root = tempfile::tempdir().unwrap();
    let original = full(root.path());
    let elsewhere = tempfile::tempdir().unwrap();
    let destination = elsewhere.path().join("copy");
    let copy = original.copy_to(&destination).unwrap();
    assert_eq!(copy.files(), original.files(), "the copy lost a file");
    assert!(copy.diff(&original).is_empty());
    assert_eq!(copy.cost(), original.cost());
    // Editing the copy does not reach the original: a proposal has to be separable from what it
    // came from, or the reference run and the probe are the same run.
    fs::write(destination.join("guardrails.md"), "Something else.\n").unwrap();
    let changed = Harness::open(&destination).unwrap();
    assert!(!changed.diff(&original).is_empty());
    assert!(original.diff(&Harness::open(root.path()).unwrap()).is_empty());
    assert!(original.copy_to(&destination).is_err(), "a copy is not written over an existing harness");
}

#[test]
fn a_harness_is_never_copied_inside_itself() {
    let root = tempfile::tempdir().unwrap();
    let harness = full(root.path());
    let inside = root.path().join("skills/candidate");
    let error = harness.copy_to(&inside).unwrap_err().0;
    assert!(error.contains("is inside the harness"), "{error}");
    assert!(!inside.exists() || std::fs::read_dir(&inside).unwrap().next().is_none(), "nothing was written before the refusal");
}

#[test]
fn a_diff_names_every_file_that_differs_and_what_it_costs() {
    let root = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let base = full(root.path());
    let candidate_dir = elsewhere.path().join("candidate");
    base.copy_to(&candidate_dir).unwrap();
    let guardrails_before = fs::metadata(root.path().join("guardrails.md")).unwrap().len() as i64;
    let memory_before = fs::metadata(root.path().join("memory.md")).unwrap().len() as i64;
    let guardrails_after = "Two rules now.\nAnd one more.\n";
    fs::write(candidate_dir.join("guardrails.md"), guardrails_after).unwrap();
    fs::write(candidate_dir.join("scripts/plan.sh"), "#!/bin/sh\n# A new helper.\n").unwrap();
    fs::remove_file(candidate_dir.join("memory.md")).unwrap();
    fs::write(candidate_dir.join("skills/deploy/check.py"), "A helper inside a skill counts too.\n").unwrap();
    let candidate = Harness::open(&candidate_dir).unwrap();

    let diff = base.diff(&candidate);
    let paths: Vec<&str> = diff.changes.iter().map(|change| change.path.as_str()).collect();
    assert_eq!(paths, ["guardrails.md", "memory.md", "scripts/plan.sh", "skills/deploy/check.py"], "{paths:?}");
    assert_eq!(diff.changes[0].kind, ChangeKind::Changed);
    assert_eq!(diff.changes[1].kind, ChangeKind::Removed);
    assert_eq!(diff.changes[2].component, Some(ComponentKind::Script));
    assert_eq!(diff.changes[3].component, None, "a skill's helper belongs to the skill, which did not itself change");
    assert_eq!(diff.touched(), [ComponentKind::Guardrails, ComponentKind::Memory, ComponentKind::Script]);
    let expected = guardrails_after.len() as i64 - guardrails_before - memory_before;
    assert_eq!(diff.always_on_delta, expected, "only the always-on files move the cost");
    assert_eq!(candidate.diff(&base).always_on_delta, -diff.always_on_delta, "the same difference read backwards is the same size, signed the other way");
    assert!(base.diff(&base).is_empty() && base.diff(&base).format().contains("identical"));
    assert!(diff.format().contains("guardrails.md") && diff.format().contains("always-on cost"));
}

#[test]
fn an_unreachable_skill_is_an_error_because_it_will_never_be_opened() {
    let root = tempfile::tempdir().unwrap();
    write_file(root.path(), "system-prompt.md", "You are an agent.\n");
    write_file(root.path(), "skills/hidden/SKILL.md", "---\ndescription: Never offered\ndisable-model-invocation: true\n---\nDo the thing.\n");
    let harness = Harness::open(root.path()).unwrap();
    let notes = harness.validate();
    let error = notes.iter().find(|note| note.severity == Severity::Error).unwrap_or_else(|| panic!("{notes:?}"));
    assert!(error.message.contains("nothing will ever open it"), "{}", error.message);

    // Naming it in an always-on file is what makes it exist.
    write_file(root.path(), "guardrails.md", "When deploying, load the `hidden` skill.\n");
    let harness = Harness::open(root.path()).unwrap();
    assert!(!harness.validate().iter().any(|note| note.message.contains("nothing will ever open it")), "{:?}", harness.validate());
}

#[test]
fn a_script_that_is_not_there_is_an_error_wherever_it_is_named() {
    let root = tempfile::tempdir().unwrap();
    write_file(root.path(), "system-prompt.md", "Always run `scripts/check.sh` first.\n");
    // Named twice among the always-on files: they are searched as one body of text, and two
    // sentences asking for the same missing script are one problem.
    write_file(root.path(), "guardrails.md", "Never ship without `scripts/check.sh`.\n");
    write_file(root.path(), "skills/deploy/SKILL.md", "---\ndescription: Ship it\n---\nRun `scripts/check.sh` and `scripts/local.sh`.\n");
    write_file(root.path(), "skills/deploy/scripts/local.sh", "#!/bin/sh\n# Beside the skill, so it exists.\n");
    let harness = Harness::open(root.path()).unwrap();
    let errors: Vec<String> = harness.validate().iter().filter(|note| note.severity == Severity::Error).map(|note| note.message.clone()).collect();
    assert_eq!(errors.len(), 2, "one dangling script, named in two places: {errors:?}");
    assert!(errors.iter().all(|error| error.contains("scripts/check.sh")), "{errors:?}");
    assert!(!errors.iter().any(|error| error.contains("local.sh")), "the skill's own helper was not found: {errors:?}");

    write_file(root.path(), "scripts/check.sh", "#!/bin/sh\n# Now it is there.\n");
    let harness = Harness::open(root.path()).unwrap();
    assert!(!harness.validate().iter().any(|note| note.message.contains("which is not in this harness")), "{:?}", harness.validate());
}

#[test]
fn a_template_brace_and_an_empty_file_are_said_but_do_not_stop_the_run() {
    let root = tempfile::tempdir().unwrap();
    write_file(root.path(), "system-prompt.md", "Hello {{ name }}.\n");
    write_file(root.path(), "guardrails.md", "\n");
    let harness = Harness::open(root.path()).unwrap();
    let notes = harness.validate();
    assert!(notes.iter().any(|note| note.message.contains("template placeholder")), "{notes:?}");
    assert!(notes.iter().any(|note| note.message.contains("costs a slot")), "{notes:?}");
    assert!(notes.iter().all(|note| note.severity != Severity::Error), "these are warnings: {notes:?}");
}

#[test]
fn a_plugin_and_a_subagent_that_say_nothing_are_caught() {
    let root = tempfile::tempdir().unwrap();
    write_file(root.path(), "plugin/mystery.md", "# A plugin\n");
    write_file(root.path(), "subagents/helper/AGENT.md", "\n");
    write_file(root.path(), "plugin/code.ts", "export default {}\n");
    let harness = Harness::open(root.path()).unwrap();
    let notes = harness.validate();
    assert!(notes.iter().any(|note| note.message.contains("names no extension")), "{notes:?}");
    assert!(notes.iter().any(|note| note.message.contains("no description")), "{notes:?}");
    // Changed on purpose here. Tau cannot load TypeScript at run time — extensions are compiled into the
    // binary — so this file used to be an error: nobody should believe they had mounted middleware. But
    // Table 5's C8 *is* `plugin/<name>.ts`, so an upstream tree carries these legitimately, and calling
    // the paper's own format invalid meant `tau harness validate` exited 1 on a tree that is fine. It is a
    // warning now, and the message still says the file changes nothing when the harness mounts — which is
    // the misunderstanding the error existed to prevent.
    let inert = notes.iter().any(|note| note.severity == Severity::Warning && note.message.contains("code.ts") && note.message.contains("changes nothing"));
    assert!(inert, "a code plugin is named and said to be inert: {notes:?}");
    assert!(!notes.iter().any(|note| note.severity == Severity::Error && note.message.contains("code.ts")), "{notes:?}");
    // Both are plugin components now: the declaration that mounts an extension, and the upstream-style
    // code file that is inert here. `plugins()` still reports only what names an extension, which is what
    // a caller asking "what will act in my tool loop?" needs.
    assert_eq!(harness.of_kind(ComponentKind::Plugin).len(), 2, "both files are read as plugins");
    // Neither names an extension here: `mystery.md` is the mistake this test is about, and `code.ts` is
    // code, which is not asked to. Counting them apart is what keeps "two plugin components" from
    // meaning "two things acting in the tool loop".
    assert_eq!(harness.plugins().iter().filter(|declaration| declaration.extension.is_some()).count(), 0, "nothing here mounts");
    assert!(harness.subagents()[0].description.is_none());
}

#[test]
fn definitions_carry_what_a_delegation_needs() {
    let root = tempfile::tempdir().unwrap();
    let harness = full(root.path());
    let auditor = &harness.subagents()[0];
    assert_eq!((auditor.name.as_str(), auditor.description.as_deref()), ("auditor", Some("Read the diff and say what is wrong with it")));
    assert_eq!(auditor.tools.as_deref(), Some(&["read".to_owned(), "bash".to_owned()][..]));
    assert_eq!(auditor.max_turns, Some(8));
    assert_eq!(auditor.brief, "Look at the change.");
    assert_eq!(harness.plugins()[0].extension.as_deref(), Some("keep-secrets"));
    let declared = Harness::open(root.path()).unwrap();
    assert!(declared.validate().is_empty(), "{:?}", declared.validate());
}

#[test]
fn a_skeleton_harness_writes_and_reads_back() {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("harness");
    let harness = Harness::init(&directory).unwrap();
    assert_eq!(harness.components().len(), 4, "the four always-on files, and nothing in the empty directories");
    assert_eq!(harness.cost().always_on_files, 4);
    assert!(harness.validate().is_empty(), "{:?}", harness.validate());
    // D.1: an on-demand directory holds "a placeholder that names the lever; the placeholder is what lets
    // the editor discover a component exists". That is why this is a readable `README.md` and not an empty
    // `.gitkeep`: a session that lists the directory has to see the lever is there and what shape it takes.
    let placeholder = fs::read_to_string(directory.join("skills/README.md")).unwrap();
    assert!(placeholder.contains("SKILL.md"), "it names the shape: {placeholder}");
    assert!(placeholder.contains("description"), "and the field that makes it work: {placeholder}");
    for kind in ["subagents", "scripts", "plugin"] {
        assert!(directory.join(format!("{kind}/README.md")).is_file(), "{kind} has no placeholder");
    }
    assert!(harness.of_kind(ComponentKind::Skill).is_empty(), "a placeholder is not a skill");
    assert!(harness.of_kind(ComponentKind::Script).is_empty(), "a README is not a runnable helper");
    // Written over a harness that is already someone's work: refused, and their files stand.
    let again = Harness::init(&directory);
    assert!(again.is_err() && again.unwrap_err().0.contains("not written over"));
    assert!(harness.system_prompt().is_some() && harness.guardrails().is_some());
}
