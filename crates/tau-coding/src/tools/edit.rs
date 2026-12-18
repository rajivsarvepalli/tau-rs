//! The `edit` tool: exact text replacements in one file, all or nothing.

use serde::Deserialize;
use serde_json::{Value, json};
use similar::{ChangeTag, TextDiff};
use tau_agent::{AgentTool, AgentToolResult, ToolContext, ToolError};
use tau_ai::JsonObject;

use crate::tools::truncate::format_size;
use crate::tools::{MAX_LOADED_FILE_BYTES, ToolEnv, file_lock};

const BOM: char = '\u{feff}';
/// Unchanged lines shown around each change in the display diff.
const DIFF_CONTEXT_LINES: usize = 4;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Replacement {
    pub old_text: String,
    pub new_text: String,
}

#[derive(Debug, Deserialize)]
struct EditArgs {
    path: String,
    edits: Vec<Replacement>,
}

/// The result of applying replacements to LF-normalized text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedEdits {
    pub content: String,
    /// How many replacements matched only after trailing whitespace was ignored.
    pub tolerant_matches: usize,
    /// What was replaced: each span of the text that was given, with what stands there now.
    /// In the order of the text; no two overlap.
    pub replaced: Vec<(std::ops::Range<usize>, String)>,
}

pub fn normalize_to_lf(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// The ending of the line that `offset` is on. The last line of a file may have none: then
/// the line before it says what the file uses.
fn line_ending_at(raw: &str, offset: usize) -> &'static str {
    let kind = |from: &str| {
        if from.starts_with("\r\n") {
            "\r\n"
        } else if from.starts_with('\r') {
            "\r"
        } else {
            "\n"
        }
    };
    if let Some(next) = raw[offset..].find(['\r', '\n']) {
        return kind(&raw[offset + next..]);
    }
    match raw[..offset].rfind(['\r', '\n']) {
        Some(last) if raw[..last].ends_with('\r') && raw[last..].starts_with('\n') => "\r\n",
        Some(last) => kind(&raw[last..]),
        None => "\n",
    }
}

/// Make replacements in a file's own text. `replaced` are spans of the LF-normalized text.
///
/// Every line that no replacement touches stays as it was, byte for byte, whatever its
/// ending, also in a file that mixes endings. New text takes the ending of the line it goes
/// into.
///
/// In a file that mixes the old Macintosh ending (`\r`) with the Unix one (`\n`), a change
/// can bring a `\r` and a `\n` together that were two line endings, and they would read as
/// one `\r\n`. The text this makes is then not the text that was matched and shown, and the
/// tool refuses the change.
fn replace_in_original(raw: &str, replaced: &[(std::ops::Range<usize>, String)]) -> String {
    // Where each byte of the normalized text is in the file's text. A `\r\n` is one byte there.
    let bytes = raw.as_bytes();
    let mut at = Vec::with_capacity(bytes.len() + 1);
    let mut index = 0;
    while index < bytes.len() {
        at.push(index);
        index += if bytes[index] == b'\r' && bytes.get(index + 1) == Some(&b'\n') { 2 } else { 1 };
    }
    at.push(bytes.len());
    let mut output = raw.to_owned();
    for (span, new) in replaced.iter().rev() {
        let (start, end) = (at[span.start], at[span.end]);
        match line_ending_at(raw, start) {
            "\n" => output.replace_range(start..end, new),
            ending => output.replace_range(start..end, &new.replace('\n', ending)),
        }
    }
    output
}

/// Every position where `needle` occurs in `haystack`, overlapping occurrences included.
fn occurrences(haystack: &str, needle: &str) -> Vec<usize> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(offset) = haystack[from..].find(needle) {
        let position = from + offset;
        found.push(position);
        from = position + haystack[position..].chars().next().map_or(1, char::len_utf8);
    }
    found
}

/// Spans where the lines of `needle` equal whole lines of `haystack` once trailing spaces and
/// tabs are ignored. Leading whitespace must still match exactly.
fn whole_line_matches(haystack: &str, needle: &str) -> Vec<(usize, usize)> {
    let trim = |line: &str| line.trim_end_matches([' ', '\t']).to_owned();
    let includes_final_newline = needle.ends_with('\n');
    let needle_lines: Vec<String> = needle.strip_suffix('\n').unwrap_or(needle).split('\n').map(trim).collect();
    if needle_lines.iter().all(|line| line.is_empty()) {
        return Vec::new();
    }
    let mut lines: Vec<(usize, &str, bool)> = Vec::new();
    let mut offset = 0;
    for raw in haystack.split_inclusive('\n') {
        let has_newline = raw.ends_with('\n');
        lines.push((offset, raw.strip_suffix('\n').unwrap_or(raw), has_newline));
        offset += raw.len();
    }
    let count = needle_lines.len();
    let mut spans = Vec::new();
    for start in 0..lines.len().saturating_sub(count - 1) {
        let window = &lines[start..start + count];
        if window.iter().zip(&needle_lines).all(|((_, line, _), wanted)| trim(line) == *wanted) {
            let (last_offset, last_line, last_has_newline) = window[count - 1];
            let end = last_offset + last_line.len() + usize::from(includes_final_newline && last_has_newline);
            spans.push((window[0].0, end));
        }
    }
    spans
}

fn label(index: usize, total: usize) -> String {
    if total == 1 { "the text".to_owned() } else { format!("edits[{index}]") }
}

/// Apply `edits` to LF-normalized `content`.
///
/// Every `oldText` is matched against the original content, must be found exactly once, and
/// must not overlap another edit. Nothing is applied unless everything is valid.
pub fn apply_edits(content: &str, edits: &[Replacement], path: &str) -> Result<AppliedEdits, String> {
    let total = edits.len();
    if total == 0 {
        return Err("Edit tool input is invalid. edits must contain at least one replacement.".to_owned());
    }
    let mut spans: Vec<(usize, usize, String)> = Vec::new();
    let mut tolerant_matches = 0;
    for (index, edit) in edits.iter().enumerate() {
        let old = normalize_to_lf(&edit.old_text);
        let new = normalize_to_lf(&edit.new_text);
        if old.is_empty() {
            return Err(if total == 1 {
                format!("oldText must not be empty in {path}.")
            } else {
                format!("edits[{index}].oldText must not be empty in {path}.")
            });
        }
        let exact = occurrences(content, &old);
        let span = match exact.len() {
            1 => (exact[0], exact[0] + old.len()),
            0 => {
                let tolerant = whole_line_matches(content, &old);
                match tolerant.len() {
                    1 => {
                        tolerant_matches += 1;
                        tolerant[0]
                    }
                    0 => {
                        return Err(format!(
                            "Could not find {} in {path}. The old text must match exactly including all whitespace \
                             and newlines. Read the file again to see its current content.",
                            if total == 1 { "the exact text".to_owned() } else { label(index, total) }
                        ));
                    }
                    found => {
                        return Err(format!(
                            "Found {found} places matching {} in {path} once trailing whitespace is ignored. \
                             Provide more surrounding context to make it unique.",
                            label(index, total)
                        ));
                    }
                }
            }
            found => {
                return Err(format!(
                    "Found {found} occurrences of {} in {path}. {} must be unique. Please provide more context to \
                     make it unique.",
                    label(index, total),
                    if total == 1 { "The text" } else { "Each oldText" }
                ));
            }
        };
        spans.push((span.0, span.1, new));
    }

    spans.sort_by_key(|(start, end, _)| (*start, *end));
    if spans.windows(2).any(|pair| pair[1].0 < pair[0].1) {
        return Err("Edits must not overlap. Merge edits that touch the same or neighbouring text into one edit.".to_owned());
    }
    let mut result = content.to_owned();
    for (start, end, new) in spans.iter().rev() {
        result.replace_range(*start..*end, new);
    }
    if result == content {
        return Err(format!("No changes made to {path}. The replacement{} produced identical content.", if total == 1 { "" } else { "s" }));
    }
    let replaced = spans.into_iter().map(|(start, end, new)| (start..end, new)).collect();
    Ok(AppliedEdits { content: result, tolerant_matches, replaced })
}

/// A diff for people: changed lines with their line numbers and a little context.
/// Returns the diff and the first changed line of the new text.
pub fn display_diff(old: &str, new: &str) -> (String, Option<usize>) {
    let diff = TextDiff::from_lines(old, new);
    let width = old.lines().count().max(new.lines().count()).max(1).to_string().len();
    let mut lines: Vec<String> = Vec::new();
    let mut first_changed_line = None;
    for (group_index, group) in diff.grouped_ops(DIFF_CONTEXT_LINES).iter().enumerate() {
        if group_index > 0 {
            lines.push(format!(" {:>width$} ...", ""));
        }
        for operation in group {
            for change in diff.iter_changes(operation) {
                let text = change.value().trim_end_matches('\n');
                let (sign, number) = match change.tag() {
                    ChangeTag::Equal => (' ', change.new_index()),
                    ChangeTag::Delete => ('-', change.old_index()),
                    ChangeTag::Insert => ('+', change.new_index()),
                };
                let number = number.map_or(0, |index| index + 1);
                if first_changed_line.is_none() {
                    match change.tag() {
                        ChangeTag::Insert => first_changed_line = Some(number),
                        // A removed line is reported at the position it had in the new text.
                        ChangeTag::Delete => {
                            first_changed_line = Some(operation.new_range().start + 1);
                        }
                        ChangeTag::Equal => {}
                    }
                }
                lines.push(format!("{sign}{number:>width$} {text}"));
            }
        }
    }
    (lines.join("\n"), first_changed_line)
}

/// A standard unified patch between `old` and `new`.
pub fn unified_patch(path: &str, old: &str, new: &str) -> String {
    TextDiff::from_lines(old, new).unified_diff().context_radius(3).header(path, path).to_string()
}

/// Accept the older single-edit shape (`oldText` and `newText` next to `path`).
fn prepare_arguments(mut arguments: JsonObject) -> JsonObject {
    let (Some(Value::String(_)), Some(Value::String(_))) = (arguments.get("oldText"), arguments.get("newText")) else {
        return arguments;
    };
    let old_text = arguments.remove("oldText").unwrap_or_default();
    let new_text = arguments.remove("newText").unwrap_or_default();
    let mut edits = match arguments.remove("edits") {
        Some(Value::Array(edits)) => edits,
        _ => Vec::new(),
    };
    edits.push(json!({"oldText": old_text, "newText": new_text}));
    arguments.insert("edits".to_owned(), Value::Array(edits));
    arguments
}

pub fn edit_tool(env: ToolEnv) -> AgentTool {
    AgentTool::typed(
        "edit",
        "Edit a single file using exact text replacement. Every edits[].oldText must match a unique, \
         non-overlapping region of the original file. If two changes affect the same block or nearby lines, merge \
         them into one edit instead of emitting overlapping edits. Do not include large unchanged regions just to \
         connect distant changes.",
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Path to the file to edit"},
                "edits": {
                    "type": "array",
                    "description": "One or more targeted replacements.",
                    "minItems": 1,
                    "items": {
                        "type": "object",
                        "properties": {"oldText": {"type": "string"}, "newText": {"type": "string"}},
                        "required": ["oldText", "newText"],
                        "additionalProperties": false,
                    },
                },
            },
            "required": ["path", "edits"],
            "additionalProperties": false,
        }),
        move |arguments: EditArgs, _context: ToolContext| {
            let env = env.clone();
            async move {
                let path = env.resolve(&arguments.path);
                let shown = path.display().to_string();
                if !path.exists() {
                    return Err(ToolError::new(format!("Could not edit file: {shown}. File not found.")));
                }
                if path.is_dir() {
                    return Err(ToolError::new(format!("Could not edit file: {shown}. Path is a directory.")));
                }
                // An edit reads the whole file, changes a piece of it and writes the whole file
                // back, so it holds the same ceiling `read` does. Without one, editing a log that
                // grew past the machine costs the machine.
                if let Ok(metadata) = tokio::fs::metadata(&path).await {
                    let size = metadata.len();
                    if size > MAX_LOADED_FILE_BYTES {
                        return Err(ToolError::new(format!(
                            "Could not edit file: {shown}. It is {}, which is more than the {} an edit loads into memory to \
                             change part of it. Change it with a bash command that rewrites the part you need, or replace \
                             the file whole with write.",
                            format_size(size as usize),
                            format_size(MAX_LOADED_FILE_BYTES as usize)
                        )));
                    }
                }
                let lock = file_lock(&path);
                let _guard = lock.lock().await;
                let bytes = tokio::fs::read(&path)
                    .await
                    .map_err(|error| ToolError::new(format!("Could not read {shown}: {error}")))?;
                let raw = String::from_utf8(bytes)
                    .map_err(|_| ToolError::new(format!("Could not edit file: {shown}. It is not UTF-8 text.")))?;
                let (bom, content) = match raw.strip_prefix(BOM) {
                    Some(rest) => (true, rest),
                    None => (false, raw.as_str()),
                };
                // The old text is looked for with every line ending read as `\n`, so that it
                // matches whatever the file uses. What is written is the file's own text
                // with the replacements made in it.
                let original = normalize_to_lf(content);
                let applied = apply_edits(&original, &arguments.edits, &shown).map_err(ToolError::new)?;
                let mut output = String::new();
                if bom {
                    output.push(BOM);
                }
                let written = replace_in_original(content, &applied.replaced);
                if normalize_to_lf(&written) != applied.content {
                    return Err(ToolError::new(format!(
                        "Could not edit file: {shown}. The file has line endings of more than one kind, and the change would \
                         join two of them into one. Nothing was changed. Include the line break next to the change in oldText \
                         and in newText."
                    )));
                }
                output.push_str(&written);
                tokio::fs::write(&path, output.as_bytes())
                    .await
                    .map_err(|error| ToolError::new(format!("Could not write {shown}: {error}")))?;

                let (diff, first_changed_line) = display_diff(&original, &applied.content);
                let count = arguments.edits.len();
                let mut text = format!("Successfully replaced {count} block(s) in {shown}.");
                if applied.tolerant_matches > 0 {
                    text.push_str(&format!(
                        " {} of them matched only after trailing whitespace was ignored.",
                        applied.tolerant_matches
                    ));
                }
                Ok(AgentToolResult::text(text).with_details(json!({
                    "path": shown,
                    "edits": count,
                    "diff": diff,
                    "patch": unified_patch(&shown, &original, &applied.content),
                    "firstChangedLine": first_changed_line,
                    "tolerantMatches": applied.tolerant_matches,
                })))
            }
        },
    )
    .with_argument_preparer(prepare_arguments)
    .with_prompt_snippet("Make precise file edits with exact text replacement, including multiple disjoint edits in one call")
    .with_prompt_guidelines([
        "Use edit for precise changes (edits[].oldText must match exactly)",
        "When changing multiple separate locations in one file, use one edit call with multiple entries in edits[] instead of multiple edit calls",
        "Each edits[].oldText is matched against the original file, not after earlier edits are applied. Do not emit overlapping or nested edits. Merge nearby changes into one edit.",
        "Keep edits[].oldText as small as possible while still being unique in the file. Do not pad with large unchanged regions.",
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use tau_ai::CancellationToken;

    fn replacement(old: &str, new: &str) -> Replacement {
        Replacement { old_text: old.to_owned(), new_text: new.to_owned() }
    }

    async fn run(tool: &AgentTool, arguments: Value) -> Result<AgentToolResult, ToolError> {
        let arguments: JsonObject = arguments.as_object().cloned().unwrap();
        let checked = tool.check_arguments(&arguments).map_err(ToolError::new)?;
        tool.execute(checked, ToolContext::new("call", CancellationToken::new())).await
    }

    #[test]
    fn edits_match_the_original_and_apply_together() {
        let content = "fn a() {}\nfn b() {}\nfn c() {}\n";
        let applied = apply_edits(content, &[replacement("fn c", "fn z"), replacement("fn a() {}", "fn a() { 1 }")], "f.rs").unwrap();
        assert_eq!(applied.content, "fn a() { 1 }\nfn b() {}\nfn z() {}\n");
        assert_eq!(applied.tolerant_matches, 0);
    }

    #[test]
    fn ambiguous_missing_overlapping_and_empty_edits_are_refused() {
        let content = "aaa\nx = 1\nx = 1\n";
        let error = apply_edits(content, &[replacement("aa", "b")], "f").unwrap_err();
        assert!(error.starts_with("Found 2 occurrences of the text in f."), "overlapping matches count: {error}");
        let error = apply_edits(content, &[replacement("x = 1", "x = 2")], "f").unwrap_err();
        assert!(error.contains("Found 2 occurrences"), "{error}");
        let error = apply_edits(content, &[replacement("missing", "x")], "f").unwrap_err();
        assert!(error.starts_with("Could not find the exact text in f."), "{error}");
        let error = apply_edits(content, &[replacement("aaa\nx", "1"), replacement("x = 1\nx", "2")], "f").unwrap_err();
        assert!(error.starts_with("Edits must not overlap"), "{error}");
        let error = apply_edits(content, &[replacement("aaa", "b"), replacement("", "y")], "f").unwrap_err();
        assert_eq!(error, "edits[1].oldText must not be empty in f.");
        let error = apply_edits(content, &[replacement("aaa", "aaa")], "f").unwrap_err();
        assert!(error.starts_with("No changes made to f."), "{error}");
    }

    #[test]
    fn trailing_whitespace_differences_do_not_block_a_unique_whole_line_match() {
        let content = "def run():  \n    value = 1\t\n    return value\n";
        let applied = apply_edits(content, &[replacement("def run():\n    value = 1\n", "def run():\n    value = 2\n")], "f.py").unwrap();
        assert_eq!(applied.content, "def run():\n    value = 2\n    return value\n");
        assert_eq!(applied.tolerant_matches, 1);
        let error = apply_edits("  x\n", &[replacement("x", "y  ")], "f").map(|applied| applied.content);
        assert_eq!(error.unwrap(), "  y  \n", "an exact match inside a line still works");
        let error = apply_edits("    indented\n", &[replacement("indented \n", "x\n")], "f").unwrap_err();
        assert!(error.starts_with("Could not find"), "leading whitespace must match: {error}");
    }

    #[test]
    fn diffs_show_numbered_changes_and_the_first_changed_line() {
        let old = (1..=12).map(|n| format!("line {n}")).collect::<Vec<_>>().join("\n") + "\n";
        let new = old.replace("line 6\n", "line six\nextra\n");
        let (diff, first) = display_diff(&old, &new);
        assert_eq!(first, Some(6));
        assert!(diff.contains("- 6 line 6"), "{diff}");
        assert!(diff.contains("+ 6 line six"), "{diff}");
        assert!(diff.contains("+ 7 extra"), "{diff}");
        assert!(diff.contains("  2 line 2") && !diff.contains("line 1\n"), "four lines of context: {diff}");
        let patch = unified_patch("f.txt", &old, &new);
        assert!(patch.starts_with("--- f.txt\n+++ f.txt\n@@ -3,7 +3,8 @@"), "{patch}");
        let (_, first) = display_diff("a\nb\nc\n", "a\nc\n");
        assert_eq!(first, Some(2), "a deletion is reported where the text now continues");
    }

    #[tokio::test]
    async fn crlf_files_and_byte_order_marks_survive_an_edit() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("win.txt");
        std::fs::write(&path, "\u{feff}first\r\nsecond\r\nthird\r\n").unwrap();
        let tool = edit_tool(ToolEnv::new(directory.path()));
        let result = run(&tool, json!({"path": "win.txt", "edits": [{"oldText": "second\nthird", "newText": "2nd\n3rd"}]})).await.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "\u{feff}first\r\n2nd\r\n3rd\r\n");
        assert_eq!(result.details["firstChangedLine"], 2);
        assert_eq!(result.text_content(), format!("Successfully replaced 1 block(s) in {}.", path.display()));
    }

    #[tokio::test]
    async fn an_edit_changes_only_what_it_replaces_whatever_the_line_endings() {
        let directory = tempfile::tempdir().unwrap();
        let tool = edit_tool(ToolEnv::new(directory.path()));
        let edited = |before: &'static str, old: &'static str, new: &'static str| {
            let (tool, path) = (tool.clone(), directory.path().join("f.txt"));
            async move {
                std::fs::write(&path, before).unwrap();
                run(&tool, json!({"path": "f.txt", "edits": [{"oldText": old, "newText": new}]})).await.unwrap();
                std::fs::read_to_string(&path).unwrap()
            }
        };
        // A file that mixes endings: every line that is not replaced keeps its own.
        assert_eq!(edited("a\r\nb\r\nc\nd\n", "b", "B").await, "a\r\nB\r\nc\nd\n");
        assert_eq!(edited("a\r\nb\r\nc\nd\n", "d", "D").await, "a\r\nb\r\nc\nD\n");
        // New lines take the ending of the line they go into.
        assert_eq!(edited("a\r\nb\r\nc\nd\n", "b", "b\nb2").await, "a\r\nb\r\nb2\r\nc\nd\n");
        assert_eq!(edited("a\r\nb\r\nc\nd\n", "c", "c\nc2").await, "a\r\nb\r\nc\nc2\nd\n");
        // Old text is found across a line break of either kind, and a break that is
        // replaced is written the way it was.
        assert_eq!(edited("a\r\nb\r\nc\nd\n", "a\nb", "A\nB").await, "A\r\nB\r\nc\nd\n");
        assert_eq!(edited("a\r\nb\r\nc\nd\n", "b\nc\n", "bc\n").await, "a\r\nbc\r\nd\n");
        // A file of the old Macintosh kind stays one.
        assert_eq!(edited("a\rb\rc", "b", "B\nB2").await, "a\rB\rB2\rc");
        // The last line has no ending: the line before it says what the file uses.
        assert_eq!(edited("a\r\nlast", "last", "last\nmore").await, "a\r\nlast\r\nmore");
        assert_eq!(edited("only", "only", "one\ntwo").await, "one\ntwo");
        // Text that is not ASCII before and inside what is replaced.
        assert_eq!(edited("é\r\nüber\r\nz\n", "über", "ÜBER\nß").await, "é\r\nÜBER\r\nß\r\nz\n");
    }

    #[tokio::test]
    async fn a_change_that_would_join_two_line_endings_into_one_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("mixed.txt");
        let tool = edit_tool(ToolEnv::new(directory.path()));
        // A lone carriage return, and the line feed that comes after the text that is changed.
        for (before, old, new) in [("a\rX\nb", "X", ""), ("a\rb\nc\n", "b", "\nb"), ("a\rb\nc", "a\nb", "A\n")] {
            std::fs::write(&path, before).unwrap();
            let error = run(&tool, json!({"path": "mixed.txt", "edits": [{"oldText": old, "newText": new}]})).await.unwrap_err();
            assert!(error.message.contains("would join two of them into one"), "{before:?}: {}", error.message);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), before, "nothing was changed");
        }
        // With the line break in the change, it is made.
        std::fs::write(&path, "a\rX\nb").unwrap();
        run(&tool, json!({"path": "mixed.txt", "edits": [{"oldText": "X\n", "newText": ""}]})).await.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "a\rb");
    }

    /// Every text of up to six characters made of `a`, `é` (two bytes) and the two line
    /// breaks, every span of it between characters, and four texts to put there. The change
    /// reaches nothing outside its span, and the text it makes reads as the matched text with
    /// the span replaced, except where it brings a `\r` and a `\n` together.
    #[test]
    fn a_replacement_stays_in_its_span_for_every_small_text() {
        let mut texts = vec![String::new()];
        let mut from = 0;
        for _ in 0..6 {
            let to = texts.len();
            for index in from..to {
                for ch in ['a', 'é', '\r', '\n'] {
                    let mut longer = texts[index].clone();
                    longer.push(ch);
                    texts.push(longer);
                }
            }
            from = to;
        }
        let (mut made, mut joined) = (0, 0);
        for raw in &texts {
            let normalized = normalize_to_lf(raw);
            // For each place of the normalized text, where its text ends in the file's: the
            // longest text of the file that reads as that many bytes (a `\r\n` is one break).
            let mut raw_end_of = std::collections::BTreeMap::new();
            for cut in (0..=raw.len()).filter(|cut| raw.is_char_boundary(*cut)) {
                raw_end_of.insert(normalize_to_lf(&raw[..cut]).len(), cut);
            }
            let places: Vec<usize> = normalized.char_indices().map(|(place, _)| place).chain([normalized.len()]).collect();
            for (index, start) in places.iter().enumerate() {
                for end in &places[index + 1..] {
                    for new in ["", "x", "\n", "é\nü"] {
                        let written = replace_in_original(raw, &[(*start..*end, new.to_owned())]);
                        let (before, after) = (&raw[..raw_end_of[start]], &raw[raw_end_of[end]..]);
                        assert!(written.starts_with(before) && written.ends_with(after), "{raw:?} {start}..{end} {new:?} gave {written:?}");
                        let (cut_start, cut_end) = (before.len(), written.len() - after.len());
                        assert!(cut_start <= cut_end, "{raw:?} {start}..{end} {new:?} gave {written:?}");
                        assert_eq!(normalize_to_lf(&written[cut_start..cut_end]), new, "{raw:?} {start}..{end} {new:?} gave {written:?}");
                        let joins = |at: usize| written[..at].ends_with('\r') && written[at..].starts_with('\n');
                        let expected = format!("{}{new}{}", &normalized[..*start], &normalized[*end..]);
                        if normalize_to_lf(&written) == expected {
                            made += 1;
                        } else {
                            assert!(joins(cut_start) || joins(cut_end), "{raw:?} {start}..{end} {new:?} gave {written:?}");
                            joined += 1;
                        }
                    }
                }
            }
        }
        assert!(made > 100_000 && joined > 100, "{made} made, {joined} joined");
    }

    #[test]
    fn several_replacements_are_made_in_the_text_of_the_file_itself() {
        let raw = "one\r\ntwo\nthree\r\nfour\n";
        let applied = apply_edits(&normalize_to_lf(raw), &[replacement("four", "4\n5"), replacement("one\ntwo", "1\n2")], "f").unwrap();
        assert_eq!(applied.content, "1\n2\nthree\n4\n5\n");
        assert_eq!(applied.replaced, [(0..7, "1\n2".to_owned()), (14..18, "4\n5".to_owned())]);
        assert_eq!(replace_in_original(raw, &applied.replaced), "1\r\n2\nthree\r\n4\n5\n");
    }

    #[tokio::test]
    async fn failed_edits_leave_the_file_untouched_and_older_argument_shapes_work() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("a.txt");
        std::fs::write(&path, "alpha\nbeta\n").unwrap();
        let tool = edit_tool(ToolEnv::new(directory.path()));
        let error =
            run(&tool, json!({"path": "a.txt", "edits": [{"oldText": "alpha", "newText": "A"}, {"oldText": "nope", "newText": "x"}]})).await.unwrap_err();
        assert!(error.message.starts_with("Could not find edits[1]"), "{}", error.message);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "alpha\nbeta\n");

        run(&tool, json!({"path": "a.txt", "oldText": "beta", "newText": "B"})).await.unwrap();
        run(&tool, json!({"path": "a.txt", "edits": "[{\"oldText\": \"alpha\", \"newText\": \"A\"}]"})).await.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "A\nB\n");
        let error = run(&tool, json!({"path": "missing.txt", "edits": [{"oldText": "a", "newText": "b"}]})).await.unwrap_err();
        assert!(error.message.ends_with("File not found."), "{}", error.message);
    }

    /// `read` will not load a file past the bound and `edit` had no bound at all, so the tool that
    /// loads the whole file *twice* -- once to change it, once to diff it -- was the one that would
    /// try. An edit of a log that grew past the machine costs the machine.
    #[tokio::test]
    async fn a_file_bigger_than_the_bound_is_not_edited_and_says_why() {
        let directory = tempfile::tempdir().unwrap();
        // Sparse, so the test claims a size without writing it.
        let path = directory.path().join("huge.log");
        std::fs::File::create(&path).unwrap().set_len(MAX_LOADED_FILE_BYTES + 1).unwrap();
        let tool = edit_tool(ToolEnv::new(directory.path()));
        let error = run(&tool, json!({"path": "huge.log", "edits": [{"oldText": "x", "newText": "y"}]})).await.unwrap_err();
        assert!(error.message.contains("256.0MB"), "{}", error.message);
        assert!(error.message.contains("replace"), "it says what to do instead: {}", error.message);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), MAX_LOADED_FILE_BYTES + 1, "nothing was written");
    }
}
