//! Markdown as styled terminal lines.
//!
//! The model writes Markdown; this turns it into lines that fit a width: headings, emphasis,
//! inline code, code blocks, lists, quotes, rules, links and simple tables. It is called
//! again on every streamed fragment, so it has to be cheap and must never fail on half a
//! document.

use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::theme::Theme;
use crate::wrap::{width_of, wrap_exact, wrap_spans};

struct ListState {
    /// The next number of an ordered list.
    number: Option<u64>,
}

struct Renderer<'a> {
    theme: &'a Theme,
    width: usize,
    out: Vec<Line<'static>>,
    /// The inline text of the block being read.
    inline: Vec<Span<'static>>,
    styles: Vec<Style>,
    lists: Vec<ListState>,
    quotes: usize,
    /// The marker of a list item whose first line has not been written yet.
    marker: Option<String>,
    code: Option<String>,
    link: Option<String>,
    table: Option<Vec<Vec<String>>>,
    cell: String,
    /// A block ended; the next one is separated from it by an empty line.
    gap: bool,
}

impl Renderer<'_> {
    fn style(&self) -> Style {
        self.styles.last().copied().unwrap_or_default()
    }

    fn push_style(&mut self, change: impl FnOnce(Style) -> Style) {
        self.styles.push(change(self.style()));
    }

    fn quote_prefix(&self) -> Vec<Span<'static>> {
        (0..self.quotes).map(|_| Span::styled("│ ".to_owned(), Style::new().fg(self.theme.border))).collect()
    }

    /// The prefix of the first line of a block and of its following lines.
    fn prefixes(&mut self) -> (Vec<Span<'static>>, Vec<Span<'static>>) {
        let mut first = self.quote_prefix();
        let mut rest = first.clone();
        let depth = self.lists.len();
        if depth > 0 {
            let outer = "  ".repeat(depth - 1);
            let marker = self.marker.take();
            let marker_width = marker.as_deref().map_or(2, width_of);
            first.push(Span::raw(outer.clone()));
            match marker {
                Some(marker) => first.push(Span::styled(marker, Style::new().fg(self.theme.muted))),
                None => first.push(Span::raw(" ".repeat(marker_width))),
            }
            rest.push(Span::raw(format!("{outer}{}", " ".repeat(marker_width))));
        }
        (first, rest)
    }

    fn start_block(&mut self) {
        if self.gap && !self.out.is_empty() {
            self.out.push(Line::from(self.quote_prefix()));
        }
        self.gap = false;
    }

    fn flush_inline(&mut self) {
        if self.inline.is_empty() {
            return;
        }
        self.start_block();
        let spans = std::mem::take(&mut self.inline);
        let (first, rest) = self.prefixes();
        // A hard break inside a paragraph arrives as a span holding a newline.
        let mut paragraph: Vec<Span<'static>> = Vec::new();
        let mut first_prefix = first;
        for span in spans {
            if span.content == "\n" {
                self.out.extend(wrap_spans(&paragraph, self.width, &first_prefix, &rest));
                paragraph.clear();
                first_prefix.clone_from(&rest);
            } else {
                paragraph.push(span);
            }
        }
        self.out.extend(wrap_spans(&paragraph, self.width, &first_prefix, &rest));
    }

    fn text(&mut self, text: &str) {
        if let Some(code) = &mut self.code {
            code.push_str(text);
        } else if self.table.is_some() {
            self.cell.push_str(text);
        } else {
            self.inline.push(Span::styled(text.to_owned(), self.style()));
        }
    }

    fn code_block(&mut self, code: &str) {
        self.start_block();
        let (first, rest) = self.prefixes();
        let gutter = |prefix: &[Span<'static>]| {
            let mut prefix = prefix.to_vec();
            prefix.push(Span::styled("  ".to_owned(), Style::new()));
            prefix
        };
        let style = Style::new().fg(self.theme.code);
        let mut lines = wrap_exact(code.strip_suffix('\n').unwrap_or(code), style, self.width, &gutter(&rest));
        if let (Some(line), true) = (lines.first_mut(), first != rest) {
            // The first line of a code block that opens a list item carries the item's marker.
            let own: Vec<Span<'static>> = line.spans.split_off(rest.len() + 1);
            line.spans = gutter(&first);
            line.spans.extend(own);
        }
        self.out.extend(lines);
        self.gap = true;
    }

    fn finish_table(&mut self, rows: Vec<Vec<String>>) {
        self.start_block();
        let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
        let mut widths: Vec<usize> =
            (0..columns).map(|column| rows.iter().filter_map(|row| row.get(column)).map(|cell| width_of(cell)).max().unwrap_or(0)).collect();
        // Shrink the widest columns until the table fits; cells are then cut, not wrapped.
        let separators = columns.saturating_sub(1) * 3;
        while widths.iter().sum::<usize>() + separators > self.width && widths.iter().any(|width| *width > 4) {
            if let Some(widest) = widths.iter_mut().max() {
                *widest -= 1;
            }
        }
        let border = Style::new().fg(self.theme.border);
        for (index, row) in rows.iter().enumerate() {
            let mut spans = self.quote_prefix();
            for (column, width) in widths.iter().enumerate() {
                if column > 0 {
                    spans.push(Span::styled(" │ ".to_owned(), border));
                }
                let cell = row.get(column).map(String::as_str).unwrap_or_default();
                let cell = crate::wrap::truncate(cell, *width);
                let padding = " ".repeat(width.saturating_sub(width_of(&cell)));
                let style = if index == 0 { Style::new().add_modifier(Modifier::BOLD) } else { Style::new() };
                spans.push(Span::styled(format!("{cell}{padding}"), style));
            }
            self.out.push(Line::from(spans));
            if index == 0 {
                let rule: Vec<String> = widths.iter().map(|width| "─".repeat(*width)).collect();
                let mut spans = self.quote_prefix();
                spans.push(Span::styled(rule.join("─┼─"), border));
                self.out.push(Line::from(spans));
            }
        }
        self.gap = true;
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => {}
            Tag::Heading { .. } => {
                let color = self.theme.heading;
                self.push_style(|style| style.fg(color).add_modifier(Modifier::BOLD));
            }
            Tag::BlockQuote(_) => {
                self.flush_inline();
                self.start_block();
                self.quotes += 1;
            }
            Tag::CodeBlock(kind) => {
                self.flush_inline();
                let _language = match kind {
                    CodeBlockKind::Fenced(language) => language.to_string(),
                    CodeBlockKind::Indented => String::new(),
                };
                self.code = Some(String::new());
            }
            Tag::List(first) => {
                self.flush_inline();
                if self.lists.is_empty() {
                    self.start_block();
                }
                self.lists.push(ListState { number: first });
            }
            Tag::Item => {
                self.flush_inline();
                let marker = match self.lists.last_mut().and_then(|list| list.number.as_mut()) {
                    Some(number) => {
                        *number += 1;
                        format!("{}. ", *number - 1)
                    }
                    None => "• ".to_owned(),
                };
                self.marker = Some(marker);
                // Items of a list follow each other without empty lines.
                self.gap = false;
            }
            Tag::Emphasis => self.push_style(|style| style.add_modifier(Modifier::ITALIC)),
            Tag::Strong => self.push_style(|style| style.add_modifier(Modifier::BOLD)),
            Tag::Strikethrough => self.push_style(|style| style.add_modifier(Modifier::CROSSED_OUT)),
            Tag::Link { dest_url, .. } => {
                let color = self.theme.link;
                self.push_style(|style| style.fg(color).add_modifier(Modifier::UNDERLINED));
                self.link = Some(dest_url.to_string());
            }
            Tag::Image { dest_url, .. } => self.text(&format!("[image: {dest_url}] ")),
            Tag::Table(_) => {
                self.flush_inline();
                self.table = Some(Vec::new());
            }
            Tag::TableHead | Tag::TableRow => {
                if let Some(table) = &mut self.table {
                    table.push(Vec::new());
                }
            }
            Tag::TableCell => self.cell.clear(),
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => {
                self.flush_inline();
                self.gap = true;
            }
            TagEnd::Heading(_) => {
                self.flush_inline();
                self.styles.pop();
                self.gap = true;
            }
            TagEnd::BlockQuote(_) => {
                self.flush_inline();
                self.quotes = self.quotes.saturating_sub(1);
                self.gap = true;
            }
            TagEnd::CodeBlock => {
                if let Some(code) = self.code.take() {
                    self.code_block(&code);
                }
            }
            TagEnd::List(_) => {
                self.flush_inline();
                self.lists.pop();
                self.marker = None;
                self.gap = self.lists.is_empty();
            }
            TagEnd::Item => {
                self.flush_inline();
                // An item with nothing in it still shows its marker.
                if self.marker.is_some() {
                    let (first, _) = self.prefixes();
                    self.out.push(Line::from(first));
                }
                self.gap = false;
            }
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => {
                self.styles.pop();
            }
            TagEnd::Link => {
                self.styles.pop();
                if let Some(url) = self.link.take() {
                    let shown: String = self.inline.last().map(|span| span.content.to_string()).unwrap_or_default();
                    if !url.is_empty() && shown != url && !url.starts_with('#') {
                        self.inline.push(Span::styled(format!(" ({url})"), Style::new().fg(self.theme.muted)));
                    }
                }
            }
            TagEnd::TableCell => {
                let cell = std::mem::take(&mut self.cell);
                if let Some(row) = self.table.as_mut().and_then(|table| table.last_mut()) {
                    row.push(cell);
                }
            }
            TagEnd::Table => {
                if let Some(rows) = self.table.take() {
                    self.finish_table(rows);
                }
            }
            _ => {}
        }
    }

    fn event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) | Event::InlineMath(text) | Event::DisplayMath(text) => self.text(&text),
            Event::Code(code) => {
                if self.table.is_some() {
                    self.cell.push_str(&code);
                } else {
                    let style = self.style().fg(self.theme.code);
                    self.inline.push(Span::styled(code.to_string(), style));
                }
            }
            Event::SoftBreak => self.text(" "),
            Event::HardBreak => {
                if self.table.is_none() && self.code.is_none() {
                    self.inline.push(Span::raw("\n".to_owned()));
                }
            }
            Event::Rule => {
                self.flush_inline();
                self.start_block();
                let mut spans = self.quote_prefix();
                spans.push(Span::styled("─".repeat(self.width.min(40)), Style::new().fg(self.theme.border)));
                self.out.push(Line::from(spans));
                self.gap = true;
            }
            Event::TaskListMarker(done) => self.text(if done { "[x] " } else { "[ ] " }),
            Event::FootnoteReference(name) => self.text(&format!("[{name}]")),
        }
    }
}

/// Render Markdown to lines no wider than `width`.
pub fn render_markdown(text: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let options = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut renderer = Renderer {
        theme,
        width: width.max(8),
        out: Vec::new(),
        inline: Vec::new(),
        styles: Vec::new(),
        lists: Vec::new(),
        quotes: 0,
        marker: None,
        code: None,
        link: None,
        table: None,
        cell: String::new(),
        gap: false,
    };
    for event in Parser::new_ext(text, options) {
        renderer.event(event);
    }
    // A stream can stop in the middle of anything: show what there is.
    renderer.flush_inline();
    if let Some(code) = renderer.code.take() {
        renderer.code_block(&code);
    }
    if let Some(rows) = renderer.table.take() {
        renderer.finish_table(rows);
    }
    renderer.out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wrap::plain;

    fn render(text: &str, width: usize) -> Vec<String> {
        render_markdown(text, width, &Theme::ansi()).iter().map(plain).collect()
    }

    #[test]
    fn paragraphs_headings_and_emphasis() {
        let theme = Theme::ansi();
        let lines = render_markdown("# Title\n\nSome **bold** and `code` text that is long enough to wrap around.", 30, &theme);
        let text: Vec<String> = lines.iter().map(plain).collect();
        assert_eq!(text, ["Title", "", "Some bold and code text that", "is long enough to wrap around."]);
        assert!(lines[0].spans[0].style.add_modifier.contains(Modifier::BOLD));
        let bold = lines[2].spans.iter().find(|span| span.content == "bold").unwrap();
        assert!(bold.style.add_modifier.contains(Modifier::BOLD));
        let code = lines[2].spans.iter().find(|span| span.content == "code").unwrap();
        assert_eq!(code.style.fg, Some(theme.code));
    }

    #[test]
    fn lists_hang_and_nest() {
        let text = "Steps:\n\n1. First step with enough words to wrap\n2. Second\n   - nested one\n   - nested two\n\nDone.";
        assert_eq!(
            render(text, 24),
            ["Steps:", "", "1. First step with", "   enough words to wrap", "2. Second", "  • nested one", "  • nested two", "", "Done."]
        );
        assert_eq!(render("- [x] done\n- [ ] todo", 30), ["• [x] done", "• [ ] todo"]);
    }

    #[test]
    fn code_blocks_keep_their_spacing() {
        let text = "Run:\n\n```rust\nfn main() {\n    println!(\"hi\");\n}\n```\n\nThen stop.";
        assert_eq!(render(text, 40), ["Run:", "", "  fn main() {", "      println!(\"hi\");", "  }", "", "Then stop."]);
    }

    #[test]
    fn quotes_rules_links_and_tables() {
        assert_eq!(render("> quoted text\n> more", 30), ["│ quoted text more"]);
        assert_eq!(render("a\n\n---\n\nb", 10), ["a", "", "──────────", "", "b"]);
        assert_eq!(render("See [the docs](https://example.com/docs).", 60), ["See the docs (https://example.com/docs)."]);
        assert_eq!(render("<https://example.com>", 60), ["https://example.com"]);
        let table = render("| Name | Size |\n|------|------|\n| a.rs | 12 |\n| long-file-name.rs | 3 |", 40);
        assert_eq!(table, ["Name              │ Size", "──────────────────┼─────", "a.rs              │ 12  ", "long-file-name.rs │ 3   "]);
    }

    #[test]
    fn half_a_document_still_renders() {
        assert_eq!(render("Here is the code:\n\n```python\nprint(1", 40), ["Here is the code:", "", "  print(1"]);
        assert_eq!(render("**bold but not clos", 40), ["**bold but not clos"]);
        assert_eq!(render("", 40), Vec::<String>::new());
        assert_eq!(render("line one  \nline two", 40), ["line one", "line two"]);
    }
}
