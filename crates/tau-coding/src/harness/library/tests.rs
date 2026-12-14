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

    assert!(path.is_file());
    assert_eq!(path.parent().unwrap().file_name().unwrap().to_string_lossy(), "retired");
    assert!(library.get("reopen-the-file").is_none(), "a retired entry is not in the index");
    let retired = Entry::parse("reopen-the-file", &fs::read_to_string(path).unwrap()).unwrap();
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
    let before = fs::read_to_string(library.entries().join("reopen-the-file.md")).unwrap();

    assert!(library.reinforce(&cited_in(&["kept -> guardrails -> it checked".to_owned()]), true).unwrap().is_empty());
    assert_eq!(fs::read_to_string(library.entries().join("reopen-the-file.md")).unwrap(), before);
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
