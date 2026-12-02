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

impl SessionInfo {
    /// What this session's own fields say, before its file is read: the name it was given, the
    /// model it used. A match here is worth reporting before one in the text, because a person
    /// chose it.
    fn field_snippets(&self, words: &[String]) -> Vec<Snippet> {
        let mut found = Vec::new();
        for (found_in, text) in [("name", self.name.as_deref()), ("model", self.model.as_deref())] {
            if let Some(text) = text.filter(|text| all_there(&text.to_lowercase(), words)) {
                found.push(Snippet { found_in: found_in.to_owned(), entry_id: None, text: excerpt(text, &words[0]) });
            }
        }
        found
    }
}

/// Which of `sessions` mention every word of `query`, and where.
///
/// Reading the whole of every session is the cost, so the caller chooses the scope — the sessions
/// of one project, or all of them. A file that cannot be read is passed over: a session on a disk
/// that is not there now is no reason for a search to fail, and the listing already showed that
/// the file was there a moment ago.
///
/// Sessions come back in the order they were given, except that one where the words were *said*
/// is moved before one where they only scrolled past inside output. Within a session, matches come
/// in the order the entries were written, said before printed.
pub fn search(sessions: &[SessionInfo], query: &str) -> Vec<SessionHit> {
    let words = query_words(query);
    if words.is_empty() {
        return Vec::new();
    }
    let mut hits: Vec<SessionHit> = Vec::new();
    for session in sessions {
        let mut snippets = session.field_snippets(&words);
        if snippets.len() < SNIPPETS_PER_HIT {
            snippets.extend(in_file(&session.path, &words, SNIPPETS_PER_HIT - snippets.len()));
        }
        if !snippets.is_empty() {
            hits.push(SessionHit { session: session.clone(), snippets });
        }
    }
    hits.sort_by_key(|hit| usize::from(hit.snippets.iter().all(|snippet| in_output(&snippet.found_in))));
    hits
}

/// The matches in one session file, from the start of it, no more than `limit` of them.
fn in_file(path: &Path, words: &[String], limit: usize) -> Vec<Snippet> {
    let Ok(text) = std::fs::read_to_string(path) else { return Vec::new() };
    let read = parse_session(&text);
    let mut said = Vec::new();
    let mut printed = Vec::new();
    for entry in &read.entries {
        let Some((found_in, text)) = says(entry) else { continue };
        if !all_there(&text.to_lowercase(), words) {
            continue;
        }
        let snippet = Snippet { found_in, entry_id: Some(entry.id.clone()), text: excerpt(&text, &words[0]) };
        if in_output(&snippet.found_in) {
            // Held aside rather than dropped: if nothing is said in the whole session, this is
            // the best there is, and it is still an answer.
            if printed.len() < limit {
                printed.push(snippet);
            }
        } else {
            said.push(snippet);
            if said.len() == limit {
                break;
            }
        }
    }
    said.extend(printed);
    said.truncate(limit);
    said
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
        // The one with the bookmark leads: its name did not match, but its label was said as
        // words of its own.
        assert_eq!(hits[0].snippets[0].found_in, "label");
        assert_eq!(hits[1].snippets[0].found_in, "name");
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
