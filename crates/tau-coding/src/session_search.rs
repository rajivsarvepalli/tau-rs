//! Which sessions mention something, and where they say it.
//!
//! [`crate::session_manager`] answers "what sessions has this project had". This answers the
//! other question, the one asked after a few weeks of work: "in which of them did we talk about
//! the rate limiter". The answer is in the files, so it is found by reading them.
//!
//! The rule is one sentence: **every word of the query has to appear in the same place** — in the
//! text of one message, in one label, in the session's name. Not somewhere in the file, which
//! would match almost everything a project has held, and not in one exact phrase, which would
//! miss "the limiter watches the rate" for `rate limiter`.
//!
//! Search is not incremental and has no index: it reads the files it is given. The scope is the
//! caller's choice, because the cost is the scope — one project's sessions, or every project's.
//!
//! What is left comes back best match first, on three whole numbers: what kind of thing the words
//! were found in, whether they were said in the order typed, and how often the session returns to
//! them. Ties keep the order the caller gave, which is newest first. The rule is a bound and a few
//! additions rather than a tuned score, as [`crate::suggest`] is for a mistyped name, for the same
//! reason: it can be read, and argued with, on the page it is written on.

use std::path::Path;

use serde::Serialize;
use tau_agent::session::{SessionEntry, parse_session};

use crate::session_manager::SessionInfo;

/// How many places one session is allowed to report. More turns a list of sessions into a wall of
/// quoted text; fewer hides the one line that was the answer.
pub const SNIPPETS_PER_HIT: usize = 3;
/// How long a reported line is, in characters, with the words kept inside the cut.
const SNIPPET_CHARS: usize = 140;

/// Where a search found what it was looking for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snippet {
    /// What the match was in: a message's role (`user`, `assistant`, `toolResult`, `custom`,
    /// `bash`), or one of `name`, `label`, `model`, `summary` for the entries that are not
    /// messages but say things.
    pub found_in: String,
    /// The entry the match is in, so a caller can open the session there. Nothing for a match in
    /// what the listing knows rather than the file: a name the Python version keeps in its index,
    /// for example.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry_id: Option<String>,
    /// A line of the matched text with the words in it, cut to fit.
    pub text: String,
}

/// A session that matched, and up to [`SNIPPETS_PER_HIT`] places in it that matched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionHit {
    #[serde(flatten)]
    pub session: SessionInfo,
    pub snippets: Vec<Snippet>,
}

/// The words a query is taken to mean: whitespace-separated, lower-cased. There are no operators,
/// no quoting and no patterns — see the top of this module for why.
pub fn query_words(query: &str) -> Vec<String> {
    query.to_lowercase().split_whitespace().map(str::to_owned).collect()
}

/// Whether every word appears in a haystack that is already lower-cased. An empty query asks for
/// nothing and finds nothing: a list of every session is what `tau sessions` is for.
fn all_there(haystack: &str, words: &[String]) -> bool {
    !words.is_empty() && words.iter().all(|word| haystack.contains(word.as_str()))
}

/// Whether a match was found in what a tool or a shell printed rather than in something a person
/// or the model said. Output is searched — "which session ran the test that fails like that" is a
/// question about it — but it is not what a list should lead with.
fn in_output(found_in: &str) -> bool {
    matches!(found_in, "toolResult" | "bash")
}

/// The line of `text` to show for a match: the one holding the first word where there is such a
/// line, cut to [`SNIPPET_CHARS`] characters with the word inside the cut. A match quoted with
/// the whole of a long message is not a match reported usefully.
fn excerpt(text: &str, first: &str) -> String {
    let whole = text.trim();
    let line = whole.lines().map(str::trim).find(|line| !line.is_empty() && line.to_lowercase().contains(first)).unwrap_or(whole);
    let characters: Vec<char> = line.chars().collect();
    if characters.len() <= SNIPPET_CHARS {
        return if line.is_empty() { "(empty)".to_owned() } else { line.to_owned() };
    }
    // Counted in characters, on the line itself. The obvious shortcut — find the word in the
    // lower-cased copy and use that index — is wrong: lower-casing can change how many bytes a
    // character takes (`İ` becomes two), so the index is not one into the original and cutting at
    // it lands between two bytes of a character. A miss here only means the window starts at the
    // beginning of the line instead of around the word.
    let at = word_at(&characters, first).unwrap_or(0);
    let start = at.saturating_sub(SNIPPET_CHARS / 4).min(characters.len() - SNIPPET_CHARS);
    let end = start + SNIPPET_CHARS;
    let mut shown = String::new();
    if start > 0 {
        shown.push('…');
    }
    shown.extend(&characters[start..end]);
    if end < characters.len() {
        shown.push('…');
    }
    shown
}

/// Where `word` first appears among `characters`, ignoring case, as an index into them. `None`
/// when it does not appear, and when the word is longer than the line: there is no window to
/// centre, and the beginning is as good a place as any.
fn word_at(characters: &[char], word: &str) -> Option<usize> {
    let target: Vec<char> = word.chars().collect();
    if target.is_empty() || target.len() > characters.len() {
        return None;
    }
    (0..=characters.len() - target.len())
        .find(|&start| characters[start..start + target.len()].iter().zip(&target).all(|(have, want)| have.to_lowercase().eq(want.to_lowercase())))
}

/// One place the query matched, with the facts about it that the ordering reads.
#[derive(Debug, Clone, Copy)]
struct Match {
    /// What kind of thing it was found in, already turned into its weight.
    place: usize,
    /// Whether the words appear in the order they were typed, with nothing between them but spaces.
    as_phrase: bool,
    /// Whether this place counts as a *further* mention. The session's own fields do not: a name is
    /// one fact about a session, and it appears twice in a search — once in the listing and once as
    /// an entry in the file — so counting both would give every named session a repeat for free.
    counted: bool,
}

/// What a match is worth, by what kind of thing it was found in.
///
/// A label is a bookmark a person chose at a point in the conversation, and it is the strongest
/// thing a file can say. A name is next, and *only* next: a session's name is often one Tau invented
/// from the first message, which is why "Initial Greeting" can match a query about greetings and
/// mean nothing. `user`, `assistant` and `custom` are words that were said; a summary is Tau's own
/// compressed version of what was said; the model is a field of the listing rather than anything said
/// at all; and a tool result or a shell's output is something that scrolled past. The spread is wide
/// on purpose: one of these being true should not be undone by three of another.
fn place_weight(found_in: &str) -> usize {
    match found_in {
        "label" => 8,
        "name" => 7,
        "user" | "assistant" | "custom" => 6,
        "summary" => 4,
        "model" => 2,
        _ => 1,
    }
}

/// What the words are worth when they turn up as the phrase that was typed. It is one step of the
/// table and no more, so the phrase inside a tool result (1 + 2, or 5 with every repetition it can
/// earn) still loses to the same words said once (6).
const PHRASE_BONUS: usize = 2;
/// The most the repetition bonus adds. A session that comes back to a subject nine times is not nine
/// times the answer, and the cap is deliberate in a second way: two is less than the step between a
/// thing printed and a thing said (1 and 6), so no number of matches inside tool output can outrank
/// one sentence a person said. That is the rule this module had before there were scores at all, and
/// the cap is what keeps it true.
const REPEAT_BONUS: usize = 2;

/// How good a set of matches is: the best place any of them was found, plus [`PHRASE_BONUS`] if the
/// words were said in the order typed, plus up to [`REPEAT_BONUS`] for returning to the subject.
fn score(matches: &[Match]) -> usize {
    let Some(best) = matches.iter().map(|matched| matched.place).max() else { return 0 };
    let phrase = usize::from(matches.iter().any(|matched| matched.as_phrase)) * PHRASE_BONUS;
    let repeats = matches.iter().filter(|matched| matched.counted).count().saturating_sub(1).min(REPEAT_BONUS);
    best + phrase + repeats
}

/// The text as one lower-cased line, for the phrase test alone. A phrase that runs over a line break
/// is the phrase: [`all_there`] does not care where in the text the words sit, so a test that did
/// would rank a wrapped sentence below a scattered one.
fn flattened(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

impl SessionInfo {
    /// What this session's own fields say, before its file is read: the name it was given, the
    /// model it used. A match here is worth reporting before one in the text, because a person
    /// chose it.
    fn field_matches(&self, words: &[String], phrase: &str) -> (Vec<Snippet>, Vec<Match>) {
        let mut found = Vec::new();
        let mut matches = Vec::new();
        for (found_in, text) in [("name", self.name.as_deref()), ("model", self.model.as_deref())] {
            if let Some(text) = text.filter(|text| all_there(&text.to_lowercase(), words)) {
                matches.push(Match { place: place_weight(found_in), as_phrase: flattened(text).contains(phrase), counted: false });
                found.push(Snippet { found_in: found_in.to_owned(), entry_id: None, text: excerpt(text, &words[0]) });
            }
        }
        (found, matches)
    }
}

/// Which of `sessions` mention every word of `query`, and where.
///
/// Reading the whole of every session is the cost, so the caller chooses the scope — the sessions
/// of one project, or all of them. A file that cannot be read is passed over: a session on a disk
/// that is not there now is no reason for a search to fail, and the listing already showed that
/// the file was there a moment ago.
///
/// Sessions come back best match first, by [`score`]: one where the words were *said* is moved
/// before one where they only scrolled past inside output, a phrase beats the same words scattered
/// through one message, and a session that returns to the subject beats one that touches it once.
/// Two sessions that score the same stay in the order they were given, which is the listing's newest
/// first. Within a session, matches come in the order the entries were written, said before printed.
pub fn search(sessions: &[SessionInfo], query: &str) -> Vec<SessionHit> {
    let words = query_words(query);
    if words.is_empty() {
        return Vec::new();
    }
    let phrase = words.join(" ");
    let mut scored: Vec<(usize, SessionHit)> = Vec::new();
    for session in sessions {
        let (fields, mut matches) = session.field_matches(&words, &phrase);
        let (from_file, file_matches) = in_file(&session.path, &words, &phrase, SNIPPETS_PER_HIT.saturating_sub(fields.len()));
        matches.extend(file_matches);
        let snippets: Vec<Snippet> = fields.into_iter().chain(from_file).take(SNIPPETS_PER_HIT).collect();
        if snippets.is_empty() {
            continue;
        }
        scored.push((score(&matches), SessionHit { session: session.clone(), snippets }));
    }
    // `sort_by_key` is stable, so a tie is left where the caller put it rather than being settled by
    // the clock. Recency is the listing's business; this is the part that decides relevance.
    scored.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    scored.into_iter().map(|(_, hit)| hit).collect()
}

/// The matches in one session file, from the start of it: up to `limit` of them to show, and every
/// one of them for [`score`]. What was said is held apart from what was printed, and said comes
/// first: if nothing is said in the whole session, the printed matches are still an answer.
fn in_file(path: &Path, words: &[String], phrase: &str, limit: usize) -> (Vec<Snippet>, Vec<Match>) {
    let Ok(text) = std::fs::read_to_string(path) else { return (Vec::new(), Vec::new()) };
    let read = parse_session(&text);
    let mut said = Vec::new();
    let mut printed = Vec::new();
    let mut matches = Vec::new();
    for entry in &read.entries {
        let Some((found_in, text)) = says(entry) else { continue };
        let lower = text.to_lowercase();
        if !all_there(&lower, words) {
            continue;
        }
        matches.push(Match { place: place_weight(&found_in), as_phrase: flattened(&text).contains(phrase), counted: true });
        let snippet = Snippet { found_in, entry_id: Some(entry.id.clone()), text: excerpt(&text, &words[0]) };
        if in_output(&snippet.found_in) {
            // Held aside rather than dropped: if nothing is said in the whole session, this is
            // the best there is, and it is still an answer.
            if printed.len() < limit {
                printed.push(snippet);
            }
        } else if said.len() < limit {
            said.push(snippet);
        }
        // And no `break` once the shown snippets are full, for the same reason: the count of places
        // belongs to the score. The file is read and parsed whatever happens here, so what the rest
        // of the entries cost is a comparison each.
    }
    said.extend(printed);
    said.truncate(limit);
    (said, matches)
}

/// What an entry says, in the words of whoever said it. `None` for an entry that says nothing in
/// words — a model change or a leaf is not something a search should find by its own fields, since
/// the listing already knows the model and reports it as `model`.
fn says(entry: &SessionEntry) -> Option<(String, String)> {
    use tau_agent::session::EntryKind;
    match &entry.kind {
        EntryKind::Message { message } => {
            let role = match message.as_ref() {
                tau_agent::AgentMessage::BashExecution(_) => "bash",
                other => other.role(),
            };
            Some((role.to_owned(), message.text()))
        }
        EntryKind::CustomMessage { content, .. } => Some(("custom".to_owned(), content.text())),
        EntryKind::Label { label: Some(label), .. } if !label.trim().is_empty() => Some(("label".to_owned(), label.clone())),
        EntryKind::Compaction { summary, .. } => Some(("summary".to_owned(), summary.clone())),
        EntryKind::BranchSummary { summary, .. } => Some(("summary".to_owned(), summary.clone())),
        EntryKind::SessionInfo { name: Some(name), .. } => Some(("name".to_owned(), name.clone())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Arc;
    use tau_agent::AgentMessage;
    use tau_agent::session::{EntryKind, JsonlSessionStorage, SessionEntry, SessionHeader, SessionStorage};

    use crate::paths::TauPaths;
    use crate::session_manager::SessionManager;

    /// A project with its sessions written, listed the way the command line would list them.
    struct Fixture {
        _root: tempfile::TempDir,
        manager: SessionManager,
        cwd: PathBuf,
    }

    fn fixture() -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let manager = SessionManager::new(TauPaths::new(root.path().join(".tau"), root.path().join(".agents")));
        let cwd = root.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        Fixture { _root: root, manager, cwd }
    }

    impl Fixture {
        async fn session(&self, id: &str, entries: Vec<EntryKind>) -> SessionInfo {
            let path = self.manager.session_path(&self.cwd, id).unwrap();
            let storage = JsonlSessionStorage::new(&path, Some(SessionHeader::new(id, Some(self.cwd.display().to_string()))));
            let mut parent = None;
            let mut written = Vec::new();
            for kind in entries {
                let entry = SessionEntry::new(parent.clone(), kind);
                parent = Some(entry.id.clone());
                written.push(entry);
            }
            storage.append(&written).await.unwrap();
            self.manager.list(&self.cwd).into_iter().find(|session| session.id == id).unwrap()
        }
    }

    fn said(message: AgentMessage) -> EntryKind {
        EntryKind::Message { message: Arc::new(message) }
    }

    fn user(text: impl Into<String>) -> EntryKind {
        said(AgentMessage::user(text))
    }

    fn assistant(text: impl Into<String>) -> EntryKind {
        said(AgentMessage::Assistant(tau_ai::AssistantMessage::from_text(text)))
    }

    fn tool_output(text: &str) -> EntryKind {
        said(AgentMessage::ToolResult(tau_ai::ToolResultMessage {
            tool_call_id: "call-1".to_owned(),
            tool_name: "bash".to_owned(),
            content: vec![tau_ai::ContentBlock::Text(tau_ai::TextContent::new(text))],
            details: serde_json::Value::Null,
            added_tool_names: None,
            is_error: false,
            timestamp: 0,
        }))
    }

    #[tokio::test]
    async fn every_word_has_to_be_said_in_one_thing_said() {
        let fixture = fixture();
        let together = fixture.session("together", vec![user("greeting"), user("the rate limiter drops bursts over fifty")]).await;
        let apart = fixture.session("apart", vec![user("what is a rate"), assistant("the limiter is the second half")]).await;
        let silent = fixture.session("silent", vec![user("hello")]).await;

        let hits = search(&[together, apart, silent], "rate limiter");
        assert_eq!(hits.iter().map(|hit| hit.session.id.as_str()).collect::<Vec<_>>(), ["together"], "words in two different messages are not one answer");
        // The entry the match is in comes back, so a caller can open the session there.
        let read = parse_session(&std::fs::read_to_string(&hits[0].session.path).unwrap());
        assert_eq!(hits[0].snippets[0].entry_id.as_deref(), Some(read.entries[1].id.as_str()));
        assert_eq!(hits[0].snippets[0].found_in, "user");
        assert!(hits[0].snippets[0].text.contains("rate limiter"), "the excerpt carries what was asked for");
    }

    #[tokio::test]
    async fn a_session_where_the_words_were_said_is_listed_before_one_where_they_scrolled_past() {
        let fixture = fixture();
        // Given in the other order, so the sort is what changed it.
        let only_output = fixture.session("output", vec![tool_output("failures:\n    test_the_rate_limiter"), user("carry on")]).await;
        let spoken = fixture.session("spoken", vec![user("fix the rate limiter")]).await;

        let hits = search(&[only_output, spoken], "rate limiter");
        assert_eq!(hits.iter().map(|hit| hit.session.id.as_str()).collect::<Vec<_>>(), ["spoken", "output"], "both match; only one is what was said");
        assert_eq!(hits[0].snippets[0].found_in, "user");
        assert_eq!(hits[1].snippets[0].found_in, "toolResult", "output is reported as what it is");
    }

    #[tokio::test]
    async fn a_name_and_a_bookmark_are_searchable_too() {
        let fixture = fixture();
        let named = fixture
            .session("named", vec![EntryKind::SessionInfo { name: Some("Rate limiter design".to_owned()), cwd: None, created_at: None }, user("hello")])
            .await;
        let labelled = fixture
            .session(
                "labelled",
                vec![user("before the detour"), EntryKind::Label { target_id: "x".to_owned(), label: Some("the rate limiter question".to_owned()) }],
            )
            .await;

        let hits = search(&[labelled, named], "rate limiter");
        assert_eq!(hits.len(), 2);
        // The one with the bookmark leads, and not by accident of the order they were given in: a
        // label is worth 8 and a name 7, because a name is often one Tau invented from the first
        // message and a bookmark is always a person's own choice.
        assert_eq!(hits[0].snippets[0].found_in, "label");
        assert_eq!(hits[1].snippets[0].found_in, "name");
    }

    #[tokio::test]
    async fn a_chosen_bookmark_leads_a_name_tau_invented_from_the_same_words() {
        let fixture = fixture();
        // A session can carry the words in its name because Tau wrote that name from the first
        // message, which is not a person saying what the session was about. Given named first, so it
        // is the weights that move the bookmark up and not the order they came in.
        let named = fixture
            .session("named", vec![EntryKind::SessionInfo { name: Some("Rate limiter design".to_owned()), cwd: None, created_at: None }, user("hello")])
            .await;
        let bookmarked = fixture
            .session("bookmarked", vec![user("hello"), EntryKind::Label { target_id: "x".to_owned(), label: Some("the rate limiter question".to_owned()) }])
            .await;

        let hits = search(&[named, bookmarked], "rate limiter");
        assert_eq!(
            hits.iter().map(|hit| hit.session.id.as_str()).collect::<Vec<_>>(),
            ["bookmarked", "named"],
            "a bookmark is a choice and a name is often a guess"
        );
    }

    #[tokio::test]
    async fn the_phrase_as_typed_leads_the_same_words_scattered_through_one_message() {
        let fixture = fixture();
        // Both say every word in one thing said, so both match; only one says what was typed.
        let scattered = fixture.session("scattered", vec![user("the limiter that watches the rate closely")]).await;
        let phrase = fixture.session("phrase", vec![user("the rate limiter drops bursts")]).await;

        let hits = search(&[scattered, phrase], "rate limiter");
        assert_eq!(
            hits.iter().map(|hit| hit.session.id.as_str()).collect::<Vec<_>>(),
            ["phrase", "scattered"],
            "the words in the order typed is the better answer"
        );
    }

    #[tokio::test]
    async fn a_session_that_returns_to_the_subject_leads_one_that_touches_it_once() {
        let fixture = fixture();
        let once = fixture.session("once", vec![user("the rate limiter again"), assistant("yes"), user("unrelated")]).await;
        let often = fixture
            .session(
                "often",
                vec![user("the rate limiter drops bursts"), assistant("the rate limiter is a token bucket"), user("why is the rate limiter at fifty")],
            )
            .await;

        // Given the lesser one first, so it is the returning that moves `often` up and not the order
        // the sessions were handed in.
        let hits = search(&[once, often], "rate limiter");
        assert_eq!(hits.iter().map(|hit| hit.session.id.as_str()).collect::<Vec<_>>(), ["often", "once"]);
        assert_eq!(hits[0].snippets.len(), SNIPPETS_PER_HIT, "and still only a few places are quoted");
    }

    #[tokio::test]
    async fn no_number_of_matches_in_output_outranks_one_sentence_that_was_said() {
        let fixture = fixture();
        // The invariant the module had before there were scores: a build log that repeats the words
        // forty times is not a conversation about them. `REPEAT_BONUS` is what keeps it true.
        let mut log = Vec::new();
        for index in 0..40 {
            log.push(tool_output(&format!("test_rate_limiter_{index} FAILED")));
        }
        log.push(user("carry on"));
        let noisy = fixture.session("noisy", log).await;
        let said = fixture.session("said", vec![user("the rate limiter drops bursts")]).await;

        let hits = search(&[noisy, said], "rate limiter");
        assert_eq!(hits.iter().map(|hit| hit.session.id.as_str()).collect::<Vec<_>>(), ["said", "noisy"], "forty printed lines do not buy first place");
        assert_eq!(hits[1].snippets[0].found_in, "toolResult");
    }

    #[tokio::test]
    async fn two_sessions_that_score_the_same_stay_in_the_order_they_were_given() {
        let fixture = fixture();
        let first = fixture.session("first", vec![user("the rate limiter drops bursts")]).await;
        let second = fixture.session("second", vec![user("the rate limiter drops bursts")]).await;

        // Nothing here says which of two identical answers is better, so the listing's newest-first
        // stands. `sort_by` is stable; the test is here so that a future `sort_unstable_by` or a
        // recency term is a decision rather than a side effect.
        let hits = search(&[first, second], "rate limiter");
        assert_eq!(hits.iter().map(|hit| hit.session.id.as_str()).collect::<Vec<_>>(), ["first", "second"]);
    }

    #[tokio::test]
    async fn a_long_message_is_reported_as_the_line_that_matched() {
        let fixture = fixture();
        let padding = "x".repeat(400);
        // One message, three lines, and the words in the middle of the longest of them.
        let session = fixture.session("long", vec![assistant(format!("intro\n{padding} rate limiter {padding}\noutro"))]).await;

        let hits = search(std::slice::from_ref(&session), "rate limiter");
        let shown = &hits[0].snippets[0].text;
        assert!(shown.contains("rate limiter"), "the cut keeps the words in view");
        assert!(shown.chars().count() <= SNIPPET_CHARS + 2, "the excerpt is a line, not a message: {} characters", shown.chars().count());
        assert!(shown.starts_with('…') && shown.ends_with('…'), "a cut at both ends says it cut: {} characters", shown.chars().count());

        // Where the words run to the end of the line, the window slides back to fit and there is
        // nothing after them to cut away.
        let session = fixture.session("tail", vec![assistant(format!("intro\n{padding} rate limiter tail"))]).await;
        let hits = search(&[session], "rate limiter");
        let shown = &hits[0].snippets[0].text;
        assert!(shown.starts_with('…') && shown.ends_with("tail"), "the cut is honest about which end it made: …{shown}");
    }

    #[tokio::test]
    async fn a_line_that_is_not_ascii_is_cut_where_the_words_are() {
        let fixture = fixture();
        // Lower-casing `İ` makes it two characters, so an index found in the lower-cased copy of
        // this line is not an index into the line. It used to be how the window was placed, and a
        // search that reached a long line like this one cut the string between two bytes of a
        // character and panicked.
        let padding = "İstanbul ".repeat(40);
        let session = fixture.session("turkish", vec![assistant(format!("{padding}rate limiter {padding}"))]).await;

        let hits = search(&[session], "rate limiter");
        let shown = &hits[0].snippets[0].text;
        assert!(shown.contains("rate limiter"), "the words are in what is reported: {}", shown.chars().count());
        assert!(shown.chars().count() <= SNIPPET_CHARS + 2, "and it is still an excerpt");
        // A word that only *looks* like it is there under case folding is not found, and the
        // excerpt starts at the beginning of the line rather than pretending otherwise.
        let folded = fixture.session("folded", vec![assistant(format!("{padding}rate limiter"))]).await;
        let hits = search(&[folded], "istanbul rate");
        assert!(hits.is_empty(), "there is no `istanbul` in `İstanbul` once Tau has looked");
    }

    #[tokio::test]
    async fn a_query_that_asks_nothing_answers_nothing() {
        let fixture = fixture();
        let session = fixture.session("one", vec![user("hello")]).await;
        for query in ["", "   ", "\t"] {
            assert!(search(std::slice::from_ref(&session), query).is_empty(), "\"{query}\" matches every session, which is what listing is for");
        }
        assert!(search(&[], "anything").is_empty());
    }

    #[tokio::test]
    async fn a_file_that_is_not_there_is_passed_over() {
        let fixture = fixture();
        let mut session = fixture.session("gone", vec![user("hello")]).await;
        std::fs::remove_file(&session.path).unwrap();
        session.name = Some("the rate limiter session".to_owned());
        // The listing still knows it, its fields still match, and the missing file is no crisis.
        let hits = search(std::slice::from_ref(&session), "rate limiter");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].snippets[0].found_in, "name");
        assert_eq!(hits[0].snippets[0].entry_id, None, "a match in the listing has no entry to go to");
        session.name = None;
        assert!(search(&[session], "rate limiter").is_empty());
    }

    #[tokio::test]
    async fn matches_are_capped_and_the_rest_of_the_file_is_not_quoted() {
        let fixture = fixture();
        let mut entries = Vec::new();
        for index in 0..10 {
            entries.push(user(format!("the rate limiter, line {index}")));
        }
        let session = fixture.session("many", entries).await;

        let hits = search(&[session], "rate limiter");
        assert_eq!(hits[0].snippets.len(), SNIPPETS_PER_HIT, "a session reports a few places, not all of them");
        assert!(hits[0].snippets.iter().any(|snippet| snippet.text.contains("line 0")), "the first match is among those reported");
    }
}
