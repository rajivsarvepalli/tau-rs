//! The prompt editor: a small buffer with selection, history and compact pastes.

use std::ops::Range;
use unicode_width::UnicodeWidthChar;

const PASTE_THRESHOLD: usize = 2_000;
type Point = (usize, usize);

#[derive(Debug, Default)]
pub(crate) struct DisplayRow {
    pub text: String,
    pub selected: Range<usize>,
    pub selected_newline: bool,
}

/// A paste refers to its exact byte range, never to the spelling of a label. Typing or
/// pasting the same label cannot make old content reappear.
#[derive(Debug, Clone)]
struct Paste {
    range: Range<usize>,
    content: std::sync::Arc<str>,
}

#[derive(Debug, Clone, Default)]
struct Buffer {
    shown: String,
    pastes: Vec<Paste>,
    cursor: usize,
}

/// The text being written and where the cursor is in it.
#[derive(Debug, Clone, Default)]
pub struct Editor {
    buffer: Buffer,
    /// Byte position of the other end of the selection.
    anchor: Option<usize>,
    history: Vec<String>,
    browsing: Option<usize>,
    draft: Buffer,
}

fn byte_index(line: &str, col: usize) -> usize {
    line.char_indices().nth(col).map_or(line.len(), |(index, _)| index)
}

fn normalize(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

fn is_word(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

impl Editor {
    pub fn new() -> Self {
        Self::default()
    }

    /// The text visible in the editor, including any paste labels.
    pub fn text(&self) -> String {
        self.buffer.shown.clone()
    }

    pub fn is_empty(&self) -> bool {
        self.buffer.shown.is_empty()
    }

    /// The cursor as (row, column in characters).
    pub fn cursor(&self) -> Point {
        let before = &self.buffer.shown[..self.buffer.cursor];
        (before.bytes().filter(|byte| *byte == b'\n').count(), self.before_cursor().chars().count())
    }

    pub fn line_count(&self) -> usize {
        self.buffer.shown.bytes().filter(|byte| *byte == b'\n').count() + 1
    }

    fn selection(&self) -> Option<Range<usize>> {
        let anchor = self.anchor?;
        let cursor = self.buffer.cursor;
        (anchor != cursor).then(|| anchor.min(cursor)..anchor.max(cursor))
    }

    pub(crate) fn has_selection(&self) -> bool {
        self.selection().is_some()
    }

    /// Move just the cursor, leaving the other end of the selection where it started.
    pub(crate) fn select_by(&mut self, movement: impl FnOnce(&mut Self)) {
        let anchor = self.anchor.take().unwrap_or(self.buffer.cursor);
        movement(self);
        self.anchor = Some(anchor);
    }

    fn end_selection(&mut self, forward: bool) -> bool {
        let selected = self.selection();
        self.anchor = None;
        if let Some(range) = selected {
            self.buffer.cursor = if forward { range.end } else { range.start };
            return true;
        }
        false
    }

    fn line_start(&self) -> usize {
        self.buffer.shown[..self.buffer.cursor].rfind('\n').map_or(0, |byte| byte + 1)
    }

    fn line_end(&self) -> usize {
        self.buffer.shown[self.buffer.cursor..].find('\n').map_or(self.buffer.shown.len(), |byte| self.buffer.cursor + byte)
    }

    /// The current line up to the cursor.
    pub fn before_cursor(&self) -> &str {
        &self.buffer.shown[self.line_start()..self.buffer.cursor]
    }

    pub(crate) fn looks_like_shell(&self) -> bool {
        self.buffer.shown.trim_start().starts_with('!')
    }

    pub fn set_text(&mut self, text: &str) {
        let shown = normalize(text);
        self.buffer = Buffer { cursor: shown.len(), shown, pastes: Vec::new() };
        self.anchor = None;
    }

    pub fn clear(&mut self) {
        self.set_text("");
        self.browsing = None;
        self.draft = Buffer::default();
    }

    fn expanded(&self) -> String {
        let mut text = String::new();
        let mut start = 0;
        for paste in &self.buffer.pastes {
            text.push_str(&self.buffer.shown[start..paste.range.start]);
            text.push_str(&paste.content);
            start = paste.range.end;
        }
        text.push_str(&self.buffer.shown[start..]);
        text
    }

    /// A folded paste must not hide a command about to be executed. If expansion makes a
    /// command, make its contents visible and require a fresh Enter instead.
    pub(crate) fn reveal_pastes_for_command(&mut self) -> bool {
        if self.buffer.pastes.is_empty() {
            return false;
        }
        // Only a paste at, or before, the first non-space character can change a plain
        // prompt into a command. A paste elsewhere matters if the visible text is a command.
        let trimmed = self.buffer.shown.trim_start();
        let first = self.buffer.shown.len() - trimmed.len();
        if !trimmed.starts_with(['!', '/']) && self.buffer.pastes[0].range.start > first {
            return false;
        }
        let text = self.expanded();
        if text.trim_start().starts_with(['!', '/']) {
            self.set_text(&text);
            true
        } else {
            false
        }
    }

    /// Take the full prompt for sending, then empty the editor.
    pub fn take(&mut self) -> String {
        let text = self.expanded();
        if !text.trim().is_empty() && self.history.last() != Some(&text) {
            self.history.push(text.clone());
        }
        self.clear();
        text
    }

    pub fn set_history(&mut self, history: Vec<String>) {
        self.history = history;
        self.browsing = None;
        self.draft = Buffer::default();
    }

    /// All edits (including deleting across lines) keep paste positions here. A paste is
    /// one unit for editing even if its label wraps across multiple screen rows.
    fn replace(&mut self, range: Range<usize>, text: &str) {
        let start = self.paste_edge(range.start, false);
        let end = self.paste_edge(range.end, true);
        self.buffer.pastes.retain_mut(|paste| {
            if paste.range.end <= start {
                return true;
            }
            if paste.range.start >= end {
                let next = start + text.len();
                paste.range = (paste.range.start - end + next)..(paste.range.end - end + next);
                return true;
            }
            false
        });
        self.buffer.shown.replace_range(start..end, text);
        self.buffer.cursor = start + text.len();
        self.anchor = None;
    }

    fn replace_selection(&mut self, text: &str) {
        let cursor = self.buffer.cursor;
        let range = self.selection().unwrap_or(cursor..cursor);
        self.replace(range, text);
    }

    pub fn insert_char(&mut self, ch: char) {
        self.replace_selection(ch.encode_utf8(&mut [0; 4]));
    }

    pub fn insert_str(&mut self, text: &str) {
        self.replace_selection(&normalize(text));
    }

    pub(crate) fn paste(&mut self, text: &str) {
        let content = normalize(text);
        let count = content.chars().count();
        // A short or standalone command paste remains verbatim and visible.
        if count <= PASTE_THRESHOLD || (self.is_empty() && content.trim_start().starts_with(['!', '/'])) {
            return self.replace_selection(&content);
        }
        let lines = content.bytes().filter(|byte| *byte == b'\n').count() + 1;
        let label = format!("[Pasted content: {count} characters, {lines} lines]");
        self.replace_selection(&label);
        let end = self.buffer.cursor;
        let start = end - label.len();
        let index = self.buffer.pastes.partition_point(|paste| paste.range.start < start);
        self.buffer.pastes.insert(index, Paste { range: start..end, content: content.into() });
    }

    pub(crate) fn prepend(&mut self, text: &str) {
        let text = normalize(text);
        self.replace(0..0, &text);
        self.buffer.cursor = self.buffer.shown.len();
    }

    pub fn newline(&mut self) {
        self.insert_char('\n');
    }

    fn previous_char(&self) -> usize {
        self.buffer.shown[..self.buffer.cursor].char_indices().next_back().map_or(0, |(index, _)| index)
    }

    fn next_char(&self) -> usize {
        let cursor = self.buffer.cursor;
        cursor + self.buffer.shown[cursor..].chars().next().map_or(0, char::len_utf8)
    }

    pub fn backspace(&mut self) {
        let range = self.selection().unwrap_or_else(|| self.previous_char()..self.buffer.cursor);
        self.replace(range, "");
    }

    pub fn delete(&mut self) {
        let range = self.selection().unwrap_or_else(|| self.buffer.cursor..self.next_char());
        self.replace(range, "");
    }

    fn paste_edge(&self, point: usize, forward: bool) -> usize {
        let index = self.buffer.pastes.partition_point(|paste| paste.range.end <= point);
        self.buffer.pastes.get(index).filter(|paste| paste.range.start < point).map_or(point, |paste| if forward { paste.range.end } else { paste.range.start })
    }

    pub fn left(&mut self) {
        if !self.end_selection(false) {
            self.buffer.cursor = self.paste_edge(self.previous_char(), false);
        }
    }

    pub fn right(&mut self) {
        if !self.end_selection(true) {
            self.buffer.cursor = self.paste_edge(self.next_char(), true);
        }
    }

    pub fn home(&mut self) {
        self.anchor = None;
        self.buffer.cursor = self.line_start();
    }

    pub fn end(&mut self) {
        self.anchor = None;
        self.buffer.cursor = self.line_end();
    }

    pub fn up(&mut self) -> bool {
        self.anchor = None;
        let here = self.line_start();
        if here == 0 {
            return false;
        }
        let end = here - 1;
        let start = self.buffer.shown[..end].rfind('\n').map_or(0, |byte| byte + 1);
        let col = self.before_cursor().chars().count();
        self.buffer.cursor = self.paste_edge(start + byte_index(&self.buffer.shown[start..end], col), false);
        true
    }

    pub fn down(&mut self) -> bool {
        self.anchor = None;
        let end = self.line_end();
        if end == self.buffer.shown.len() {
            return false;
        }
        let start = end + 1;
        let line = self.buffer.shown[start..].split('\n').next().unwrap_or_default();
        let col = self.before_cursor().chars().count();
        self.buffer.cursor = self.paste_edge(start + byte_index(line, col), true);
        true
    }

    fn word_start(&self) -> usize {
        let mut bytes = 0;
        let mut found = false;
        for ch in self.before_cursor().chars().rev() {
            if is_word(ch) {
                found = true;
            } else if found {
                break;
            }
            bytes += ch.len_utf8();
        }
        self.paste_edge(self.buffer.cursor - bytes, false)
    }

    pub fn word_left(&mut self) {
        if self.end_selection(false) {
            return;
        }
        if self.buffer.cursor == self.line_start() {
            self.left();
        } else {
            self.buffer.cursor = self.word_start();
        }
    }

    pub fn word_right(&mut self) {
        if self.end_selection(true) {
            return;
        }
        let end = self.line_end();
        if self.buffer.cursor == end {
            return self.right();
        }
        let mut bytes = 0;
        let mut found = false;
        for ch in self.buffer.shown[self.buffer.cursor..end].chars() {
            if is_word(ch) {
                found = true;
            } else if found {
                break;
            }
            bytes += ch.len_utf8();
        }
        self.buffer.cursor = self.paste_edge(self.buffer.cursor + bytes, true);
    }

    pub fn delete_word_back(&mut self) {
        let start = if self.buffer.cursor == self.line_start() { self.previous_char() } else { self.word_start() };
        let range = self.selection().unwrap_or(start..self.buffer.cursor);
        self.replace(range, "");
    }

    pub fn kill_to_end(&mut self) {
        let end = self.line_end();
        let end = if end == self.buffer.cursor { self.next_char() } else { end };
        let range = self.selection().unwrap_or(self.buffer.cursor..end);
        self.replace(range, "");
    }

    pub fn kill_to_start(&mut self) {
        let range = self.selection().unwrap_or_else(|| self.line_start()..self.buffer.cursor);
        self.replace(range, "");
    }

    /// Replace characters from a completion's start column up to the cursor.
    pub fn replace_before_cursor(&mut self, start_col: usize, text: &str) {
        let start = self.line_start() + byte_index(self.before_cursor(), start_col);
        let range = self.selection().unwrap_or(start..self.buffer.cursor);
        self.replace(range, text);
    }

    pub fn history_previous(&mut self) -> bool {
        let index = match self.browsing {
            Some(0) => return false,
            Some(index) => index - 1,
            None if self.history.is_empty() => return false,
            None => {
                self.draft = std::mem::take(&mut self.buffer);
                self.history.len() - 1
            }
        };
        self.browsing = Some(index);
        let entry = self.history[index].clone();
        self.set_text(&entry);
        true
    }

    pub fn history_next(&mut self) -> bool {
        let Some(index) = self.browsing else { return false };
        if index + 1 < self.history.len() {
            self.browsing = Some(index + 1);
            let entry = self.history[index + 1].clone();
            self.set_text(&entry);
        } else {
            self.browsing = None;
            self.buffer = std::mem::take(&mut self.draft);
            self.anchor = None;
        }
        true
    }

    pub fn layout(&self, width: usize) -> (Vec<String>, Point) {
        let (rows, cursor) = self.display(width);
        (rows.into_iter().map(|row| row.text).collect(), cursor)
    }

    pub(crate) fn display(&self, width: usize) -> (Vec<DisplayRow>, Point) {
        let width = width.max(1);
        let selected = self.selection();
        let is_selected = |index| selected.as_ref().is_some_and(|range| range.contains(&index));
        let mut rows = Vec::new();
        let mut row = DisplayRow::default();
        let mut used = 0;
        let mut cursor = (0, 0);
        for (index, ch) in self.buffer.shown.char_indices() {
            if ch == '\n' {
                if self.buffer.cursor == index {
                    cursor = (rows.len(), used.min(width - 1));
                }
                row.selected_newline = used < width && is_selected(index);
                rows.push(std::mem::take(&mut row));
                used = 0;
                continue;
            }
            let ch_width = UnicodeWidthChar::width(ch).unwrap_or(0);
            if used > 0 && used + ch_width > width {
                rows.push(std::mem::take(&mut row));
                used = 0;
            }
            if self.buffer.cursor == index {
                cursor = (rows.len(), used);
            }
            if is_selected(index) {
                if row.selected.is_empty() {
                    row.selected.start = row.text.len();
                }
                row.selected.end = row.text.len() + ch.len_utf8();
            }
            row.text.push(ch);
            used += ch_width;
        }
        if self.buffer.cursor == self.buffer.shown.len() {
            cursor = if used >= width { (rows.len() + 1, 0) } else { (rows.len(), used) };
        }
        rows.push(row);
        if cursor.0 >= rows.len() {
            rows.push(DisplayRow::default());
        }
        (rows, cursor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn editor(text: &str) -> Editor {
        let mut editor = Editor::new();
        editor.set_text(text);
        editor
    }

    #[test]
    fn typing_and_deleting_across_lines() {
        let mut editor = Editor::new();
        assert!(editor.is_empty());
        editor.insert_str("héllo\r\nwörld");
        assert_eq!((editor.text().as_str(), editor.cursor()), ("héllo\nwörld", (1, 5)));
        editor.home();
        editor.backspace();
        assert_eq!((editor.text().as_str(), editor.cursor()), ("héllowörld", (0, 5)));
        editor.newline();
        editor.left();
        editor.delete();
        assert_eq!(editor.text(), "héllowörld");
        editor.insert_char('!');
        editor.end();
        editor.insert_char('?');
        assert_eq!(editor.text(), "héllo!wörld?");
        assert_eq!(editor.before_cursor(), "héllo!wörld?");
    }

    #[test]
    fn words_and_kills() {
        let mut editor = editor("fix the_parser now");
        editor.word_left();
        assert_eq!(editor.cursor(), (0, 15));
        editor.word_left();
        assert_eq!(editor.cursor(), (0, 4));
        editor.word_right();
        assert_eq!(editor.cursor(), (0, 14));
        editor.delete_word_back();
        assert_eq!(editor.text(), "fix  now");
        editor.kill_to_end();
        assert_eq!(editor.text(), "fix ");
        editor.kill_to_start();
        assert_eq!((editor.text().as_str(), editor.cursor()), ("", (0, 0)));
    }

    #[test]
    fn a_completion_replaces_what_was_typed_of_it() {
        let mut editor = editor("look at @src/ma");
        editor.replace_before_cursor(8, "src/main.rs ");
        assert_eq!((editor.text().as_str(), editor.cursor()), ("look at src/main.rs ", (0, 20)));
    }

    #[test]
    fn history_is_browsed_and_the_draft_comes_back() {
        let mut editor = Editor::new();
        for text in ["first", "second", "second", "  "] {
            editor.set_text(text);
            editor.take();
        }
        assert!(editor.is_empty());
        editor.insert_str("draft");
        assert!(editor.history_previous());
        assert_eq!(editor.text(), "second");
        assert!(editor.history_previous());
        assert_eq!(editor.text(), "first");
        assert!(!editor.history_previous());
        assert!(editor.history_next());
        assert!(editor.history_next());
        assert_eq!(editor.text(), "draft");
        assert!(!editor.history_next());
    }

    #[test]
    fn up_and_down_stay_inside_the_text() {
        let mut editor = editor("long first line\nab");
        assert!(!editor.down());
        assert!(editor.up());
        assert_eq!(editor.cursor(), (0, 2));
        assert!(!editor.up());
    }

    #[test]
    fn extending_and_replacing_a_unicode_selection_across_lines() {
        let mut editor = editor("aé猫\nbê\nc");
        editor.left();
        editor.select_by(|editor| {
            editor.up();
        });
        editor.select_by(|editor| {
            editor.up();
        });
        editor.select_by(Editor::right);
        editor.select_by(Editor::right);
        let (rows, _) = editor.display(3);
        assert_eq!(rows[0].text, "aé");
        assert!(rows[0].selected.is_empty());
        assert_eq!(&rows[1].text[rows[1].selected.clone()], "猫");
        assert!(rows[1].selected_newline);
        assert_eq!(&rows[2].text[rows[2].selected.clone()], "bê");
        editor.insert_str("新\nline");
        assert_eq!(editor.text(), "aé新\nlinec");
        assert!(!editor.has_selection());
        assert_eq!(editor.cursor(), (1, 4));
        editor.select_by(Editor::word_left);
        editor.right();
        assert_eq!(editor.cursor(), (1, 4), "an ordinary arrow collapses a selection at its edge");
    }

    #[test]
    fn two_identically_labelled_pastes_keep_distinct_payloads_through_edits() {
        let a = "é\n".repeat(1001);
        let b = "猫\n".repeat(1001);
        let mut editor = Editor::new();
        editor.paste(&a);
        let label = editor.text();
        editor.insert_char('|');
        editor.paste(&b);
        assert_eq!(editor.text(), format!("{label}|{label}"));
        editor.home();
        editor.select_by(Editor::right);
        editor.insert_str(&label);
        editor.prepend("prefix: ");
        assert_eq!(editor.take(), format!("prefix: {label}|{b}"));
        assert!(editor.is_empty());
    }

    #[test]
    fn history_restores_the_compact_draft_and_deleting_it_drops_the_payload() {
        let mut editor = editor("old prompt");
        editor.take();
        let content = "中ab\n".repeat(700);
        editor.paste(&content);
        let draft = editor.text();
        assert!(editor.history_previous());
        assert!(editor.history_next());
        assert_eq!(editor.text(), draft);
        assert_eq!(editor.expanded(), content);
        editor.backspace();
        editor.insert_str(&draft);
        assert_eq!(editor.take(), draft, "an ordinary label never expands");
    }

    #[test]
    fn a_folded_paste_in_a_command_is_revealed_before_submission() {
        let mut editor = editor("  ");
        let command = format!("/name {}", "long ".repeat(410));
        editor.paste(&command);
        assert_ne!(editor.text(), command);
        assert!(editor.reveal_pastes_for_command());
        assert_eq!(editor.text(), format!("  {command}"));
        assert!(!editor.reveal_pastes_for_command());
        assert_eq!(editor.take(), format!("  {command}"));
    }

    #[test]
    fn long_lines_wrap_on_screen_and_the_cursor_follows() {
        let editor = editor("abcdefgh\nxy");
        let (rows, cursor) = editor.layout(5);
        assert_eq!((rows, cursor), (vec!["abcde".to_owned(), "fgh".to_owned(), "xy".to_owned()], (2, 2)));
        let mut full = Editor::new();
        full.insert_str("abcde");
        assert_eq!(full.layout(5), (vec!["abcde".to_owned(), String::new()], (1, 0)));
        let wide = self::editor("日本語");
        assert_eq!(wide.layout(4), (vec!["日本".to_owned(), "語".to_owned()], (1, 2)));
        assert_eq!(Editor::new().layout(10), (vec![String::new()], (0, 0)));
    }
}
