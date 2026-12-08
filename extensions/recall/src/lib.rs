//! Find an earlier session by what was said in it, without leaving Tau.
//!
//! The question arrives in the middle of work: *where did we do this before?* You are two prompts
//! into a session, you remember solving the rate limiter three weeks ago, and nothing you can type
//! from here answers it. `tau sessions --query` answers it from the command line, which means
//! leaving — and leaving is exactly why the question goes unasked.
//!
//! ```text
//! /recall rate limiter
//! 2 sessions say "rate limiter", best match first:
//!
//!   dc3dc848  2026-11-14 22:07  fix the rate limiter bursts      (user: the rate limiter drops bursts over 50)
//!   28d5fa00  2026-10-30 09:12  Initial Greeting                 (assistant: the limiter watches the rate closely)
//!
//! /resume dc3dc848 goes on from there; /resume --all lists every project.
//! ```
//!
//! It searches **every project**, not just this one — that is the difference between this and the
//! command line's listing, which stays with the directory you are in. The rule about what matches
//! is the same one `tau sessions --query` uses and comes from the same code: **every word has to
//! appear in one thing said**, one message or one bookmark or the session's name. Words in two
//! different messages are not an answer to a question about one thought.
//!
//! Reading is what this does. It does not switch sessions, because a search that also moves you
//! somewhere else has destroyed the place you were typing from, and the one match you wanted is
//! rarely the one you would have jumped to.

use std::path::Path;
use std::sync::Arc;

use tau_coding::extensions::prelude::*;
use tau_coding::session_manager::SessionManager;
use tau_coding::session_search::{SessionHit, search};

/// How many sessions one answer lists. Past this the person is reading a list rather than finding
/// a conversation, and `tau sessions --query` is the tool for that.
const MAX_SESSIONS: usize = 8;
/// One line of context from the session that matched. More than one turns eight rows into a wall.
const ONE_SNIPPET: usize = 1;

/// Whether a hit came from the project the person is standing in.
///
/// Both names are resolved before they are compared. A session file records the directory as it was
/// written when the session started, and a running session works in the resolved one, and on macOS
/// those differ for the *same* directory because `/var` is a link to `/private/var`. A search that
/// reported the current project as somewhere else would be worse than no marker at all.
fn is_here(hit: &SessionHit, here: &Path) -> bool {
    let Some(written) = hit.session.cwd.as_deref() else { return false };
    let wanted = Path::new(written);
    if wanted == here {
        return true;
    }
    match (std::fs::canonicalize(wanted), std::fs::canonicalize(here)) {
        (Ok(one), Ok(other)) => one == other,
        // A project that is not on disk any more — a deleted checkout, an unmounted volume — is
        // not this one, and the answer should still say where its session came from.
        _ => false,
    }
}

/// One row: as much of the id as a person would type, when, what it was called, and the line that
/// matched. The id column is what `/resume` takes, so it goes first.
fn row(hit: &SessionHit, here: &Path, width: usize) -> String {
    let short: String = hit.session.id.chars().take(width).collect();
    let when = tau_coding::session_manager::format_time(hit.session.updated_at);
    let title: String = hit.session.title().chars().take(48).collect();
    let said = hit.snippets.iter().take(ONE_SNIPPET).map(|snippet| format!("({}: {})", snippet.found_in, snippet.text)).next().unwrap_or_default();
    // Another project is worth saying, briefly: the same words in a sibling repository are a
    // different answer. The last part of the path is what a person recognizes; the whole of it is
    // what they can get from `tau sessions --all`.
    let outside = match hit.session.cwd.as_deref() {
        Some(directory) if !is_here(hit, here) => {
            format!("  [in {}]", Path::new(directory).file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_else(|| directory.to_owned()))
        }
        _ => String::new(),
    };
    format!("  {short}  {when}  {title}{outside}    {said}")
}

struct RecallExtension;

impl Extension for RecallExtension {
    fn name(&self) -> &str {
        "recall"
    }

    fn register(&self, api: &mut ExtensionApi<'_>) {
        api.register_command_with_details(
            "recall",
            "Find an earlier session by what was said in it, in any project: /recall <words>.",
            "/recall <words>",
            &["where"],
            move |arguments: String, context: ExtensionContext| {
                async move {
                    let words = arguments.trim();
                    if words.is_empty() {
                        // A search with no query is not a search of everything; it is a person who
                        // has not typed the thing they are looking for yet.
                        return Err("Say what to look for: /recall rate limiter.".to_owned());
                    }
                    let manager = SessionManager::new(context.session.paths().clone());
                    let here = context.session.cwd();
                    // Every project, and the archived ones of every project: a conversation someone
                    // filed away is still one they had, and "where did we do that" does not care.
                    let mut listed = manager.list_all();
                    listed.extend(manager.list_all_archived());
                    let hits = search(&listed, words);
                    let sessions: Vec<tau_coding::session_manager::SessionInfo> = hits.iter().map(|hit| hit.session.clone()).collect();
                    if hits.is_empty() {
                        return Ok(Some(format!(
                            "No session of any project says \"{words}\" in one thing said. `tau sessions --query \"{words}\"` searches this project the same way, and /resume lists the sessions of this directory."
                        )));
                    }
                    let shown = hits.len().min(MAX_SESSIONS);
                    let (n, were) = (hits.len(), if hits.len() == 1 { "session" } else { "sessions" });
                    // `search` answers best match first now, and this is where that shows: the eight
                    // listed are the eight that match best, not the eight that happened last.
                    let order = if hits.len() == 1 { String::new() } else { ", best match first".to_owned() };
                    let mut lines = vec![format!(
                        "{n} {were} {} \"{words}\"{order}:",
                        if hits.len() == 1 { "says" } else { "say" }
                    )];
                    lines.push(String::new());
                    let width = tau_coding::session_manager::id_width(&sessions);
                    lines.extend(hits.iter().take(shown).map(|hit| row(hit, here, width)));
                    lines.push(String::new());
                    lines.push(format!(
                        "/resume {} goes on from there.{}",
                        hits[0].session.id.chars().take(tau_coding::session_manager::id_width(&sessions)).collect::<String>(),
                        if hits.len() > shown { format!(" {} more not listed — `tau sessions --query` shows all of them.", hits.len() - shown) } else { String::new() }
                    ));
                    Ok(Some(lines.join("\n")))
                }
            },
        );
    }
}

/// The entry point `tau install` looks for.
pub fn extension() -> Arc<dyn Extension> {
    Arc::new(RecallExtension)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use tau_agent::AgentMessage;
    use tau_agent::session::{EntryKind, JsonlSessionStorage, SessionEntry, SessionHeader, SessionStorage};
    use tau_coding::commands::CommandOutcome;
    use tau_coding::paths::TauPaths;
    use tau_coding::testing::ScriptedSession;
    use tau_coding::testing::fake::FakeTurn;

    async fn command(session: &CodingSession, line: &str) -> String {
        match session.run_command(line).await {
            Ok(CommandOutcome::Done(text)) => text.unwrap_or_default(),
            Ok(other) => panic!("{line} is not a command that answers: {other:?}"),
            Err(error) => panic!("{line} was refused: {error}"),
        }
    }

    /// What a command answered when it would not do the thing. A refused command is an answer in
    /// Tau, not a failure: the person reads the sentence and the session goes on.
    async fn refusal(session: &CodingSession, line: &str) -> String {
        match session.run_command(line).await {
            Ok(CommandOutcome::Done(Some(text))) => text,
            Ok(other) => panic!("{line} should have answered with a refusal: {other:?}"),
            Err(error) => panic!("{line} failed outright: {error}"),
        }
    }

    /// A project of its own, with one session that says `said` and one that does not.
    async fn project(root: &Path, name: &str, said: &str) -> PathBuf {
        let cwd = root.join(name);
        std::fs::create_dir_all(&cwd).unwrap();
        let paths = TauPaths::new(root.join("home/.tau"), root.join("home/.agents"));
        let manager = SessionManager::new(paths);
        let path = manager.session_path(&cwd, &format!("{name}-1")).unwrap();
        let storage = JsonlSessionStorage::new(&path, Some(SessionHeader::new(format!("{name}-1"), Some(cwd.display().to_string()))));
        let quiet = AgentMessage::user(format!("a question about {name}"));
        let spoken = AgentMessage::user(said.to_owned());
        let entries = [EntryKind::Message { message: std::sync::Arc::new(quiet) }, EntryKind::Message { message: std::sync::Arc::new(spoken) }]
            .into_iter()
            .enumerate()
            .map(|(index, kind)| {
                let mut entry = SessionEntry::new(if index == 0 { None } else { Some(format!("e{index}")) }, kind);
                entry.id = format!("e{}", index + 1);
                entry
            })
            .collect::<Vec<_>>();
        let mut written: Vec<SessionEntry> = Vec::new();
        let mut parent = None;
        for entry in entries {
            let mut entry = entry;
            entry.parent_id = parent.take();
            parent = Some(entry.id.clone());
            written.push(entry);
        }
        storage.append(&written).await.unwrap();
        cwd
    }

    #[tokio::test]
    async fn a_session_of_another_project_is_found_and_said_to_be_one() -> Result<(), Box<dyn std::error::Error>> {
        let scratch = tempfile::tempdir().unwrap();
        let work = scratch.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let here = project(&work, "alpha", "the rate limiter drops bursts").await;
        project(&work, "beta", "the parser needs a rewrite").await;

        // The extension searches the home of the session it is in, so the test builds that home by
        // hand: two projects side by side, and a session open in one of them.
        let shown = command(&open_in(&work, &here).await, "/recall rate limiter").await;
        assert!(shown.contains("1 session says"), "{shown}");
        assert!(shown.contains("alpha-1"), "the session id is what /resume takes: {shown}");
        assert!(shown.contains("rate limiter drops bursts"), "the line that matched is the answer: {shown}");
        Ok(())
    }

    #[tokio::test]
    async fn a_question_with_no_words_is_answered_with_the_shape_of_one() -> Result<(), Box<dyn std::error::Error>> {
        let scripted = ScriptedSession::open(vec![FakeTurn::text("answer")], vec![extension()]).await?;
        let problem = refusal(&scripted.session, "/recall").await;
        assert!(problem.contains("Say what to look for"), "{problem}");
        assert!(problem.contains("/recall rate limiter"), "a refusal that shows an example is a lesson: {problem}");
        Ok(())
    }

    #[tokio::test]
    async fn nothing_found_says_so_and_names_the_two_things_that_might_help() -> Result<(), Box<dyn std::error::Error>> {
        let scripted = ScriptedSession::open(vec![FakeTurn::text("answer")], vec![extension()]).await?;
        let shown = command(&scripted.session, "/recall zeltron 9000").await;
        assert!(shown.contains("No session of any project says"), "{shown}");
        assert!(shown.contains("tau sessions --query"), "{shown}");
        assert!(shown.contains("/resume"), "{shown}");
        Ok(())
    }

    #[tokio::test]
    async fn words_said_in_two_different_messages_are_not_a_match() -> Result<(), Box<dyn std::error::Error>> {
        let scratch = tempfile::tempdir().unwrap();
        let work = scratch.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let here = project(&work, "gamma", "the limiter is fine").await;
        project(&work, "delta", "the rate is high").await;
        let session = open_in(&work, &here).await;

        let shown = command(&session, "/recall rate limiter").await;
        assert!(shown.contains("No session of any project says"), "one word here and one there is not an answer: {shown}");
        let both = command(&session, "/recall rate").await;
        assert!(both.contains("delta-1"), "but the word on its own finds it: {both}");
        Ok(())
    }

    #[tokio::test]
    async fn a_long_list_stops_at_eight_and_says_it_did() -> Result<(), Box<dyn std::error::Error>> {
        let scratch = tempfile::tempdir().unwrap();
        let work = scratch.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let mut here = None;
        for index in 0..=(MAX_SESSIONS + 2) {
            let cwd = project(&work, &format!("p{index}"), "the shared phrase about widgets").await;
            if index == 0 {
                here = Some(cwd);
            }
        }
        let shown = command(&open_in(&work, &here.unwrap()).await, "/recall shared phrase").await;
        assert!(shown.contains(format!("{} sessions say", MAX_SESSIONS + 3).as_str()), "{shown}");
        assert_eq!(shown.matches("  p").count(), MAX_SESSIONS, "the list is capped but the count is not: {shown}");
        assert!(shown.contains("more not listed"), "{shown}");
        Ok(())
    }

    #[tokio::test]
    async fn the_first_row_is_the_best_match_and_not_the_newest_one() -> Result<(), Box<dyn std::error::Error>> {
        // Three projects say both words. Two say them scattered through a message and were written
        // later; one says the phrase that was typed and was written first, and is named so that the
        // listing's own tie-break would leave it last too. Without ranking it is the last row of
        // three; ranked, it is the first.
        let scratch = tempfile::tempdir().unwrap();
        let work = scratch.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let keeper = project(&work, "zeta", "the shared phrase about widgets").await;
        project(&work, "alpha", "the phrase is nowhere near shared").await;
        project(&work, "beta", "shared, in a word, is the phrase").await;

        let shown = command(&open_in(&work, &keeper).await, "/recall shared phrase").await;
        assert!(shown.contains("best match first"), "the answer says what it ordered itself by: {shown}");
        let rows: Vec<&str> = shown.lines().filter(|line| line.starts_with("  ")).collect();
        assert_eq!(rows.len(), 3, "{shown}");
        assert!(rows[0].contains("zeta-1"), "the phrase leads: {rows:?}");
        Ok(())
    }

    #[tokio::test]
    async fn the_project_you_are_in_is_not_marked_as_somewhere_else() -> Result<(), Box<dyn std::error::Error>> {
        // The session's own file names the directory as it was written, and the running session
        // works in the resolved one. On macOS those two differ for the same directory (`/var` is a
        // link), and a search that told you your own project was somewhere else would be worse than
        // no search.
        let scratch = tempfile::tempdir().unwrap();
        let work = scratch.path().join("work");
        let here = project(&work, "epsilon", "a phrase unique to epsilon").await;
        let session = open_in(&work, &here).await;

        let shown = command(&session, "/recall unique to epsilon").await;
        assert!(shown.contains("epsilon-1"), "{shown}");
        assert!(!shown.contains("[in "), "this project was labelled as another one: {shown}");
        Ok(())
    }

    #[test]
    fn recall_is_a_name_no_built_in_command_answers_to() {
        let reserved = tau_coding::commands::reserved_command_names();
        for name in ["recall", "where"] {
            assert!(!reserved.contains(&name), "{name} belongs to a built-in command");
        }
    }

    /// A session in `cwd`, reading its own home at `work/home/.tau`, with this extension in it.
    async fn open_in(work: &Path, cwd: &Path) -> CodingSession {
        let paths = TauPaths::new(work.join("home/.tau"), work.join("home/.agents"));
        let provider = tau_coding::testing::fake::FakeProvider::new(vec![FakeTurn::text("answer")]);
        let mut options = tau_coding::testing::scripted_options(&work.join("home"), &provider).unwrap();
        options.paths = paths;
        options.cwd = cwd.to_path_buf();
        options.extensions = vec![extension()];
        CodingSession::open(options).await.unwrap()
    }
}
