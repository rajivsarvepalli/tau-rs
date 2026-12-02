//! Files dragged into the terminal.
//!
//! A terminal has no event for a dropped file. It types the file's path, and that arrives as
//! a paste. How the path is written depends on the terminal: spaces escaped with a
//! backslash, the path in quotes, a `file://` address, or the bare path. A paste that is
//! nothing but the paths of files that exist is turned into those paths, written one way.

use std::path::Path;

/// The words of a line as a shell would cut it: quotes group, and outside Windows a
/// backslash takes the next character as it is. `None` when a quote is never closed.
pub fn shell_words(text: &str) -> Option<Vec<String>> {
    words(text, !cfg!(windows))
}

/// The same, with the question the platform answers put as an argument: does a backslash stand for an
/// escape outside quotes, and inside them for another backslash? A parameter as well as a `cfg!` so
/// that either platform's pair of rules can be checked on the machine that is not it — which is how
/// the mismatch between [`quoted`] and this was found at all.
fn words(text: &str, backslash_escapes: bool) -> Option<Vec<String>> {
    let (mut words, mut word, mut started) = (Vec::new(), String::new(), false);
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\'' => {
                started = true;
                loop {
                    match chars.next()? {
                        '\'' => break,
                        inner => word.push(inner),
                    }
                }
            }
            '"' => {
                started = true;
                loop {
                    match chars.next()? {
                        '"' => break,
                        // A backslash escapes a quote everywhere, and itself only where a backslash
                        // is an escape character to begin with. On Windows it is not one: a path is
                        // made of them, and `C:\work` in a paste means one separator, so leaving the
                        // doubling there in place would eat a path's own spelling.
                        '\\' if chars.peek().is_some_and(|next| *next == '"' || (*next == '\\' && backslash_escapes)) => word.extend(chars.next()),
                        inner => word.push(inner),
                    }
                }
            }
            '\\' if backslash_escapes => {
                started = true;
                word.extend(chars.next());
            }
            ch if ch.is_whitespace() => {
                if std::mem::take(&mut started) {
                    words.push(std::mem::take(&mut word));
                }
            }
            ch => {
                started = true;
                word.push(ch);
            }
        }
    }
    if started {
        words.push(word);
    }
    Some(words)
}

/// `%41` and its like turned back into the bytes they stand for.
fn percent_decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let hex = bytes.get(index + 1..index + 3).and_then(|pair| std::str::from_utf8(pair).ok()).and_then(|pair| u8::from_str_radix(pair, 16).ok());
        match (bytes[index], hex) {
            (b'%', Some(byte)) => {
                decoded.push(byte);
                index += 3;
            }
            (byte, _) => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// The path a word names, when it is the absolute path of something that exists.
fn existing(word: &str) -> Option<String> {
    let path = match word.strip_prefix("file://") {
        Some(address) => {
            // `file:///path` and `file://localhost/path` are files of this machine.
            let (host, path) = address.split_at(address.find('/')?);
            if !host.is_empty() && host != "localhost" {
                return None;
            }
            percent_decoded(path)
        }
        None => word.to_owned(),
    };
    (Path::new(&path).is_absolute() && Path::new(&path).exists()).then_some(path)
}

/// A path as it is written in a prompt: in double quotes when it has a space in it, with what the
/// quotes would otherwise hide escaped.
///
/// A backslash is escaped only where a shell reading the prompt would take it as an escape, which is
/// the rule [`shell_words`] follows when this version reads the same text back. On Windows the answer
/// is that it escapes nothing: the first version doubled every separator in a dropped path, so a file
/// at `C:\work\my shot.png` was pasted into the prompt as `C:\\work\\my shot.png`, which no
/// Windows shell, and no one reading the transcript, means. A test on Unix cannot see this at all,
/// because a Unix path has no backslash in it to double; it took the Windows runner.
fn written(path: &str) -> String {
    quoted(path, !cfg!(windows))
}

/// The same, with the question the platform answers put as an argument: does a backslash escape
/// anything where this will be read? A parameter rather than a `cfg!` because the Windows half of the
/// first version of this rule was written on macOS, agreed with its own test on macOS, and was wrong
/// in the only place it could be seen. Asking both halves of the rule as an argument lets either
/// machine check what the other one does.
fn quoted(path: &str, backslash_escapes: bool) -> String {
    if !path.contains(char::is_whitespace) {
        return path.to_owned();
    }
    let escaped = match backslash_escapes {
        true => path.replace('\\', "\\\\").replace('"', "\\\""),
        false => path.replace('"', "\\\""),
    };
    format!("\"{escaped}\"")
}

/// What a paste becomes when it is nothing but absolute paths of files that exist: those
/// paths, separated by spaces. `None` for every other paste.
pub fn dropped_paths(text: &str) -> Option<String> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    // One file whose path has spaces that nothing escapes.
    if let Some(path) = existing(text) {
        return Some(written(&path));
    }
    let paths: Vec<String> = shell_words(text)?.iter().map(|word| existing(word)).collect::<Option<_>>()?;
    (!paths.is_empty()).then(|| paths.iter().map(|path| written(path)).collect::<Vec<_>>().join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_written_path_reads_back_as_the_path_it_was_written_from() {
        // Writer and reader are the two halves of one rule and must agree, or a dropped file arrives
        // in the prompt as a path that names nothing. Both platforms' pairs are asked on whichever
        // machine this runs, because the mismatch that reached a Windows runner was invisible from
        // the one that wrote it: a Unix path has no backslash to get wrong.
        for (path, escapes) in [
            ("/work/my shot.png", true),
            ("/work/my shot.png", false),
            (r#"C:\work\my shot.png"#, true),
            (r#"C:\work\my shot.png"#, false),
            ("weird \"name\".md", true),
            ("weird \"name\".md", false),
        ] {
            let written = quoted(path, escapes);
            let words = words(&written, escapes).unwrap_or_else(|| panic!("{path} written as {written} does not read back"));
            assert_eq!(words, [path.to_owned()], "{path} (escaping: {escapes}) went out as {written} and came back as {words:?}");
        }
        // And the host picks the pair it should.
        assert_eq!(written(r#"C:\work\my shot.png"#), quoted(r#"C:\work\my shot.png"#, !cfg!(windows)));
    }

    #[test]
    fn a_windows_path_keeps_the_separators_it_arrived_with() {
        // The rule differs by platform, so the test says both halves of it. Doubling a backslash is
        // right inside POSIX double quotes, where a backslash escapes; on Windows a backslash is a
        // separator and escapes nothing, so the same code turned `C:\work\my shot.png` into a path no
        // Windows shell means and no person reading the transcript means.
        let path = r#"C:\work\my shot.png"#;
        // The Windows half, asked for by name, on whichever machine this runs.
        assert_eq!(quoted(path, false), "\"C:\\work\\my shot.png\"", "a Windows path doubled its separators");
        // And the POSIX half, which really does escape, so that the rule above is not simply "never
        // escape anything" with a test that agrees with it.
        assert_eq!(quoted(path, true), "\"C:\\\\work\\\\my shot.png\"", "a POSIX path left its backslashes bare");
        // The host gets the half it should, from the same two calls.
        assert_eq!(written(path), quoted(path, !cfg!(windows)));
        // A quote needs escaping wherever it appears, and a path with no space needs nothing at all.
        assert_eq!(quoted("a\"b c.md", false), "\"a\\\"b c.md\"");
        assert_eq!(quoted("a\"b c.md", true), "\"a\\\"b c.md\"");
        assert_eq!(quoted("/work/plain.png", true), "/work/plain.png");
        assert_eq!(quoted("C:\\work\\plain.png", false), "C:\\work\\plain.png");
    }

    #[test]
    fn a_line_is_cut_into_words_the_way_a_shell_does_it() {
        let words = |text: &str| shell_words(text).unwrap();
        assert_eq!(words("  a  b c "), ["a", "b", "c"]);
        assert_eq!(words(r#"one "two three" 'four five' six"#), ["one", "two three", "four five", "six"]);
        assert_eq!(words(r#""say \"hi\"" 'it''s' """#), [r#"say "hi""#, "its", ""]);
        assert_eq!(words(r#""C:\dir\file.png""#), [r"C:\dir\file.png"], "a backslash inside quotes stays");
        if !cfg!(windows) {
            assert_eq!(words(r"my\ file.png other"), ["my file.png", "other"]);
        }
        assert_eq!(shell_words("don't"), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_paste_of_files_becomes_their_paths_however_the_terminal_wrote_them() {
        let directory = tempfile::tempdir().unwrap();
        let base = directory.path().canonicalize().unwrap();
        let plain = base.join("plain.png");
        let spaced = base.join("my file (1).png");
        std::fs::write(&plain, "x").unwrap();
        std::fs::write(&spaced, "x").unwrap();
        let (plain, spaced) = (plain.display().to_string(), spaced.display().to_string());
        let quoted = format!("\"{spaced}\"");

        assert_eq!(dropped_paths(&format!("{plain}\n")), Some(plain.clone()));
        // The four ways a terminal writes a path with spaces in it.
        assert_eq!(dropped_paths(&spaced), Some(quoted.clone()), "bare");
        assert_eq!(dropped_paths(&spaced.replace(' ', "\\ ").replace('(', "\\(").replace(')', "\\)")), Some(quoted.clone()), "escaped");
        assert_eq!(dropped_paths(&format!("'{spaced}'")), Some(quoted.clone()), "in quotes");
        assert_eq!(dropped_paths(&format!("file://{}", spaced.replace(' ', "%20"))), Some(quoted.clone()), "as an address");
        assert_eq!(dropped_paths(&format!("file://localhost{plain}")), Some(plain.clone()));
        // Several files at once.
        assert_eq!(dropped_paths(&format!("{plain} '{spaced}'")), Some(format!("{plain} {quoted}")));

        // Anything else is an ordinary paste.
        assert_eq!(dropped_paths(&format!("look at {plain}")), None);
        assert_eq!(dropped_paths("plain.png"), None, "a relative path");
        assert_eq!(dropped_paths(&format!("{plain}.missing")), None);
        assert_eq!(dropped_paths(&format!("file://elsewhere{plain}")), None, "a file of another machine");
        assert_eq!(dropped_paths("   "), None);
    }
}
