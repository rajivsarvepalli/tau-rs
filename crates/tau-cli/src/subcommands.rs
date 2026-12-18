//! The commands that do not open a session: listing, exporting, credentials, trust, checks.

use std::borrow::Cow;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use clap::CommandFactory;
use serde_json::json;
use tau_coding::Extension;
use tau_coding::catalog::{Catalog, ProviderEntry};
use tau_coding::catalog_refresh::{Changes, RefreshReport, refresh_public_models, with_cached_models};
use tau_coding::commands::{ExportFormat, HtmlExportOptions};
use tau_coding::config::Config;
use tau_coding::credentials::CredentialStore;
use tau_coding::export::export_session_file_report;
use tau_coding::paths::TauPaths;
use tau_coding::provider_probe::{self, ModelFacts};
use tau_coding::provider_runtime::{AuthStatus, auth_status};
use tau_coding::session_manager::{SessionInfo, SessionManager, format_time};
use tau_coding::session_search::SessionHit;
use tau_coding::state::State;
use tau_coding::stats::{format_cost, format_tokens};
use tau_coding::trust::{TrustDecision, TrustStore, detect_protected_resources};
use tau_coding::usage::{GroupBy, UsageRow};

use crate::args::{Cli, Command, UsageGroup};
use crate::{install, login};

use crate::output::say;

fn current_dir(cwd: Option<PathBuf>) -> Result<PathBuf, String> {
    let cwd = match cwd {
        Some(cwd) => cwd,
        None => std::env::current_dir().map_err(|error| format!("could not find the current directory: {error}"))?,
    };
    // Resolved, then plain: this is the path a session records as where it happened, and on
    // Windows the resolved spelling has a `\\?\\` in front that no other program puts there.
    Ok(tau_coding::fsutil::plain_path(&cwd.canonicalize().map_err(|error| format!("could not open {}: {error}", cwd.display()))?))
}

/// The configuration and the catalog built from it, with what was wrong with the file.
fn load_catalog(paths: &TauPaths) -> Result<(Config, Catalog), String> {
    let (config, diagnostics) = Config::load(&paths.config_file()).map_err(|error| error.0)?;
    for diagnostic in diagnostics {
        eprintln!("{}", diagnostic.format());
    }
    let catalog = Catalog::builtin().and_then(|catalog| catalog.with_user_tables(config.providers.clone())).map_err(|error| error.0)?;
    let catalog = tau_coding::managed_providers::with_managed_providers(catalog, paths);
    let catalog = tau_coding::local::with_cached_provider(with_cached_models(catalog, paths), &config, paths);
    Ok((config, catalog))
}

fn print_json(value: &serde_json::Value) {
    say!("{}", serde_json::to_string_pretty(value).unwrap_or_default());
}

/// Delete what was named: one session, or the group older than a number of days.
///
/// The two are refused together rather than mixed, because `tau delete 0b6d --older-than 30` reads
/// like it might mean "and also the old ones", and no deletion should be that easy to ask for by
/// accident.
///
/// Archiving is the ordinary answer to "this is finished"; deleting is the answer to "this is
/// gone". So the command shows what is about to be lost, and asks — unless `--yes` was typed, or
/// there is nobody to ask, in which case it refuses rather than guessing. A script that means it
/// says `--yes`; a person who does not have a terminal in front of them is not being helped by a
/// prompt that reads an empty line as consent.
async fn remove(paths: &TauPaths, wanted: Option<&str>, older_than: Option<i64>, yes: bool, also_archived: bool) -> Result<ExitCode, String> {
    let manager = SessionManager::new(paths.clone());
    let cwd = current_dir(None)?;
    match (wanted.map(str::trim), older_than) {
        (Some(wanted), None) => remove_named(&manager, &cwd, wanted, yes, also_archived).await,
        (None, Some(days)) => remove_older_than(&manager, &cwd, days, yes, also_archived).await,
        (None, None) => Err("Name a session, or say `--older-than <DAYS>` to delete a group of them.".to_owned()),
        (Some(_), Some(_)) => Err("`--older-than` chooses the sessions itself; name one session or none.".to_owned()),
    }
}

/// Delete every session of this directory whose file last changed more than `days` whole days ago.
///
/// A group is too much to ask about one at a time, and too much to do on a guess. So the single
/// `tau delete` asks, and this shows: without `--yes` it prints what would go and stops, which is
/// the half of a retention rule a person wants to check before they run it in a cron job.
async fn remove_older_than(manager: &SessionManager, cwd: &Path, days: i64, yes: bool, also_archived: bool) -> Result<ExitCode, String> {
    if days < 1 {
        return Err("`--older-than` counts whole days, so it is at least 1.".to_owned());
    }
    let mut candidates = manager.list(cwd);
    if also_archived {
        candidates.extend(manager.list_archived(cwd));
    }
    let old = tau_coding::session_manager::older_than(&candidates, days, tau_ai::now_ms());
    let when = format!("more than {} day{} ago", days, if days == 1 { "" } else { "s" });
    if old.is_empty() {
        say!("No session of {} was last changed {}. Nothing was deleted.", scope(false, also_archived), when);
        return Ok(ExitCode::SUCCESS);
    }
    let rows: Vec<Vec<String>> = old
        .iter()
        .map(|session| {
            vec![
                session.id.clone(),
                format_time(session.updated_at),
                match tau_coding::session_manager::queued_prompts(&session.path, &session.id) {
                    0 => format!("{} msgs", session.message_count),
                    // The column a person reads before adding `--yes`, which is the moment the
                    // question "is anything still waiting in there?" is worth answering.
                    waiting => format!("{} msgs · {} queued", session.message_count, waiting),
                },
                if session.archived { "archived".to_owned() } else { String::new() },
                session.title().to_owned(),
            ]
        })
        .collect();
    print_table(&rows);
    if !yes {
        say!("\nNothing was deleted. Add --yes to delete these {} session(s).", old.len());
        return Ok(ExitCode::SUCCESS);
    }
    // Each one goes the way a single one goes: its own lock, its own file, its own answer. A
    // session that cannot be removed is named and the rest of the group still goes, because a
    // retention rule that stopped at the first oddity would quietly never finish.
    let (mut deleted, mut freed) = (0usize, 0u64);
    let (mut refused, mut left_alone) = (Vec::new(), Vec::new());
    let (mut dropped, mut dropped_sessions) = (0usize, 0usize);
    for session in &old {
        // A session the Python version wrote is not this program's to remove -- that version keeps
        // its own index of the folder and would go on listing a file that is not there. It is not a
        // failure of the rule, so it is said and kept out of the exit code: a job that returns 1
        // every time because one old file belongs to another program teaches whoever ran it to stop
        // reading its output. Something that could not be removed *is* a failure, and does return 1.
        if session.python_format {
            left_alone.push(session.id.clone());
            continue;
        }
        // Read the queue before the file is gone: afterwards there is nothing left to ask, and a
        // count taken from a deleted file is a silent zero.
        let waiting = tau_coding::session_manager::queued_prompts(&session.path, &session.id);
        match manager.delete(session) {
            Ok(bytes) => {
                deleted += 1;
                freed += bytes;
                dropped += waiting;
                dropped_sessions += usize::from(waiting > 0);
            }
            Err(error) => refused.push(error),
        }
    }
    say!("Deleted {deleted} session(s) of {} last changed {} and freed {}.", scope(false, also_archived), when, format_size(freed));
    if dropped > 0 {
        say!(
            "{dropped} prompt{} queued with /later {} never run, in {dropped_sessions} of those session(s), and went with the files.",
            if dropped == 1 { "" } else { "s" },
            if dropped == 1 { "was" } else { "were" }
        );
    }
    for id in left_alone {
        say!("Left alone: {id} was written by the Python version of Tau, which keeps its own index of this folder. Remove it with that version.");
    }
    for error in &refused {
        say!("Not deleted: {error}");
    }
    Ok(match refused.is_empty() {
        true => ExitCode::SUCCESS,
        false => ExitCode::FAILURE,
    })
}

/// One session named by id, id prefix, the name it was given, or a path.
async fn remove_named(manager: &SessionManager, cwd: &Path, wanted: &str, yes: bool, also_archived: bool) -> Result<ExitCode, String> {
    // A path first, and before any id rule: a path is a fair way to name a session and an invalid
    // way to spell an id, so checking the id rules over it would refuse the thing the person typed
    // while holding the file in front of them. `tau export` resolves a path the same way.
    if crate::names_a_file(wanted) {
        let path = tau_coding::paths::expand_user(wanted);
        let info = manager.info_of(&path).ok_or_else(|| format!("{} holds no session.", path.display()))?;
        return remove_one(manager, &info, yes).await;
    }
    // Nothing typed is nobody's name either; see `archive` for the same line of reasoning.
    if wanted.trim().is_empty() {
        tau_coding::session_manager::validate_session_id(wanted)?;
    }
    // The saved sessions, and the archived ones when asked for — `--archived` because an archived
    // session is the usual thing to be finished with, and being told to bring it back first in
    // order to delete it would be a joke.
    let mut candidates = manager.list(cwd);
    if also_archived {
        candidates.extend(manager.list_archived(cwd));
    }
    // The id rules are asked only of a string that could be an id at all. A name with a space in it
    // cannot be one, and this is a command that deletes files: answering it with "invalid session
    // id" would be the one refusal that teaches the person nothing about what they typed.
    if tau_coding::session_manager::validate_session_id(wanted).is_ok() {
        // The whole id of a session in another project is never taken for the beginning of one here.
        if candidates.iter().all(|session| session.id != wanted)
            && (manager.list_all().iter().any(|session| session.id == wanted) || manager.list_all_archived().iter().any(|session| session.id == wanted))
        {
            return Err(format!(
                "Session {wanted} belongs to another directory. Run this where the session was made, or name its file: `tau sessions --all --json` shows the paths."
            ));
        }
        if let Some(session) = SessionManager::pick(&candidates, wanted)
            .map_err(|error| error.to_string())?
            .or_else(|| manager.list_all().into_iter().find(|session| session.id == wanted))
        {
            return remove_one(manager, &session, yes).await;
        }
    }
    // Then the name it was given, which is what a person keeps and what `--resume`, `tau rename` and
    // `tau export` all answer since phase 71.
    if let Some(session) = SessionManager::named(&candidates, wanted).map_err(|error| error.to_string())? {
        return remove_one(manager, &session, yes).await;
    }
    // An archived session's name is not deleted by a command that was not told about the archive.
    // The refusal says where it is, as it has always said so for an id.
    if !also_archived && SessionManager::named(&manager.list_archived(cwd), wanted).map_err(|error| error.to_string())?.is_some() {
        return Err(format!(
            "Session {wanted} is archived. Bring it back with `tau unarchive \"{wanted}\"`, or delete it with `tau delete --archived \"{wanted}\"`."
        ));
    }
    // Somewhere else, under the same name: the same refusal the id path gives, ambiguity there
    // included, because "a session in another project is called that" is the useful sentence and
    // "two of them are" is not this directory's decision to make.
    if SessionManager::named(&manager.list_all(), wanted)
        .ok()
        .flatten()
        .or_else(|| SessionManager::named(&manager.list_all_archived(), wanted).ok().flatten())
        .is_some()
    {
        return Err(format!(
            "Session {wanted} belongs to another directory. Run this where the session was made, or name its file: `tau sessions --all --json` shows the paths."
        ));
    }
    Err(format!(
        "No session of this directory is called {wanted}, and no id is or begins with it. `tau sessions` lists them, and `tau sessions --query` finds one by what was said in it."
    ))
}

/// What a session still has queued with `/later`, in the words a delete says it in.
///
/// A queued prompt is the one thing in a session file that was never asked, so a delete that counts
/// only bytes is a delete that throws away a question. Said before the asking, because a person
/// deciding whether an old session is worth keeping asks a different question once they know one is
/// waiting inside it; and said again after, because `--yes` never asked.
fn queued_prompts_note(count: usize, deleted: bool) -> Option<String> {
    if count == 0 {
        return None;
    }
    let plural = if count == 1 { "" } else { "s" };
    Some(match deleted {
        true => format!("{count} prompt{plural} queued with /later {} never run, and went with the file.", if count == 1 { "was" } else { "were" }),
        false => format!(
            "Also in there: {count} prompt{plural} queued with /later {} never run. {} go with the file.",
            if count == 1 { "has" } else { "have" },
            if count == 1 { "It" } else { "They" }
        ),
    })
}

/// The shown line, the asking, and the removal of one resolved session.
async fn remove_one(manager: &SessionManager, session: &SessionInfo, yes: bool) -> Result<ExitCode, String> {
    // Read it once, before anything is removed: the file will not be there to ask afterwards, and a
    // count taken from a deleted session is a silent zero.
    let queued = tau_coding::session_manager::queued_prompts(&session.path, &session.id);
    let what = format!(
        "{} ({}) — {}, {} {}, {}",
        session.id,
        format_time(session.updated_at),
        session.title(),
        session.message_count,
        if session.message_count == 1 { "message" } else { "messages" },
        if session.archived { "archived" } else { "this directory" }
    );
    if !yes {
        if !std::io::stdin().is_terminal() {
            return Err(format!("Deleting a session cannot be undone. Ask again with --yes to delete {what}."));
        }
        say!("About to delete: {what}");
        say!("Its file: {}", session.path.display());
        if let Some(note) = queued_prompts_note(queued, false) {
            say!("{note}");
        }
        let answer = login::read_line("Type yes to delete it: ".to_owned()).await?;
        if !matches!(answer.trim().to_ascii_lowercase().as_str(), "yes" | "y") {
            say!("Nothing was deleted.");
            return Ok(ExitCode::SUCCESS);
        }
    }
    let bytes = manager.delete(session)?;
    say!("Deleted {what}.");
    // The asking was the chance to change your mind; past that, the least the command can do is say
    // what left with the file. A `--yes` run gets this line and no other.
    if let Some(note) = queued_prompts_note(queued, true) {
        say!("{note}");
    }
    say!("Freed {} and {} of data.", session.path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default(), format_size(bytes));
    Ok(ExitCode::SUCCESS)
}

/// Bytes as a person reads them: `4.1 MB`, `18 KB`, `910 bytes`.
fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["bytes", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    match unit {
        0 => format!("{bytes} {}", UNITS[0]),
        1 => format!("{value:.0} {}", UNITS[1]),
        _ => format!("{value:.1} {}", UNITS[unit]),
    }
}

/// Print rows as columns padded to the widest cell.
pub(crate) fn print_table(rows: &[Vec<String>]) {
    print_table_with_notes(rows, &vec![Vec::new(); rows.len()])
}

/// The same, with lines of detail under the row they belong to. The columns are still sized by
/// the rows alone, so the detail cannot push the table about.
fn print_table_with_notes(rows: &[Vec<String>], notes: &[Vec<String>]) {
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
    let width = |column: usize| rows.iter().filter_map(|row| row.get(column)).map(|cell| cell.chars().count()).max().unwrap_or(0);
    let widths: Vec<usize> = (0..columns).map(width).collect();
    for (row, note) in rows.iter().zip(notes) {
        let cells: Vec<String> = row.iter().enumerate().map(|(column, cell)| format!("{cell:<width$}", width = widths[column])).collect();
        say!("{}", cells.join("  ").trim_end());
        for line in note {
            say!("    {line}");
        }
    }
}

fn sessions(paths: &TauPaths, all: bool, archived: bool, as_json: bool, query: Option<&str>, older_than: Option<i64>) -> Result<ExitCode, String> {
    if older_than.is_some_and(|days| days < 1) {
        return Err("`--older-than` counts whole days, so it is at least 1.".to_owned());
    }
    let manager = SessionManager::new(paths.clone());
    let cwd = current_dir(None)?;
    let listed: Vec<SessionInfo> = if all {
        manager.list_all()
    } else if archived {
        manager.list_archived(&cwd)
    } else {
        manager.list(&cwd)
    };
    // Age is asked of the listing before anything reads a file: it is a fact about when the file
    // last changed, which the listing already has. What is left is what the search and the print
    // would see, so `--older-than 30 --query words` means "the old sessions that say the words".
    let listed = match older_than {
        Some(days) => tau_coding::session_manager::older_than(&listed, days, tau_ai::now_ms()).into_iter().cloned().collect(),
        None => listed,
    };
    // A query narrows the list to the sessions that say the words, and costs a read of every
    // file in the scope. That is the right trade: the scope is one project's folder, and the
    // person asking has already given up on the titles.
    let hits: Vec<SessionHit> = match query {
        Some(query) => tau_coding::session_search::search(&listed, query),
        None => listed.iter().cloned().map(|session| SessionHit { session, snippets: Vec::new() }).collect(),
    };
    if as_json {
        print_json(&json!(hits));
        return Ok(ExitCode::SUCCESS);
    }
    if hits.is_empty() {
        say!(
            "{}",
            match (query, older_than) {
                (Some(query), _) => format!("No session of {} says \"{query}\".", scope(all, archived)),
                // The sessions may well be there and simply younger than the rule. Saying "no
                // sessions" would be a lie about the directory rather than about the filter.
                (None, Some(days)) => format!(
                    "No session of {} was last changed more than {} day{} ago.{}",
                    scope(all, archived),
                    days,
                    if days == 1 { "" } else { "s" },
                    if all { "" } else { " Use --all to look at every project" }
                ),
                (None, None) =>
                    format!("No sessions{}.{}", if all { "" } else { " for this directory" }, if all { "" } else { " Use --all to see every project" }),
            }
        );
        return Ok(ExitCode::SUCCESS);
    }
    // As much of each id as it takes to tell these sessions apart; the same rule the resume
    // picker uses, so a prefix shown in one place types back in another.
    let sessions: Vec<&SessionInfo> = hits.iter().map(|hit| &hit.session).collect();
    let owned: Vec<SessionInfo> = sessions.into_iter().cloned().collect();
    let shown = tau_coding::session_manager::id_width(&owned);
    let short = |session: &SessionInfo, length: usize| session.id.chars().take(length).collect::<String>();
    // One row per session, and under each row the places the words were found. A search that
    // only says "this one matches" leaves the person to open the session and look.
    let rows: Vec<Vec<String>> = hits
        .iter()
        .map(|hit| {
            let session = &hit.session;
            let mut row = vec![
                short(session, shown),
                format_time(session.updated_at),
                format!("{} msgs", session.message_count),
                session.model.clone().unwrap_or_default(),
            ];
            if all {
                row.push(session.cwd.clone().unwrap_or_default());
            }
            row.push(session.title().to_owned());
            row
        })
        .collect();
    let notes: Vec<Vec<String>> =
        hits.iter().map(|hit| hit.snippets.iter().map(|snippet| format!("{}: {}", snippet.found_in, snippet.text)).collect()).collect();
    print_table_with_notes(&rows, &notes);
    say!(
        "\n{}",
        match query {
            Some(_) => "Resume one with: tau -r <id>. With --json, each match also carries the entry it was found in.",
            None => "Resume one with: tau -r <id>",
        }
    );
    Ok(ExitCode::SUCCESS)
}

/// Add up what the saved sessions spent, and say what the addition had to leave out.
///
/// The figures come from the session files and not from a service: what each provider reported
/// for an answer, priced with the catalog this `tau` has. That is also why a fork is not billed
/// twice -- `/fork` copies its parent's entries with their ids, and the walk counts each id once.
fn usage(paths: &TauPaths, all: bool, archived: bool, days: Option<i64>, by: UsageGroup, as_json: bool) -> Result<ExitCode, String> {
    if days.is_some_and(|days| days < 1) {
        return Err("`--days` counts whole days of answers, so it is at least 1.".to_owned());
    }
    let (_, catalog) = load_catalog(paths)?;
    let manager = SessionManager::new(paths.clone());
    let cwd = current_dir(None)?;
    let listed: Vec<SessionInfo> = if all {
        manager.list_all()
    } else if archived {
        manager.list_archived(&cwd)
    } else {
        manager.list(&cwd)
    };
    const DAY_MS: i64 = 86_400_000;
    let since = days.map(|days| tau_ai::now_ms() - days.saturating_mul(DAY_MS));
    let group = match by {
        UsageGroup::Model => GroupBy::Model,
        UsageGroup::Day => GroupBy::Day,
        UsageGroup::Project => GroupBy::Project,
    };
    // The same pricing a session would have used, so that this table and the figures in `/session`
    // are two ways of adding the same thing rather than two ways of guessing.
    let pricing = |provider: &str, model: &str, prompt_tokens: u64| catalog.provider(provider).and_then(|entry| entry.cost_for(model, prompt_tokens));
    let report = tau_coding::usage::usage_over(&listed, group, since, &pricing);
    if as_json {
        print_json(&json!(report));
        return Ok(ExitCode::SUCCESS);
    }
    if report.rows.is_empty() {
        let when = match days {
            Some(days) => format!(" in the last {days} day{}", if days == 1 { "" } else { "s" }),
            None => String::new(),
        };
        say!("No answers recorded in {}{when}.", scope(all, archived));
        if !all {
            say!("Use --all to add up every project.");
        }
        return Ok(ExitCode::SUCCESS);
    }
    let heading = match by {
        UsageGroup::Model => "Model",
        UsageGroup::Day => "Day",
        UsageGroup::Project => "Project",
    };
    let mut rows: Vec<Vec<String>> =
        vec![vec![heading.to_owned(), "Answers".to_owned(), "In".to_owned(), "Out".to_owned(), "Cached".to_owned(), "Est. cost".to_owned()]];
    rows.extend(report.rows.iter().map(usage_cells));
    rows.push(usage_cells(&report.total));
    print_table(&rows);
    // Each of these is a way the total is smaller than it looks, so each is said.
    let mut notes = Vec::new();
    if report.shared_responses > 0 {
        notes.push(format!(
            "{} answers are carried by more than one file -- a fork and what it was forked from -- and are counted once.",
            report.shared_responses
        ));
    }
    if report.recorded_responses > 0 {
        notes.push(format!(
            "{} of these answers were paid for in a session that was never saved — a subagent's run, asked by one that was. They are counted here because the session that asked for them kept the figures, and nowhere else keeps them.",
            report.recorded_responses
        ));
    }
    if report.files_unread > 0 {
        notes.push(format!("{} session file(s) were listed but could not be read, so nothing in them is in these figures.", report.files_unread));
    }
    if report.lines_skipped > 0 {
        notes.push(format!("{} line(s) in those files are not entries this Tau can read.", report.lines_skipped));
    }
    if report.total.unpriced {
        notes.push(
            "Some answers have no price in the catalog: their rows show `unknown` and the total shows no figure rather than one that leaves them out."
                .to_owned(),
        );
    }
    for note in notes {
        say!("\n{note}");
    }
    say!(
        "\n{} session(s) of {} were read{}. Figures are what each provider reported; /session totals one session's own answers.",
        report.sessions_read,
        scope(all, archived),
        match days {
            Some(days) => format!(", keeping the last {} day{}", days, if days == 1 { "" } else { "s" }),
            None => String::new(),
        }
    );
    Ok(ExitCode::SUCCESS)
}

/// One row as a person reads it. The last row of the table is the total, which is why `total` is
/// not treated specially here: it is the same addition with more in it.
fn usage_cells(row: &UsageRow) -> Vec<String> {
    let cached =
        if row.input_tokens > 0 && row.cached_input_tokens > 0 { format!("{}%", (100 * row.cached_input_tokens) / row.input_tokens) } else { "-".to_owned() };
    let cost = match row.estimated_cost {
        Some(cost) => format_cost(cost),
        None if row.unpriced => "unknown".to_owned(),
        None => "-".to_owned(),
    };
    vec![row.key.clone(), format!("{}", row.responses), format_tokens(row.input_tokens), format_tokens(row.output_tokens), cached, cost]
}

/// How a listing was scoped, for the sentence that says it found nothing.
fn scope(all: bool, archived: bool) -> &'static str {
    match (all, archived) {
        (true, _) => "any project",
        (false, true) => "this directory's archived sessions",
        (false, false) => "this directory",
    }
}

/// Move a session of this directory into its archive, or back out of it.
fn archive(paths: &TauPaths, wanted: &str, archive: bool) -> Result<ExitCode, String> {
    let manager = SessionManager::new(paths.clone());
    let cwd = current_dir(None)?;
    let wanted = wanted.trim();
    // Nothing typed, or a blank, is nobody's name either: the empty string normalizes to no name,
    // and "no session of this directory is called " is a sentence with a hole in it. So the empty
    // argument keeps the refusal it has always had, and anything with letters in it is allowed to
    // be a name further down, where the id rules are asked only of a string that could be an id.
    if wanted.is_empty() {
        tau_coding::session_manager::validate_session_id(wanted)?;
    }
    let (saved, archived) = (manager.list(&cwd), manager.list_archived(&cwd));
    let (candidates, others) = if archive { (&saved, &archived) } else { (&archived, &saved) };
    // The id rules are asked only of a string that could be an id at all: a name with a space in it
    // cannot be one, and "invalid session id" is not the answer to "which session is called Payments
    // retry". `--resume` gave that up in phase 71; a command that takes `<SESSION>` has no business
    // being stricter than the one that opens one.
    if tau_coding::session_manager::validate_session_id(wanted).is_ok() {
        // A whole id is looked for before anything is taken for the beginning of one: the id
        // of a session that is in the other state, or in another project, never moves a
        // different session whose id merely begins the same way.
        if !candidates.iter().any(|session| session.id == wanted) {
            if others.iter().any(|session| session.id == wanted) {
                return Err(format!("Session {wanted} is {}.", if archive { "already archived" } else { "not archived" }));
            }
            if manager.exists(wanted) {
                return Err(format!("Session {wanted} belongs to another directory. Run this where the session was made."));
            }
        }
        // The session with exactly this id, or else the only one whose id begins with it.
        if let Some(session) = SessionManager::pick(candidates, wanted).map_err(|error| error.to_string())? {
            return move_one(&manager, &session, archive);
        }
    }
    // Then the name it was given. The command says which pool — `tau unarchive` looks in the archive
    // and nowhere else — so a name is asked of the offered pool, then of the other one here, then of
    // any other project, and each refusal says where the session actually is.
    if let Some(session) = SessionManager::named(candidates, wanted).map_err(|error| error.to_string())? {
        return move_one(&manager, &session, archive);
    }
    if SessionManager::named(others, wanted).map_err(|error| error.to_string())?.is_some() {
        return Err(format!("Session {wanted} is {}.", if archive { "already archived" } else { "not archived" }));
    }
    // A name that fits two sessions somewhere else is refused as the thing it is — a session of
    // another directory — rather than as an argument this one cannot parse.
    if SessionManager::named(&manager.list_all(), wanted).ok().flatten().is_some() {
        return Err(format!("Session {wanted} belongs to another directory. Run this where the session was made."));
    }
    Err(format!(
        "No {} session of this directory is called {wanted}, and no id is or begins with it. `tau sessions{}` lists them.",
        if archive { "saved" } else { "archived" },
        if archive { "" } else { " --archived" }
    ))
}

/// The move of one resolved session, and the line that says it happened.
fn move_one(manager: &SessionManager, session: &SessionInfo, archive: bool) -> Result<ExitCode, String> {
    let path = if archive { manager.archive(session) } else { manager.unarchive(session) }?;
    say!("{} {} ({})", if archive { "Archived" } else { "Restored" }, session.title(), path.display());
    Ok(ExitCode::SUCCESS)
}

pub(crate) async fn rename(paths: &TauPaths, wanted: &str, name: &[String]) -> Result<ExitCode, String> {
    let manager = SessionManager::new(paths.clone());
    let cwd = current_dir(None)?;
    let wanted = wanted.trim();
    let name = name.join(" ");
    // A path names a session that no id prefix can reach, and it is the same distinction `export`
    // makes: the file is taken as it stands, and only a name that cannot be a path is looked up.
    let session = if crate::names_a_file(wanted) {
        let file = tau_coding::paths::expand_user(wanted);
        if !file.is_file() {
            return Err(format!("there is no session file at {}", file.display()));
        }
        // `info_of` reads the file the way the listing does, so a path and an id cannot come to
        // different answers about the same session.
        manager.info_of(&file).ok_or_else(|| format!("{} holds no session this version reads.", file.display()))?
    } else {
        tau_coding::session_manager::validate_session_id(wanted)?;
        // Saved here first: a name is worth correcting in the list a person is looking at. Archived
        // and other-project sessions come next, because `rename` has no reason to prefer one place.
        let saved = manager.list(&cwd);
        match SessionManager::pick(&saved, wanted).map_err(|error| error.to_string())? {
            Some(session) => session,
            // An archived session is named from the archive, and `find` refuses archived ids for the
            // reason it refuses them when resuming: a person has to say which they mean. Here they have
            // said it, because a rename has nowhere else to go.
            None => match SessionManager::pick(&manager.list_archived(&cwd), wanted).map_err(|error| error.to_string())? {
                Some(session) => session,
                None => manager.find(Some(&cwd), wanted).map_err(|error| error.to_string())?,
            },
        }
    };
    let said = manager.rename(&session, &name).await?;
    say!("Renamed {} to \"{said}\"", session.title());
    Ok(ExitCode::SUCCESS)
}

pub(crate) async fn export(paths: &TauPaths, session: &str, format: Option<String>, output: Option<PathBuf>, include_jsonl: bool) -> Result<ExitCode, String> {
    let (_, catalog) = load_catalog(paths)?;
    let cwd = current_dir(None)?;
    let file = if crate::names_a_file(session) {
        let file = tau_coding::paths::expand_user(session);
        if !file.is_file() {
            return Err(format!("there is no session file at {}", file.display()));
        }
        file
    } else {
        SessionManager::new(paths.clone()).find(Some(&cwd), session).map_err(|error| error.to_string())?.path
    };
    let format = match format {
        Some(format) => format.parse::<ExportFormat>()?,
        None => output.as_ref().and_then(|path| path.extension()).and_then(|extension| extension.to_str()?.parse().ok()).unwrap_or_default(),
    };
    let html = HtmlExportOptions { include_jsonl, include_system: false };
    let report = export_session_file_report(&catalog, &file, format, output.as_deref(), &cwd, html).await.map_err(|error| error.to_string())?;
    say!("Exported the session to {}", report.path.display());
    if let Some(warning) = report.warning {
        crate::output::say_aside!("{warning}");
    }
    Ok(ExitCode::SUCCESS)
}

async fn models(paths: &TauPaths, provider: Option<String>, all: bool, as_json: bool, probe: bool) -> Result<ExitCode, String> {
    let (_, catalog) = load_catalog(paths)?;
    let credentials = CredentialStore::new(paths.credentials_file());
    if let Some(name) = &provider
        && catalog.provider(name).is_none()
    {
        return Err(format!("unknown provider: {name}. `tau providers` lists them"));
    }
    if probe {
        let name = provider.as_deref().ok_or_else(|| "`--probe` needs the provider to ask: tau models --provider NAME --probe".to_owned())?;
        return probe_models(paths, &catalog, &credentials, name, as_json).await;
    }
    let selected: Vec<&ProviderEntry> = catalog
        .providers
        .iter()
        .filter(|entry| provider.as_ref().is_none_or(|name| *name == entry.name))
        .filter(|entry| all || provider.is_some() || auth_status(entry, &credentials).is_usable())
        .collect();
    if as_json {
        let models: Vec<serde_json::Value> = selected
            .iter()
            .flat_map(|entry| {
                entry.models.iter().map(|model| {
                    json!({
                        "provider": entry.name,
                        "id": model,
                        "name": entry.model_name(model),
                        "contextWindow": entry.context_window(model),
                        "supportsImages": entry.supports_images(model),
                        "thinkingLevels": entry.thinking_levels(model).iter().map(|level| level.as_str()).collect::<Vec<_>>(),
                    })
                })
            })
            .collect();
        print_json(&json!(models));
        return Ok(ExitCode::SUCCESS);
    }
    if selected.is_empty() {
        say!("No provider has credentials yet. Run `tau login`, or `tau models --all` to see every model.");
        return Ok(ExitCode::SUCCESS);
    }
    let mut rows = Vec::new();
    for entry in selected {
        for model in &entry.models {
            let window = entry.context_window(model).map_or(String::new(), |window| format!("{} ctx", format_tokens(window)));
            let thinking = if entry.thinking_levels(model).is_empty() { "" } else { "thinking" };
            let images = if entry.supports_images(model) { "images" } else { "" };
            rows.push(vec![format!("{}/{model}", entry.name), window, thinking.to_owned(), images.to_owned()]);
        }
    }
    print_table(&rows);
    Ok(ExitCode::SUCCESS)
}

/// Ask one provider's own server what its models can do, and say what to write down. Nothing is
/// written here: a table in `config.toml` belongs to the user, and a provider Tau owns is re-added
/// with `tau login`, which saves the answer as it goes.
async fn probe_models(paths: &TauPaths, catalog: &Catalog, credentials: &CredentialStore, provider: &str, as_json: bool) -> Result<ExitCode, String> {
    let entry = catalog.provider(provider).ok_or_else(|| format!("unknown provider: {provider}. `tau providers` lists them"))?;
    let key = match auth_status(entry, credentials) {
        AuthStatus::SavedKey => credentials.api_key(entry.credential_key()),
        AuthStatus::Environment(name) => std::env::var(name).ok().filter(|value| !value.trim().is_empty()),
        _ => None,
    };
    let signal = tau_ai::CancellationToken::new();
    let facts = provider_probe::probe_entry(entry, key.as_deref(), &signal).await.map_err(|error| error.to_string())?;
    if facts.is_empty() {
        say!("{} listed no model Tau could read.", entry.base_url);
        return Ok(ExitCode::SUCCESS);
    }
    if as_json {
        let models: Vec<serde_json::Value> = facts
            .iter()
            .map(|model| {
                json!({
                    "id": model.id,
                    "configured": entry.has_model(&model.id),
                    "contextWindow": model.context_window,
                    "supportsImages": model.images,
                    "thinkingLevels": model.levels.iter().map(|level| level.as_str()).collect::<Vec<_>>(),
                    "thinkingLevelWords": model.level_words,
                    "defaultThinkingLevel": model.default_level.map(|level| level.as_str()),
                })
            })
            .collect();
        print_json(&json!({ "provider": provider, "models": models }));
        return Ok(ExitCode::SUCCESS);
    }
    say!("{} answers for {} {}:", entry.display_name, facts.len(), if facts.len() == 1 { "model" } else { "models" });
    for model in &facts {
        let unlisted = if entry.has_model(&model.id) { "" } else { "   (not configured)" };
        say!("  {model}{unlisted}");
    }
    let configured: Vec<ModelFacts> = facts.iter().filter(|model| entry.has_model(&model.id)).cloned().collect();
    let chosen = if configured.is_empty() { facts.clone() } else { configured };
    if chosen.iter().any(|model| !entry.thinking_levels(&model.id).is_empty()) {
        say!("This provider already declares thinking levels, so Tau sends what is declared rather than what is above.");
    } else if !entry.builtin && saved_provider(paths, provider) {
        say!("Re-add it to save what the server says: tau login {provider} --url {}", entry.base_url);
    } else {
        say!("\nWhat the server offers, as lines for its table in {}:", paths.config_file().display());
        say!("{}", provider_probe::config_snippet(&chosen));
    }
    Ok(ExitCode::SUCCESS)
}

/// Whether a provider comes from `providers.json`, the file Tau owns.
fn saved_provider(paths: &TauPaths, name: &str) -> bool {
    tau_coding::managed_providers::ManagedProviders::load(paths).into_iter().any(|saved| saved.name == name)
}

fn providers(paths: &TauPaths, as_json: bool) -> Result<ExitCode, String> {
    let (_, catalog) = load_catalog(paths)?;
    let credentials = CredentialStore::new(paths.credentials_file());
    if as_json {
        let providers: Vec<serde_json::Value> = catalog
            .providers
            .iter()
            .map(|entry| {
                let status = auth_status(entry, &credentials);
                json!({
                    "name": entry.name,
                    "displayName": entry.display_name,
                    "ready": status.is_usable(),
                    "auth": status.describe(),
                    "apiKeyEnv": entry.api_key_env,
                    "models": entry.models.len(),
                    "defaultModel": entry.default_model,
                    "builtin": entry.builtin,
                })
            })
            .collect();
        print_json(&json!(providers));
        return Ok(ExitCode::SUCCESS);
    }
    let rows: Vec<Vec<String>> = catalog
        .providers
        .iter()
        .map(|entry| {
            let status = auth_status(entry, &credentials);
            let mark = if status.is_usable() { "ready" } else { "-" };
            // What to set to make the provider ready, for the ones that take a key.
            let variable = entry.api_key_env.clone().unwrap_or_default();
            vec![entry.name.clone(), mark.to_owned(), status.describe(), variable, format!("{} models", entry.models.len()), entry.display_name.clone()]
        })
        .collect();
    print_table(&rows);
    say!("\nConnect one with: tau login <provider>");
    Ok(ExitCode::SUCCESS)
}

fn logout(paths: &TauPaths, provider: &str) -> Result<ExitCode, String> {
    let (_, catalog) = load_catalog(paths)?;
    let entry = catalog.provider(provider).ok_or_else(|| format!("unknown provider: {provider}. `tau providers` lists them"))?;
    let credentials = CredentialStore::new(paths.credentials_file());
    if !credentials.remove(entry.credential_key()).map_err(|error| error.to_string())? {
        say!("No saved credentials for {}.", entry.display_name);
        return Ok(ExitCode::SUCCESS);
    }
    say!("Removed the saved credentials for {}.", entry.display_name);
    let status = auth_status(entry, &credentials);
    if status.is_usable() {
        say!("It can still be used: {}.", status.describe());
    } else {
        // Do not start the next session on a model that can no longer be reached.
        let _ = State::update(&paths.state_file(), |state| {
            if state.last_model.as_ref().is_some_and(|last| last.provider == entry.name) {
                state.last_model = None;
            }
        });
    }
    Ok(ExitCode::SUCCESS)
}

fn trust(paths: &TauPaths, decision: Option<String>, cwd: Option<PathBuf>) -> Result<ExitCode, String> {
    let cwd = current_dir(cwd)?;
    let store = TrustStore::new(paths.trust_file());
    let resources = detect_protected_resources(paths, &cwd);
    let saved = |decision| store.set(&resources.cwd, decision).map_err(|error| error.0);
    match decision.as_deref().map(str::to_lowercase).as_deref() {
        None => {
            let state = match store.nearest(&resources.cwd).map_err(|error| error.0)? {
                Some((path, TrustDecision::Trusted)) => format!("trusted (saved for {})", path.display()),
                Some((path, TrustDecision::Untrusted)) => format!("not trusted (saved for {})", path.display()),
                None if resources.is_empty() => "not decided, and nothing in it needs trust".to_owned(),
                None => "not decided: Tau asks in the interactive interface and declines elsewhere".to_owned(),
            };
            say!("{}: {state}", resources.cwd.display());
            say!("Project files that need trust: {}", resources.describe());
            for path in &resources.sample_paths {
                say!("  {}", path.display());
            }
        }
        Some("yes" | "y" | "trust") => {
            saved(TrustDecision::Trusted)?;
            say!("{} is now trusted.", resources.cwd.display());
        }
        Some("no" | "n" | "untrust") => {
            saved(TrustDecision::Untrusted)?;
            say!("{} is now not trusted.", resources.cwd.display());
        }
        Some("forget" | "reset") => say!("{}", store.forget(&resources.cwd).map_err(|error| error.0)?),
        Some(other) => return Err(format!("unknown decision: {other}. Use yes, no or forget")),
    }
    Ok(ExitCode::SUCCESS)
}

/// The settings files of the Python version of Tau. This version reads none of them: its
/// settings are in `config.toml`.
const PYTHON_SETTINGS: [&str; 4] = ["providers.json", "catalog.toml", "settings.json", "tui.json"];

/// A folder that is there and cannot be listed, in the words `tau doctor` prints. A folder that is
/// not there at all is not a problem: that is what a home looks like before the first session.
fn unreadable_folder(path: &Path) -> Option<String> {
    if !path.exists() {
        return None;
    }
    if !path.is_dir() {
        return Some(format!("{} exists and is not a folder", path.display()));
    }
    match std::fs::read_dir(path) {
        Ok(_) => None,
        Err(error) => Some(format!("{} cannot be read: {error}", path.display())),
    }
}

/// The system's temporary directory, which is where the `bash` tool puts the outputs it could not
/// keep, and which is a different directory on every machine and every test.
fn temporary_directory() -> PathBuf {
    std::env::temp_dir()
}

fn doctor(paths: &TauPaths, extensions: &[Arc<dyn Extension>]) -> Result<ExitCode, String> {
    let mut problems = 0;
    say!("tau {}", env!("CARGO_PKG_VERSION"));
    say!("Home: {}{}", paths.home.display(), if paths.home.is_dir() { "" } else { " (not created yet)" });

    let config_file = paths.config_file();
    let catalog = match Config::load(&config_file) {
        Ok((config, diagnostics)) => {
            let state = if config_file.is_file() { "ok" } else { "none, using defaults" };
            say!("Config: {} ({state})", config_file.display());
            for diagnostic in &diagnostics {
                say!("  {}", diagnostic.format());
            }
            problems += diagnostics.len();
            Catalog::builtin()
                .and_then(|catalog| catalog.with_user_tables(config.providers))
                .map(|catalog| with_cached_models(catalog, paths))
                .map_err(|error| error.0)
        }
        Err(error) => Err(error.0),
    };
    let catalog = match catalog {
        Ok(catalog) => catalog,
        Err(error) => {
            say!("Config: {} (INVALID)\n  {error}", config_file.display());
            return Ok(ExitCode::FAILURE);
        }
    };

    let left_over: Vec<&str> = PYTHON_SETTINGS.into_iter().filter(|name| paths.home.join(name).is_file()).collect();
    if !left_over.is_empty() {
        say!(
            "Settings of the Python version, which this version does not read: {}. What you still want goes into {}.",
            left_over.join(", "),
            config_file.display()
        );
    }

    let credentials = CredentialStore::new(paths.credentials_file());
    let ready: Vec<String> = catalog
        .providers
        .iter()
        .map(|entry| (entry, auth_status(entry, &credentials)))
        .filter(|(_, status)| status.is_usable())
        .map(|(entry, status)| format!("{} ({})", entry.name, status.describe()))
        .collect();
    if ready.is_empty() {
        problems += 1;
        say!("Providers ready: none. Run `tau login`, or set an API key such as ANTHROPIC_API_KEY.");
    } else {
        say!("Providers ready: {}", ready.join(", "));
    }
    match State::load(&paths.state_file()) {
        Ok(state) => match state.last_model {
            Some(model) => say!("Model used last: {}", model.key()),
            None => say!("Model used last: none yet"),
        },
        Err(error) => {
            problems += 1;
            say!("State: {error}");
        }
    }

    let manager = SessionManager::new(paths.clone());
    let cwd = current_dir(None)?;
    // The listing answers "none" for a folder it cannot open, and a doctor that repeats that number
    // has just told a person they have no sessions because a directory was unreadable.
    match unreadable_folder(&paths.sessions_dir()) {
        None => {
            let here = manager.list(&cwd);
            let everywhere = manager.list_all();
            say!("Sessions: {} in this directory, {} in all ({})", here.len(), everywhere.len(), paths.sessions_dir().display());
            // The listing counts files; this reads them. A session that cannot be opened is otherwise
            // only found at the moment someone tries to resume it, which is the worst time to learn
            // it. Archived sessions are read too: "your old conversations are damaged" is worth
            // knowing before the run that tries to bring one back.
            let health = tau_coding::session_manager::check_sessions(&manager.session_files());
            if health.has_problems() {
                problems += 1;
                let which = match (health.unread, health.empty) {
                    (unread, 0) => format!("{unread} of them cannot be opened at all"),
                    (0, empty) => format!("{empty} of them hold no entries"),
                    (unread, empty) => format!("{unread} of them cannot be opened and {empty} hold no entries"),
                };
                say!("  Sessions to look at: {which}: {}. `tau sessions --all --json` shows each file's path.", health.named.join(", "));
            }
            if health.files_with_skipped > 0 {
                say!(
                    "  {} line(s) across {} file(s) are not entries this Tau reads, and were skipped. One of them may be an interrupted write; a session of the Python version has lines like this by design.",
                    health.lines_skipped,
                    health.files_with_skipped
                );
            }
        }
        Some(why) => {
            problems += 1;
            say!("Sessions: {why}, so none are counted. Nothing is deleted or written there until it can be read.");
        }
    }
    let resources = detect_protected_resources(paths, &cwd);
    match TrustStore::new(paths.trust_file()).nearest(&resources.cwd) {
        Ok(Some((_, TrustDecision::Trusted))) => say!("This project: trusted ({})", resources.describe()),
        Ok(Some((_, TrustDecision::Untrusted))) => say!("This project: not trusted ({})", resources.describe()),
        Ok(None) if resources.is_empty() => say!("This project: nothing in it needs trust"),
        Ok(None) => say!("This project: not decided ({})", resources.describe()),
        Err(error) => {
            problems += 1;
            say!("Trust: {}", error.0);
        }
    }
    let names: Vec<&str> = extensions.iter().map(|extension| extension.name()).collect();
    say!("Extensions in this build: {}", if names.is_empty() { "none".to_owned() } else { names.join(", ") });

    // The one files-in-a-place-nobody-looks-in problem Tau has. A command that prints more than a
    // tool result keeps gets its whole output written to the system's temporary directory and never
    // taken away, which is right -- the result names the path -- and is also how a disk runs out
    // without anything ever having said where the space went.
    let (logs, log_bytes) = tau_coding::tools::bash::left_behind_in(&temporary_directory());
    if logs > 0 {
        say!(
            "Command output left behind: {logs} log(s) of {} in {}.",
            tau_coding::tools::truncate::format_size(log_bytes as usize),
            temporary_directory().display()
        );
        say!("  Tau does not delete these; each is the path a result named. Delete what you have read.");
    }

    // A file that is there and cannot be read is refused by the writers rather than replaced. That
    // is right once, and wrong to leave unsaid: as things stand a person finds out when an install
    // or a login stops, weeks after the file went.
    let mut unusable = Vec::new();
    // Each reason already names its own file, because the reader is the one that found it.
    if let Some(why) = crate::install::registry_problem(paths) {
        unusable.push(why);
    }
    if let Some(why) = tau_coding::managed_providers::ManagedProviders::problem(paths) {
        unusable.push(why);
    }
    for line in &unusable {
        say!("There and unusable: {line}");
    }
    if !unusable.is_empty() {
        say!("  Tau will not write over these files. Mend them, or move them aside and let Tau write new ones.");
        problems += unusable.len();
    }
    say!("{}", if problems == 0 { "Everything looks fine.".to_owned() } else { format!("{problems} thing(s) need attention.") });
    Ok(if problems == 0 { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

async fn update(paths: &TauPaths, models: bool, offline: bool) -> Result<ExitCode, String> {
    if !models {
        return Err("This build has no self-update source. Use `tau update --models` to refresh model lists.".to_owned());
    }
    let (config, _) = Config::load(&paths.config_file()).map_err(|error| error.0)?;
    let signal = tau_ai::CancellationToken::new();
    let refresh = refresh_public_models(paths, offline || config.model_discovery_offline(), true, &signal);
    tokio::pin!(refresh);
    let report = tokio::select! {
        result = &mut refresh => result,
        interrupted = tokio::signal::ctrl_c() => {
            if interrupted.is_err() {
                refresh.await
            } else {
                signal.cancel();
                let _ = refresh.await;
                return Ok(ExitCode::from(130));
            }
        }
    }
    .map_err(|error| error.to_string())?;
    match report {
        RefreshReport::Replaced { models_dev, nvidia } => {
            for (name, changes) in [("models.dev", models_dev), ("NVIDIA", nvidia)] {
                let Changes { added, changed, removed, not_modified } = changes;
                if not_modified {
                    say!("{name}: not modified");
                } else {
                    say!("{name}: {added} added, {changed} changed, {removed} removed");
                }
            }
        }
        RefreshReport::ConcurrentUpdate => say!("Another Tau already refreshed the model cache."),
        RefreshReport::Fresh => say!("The model cache is up to date."),
    }
    Ok(ExitCode::SUCCESS)
}

async fn local(paths: &TauPaths, action: Option<String>, target: Vec<String>, yes: bool, offline: bool) -> Result<ExitCode, String> {
    use std::io::IsTerminal;
    use tau_coding::local::{self, LocalCommand};

    let (mut config, _) = Config::load(&paths.config_file()).map_err(|error| error.0)?;
    if offline {
        config.offline = Some(true);
    }
    let line = action.into_iter().chain(target).collect::<Vec<_>>().join(" ");
    let command = LocalCommand::parse(&line).map_err(|error| error.to_string())?;
    if command.needs_network() && config.model_discovery_offline() {
        return Err("Local model discovery and management are disabled in offline mode.".to_owned());
    }
    if matches!(&command, LocalCommand::Refresh | LocalCommand::Mutate(..)) && config.providers.iter().any(|table| table.name.trim() == local::PROVIDER) {
        return Err("Remove or rename the manually configured llama.cpp provider before using local management.".to_owned());
    }
    let confirmed = command.mutation(&config).map_err(|error| error.to_string())?;
    if let Some(mutation) = confirmed.as_ref().filter(|_| !yes) {
        let description = mutation.summary();
        if !std::io::stdin().is_terminal() {
            return Err(format!("This operation needs confirmation: {description}. Use --yes to confirm it."));
        }
        let response = login::read_line(format!("Confirm: {description}? Type yes to continue: ")).await?;
        if response != "yes" {
            return Err("Local model operation cancelled.".to_owned());
        }
    }
    let signal = tau_ai::CancellationToken::new();
    let run = async {
        match confirmed {
            Some(mutation) => local::apply(paths, &config, mutation, &signal).await,
            None => local::inspect(paths, &config, command, &signal).await,
        }
    };
    tokio::pin!(run);
    let result = tokio::select! {
        result = &mut run => result,
        interrupted = tokio::signal::ctrl_c() => {
            if interrupted.is_err() {
                run.await
            } else {
                signal.cancel();
                let message = run.await.map_or_else(|error| error.to_string(), |result| result.text);
                crate::output::say_aside!("{message}");
                return Ok(ExitCode::from(130));
            }
        }
    }
    .map_err(|error| error.to_string())?;
    say!("{}", result.text);
    Ok(ExitCode::SUCCESS)
}

pub async fn run(command: Command, paths: &TauPaths, extensions: &[Arc<dyn Extension>]) -> Result<ExitCode, String> {
    match command {
        Command::Sessions { all, archived, json, query, older_than } => sessions(paths, all, archived, json, query.as_deref(), older_than),
        Command::Usage { all, archived, days, by, json } => usage(paths, all, archived, days, by, json),
        Command::Archive { session } => archive(paths, &session, true),
        Command::Unarchive { session } => archive(paths, &session, false),
        Command::Delete { session, older_than, yes, archived } => remove(paths, session.as_deref(), older_than, yes, archived).await,
        Command::Rename { session, name } => rename(paths, &session, &name).await,
        Command::Export { session, destination, format, output, include_jsonl } => export(paths, &session, format, output.or(destination), include_jsonl).await,
        Command::Models { provider, all, probe, json } => models(paths, provider, all, json, probe).await,
        Command::Update { models, offline } => update(paths, models, offline).await,
        Command::Local { action, target, yes, offline } => local(paths, action, target, yes, offline).await,
        Command::Providers { json } => providers(paths, json),
        Command::Login { provider, api_key, url, models, thinking, thinking_format } => {
            let (_, catalog) = load_catalog(paths)?;
            let new = url.map(|url| login::NewProvider { name: provider.clone(), url: Some(url), models, thinking, thinking_format });
            login::run(paths, &catalog, provider, api_key, new).await
        }
        Command::Logout { provider } => logout(paths, &provider),
        Command::Trust { decision, cwd } => trust(paths, decision, cwd),
        Command::Doctor => doctor(paths, extensions),
        Command::Install { source, force } => install::install(paths, source.as_deref(), force),
        Command::Uninstall { name } => install::uninstall(paths, &name),
        Command::Extensions { json } => {
            // Both files are read for display, a project's even when nothing has decided its trust,
            // because "what would be left out here" is the question `tau extensions` is asked to
            // answer. `list` says where each name came from; a session applies the trust rule.
            let (config, _) = tau_coding::config::Config::load(&paths.config_file()).unwrap_or_default();
            let cwd = std::env::current_dir().unwrap_or_default();
            let available: Vec<&str> = extensions.iter().map(|extension| extension.name()).collect();
            let (off, _) = tau_coding::extensions::extension_exclusions(paths, &config, &cwd, true, &[], &[], &available);
            install::list(paths, &cwd, extensions, &off, json)
        }
        Command::Harness {
            action,
            directory,
            other,
            out,
            label,
            model,
            max_turns,
            timeout,
            editor_model,
            editor_turns,
            editor_timeout,
            rounds,
            parallel,
            keep_going,
            library,
            library_entries,
            learn,
            no_adopt,
            select,
            json,
        } => {
            let options = crate::harness_command::Options {
                out,
                label,
                model,
                max_turns,
                timeout,
                editor_model,
                editor_turns,
                editor_timeout,
                rounds,
                parallel,
                keep_going,
                library,
                library_entries,
                learn,
                no_adopt,
                select,
            };
            crate::harness_command::run(paths, extensions, action.as_deref(), directory, other, options, json).await
        }
        Command::Completions { shell } => completions(shell),
    }
}

/// Print the completion script for one shell.
///
/// It is written from the same definitions that parse the command line, which is the whole reason
/// to have it: a script copied into a dotfile says `tau archive` takes an id until the day it does
/// not, and nothing tells anyone. `tau` on `PATH` is what the shell should complete, and the
/// script goes to standard output so it can be redirected wherever the shell wants it.
///
/// The zsh script gets one correction on the way out, in [`zsh_word_slots`], because the generator
/// reads Tau's command line with its words in the wrong order.
fn completions(shell: clap_complete::aot::Shell) -> Result<ExitCode, String> {
    let mut script = Vec::new();
    clap_complete::aot::generate(shell, &mut Cli::command(), "tau", &mut script);
    let script = String::from_utf8_lossy(&script);
    let script = if shell == clap_complete::aot::Shell::Zsh { Cow::Owned(zsh_word_slots(&script)) } else { Cow::Borrowed(script.as_ref()) };
    // `say!` rather than a write of the bytes: a completion script piped into `head` is a person
    // looking at it, and a panic on the closed pipe is not what they came for.
    say!("{}", script.trim_end_matches('\n'));
    Ok(ExitCode::SUCCESS)
}

/// Put Tau's subcommand back in the word zsh will look for it in.
///
/// `clap_complete` lays a zsh script out for a command line that takes its positional arguments
/// *before* its subcommand — `tool <PROMPT> <COMMAND> <arguments>` — so it emits a spec for the
/// top-level positional and dispatches the command on the word after it, `$line[2]`. Tau is the
/// other shape: `PROMPT` and a subcommand are mutually exclusive (`args_conflicts_with_subcommands`),
/// so the command is the first word. Left as generated, every zsh completion of a command's own
/// argument is one word late and offers command names instead: `tau export <TAB>` lists commands
/// rather than files, and `tau completions <TAB>` lists commands rather than shells. Dropping the
/// spec for the top-level positional and reading the command from `$line[1]` is the whole
/// correction, and `PROMPT` is what the spec was for — a prompt is free text, and a static script
/// has never been able to complete it. The words of a prompt then offer nothing, which is also
/// better: `tau fix the <TAB>` used to suggest subcommands.
///
/// Options are untouched by this, because `_arguments` matches them wherever they stand: `--mode`
/// has always offered its four modes, and `-r` has always offered files.
///
/// When the anchor is not there — a different generator, a renamed field — the script is passed
/// through as clap wrote it, which is the old behaviour rather than a broken one. The test for
/// `tau completions zsh` pins the shape, so the day that happens the test says so instead of the
/// completion quietly going back to being one word late.
fn zsh_word_slots(script: &str) -> String {
    // The spec for the top-level positional, in the form zsh writes it: `'::` for an optional
    // argument, then its id. Anchored on the id and not on the help text, which is edited freely.
    const PROMPT_SPEC: &str = "'::prompt ";
    const DISPATCH: &str = "case $line[2] in";
    let Some(spec) = script.find(PROMPT_SPEC) else { return script.to_owned() };
    let Some(newline) = script[spec..].find('\n') else { return script.to_owned() };
    let after_spec = spec + newline + 1;
    let Some(dispatch) = script[after_spec..].find(DISPATCH) else { return script.to_owned() };
    let dispatch = after_spec + dispatch + DISPATCH.len();
    let mut corrected = String::with_capacity(script.len());
    corrected.push_str(&script[..spec]);
    // The region between the spec and the end of the `case` line is the top-level dispatch block,
    // which is where the shifted word indexes are. Nested blocks already read `$line[1]`.
    corrected.push_str(&script[after_spec..dispatch].replace("$line[2]", "$line[1]"));
    corrected.push_str(&script[dispatch..]);
    corrected
}
