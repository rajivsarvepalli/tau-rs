//! Writes a digest of this session to a file, so the next one can start where this one got to.
//!
//! A session reaches a point where starting again is the right move: the context is nearly full, the
//! work spans a restart, or somebody else has to pick it up. What the next session needs is not the
//! transcript — three hundred messages of exploration is the thing being escaped — and not a summary
//! from a model either, because a summary can leave out the one constraint that matters and nobody
//! can tell.
//!
//! So this writes what the session *did*, taken from the record itself:
//!
//! ```text
//! # Handoff from a Tau session
//!
//! - session: 4f2a91c0d3e47b56 (payments retry)
//! - project: /work/payments
//! - written: 2026-12-02 11:20
//! - model: claude-sonnet-4-5 · 14 turns · 6 tool calls
//!
//! ## What was asked
//!
//! > The retry loop charges twice when the gateway answers 502 after the capture. Find it.
//!
//! ## Files this session changed
//!
//! - edit `src/gateway/retry.py`
//! - write `tests/test_retry_double.py`
//!
//! ## Where it left off
//!
//! So the double charge is the `finally` block re-sending a capture that already succeeded. I have
//! not changed it yet because the test needs the gateway fixture first.
//!
//! Continue in a new session with:
//!
//!     tau "read HANDOFF.md in this project and carry on"
//! ```
//!
//! It is written by the program, from the session file, which is what makes it trustworthy in a way a
//! generated summary is not: the files listed are the ones a tool reported changing, the prompt is the
//! one that was actually sent, and the closing text is the last thing the model said to the person.
//! Nothing is inferred and nothing is invented. Where the record is thin — a session with no writes, a
//! first prompt that was a shell command — the section says so instead of quietly dropping it.
//!
//! `/handoff [path]` writes `HANDOFF.md` in the project by default. It will not overwrite a file it
//! did not write: the marker line at the top is what tells the two apart, and a handoff file is exactly
//! the kind of file someone may have real notes in.

use std::path::{Path, PathBuf};

use tau_coding::extensions::prelude::*;

/// What the file begins with, and what makes it recognisable as this extension's own output.
const MARKER: &str = "# Handoff from a Tau session";

/// The default place it goes.
const DEFAULT: &str = "HANDOFF.md";

/// An extension that hands a session on to the next one.
#[derive(Debug, Default)]
pub struct Handoff;

impl Extension for Handoff {
    fn name(&self) -> &str {
        "handoff"
    }

    fn register(&self, api: &mut ExtensionApi<'_>) {
        api.register_command_with_details(
            "handoff",
            "Write this session to a file so a new one can carry on from it.",
            "/handoff [path]",
            &[],
            |args: String, context: ExtensionContext| async move { Ok(Some(write(&context, args.trim()).await)) },
        );
    }
}

/// What the session has been, as the record shows it. Every field is optional because a young session
/// has almost none of them, and a digest that omits a section silently is a digest a reader cannot
/// rely on.
#[derive(Debug, Default)]
struct Digest {
    id: String,
    name: Option<String>,
    project: String,
    asked: Option<String>,
    turns: usize,
    calls: usize,
    model: Option<String>,
    /// Files a tool changed, in the order they were first touched, each with what was done to it.
    changed: Vec<(String, &'static str)>,
    /// The last thing the model said that had words in it.
    closing: Option<String>,
}

fn collect(context: &ExtensionContext) -> Digest {
    let session = &context.session;
    let mut digest = Digest {
        id: session.session_id(),
        name: session.session_name(),
        project: session.cwd().display().to_string(),
        model: Some(session.model().model.clone()),
        ..Digest::default()
    };

    let mut seen: Vec<String> = Vec::new();
    for message in session.messages() {
        match &*message {
            AgentMessage::User(user) => {
                // The first real prompt is the one that says what the session was for. A shell
                // command the person ran is not that, and is skipped rather than quoted.
                if digest.asked.is_none() && !user.text().trim().is_empty() {
                    digest.asked = Some(user.text().trim().to_owned());
                }
            }
            AgentMessage::Assistant(assistant) => {
                // The last thing said in words, not the last tool call: where a session left off is
                // what it told the person, and a model that ran out of context mid-thought has no
                // better trace of that than its own sentence.
                let spoken = assistant.text();
                if !spoken.trim().is_empty() {
                    digest.closing = Some(speaken_trimmed(&spoken));
                }
                for call in assistant.tool_calls() {
                    digest.calls += 1;
                    if let Some(path) = call.arguments.get("path").and_then(Value::as_str) {
                        let kind = if call.name == "write" { "write" } else { "edit" };
                        if !seen.iter().any(|known| known == path) {
                            seen.push(path.to_owned());
                            digest.changed.push((path.to_owned(), kind));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    digest.turns = session.stats().turn_count as usize;
    digest
}

/// The last thing the model said, with the running headroom a file needs rather than the whole of a
/// reply that may itself be the length of a session.
fn speaken_trimmed(text: &str) -> String {
    const KEEP: usize = 1_200;
    let trimmed = text.trim();
    if trimmed.chars().count() <= KEEP {
        return trimmed.to_owned();
    }
    let cut = trimmed.char_indices().nth(KEEP).map(|(index, _)| index).unwrap_or(trimmed.len());
    let head = trimmed[..cut].trim_end();
    let tail = trimmed[trimmed.len() - 200..].trim_start();
    format!("{head}\n\n(… the middle of that reply is left out …)\n\n{tail}")
}

/// The file's text. Markdown because it is meant to be read by a person and then by a model, and both
/// read this better than anything else.
fn text(digest: &Digest) -> String {
    let mut lines = vec![MARKER.to_owned(), String::new()];
    // The marker says who wrote the file; these two are read back before deciding to overwrite it.
    lines.push(format!("- session: {}{}", digest.id, digest.name.as_deref().map(|name| format!(" ({name})")).unwrap_or_default()));
    lines.push(format!("- project: {}", digest.project));
    lines.push(format!("- written: {}", now()));
    lines.push(format!("- model: {} · {} turns · {} tool calls", digest.model.as_deref().unwrap_or("unknown"), digest.turns, digest.calls));

    lines.extend(["".to_owned(), "## What was asked".to_owned(), String::new()]);
    match &digest.asked {
        Some(asked) => lines.extend(asked.lines().map(|line| format!("> {line}"))),
        // A session opened and used for shell commands only has no question to quote, and that is a
        // fact worth telling the next reader rather than leaving them to infer from a blank.
        None => lines.push("(nothing was asked in this session)".to_owned()),
    }

    lines.extend(["".to_owned(), "## Files this session changed".to_owned(), String::new()]);
    if digest.changed.is_empty() {
        lines.push("(no files were changed)".to_owned());
    } else {
        lines.extend(digest.changed.iter().map(|(path, kind)| format!("- {kind} `{path}`")));
    }

    lines.extend(["".to_owned(), "## Where it left off".to_owned(), String::new()]);
    lines.push(match &digest.closing {
        Some(closing) => closing.trim().to_owned(),
        None => "(the session said nothing yet)".to_owned(),
    });

    lines.extend([
        String::new(),
        "Continue in a new session with:".to_owned(),
        String::new(),
        format!("    tau \"read {DEFAULT} in this project and carry on\""),
        String::new(),
    ]);
    lines.join("\n")
}

/// Write it, or say why not.
async fn write(context: &ExtensionContext, args: &str) -> String {
    let name = if args.is_empty() { DEFAULT.to_owned() } else { args.split_whitespace().collect::<Vec<_>>().join("-") };
    let target = resolve(context, Path::new(&name));
    if let Some(parent) = target.parent()
        && let Err(error) = tokio::fs::create_dir_all(parent).await
    {
        return format!("handoff: could not create {}: {error}", parent.display());
    }
    match tokio::fs::read_to_string(&target).await {
        // Ours, so replacing it is what the person asked for twice in a row means.
        Ok(existing) if existing.starts_with(MARKER) || existing.starts_with(OLD_MARKER) => {}
        Ok(_) => {
            return format!(
                "handoff: {} already exists and was not written by this command, so nothing was changed. `/handoff <other-name>` writes somewhere else.",
                display(context, &target)
            );
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return format!("handoff: could not read {}: {error}", display(context, &target)),
    }
    let body = text(&collect(context));
    match tokio::fs::write(&target, body).await {
        Ok(()) => format!(
            "Wrote {} — the next session can pick it up with `tau \"read {} in this project and carry on\"`.",
            display(context, &target),
            display(context, &target)
        ),
        Err(error) => format!("handoff: could not write {}: {error}", display(context, &target)),
    }
}

/// The marker as versions before this one spelled it, so a file written by an older handoff is still
/// recognised as its own rather than treated as somebody's notes.
const OLD_MARKER: &str = "# Tau session handoff";

/// A path as the tools take it: absolute as written, `~` written out, otherwise under the project.
fn resolve(context: &ExtensionContext, path: &Path) -> PathBuf {
    let expanded = tau_coding::paths::expand_user(&path.display().to_string());
    if expanded.is_absolute() { expanded } else { context.session.cwd().join(expanded) }
}

/// A path for a message, spelled from the project when it is inside it.
fn display(context: &ExtensionContext, path: &Path) -> String {
    match path.strip_prefix(context.session.cwd()) {
        Ok(relative) if !relative.as_os_str().is_empty() => relative.display().to_string(),
        _ => path.display().to_string(),
    }
}

/// The date and time, without pulling in a date crate for one line of a file.
fn now() -> String {
    let seconds = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|since| since.as_secs()).unwrap_or_default();
    stamp(seconds)
}

/// A UTC date and time for a count of seconds since the epoch. Days first, then the calendar: the
/// time of day is a division and the date is not, and getting that wrong is what a hand-written date
/// conversion is most likely to do.
fn stamp(seconds: u64) -> String {
    let (days, rest) = (seconds / 86_400, seconds % 86_400);
    let (year, month, day) = civil_from_days(days as i64);
    format!("{year:04}-{month:02}-{day:02} {:02}:{:02} UTC", rest / 3600 % 24, rest / 60 % 60)
}

/// Howard Hinnant's `civil_from_days`, which turns a day count into a calendar date without a table of
/// month lengths and without getting leap years wrong.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// The entry point `tau install` looks for.
pub fn extension() -> Arc<dyn Extension> {
    Arc::new(Handoff)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_date_line_matches_the_calendar() {
        // Dates a person can check by eye, including the two leap-day edges and the century year that
        // is not a leap year. Each is counted from the epoch, which is what the file is measured in.
        assert_eq!(stamp(0), "1970-01-01 00:00 UTC");
        assert_eq!(stamp(10_956 * 86_400 + 3_600), "1999-12-31 01:00 UTC");
        assert_eq!(stamp(11_016 * 86_400), "2000-02-29 00:00 UTC");
        assert_eq!(stamp(19_782 * 86_400 + 82_769), "2024-02-29 22:59 UTC");
        assert_eq!(stamp(20_789 * 86_400 + 41_400), "2026-12-02 11:30 UTC");
        assert_eq!(stamp(47_541 * 86_400), "2100-03-01 00:00 UTC");
    }

    #[test]
    fn the_digest_says_what_happened_in_the_words_the_record_has() {
        let digest = Digest {
            id: "4f2a91c0d3e47b56".to_owned(),
            name: Some("payments retry".to_owned()),
            project: "/work/payments".to_owned(),
            asked: Some("Find the double charge.".to_owned()),
            turns: 3,
            calls: 2,
            model: Some("claude-sonnet-4-5".to_owned()),
            changed: vec![("src/gateway/retry.py".to_owned(), "edit"), ("tests/test_retry.py".to_owned(), "write")],
            closing: Some("The finally block re-sends a capture.".to_owned()),
        };
        let text = text(&digest);
        assert!(text.starts_with(MARKER), "{text}");
        assert!(text.contains("4f2a91c0d3e47b56 (payments retry)"), "{text}");
        assert!(text.contains("> Find the double charge."), "{text}");
        assert!(text.contains("- edit `src/gateway/retry.py`"), "{text}");
        assert!(text.contains("- write `tests/test_retry.py`"), "{text}");
        assert!(text.contains("The finally block re-sends a capture."), "{text}");
        assert!(text.contains("tau \"read HANDOFF.md"), "{text}");
    }

    #[test]
    fn a_thin_session_says_so_instead_of_leaving_a_blank() {
        // The sections are the point of the file. One that is quietly missing is read as "nothing
        // changed", which is a different and worse claim than "this session asked nothing yet".
        let text = text(&Digest::default());
        assert!(text.contains("(nothing was asked in this session)"), "{text}");
        assert!(text.contains("(no files were changed)"), "{text}");
        assert!(text.contains("(the session said nothing yet)"), "{text}");
    }

    #[test]
    fn a_long_reply_is_cut_with_the_joining_said() {
        let long = format!("{}{}", "a".repeat(2_000), "the end");
        let cut = speaken_trimmed(&long);
        assert!(cut.contains("the middle of that reply is left out"), "{cut}");
        assert!(cut.starts_with('a') && cut.ends_with("the end"), "{cut}");
        assert!(cut.chars().count() < long.chars().count());
        // A reply that fits is left exactly as it was.
        assert_eq!(speaken_trimmed("  short and true  \n"), "short and true");
    }
}
