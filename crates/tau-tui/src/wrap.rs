//! Fitting styled text into a width.

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub fn width_of(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

fn spans_width(spans: &[Span<'static>]) -> usize {
    spans.iter().map(|span| width_of(&span.content)).sum()
}

/// Builds wrapped lines from styled pieces.
struct Wrapper<'a> {
    lines: Vec<Line<'static>>,
    current: Vec<Span<'static>>,
    /// Width of the text on the current line, without its prefix.
    used: usize,
    available: usize,
    rest_prefix: &'a [Span<'static>],
    rest_available: usize,
}

impl Wrapper<'_> {
    fn push(&mut self, text: &str, style: Style) {
        // Extend the last span when the style is the same, to keep lines small.
        match self.current.last_mut() {
            Some(last) if last.style == style && self.used > 0 => last.content.to_mut().push_str(text),
            _ => self.current.push(Span::styled(text.to_owned(), style)),
        }
        self.used += width_of(text);
    }

    fn break_line(&mut self) {
        // Spaces at the end of a wrapped line are not worth keeping.
        if let Some(last) = self.current.last_mut() {
            let trimmed = last.content.trim_end().to_owned();
            *last = Span::styled(trimmed, last.style);
        }
        let finished = std::mem::replace(&mut self.current, self.rest_prefix.to_vec());
        self.lines.push(Line::from(finished));
        self.used = 0;
        self.available = self.rest_available;
    }

    fn word(&mut self, word: &str, style: Style) {
        let width = width_of(word);
        if self.used + width <= self.available {
            return self.push(word, style);
        }
        if width <= self.available {
            self.break_line();
            return self.push(word, style);
        }
        // Longer than a whole line: fill lines character by character.
        let mut piece = String::new();
        let mut piece_width = 0;
        for ch in word.chars() {
            let ch_width = UnicodeWidthChar::width(ch).unwrap_or(0);
            if self.used + piece_width + ch_width > self.available && (self.used + piece_width) > 0 {
                self.push(&piece, style);
                piece.clear();
                piece_width = 0;
                self.break_line();
            }
            piece.push(ch);
            piece_width += ch_width;
        }
        if !piece.is_empty() {
            self.push(&piece, style);
        }
    }
}

/// Wrap one paragraph of styled text at word boundaries.
///
/// `first_prefix` starts the first line and `rest_prefix` every following one: a list
/// marker and its hanging indent, a quote bar, a gutter. The text must not contain newlines.
pub fn wrap_spans(spans: &[Span<'static>], width: usize, first_prefix: &[Span<'static>], rest_prefix: &[Span<'static>]) -> Vec<Line<'static>> {
    let width = width.max(1);
    let available = width.saturating_sub(spans_width(first_prefix)).max(1);
    let rest_available = width.saturating_sub(spans_width(rest_prefix)).max(1);
    let mut wrapper = Wrapper { lines: Vec::new(), current: first_prefix.to_vec(), used: 0, available, rest_prefix, rest_available };
    for span in spans {
        let mut rest = span.content.as_ref();
        while !rest.is_empty() {
            let is_space = rest.starts_with(char::is_whitespace);
            let end = rest.find(|ch: char| ch.is_whitespace() != is_space).unwrap_or(rest.len());
            let (token, tail) = rest.split_at(end);
            rest = tail;
            if !is_space {
                wrapper.word(token, span.style);
            } else if wrapper.used > 0 {
                if wrapper.used + width_of(token) <= wrapper.available {
                    wrapper.push(token, span.style);
                } else {
                    wrapper.break_line();
                }
            }
        }
    }
    wrapper.lines.push(Line::from(wrapper.current));
    wrapper.lines
}

/// Wrap text exactly as it is, breaking only where the width runs out. For code and output,
/// where spaces matter.
pub fn wrap_exact(text: &str, style: Style, width: usize, prefix: &[Span<'static>]) -> Vec<Line<'static>> {
    let available = width.max(1).saturating_sub(spans_width(prefix)).max(1);
    let mut lines = Vec::new();
    for raw in text.split('\n') {
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        let mut piece = String::new();
        let mut used = 0;
        for ch in raw.chars() {
            let ch = if ch == '\t' { ' ' } else { ch };
            let ch_width = UnicodeWidthChar::width(ch).unwrap_or(0);
            if used + ch_width > available && used > 0 {
                let mut spans = prefix.to_vec();
                spans.push(Span::styled(std::mem::take(&mut piece), style));
                lines.push(Line::from(spans));
                used = 0;
            }
            piece.push(ch);
            used += ch_width;
        }
        let mut spans = prefix.to_vec();
        spans.push(Span::styled(piece, style));
        lines.push(Line::from(spans));
    }
    lines
}

/// The text of a line without its styles, for tests and for copying.
pub fn plain(line: &Line<'_>) -> String {
    line.spans.iter().map(|span| span.content.as_ref()).collect()
}

/// Cut text to a display width, ending it with `…` when it was cut.
pub fn truncate(text: &str, width: usize) -> String {
    if width_of(text) <= width {
        return text.to_owned();
    }
    let mut cut = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let ch_width = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + ch_width + 1 > width {
            break;
        }
        cut.push(ch);
        used += ch_width;
    }
    cut.push('…');
    cut
}

/// Cut text to a display width from its start, beginning it with `…` when it was cut.
pub fn truncate_start(text: &str, width: usize) -> String {
    if width_of(text) <= width {
        return text.to_owned();
    }
    let mut kept = Vec::new();
    let mut used = 0;
    for ch in text.chars().rev() {
        let ch_width = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + ch_width + 1 > width {
            break;
        }
        kept.push(ch);
        used += ch_width;
    }
    std::iter::once('…').chain(kept.into_iter().rev()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_cut_at_its_end_or_at_its_start() {
        assert_eq!(truncate("~/code/project", 20), "~/code/project");
        assert_eq!(truncate("~/code/project", 8), "~/code/…");
        assert_eq!(truncate_start("~/code/project", 20), "~/code/project");
        assert_eq!(truncate_start("~/code/project", 8), "…project");
        assert_eq!(truncate_start("日本語のフォルダ", 7), "…ォルダ", "wide characters count double");
        assert_eq!(truncate_start("abc", 0), "…");
    }

    fn wrapped(text: &str, width: usize) -> Vec<String> {
        wrap_spans(&[Span::raw(text.to_owned())], width, &[], &[]).iter().map(plain).collect()
    }

    #[test]
    fn words_wrap_at_spaces_and_long_words_are_split() {
        assert_eq!(wrapped("the quick brown fox", 10), ["the quick", "brown fox"]);
        // A word longer than a line starts where the text is and runs on.
        assert_eq!(wrapped("a verylongwordindeed b", 8), ["a verylo", "ngwordin", "deed b"]);
        assert_eq!(wrapped("", 8), [""]);
        assert_eq!(wrapped("exactly10!", 10), ["exactly10!"]);
    }

    #[test]
    fn wide_characters_count_two_columns() {
        assert_eq!(wrapped("日本語のテキスト", 8), ["日本語の", "テキスト"]);
        assert_eq!(width_of("日本"), 4);
        assert_eq!(truncate("日本語のテキスト", 7), "日本語…");
        assert_eq!(truncate("short", 10), "short");
    }

    #[test]
    fn prefixes_hang_and_styles_survive_wrapping() {
        let bold = Style::new().bold();
        let spans = [Span::raw("one two ".to_owned()), Span::styled("three four".to_owned(), bold)];
        let lines = wrap_spans(&spans, 12, &[Span::raw("• ".to_owned())], &[Span::raw("  ".to_owned())]);
        assert_eq!(lines.iter().map(plain).collect::<Vec<_>>(), ["• one two", "  three four"]);
        assert_eq!(lines[1].spans.last().unwrap().style, bold);
    }

    #[test]
    fn exact_wrapping_keeps_spaces_and_blank_lines() {
        let lines = wrap_exact("  fn main() {\n\n}", Style::new(), 8, &[Span::raw("│".to_owned())]);
        assert_eq!(lines.iter().map(plain).collect::<Vec<_>>(), ["│  fn ma", "│in() {", "│", "│}"]);
    }
}
