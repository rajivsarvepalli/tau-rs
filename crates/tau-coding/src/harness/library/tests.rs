//! The library as a store: what parses, what merges, what retrieval shows, and what the counters
//! mean. The counters are the part this module exists for — the prose is a claim, the counters are
//! what happened — so most of these tests are about who is allowed to move them.

use super::*;
use std::fs;

fn entry(slug: &str, kind: Kind, when: &str, applied: usize, delivered: usize) -> Entry {
    Entry {
        slug: slug.to_owned(),
        kind,
        component: "guardrails".to_owned(),
        when: when.to_owned(),
        body: format!("A {kind}-shaped lesson about {when}."),
        evidence: vec!["ledger-2024@step-1".to_owned()],
        applied,
        delivered,
        note: String::new(),
    }
}

/// A harness on disk, to adopt. Two components is enough to prove the tree came with it.
fn tree_at(root: &std::path::Path) -> std::path::PathBuf {
    let harness = root.join("adopted");
    fs::create_dir_all(harness.join("skills/totals")).unwrap();
    fs::write(harness.join("guardrails.md"), "Re-read the file you just wrote before answering.\n").unwrap();
    fs::write(harness.join("skills/totals/SKILL.md"), "---\nname: totals\ndescription: Add up a column\n---\n\nSum the column, then write the total.\n")
        .unwrap();
    harness
}

#[test]
fn an_adopted_entry_keeps_the_harness_and_the_index_says_where_it_is() {
    // The paper's library is a library of harnesses, not of notes about them: "executable components
    // are retained rather than summarised as prose" (D.2). A paragraph saying an earlier task used a
    // checklist cannot be copied; the tree can.
    let root = tempfile::tempdir().unwrap();
    let library = Library::create(&root.path().join("lib")).unwrap();
    let slug = library.adopt("ledger-2024", &tree_at(root.path()), "cue: a task that adds up a column", "Add the totals to totals.md").unwrap();

    assert_eq!(slug, "ledger-2024");
    assert!(library.ships_a_tree("ledger-2024"), "the harness itself is in the entry");
    assert_eq!(fs::read_to_string(library.tree_dir("ledger-2024").join("guardrails.md")).unwrap(), "Re-read the file you just wrote before answering.\n");
    assert!(library.tree_dir("ledger-2024").join("skills/totals/SKILL.md").is_file(), "a whole skill directory, not a description of one");

    let entry = library.get("ledger-2024").unwrap();
    assert_eq!(entry.kind, Kind::Adoption);
    assert!(entry.when.contains("adds up a column"), "retrieval matches on `when`: {entry:?}");
    let index = fs::read_to_string(library.index_path()).unwrap();
    assert!(index.contains("ledger-2024") && index.contains("ships `harness/`"), "the index names the path: {index}");
    // The digest is what a step actually reads, so the path has to be in it.
    let digest = library.digest(&crate::harness::library::query_words("totals column ledger"), 4);
    assert!(digest.contains("Its harness is at"), "{digest}");
    assert!(digest.contains("harness"), "{digest}");
}

#[test]
fn a_step_is_handed_the_library_harnesses_as_files_it_can_read() {
    // Staging is the difference between "an earlier task adopted a harness" and a directory the session
    // can open. This checks the files land where the digest says they do.
    let root = tempfile::tempdir().unwrap();
    let library = Library::create(&root.path().join("lib")).unwrap();
    library.adopt("ledger-2024", &tree_at(root.path()), "cue: when adding up a column", "Add the totals").unwrap();
    let chosen = library.consult(&crate::harness::library::query_words("totals column"), 4);
    let into = root.path().join("run/context/library");
    let staged = library.stage_trees(&chosen, &into).unwrap();

    assert_eq!(staged, ["ledger-2024"]);
    assert!(into.join("ledger-2024/harness/guardrails.md").is_file(), "copied where the digest points");
    assert!(into.join("ledger-2024/harness/skills/totals/SKILL.md").is_file());
    let digest = library.digest_for(&chosen, Some(&into));
    assert!(digest.contains("context/library/ledger-2024/harness"), "the digest names the staged path: {digest}");
}

#[test]
fn adopting_twice_over_the_same_task_replaces_the_tree_and_keeps_the_counters() {
    // Round three's successor is the task's adopted harness, not a second entry beside round two's.
    // Two trees under one slug would leave a reader unable to say which one the counters describe.
    let root = tempfile::tempdir().unwrap();
    let library = Library::create(&root.path().join("lib")).unwrap();
    library.adopt("ledger", &tree_at(root.path()), "first", "Add the totals").unwrap();
    library.reinforce(&["ledger".to_owned()], true).unwrap();
    let before = library.get("ledger").unwrap();
    assert_eq!((before.applied, before.delivered), (1, 1), "{before:?}");

    let second = root.path().join("adopted2");
    fs::create_dir_all(&second).unwrap();
    fs::write(second.join("guardrails.md"), "Second version.\n").unwrap();
    library.adopt("ledger", &second, "second", "Add the totals").unwrap();

    let after = library.get("ledger").unwrap();
    assert_eq!((after.applied, after.delivered), (1, 1), "the counters survive a re-adoption: {after:?}");
    assert_eq!(fs::read_to_string(library.tree_dir("ledger").join("guardrails.md")).unwrap(), "Second version.\n");
    assert!(!library.tree_dir("ledger").join("skills").exists(), "the earlier tree is replaced, not merged on top of");
}

#[test]
fn a_tree_with_nothing_in_it_is_refused() {
    // An entry that advertises a harness and ships an empty directory teaches a later step to distrust
    // the index, which is worse than not filing it.
    let root = tempfile::tempdir().unwrap();
    let library = Library::create(&root.path().join("lib")).unwrap();
    let empty = root.path().join("empty");
    fs::create_dir_all(&empty).unwrap();
    assert!(library.adopt("nothing", &empty, "", "a task").is_err());
    assert!(library.get("nothing").is_none(), "a refused adoption files nothing");
}

#[test]
fn a_library_written_before_entries_shipped_trees_is_still_read() {
    // The old form is a bare `entries/<slug>.md`. Real libraries on real machines are shaped like that,
    // and a store that silently drops them on upgrade is a store that forgets what was learned.
    let root = tempfile::tempdir().unwrap();
    let library = Library::create(&root.path().join("lib")).unwrap();
    let legacy = library.entry_legacy("reopen-the-file");
    fs::write(&legacy, "---\nslug: reopen-the-file\nkind: invariant\ncomponent: guardrails\nwhen: the run answered unchecked\napplied: 4\ndelivered: 3\n---\n\nRe-open the file.\n").unwrap();

    let (entries, broken) = library.list();
    assert_eq!(entries.len(), 1, "the flat file is an entry: {broken:?}");
    assert_eq!(entries[0].applied, 4);
    assert!(!library.ships_a_tree("reopen-the-file"), "and it has no tree, which is fine");

    // The first write migrates it, so one slug has exactly one home from then on.
    library.reinforce(&["reopen-the-file".to_owned()], true).unwrap();
    assert!(!legacy.exists(), "the flat file is gone once the entry has been written");
    assert_eq!(library.get("reopen-the-file").unwrap().applied, 5, "and its counter is the one that moved");
    let (entries, _) = library.list();
    assert_eq!(entries.len(), 1, "one entry, not the same lesson twice");
}

#[test]
fn the_attribution_table_is_read_row_by_row_and_a_verdict_is_never_optimistic() {
    // Prompt 6 makes the edit rows a first-class artifact, kept even when every row is `confounded`: "a
    // confounded row is a useful record; an invented attribution poisons the library for every later task".
    let text = r#"
<edits>
component: guardrails.md
candidates: invariant-1, domain-2
change: added a rule to re-read the artifact
observed: invariant-1 opened totals.md at turn 4 and corrected the sum
verdict: helped

component: memory.md
candidates: domain-1
change: named the amount column
observed: nothing distinguishes the two runs
verdict: no observed effect
</edits>
"#;
    let (rows, problems) = parse_edits(text);
    assert_eq!(problems, Vec::<String>::new(), "{problems:?}");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].verdict, Verdict::Helped);
    assert_eq!(rows[0].candidates, ["invariant-1", "domain-2"]);
    assert_eq!(rows[1].verdict, Verdict::NoObservedEffect);

    // A verdict word we do not know becomes `confounded`, never `helped`. The failure this guards is a row
    // that reads as established when nothing isolated it.
    assert_eq!(Verdict::parse("definitely helped a lot"), Verdict::Confounded);
    assert_eq!(Verdict::parse("Helped"), Verdict::Helped);
    assert_eq!(Verdict::parse("no effect"), Verdict::NoObservedEffect);
    assert_eq!(Verdict::parse(""), Verdict::Confounded);
}

#[test]
fn a_row_with_no_component_is_a_problem_and_not_a_row() {
    // The component is how the row gets acted on later; a table with a blank first column is worse than a
    // shorter table.
    let (rows, problems) = parse_edits("<edits>\nchange: something vague\nverdict: helped\n</edits>");
    assert!(rows.is_empty(), "{rows:?}");
    // One complaint per orphan field, each naming the line: a single "the table is malformed" would leave
    // the next reader to find which of the two lines to fix.
    assert_eq!(problems.len(), 2, "{problems:?}");
    assert!(problems.iter().all(|problem| problem.contains("before any component")), "{problems:?}");
}

#[test]
fn the_experience_block_is_the_one_durable_lesson_and_no_entry_is_honestly_nothing() {
    let text = "<experience>\ncue: a deliverable that reconciles two key sets\nlesson: reconcile before aggregating\nevidence: rows 1-2\nconfidence: medium, one rollout\n</experience>";
    let (cue, lesson, evidence, confidence) = parse_experience(text).expect("a lesson");
    assert!(cue.contains("reconciles two key sets"), "{cue}");
    assert!(lesson.contains("reconcile before aggregating"), "{lesson}");
    assert!(evidence.contains("rows 1-2") && confidence.contains("one rollout"));

    // The prompt offers NO_ENTRY as the honest answer, and the library records no entry rather than an
    // empty one.
    assert!(parse_experience("<experience>\ncue: NO_ENTRY\n</experience>").is_none());
    assert!(parse_experience("no block at all").is_none());
    assert!(parse_experience("<experience>\nconfidence: low\n</experience>").is_none(), "a confidence with no lesson is not a lesson");
}

#[test]
fn the_table_is_filed_beside_the_tree_it_describes() {
    let root = tempfile::tempdir().unwrap();
    let library = Library::create(&root.path().join("lib")).unwrap();
    library.adopt("ledger-2024", &tree_at(root.path()), "cue: reconciling keys", "Add the totals").unwrap();
    let rows = vec![
        EditRow {
            component: "guardrails.md".into(),
            candidates: vec!["invariant-1".into()],
            change: "re-read the artifact".into(),
            observed: "opened totals.md at turn 4".into(),
            verdict: Verdict::Helped,
        },
        EditRow {
            component: "memory.md".into(),
            candidates: vec!["domain-1".into()],
            change: "named the amount column".into(),
            observed: "nothing separates the runs".into(),
            verdict: Verdict::Confounded,
        },
    ];
    let path = library.record_edits("ledger-2024", "ledger-2024@step-1", &rows).unwrap().unwrap();
    assert_eq!(path, library.entry_dir("ledger-2024").join(EDITS), "beside the tree, not in `entries/` prose");
    let written = fs::read_to_string(&path).unwrap();
    assert!(written.contains("ledger-2024@step-1"), "{written}");
    assert!(written.contains("**guardrails.md**") && written.contains("helped"), "{written}");
    assert!(written.contains("confounded"), "{written}");
    assert!(written.contains("1 helped, 1 confounded"), "the tally is the first thing to read: {written}");
    assert_eq!(library.edits("ledger-2024").unwrap(), written);

    // No rows is not a file: an empty table would read as "nothing was changed" rather than "nothing was said".
    assert!(library.record_edits("nothing", "nothing@step-1", &[]).unwrap().is_none());
    assert!(!library.entry_dir("nothing").join(EDITS).exists());
}

#[test]
fn the_experience_cue_becomes_the_retrieval_key_of_the_adopted_entry() {
    // The reflector writes `cue:` as the generalisable shape; filing the task's request instead would
    // retrieve this tree by its proper name and nothing else.
    let root = tempfile::tempdir().unwrap();
    let library = Library::create(&root.path().join("lib")).unwrap();
    let experience = "---\nkind: adoption\n---\n\ncue: a deliverable that reconciles two named key sets\nlesson: reconcile first\n";
    library.adopt("ledger", &tree_at(root.path()), experience, "Add the totals to totals.md from ledger.csv").unwrap();
    let entry = library.get("ledger").unwrap();
    assert!(entry.when.contains("reconciles two named key sets"), "the cue won: {:?}", entry.when);
    assert!(!entry.when.contains("ledger.csv"), "the task's own facts are not a retrieval key: {:?}", entry.when);
}

#[test]
fn an_entry_renders_and_parses_back_with_its_counters() {
    let original = entry("reopen-the-file", Kind::Invariant, "the run answered without checking what it wrote", 7, 6);
    let text = original.render();
    let read = Entry::parse("reopen-the-file", &text).unwrap();
    assert_eq!(read.slug, "reopen-the-file");
    assert_eq!(read.kind, Kind::Invariant);
    assert_eq!(read.component, "guardrails");
    assert_eq!(read.applied, 7);
    assert_eq!(read.delivered, 6);
    assert_eq!(read.evidence, ["ledger-2024@step-1"]);
    assert!(read.holds(), "six of seven held: {:?}", read.summary());
}

#[test]
fn an_entry_without_a_when_is_refused_because_it_could_never_be_found() {
    let text = "---\nslug: mute\nkind: domain\ncomponent: memory\n---\n\nA lesson nobody will be shown.\n";
    let error = Entry::parse("mute", text).unwrap_err();
    assert!(error.contains("can never be retrieved"), "{error}");
}

#[test]
fn a_kind_that_is_not_one_of_the_three_is_said_rather_than_guessed() {
    let text = "---\nslug: odd\nkind: vibes\nwhen: always\n---\n\nBody.\n";
    let error = Entry::parse("odd", text).unwrap_err();
    assert!(error.contains("invariant, domain or trap"), "{error}");
    assert_eq!(Kind::parse("Domain"), Some(Kind::Domain));
    assert_eq!(Kind::parse("rejected"), Some(Kind::Trap));
}

#[test]
fn a_library_lists_what_it_can_read_and_says_what_it_cannot() {
    let root = tempfile::tempdir().unwrap();
    let library = Library::create(root.path()).unwrap();
    library.add(&entry("reopen-the-file", Kind::Invariant, "the run answered unchecked", 3, 3)).unwrap();
    library.add(&entry("sum-the-right-column", Kind::Domain, "a ledger has an amount column", 2, 1)).unwrap();
    fs::write(library.entries().join("broken.md"), "no front matter at all\n").unwrap();

    let (entries, broken) = library.list();
    assert_eq!(entries.len(), 2, "{entries:?}");
    assert_eq!(broken.len(), 1, "the unreadable file is reported, not skipped silently: {broken:?}");
    assert!(broken[0].contains("broken.md"), "{broken:?}");

    // The index is materialised when the library changes; reading it after dropping a file into the
    // directory by hand would read the old one, so regenerate the way `add` does.
    library.write_index().unwrap();
    let index = fs::read_to_string(library.index_path()).unwrap();
    assert!(index.contains("reopen-the-file [invariant] (3/3 held)"), "{index}");
    assert!(index.contains("Unreadable"), "{index}");
    // The trap group is absent when there are no traps, rather than an empty heading.
    assert!(!index.contains("**trap**"), "{index}");
}

#[test]
fn the_same_lesson_learned_twice_becomes_one_entry_with_both_sources() {
    let root = tempfile::tempdir().unwrap();
    let library = Library::create(root.path()).unwrap();
    library.add(&entry("reopen-the-file", Kind::Invariant, "the run answered unchecked", 0, 0)).unwrap();
    library
        .add(&Entry {
            evidence: vec!["attendance-may@step-2".to_owned()],
            body: "Reopen it.".to_owned(),
            ..entry("reopen-the-file", Kind::Invariant, "the run answered unchecked", 0, 0)
        })
        .unwrap();

    let (entries, _) = library.list();
    assert_eq!(entries.len(), 1, "two files would mean the counters measure nothing");
    assert_eq!(entries[0].evidence, ["ledger-2024@step-1", "attendance-may@step-2"], "{:?}", entries[0].evidence);
    assert!(entries[0].body.contains("Reopen it."), "the second wording is kept, not dropped");
}

#[test]
fn retrieval_shows_only_the_entries_that_speak_to_the_task() {
    let root = tempfile::tempdir().unwrap();
    let library = Library::create(root.path()).unwrap();
    library.add(&entry("reopen-the-file", Kind::Invariant, "the run answered without checking the file it wrote", 9, 9)).unwrap();
    library.add(&entry("ledger-columns", Kind::Domain, "a ledger has an amount column that is not the first", 4, 4)).unwrap();
    library.add(&entry("never-mind", Kind::Trap, "adding a skill for a one-line answer", 1, 0)).unwrap();

    let words = query_words("Add up the amounts in ledger.csv and write the total to totals.md");
    let found = library.consult(&words, 2);
    let slugs: Vec<&str> = found.iter().map(|entry| entry.slug.as_str()).collect();
    // The entry that speaks to a ledger comes first; second place goes to the lesson that has held,
    // not to the trap that has not. The third is cut by the limit, which is the point of having one:
    // an editor's context is not a warehouse. Nothing is *excluded* for failing to match a word, on
    // purpose: a library that says nothing to a step is a library that never gets consulted.
    assert_eq!(slugs, ["ledger-columns", "reopen-the-file"], "{slugs:?}");
    let digest = library.digest(&words, 5);
    assert!(digest.contains("`ledger-columns`"), "{digest}");
    assert!(digest.find("never-mind").unwrap() > digest.find("reopen-the-file").unwrap(), "{digest}");
    assert!(digest.contains("`never-mind` — trap"), "the digest says which kind each entry is: {digest}");
}

#[test]
fn an_entry_that_matches_no_word_still_ranks_by_what_happened_to_it() {
    let root = tempfile::tempdir().unwrap();
    let library = Library::create(root.path()).unwrap();
    library.add(&entry("zebra", Kind::Invariant, "something about zebras", 8, 8)).unwrap();
    library.add(&entry("aardvark", Kind::Invariant, "something about aardvarks", 8, 2)).unwrap();
    let found = library.consult(&query_words("nothing here mentions either animal"), 5);
    assert_eq!(found.iter().map(|entry| entry.slug.as_str()).collect::<Vec<_>>(), ["zebra", "aardvark"], "no words matched, so reliance alone ordered them");
}

#[test]
fn an_empty_library_says_so_in_the_digest_rather_than_leaving_a_blank_section() {
    let root = tempfile::tempdir().unwrap();
    let library = Library::create(root.path()).unwrap();
    let digest = library.digest(&query_words("anything at all"), 5);
    assert!(digest.contains("library is empty"), "{digest}");
    assert!(fs::read_to_string(library.index_path()).unwrap().contains("nothing learned yet"));
}

#[test]
fn retiring_an_entry_moves_it_and_says_why() {
    let root = tempfile::tempdir().unwrap();
    let library = Library::create(root.path()).unwrap();
    library.add(&entry("reopen-the-file", Kind::Invariant, "the run answered unchecked", 9, 1)).unwrap();
    let path = library.retire("reopen-the-file", "tried nine times, held once").unwrap();

    // The entry moves as a unit: `retired/<slug>/`, holding `EXPERIENCE.md` and, when it had one, the
    // harness beside it.
    assert!(path.is_dir(), "an entry is a directory now: {}", path.display());
    assert_eq!(path.file_name().unwrap().to_string_lossy(), "reopen-the-file");
    assert_eq!(path.parent().unwrap().file_name().unwrap().to_string_lossy(), "retired");
    assert!(library.get("reopen-the-file").is_none(), "a retired entry is not in the index");
    let retired = Entry::parse("reopen-the-file", &fs::read_to_string(path.join(EXPERIENCE)).unwrap()).unwrap();
    assert_eq!(retired.note, "tried nine times, held once");
    assert!(!fs::read_to_string(library.index_path()).unwrap().contains("reopen-the-file"));
    assert!(library.retire("nope", "gone").is_err(), "retiring a name that is not there is an error");
}

#[test]
fn counters_move_only_from_a_step_record_and_only_upwards() {
    let root = tempfile::tempdir().unwrap();
    let library = Library::create(root.path()).unwrap();
    library.add(&entry("reopen-the-file", Kind::Invariant, "the run answered unchecked", 3, 3)).unwrap();

    let cited = cited_in(&["kept -> guardrails -> it checked".to_owned(), "applied -> reopen-the-file -> the reference run answered unchecked".to_owned()]);
    assert_eq!(cited, ["reopen-the-file"]);
    let updated = library.reinforce(&cited, true).unwrap();
    assert_eq!(updated, ["reopen-the-file: 4 applied, 4 delivered"], "{updated:?}");
    assert_eq!(library.get("reopen-the-file").unwrap().applied, 4);

    // A successor that produced nothing counts as an application, not as a failure.
    library.reinforce(&cited_in(&["applied -> reopen-the-file -> because".to_owned()]), false).unwrap();
    let after = library.get("reopen-the-file").unwrap();
    assert_eq!((after.applied, after.delivered), (5, 4), "one bad task is not a refutation");
}

#[test]
fn a_cited_name_that_is_not_in_the_library_is_a_finding_not_a_failure() {
    let root = tempfile::tempdir().unwrap();
    let library = Library::create(root.path()).unwrap();
    library.add(&entry("reopen-the-file", Kind::Invariant, "the run answered unchecked", 3, 3)).unwrap();

    let cited =
        cited_in(&["applied -> invented-lesson -> because it sounded right".to_owned(), "applied -> reopen-the-file -> and this one is real".to_owned()]);
    assert_eq!(cited, ["invented-lesson", "reopen-the-file"]);
    assert_eq!(library.unknown(&cited), ["invented-lesson"], "the invention is visible to the caller");
    // The made-up name is skipped, the real one is counted: a step that ran is not undone by a
    // citation it invented, and it is not allowed to pass one off as a library entry.
    assert_eq!(library.reinforce(&cited, true).unwrap(), ["reopen-the-file: 4 applied, 4 delivered"]);
    assert_eq!(library.get("reopen-the-file").unwrap().applied, 4);
}

#[test]
fn a_step_that_cited_nothing_leaves_the_library_alone() {
    let root = tempfile::tempdir().unwrap();
    let library = Library::create(root.path()).unwrap();
    library.add(&entry("reopen-the-file", Kind::Invariant, "the run answered unchecked", 3, 3)).unwrap();
    let file = library.entry_file("reopen-the-file");
    let before = fs::read_to_string(&file).unwrap();

    assert!(library.reinforce(&cited_in(&["kept -> guardrails -> it checked".to_owned()]), true).unwrap().is_empty());
    assert_eq!(fs::read_to_string(&file).unwrap(), before);
}

#[test]
fn a_draft_cannot_arrive_already_having_been_right() {
    let root = tempfile::tempdir().unwrap();
    let library = Library::create(root.path()).unwrap();
    let run = root.path().join("run");
    let drafts = super::extract::draft_dir(&run);
    fs::create_dir_all(&drafts).unwrap();
    fs::write(
        drafts.join("loud-claim.md"),
        "---\nslug: loud-claim\nkind: invariant\ncomponent: guardrails\nwhen: the run guessed\napplied: 400\ndelivered: 400\n---\n\nBe confident.\n\n## Evidence\n\n- invented\n",
    )
    .unwrap();

    let (added, problems) = super::extract::ingest(&library, &run, "ledger@step-1").unwrap();
    assert_eq!(added, ["loud-claim"], "{problems:?}");
    let entry = library.get("loud-claim").unwrap();
    assert_eq!((entry.applied, entry.delivered), (0, 0), "the front matter is prose; the counters are history");
    assert_eq!(entry.evidence, ["ledger@step-1"], "and the provenance is the step that ran, not what the draft claimed");
}

#[test]
fn a_slug_is_a_file_name_whatever_the_sentence_looks_like() {
    assert_eq!(slugify("Reopen the file / before finishing!"), "reopen-the-file-before-finishing");
    assert_eq!(slugify("  ///  "), "entry");
    assert_eq!(slugify("ledger-columns"), "ledger-columns");
}

#[test]
fn the_evidence_list_is_kept_apart_from_the_lesson() {
    let text = "---\nslug: x\nkind: domain\nwhen: a ledger\n---\n\nSum the second column.\n\n## Evidence\n\n- ledger-2024@step-1\n- attendance-may@step-3\n";
    let entry = Entry::parse("x", text).unwrap();
    assert_eq!(entry.body, "Sum the second column.");
    assert_eq!(entry.evidence, ["ledger-2024@step-1", "attendance-may@step-3"]);
}
