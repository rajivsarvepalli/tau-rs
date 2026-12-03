//! Drawing the interface. Nothing here changes the conversation; it only shows the state.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState, Wrap};
use tau_coding::stats::{format_cost, format_tokens};

use crate::app::{App, Modal, resources};
use crate::theme::Theme;
use crate::transcript::{RenderContext, Renderers};
use crate::wrap::{truncate, truncate_start, width_of, wrap_exact};

const MAX_EDITOR_ROWS: usize = 8;
/// The most rows extensions may take between the status line and the input. A widget that wants
/// more than this is a second interface, and the input keeps priority over decoration: when the
/// terminal is short, what is left of the strip goes to the editor, not the other way round.
const MAX_WIDGET_ROWS: u16 = 4;
const MAX_COMPLETIONS: usize = 8;
const SIDEBAR_WIDTH: u16 = 34;
const MIN_WIDTH_FOR_SIDEBAR: u16 = 96;
pub(crate) const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

fn welcome(theme: &Theme) -> Vec<Line<'static>> {
    let muted = Style::new().fg(theme.muted);
    vec![
        Line::from(vec![
            Span::styled("τ ", Style::new().fg(theme.accent).add_modifier(Modifier::BOLD)),
            Span::styled(format!("tau {}", env!("CARGO_PKG_VERSION")), Style::new().add_modifier(Modifier::BOLD)),
        ]),
        Line::default(),
        Line::from(Span::styled("Ask for something, or:", muted)),
        Line::from(Span::styled("  /help    the commands        @    a file path", muted)),
        Line::from(Span::styled("  /model   choose a model      !    a shell command", muted)),
        Line::from(Span::styled("  /hotkeys the keys            /login  connect a provider", muted)),
    ]
}

fn draw_transcript(frame: &mut Frame, app: &mut App, area: Rect) {
    let text_area = Rect { width: area.width.saturating_sub(1), ..area };
    let renderers = app.session.as_ref().map(|session| Renderers::for_session(session, app.expanded)).unwrap_or_default();
    let ctx = RenderContext {
        width: usize::from(text_area.width),
        theme: &app.theme,
        show_thinking: app.show_thinking,
        expanded: app.expanded,
        renderers: &renderers,
    };
    let total = app.transcript.layout(&ctx);
    let viewport = usize::from(area.height);
    // New lines while scrolled up push the view down, so what is being read stays put.
    if app.scroll > 0 && total > app.last_total {
        app.scroll = app.scroll.saturating_add(total - app.last_total);
    }
    app.last_total = total;
    app.viewport = viewport;
    let max_scroll = total.saturating_sub(viewport);
    app.scroll = app.scroll.min(max_scroll);
    let start = max_scroll - app.scroll;
    let lines = if app.transcript.is_empty() { welcome(&app.theme) } else { app.transcript.window(start, viewport) };
    frame.render_widget(Paragraph::new(lines).style(Style::new().fg(app.theme.text)), text_area);
    if max_scroll > 0 {
        let mut state = ScrollbarState::new(max_scroll).position(start);
        let bar = Scrollbar::new(ScrollbarOrientation::VerticalRight).begin_symbol(None).end_symbol(None).style(Style::new().fg(app.theme.border));
        frame.render_stateful_widget(bar, area, &mut state);
    }
}

fn status_line(app: &App) -> Line<'static> {
    let theme = &app.theme;
    let muted = Style::new().fg(theme.muted);
    // What was entered before there is a session is not on screen anywhere else.
    let waiting = match app.waiting_prompts() {
        0 => String::new(),
        1 => "1 message waits for the session".to_owned(),
        count => format!("{count} messages wait for the session"),
    };
    // How to leave comes before everything: it is what was just asked for.
    if app.quit_armed.is_some() {
        return Line::from(Span::styled(app.quit_hint(), Style::new().fg(theme.warning)));
    }
    if app.opening {
        let waiting = if waiting.is_empty() { waiting } else { format!(" · {waiting}") };
        return Line::from(vec![
            Span::styled(format!("{} ", SPINNER[app.spinner % SPINNER.len()]), Style::new().fg(theme.accent)),
            Span::styled(format!("Starting…{waiting}"), muted),
        ]);
    }
    if !waiting.is_empty() {
        return Line::from(Span::styled(waiting, muted));
    }
    if app.running {
        let elapsed = app.run_started.map_or(0, |started| started.elapsed().as_secs());
        let queued = match app.meters.queued.len() {
            0 => String::new(),
            count => format!(" · {count} queued"),
        };
        return Line::from(vec![
            Span::styled(format!("{} ", SPINNER[app.spinner % SPINNER.len()]), Style::new().fg(theme.accent)),
            Span::styled(format!("Working… {elapsed}s · Esc interrupts{queued}"), muted),
        ]);
    }
    if app.scroll > 0 {
        return Line::from(Span::styled(format!("↑ {} lines above the end · Ctrl+End returns", app.scroll), muted));
    }
    Line::default()
}

fn footer(app: &App, width: usize) -> Line<'static> {
    let muted = Style::new().fg(app.theme.muted);
    let meters = &app.meters;
    if app.session.is_none() {
        return Line::from(Span::styled("no session", muted));
    }
    let mut left = vec![meters.model.clone()];
    left.extend(meters.thinking.as_ref().map(|level| format!("thinking {level}")));
    if meters.window > 0 {
        let percent = meters.usage.fraction_of(meters.window) * 100.0;
        left.push(format!("{percent:.0}% of {}", format_tokens(meters.window)));
    }
    left.extend(meters.stats.estimated_cost.filter(|cost| *cost > 0.0).map(format_cost));
    let left = left.join(" · ");
    let directory = app.session.as_ref().map(|session| session.cwd().display().to_string()).unwrap_or_default();
    let home = std::env::var("HOME").unwrap_or_default();
    let directory = match directory.strip_prefix(&home) {
        Some(rest) if !home.is_empty() => format!("~{rest}"),
        _ => directory,
    };
    let name = meters.name.as_ref().map(|name| format!("{name} · ")).unwrap_or_default();
    let branch = meters.branch.as_ref().map(|branch| format!(" ({branch})")).unwrap_or_default();
    let room = width.saturating_sub(width_of(&left) + 2);
    // When it does not all fit, the start of the directory goes first: its end, the
    // session's name and the branch say more.
    let directory = truncate_start(&directory, room.saturating_sub(width_of(&name) + width_of(&branch)));
    let right = format!("{name}{directory}{branch}");
    let right = if width_of(&right) > room { truncate(&right, room) } else { right };
    let gap = width.saturating_sub(width_of(&left) + width_of(&right));
    Line::from(vec![Span::styled(left, muted), Span::raw(" ".repeat(gap)), Span::styled(right, muted)])
}

fn draw_editor(frame: &mut Frame, app: &App, area: Rect, rows: &[crate::editor::DisplayRow], cursor: (usize, usize)) {
    let visible = usize::from(area.height);
    let first = cursor.0.saturating_sub(visible.saturating_sub(1));
    // A line that starts with `!` runs in the shell instead of going to the model. It looks
    // different before Enter is pressed, not after.
    let shell = app.editor.looks_like_shell();
    let (mark, color, text) = if shell { ("$ ", app.theme.warning, app.theme.warning) } else { ("› ", app.theme.accent, app.theme.text) };
    let marker = Style::new().fg(color).add_modifier(Modifier::BOLD);
    let selection = Style::new().fg(app.theme.selection_text).bg(app.theme.selection_background);
    let lines: Vec<Line> = rows
        .iter()
        .enumerate()
        .skip(first)
        .take(visible)
        .map(|(index, row)| {
            let mut spans = vec![Span::styled(if index == 0 { mark } else { "  " }, marker)];
            if row.selected.is_empty() {
                spans.push(Span::raw(row.text.as_str()));
            } else {
                spans.push(Span::raw(&row.text[..row.selected.start]));
                spans.push(Span::styled(&row.text[row.selected.clone()], selection));
                spans.push(Span::raw(&row.text[row.selected.end..]));
            }
            if row.selected_newline {
                spans.push(Span::styled(" ", selection));
            }
            Line::from(spans)
        })
        .collect();
    frame.render_widget(Paragraph::new(lines).style(Style::new().fg(text)), area);
    // While a question takes no keys yet, typing still goes to the prompt.
    if app.modal.is_none() || app.holds_keys() {
        let x = area.x + 2 + u16::try_from(cursor.1).unwrap_or(0);
        let y = area.y + u16::try_from(cursor.0 - first).unwrap_or(0);
        frame.set_cursor_position(Position::new(x.min(area.right().saturating_sub(1)), y));
    }
}

fn draw_sidebar(frame: &mut Frame, app: &mut App, area: Rect) {
    let theme = &app.theme;
    let muted = Style::new().fg(theme.muted);
    let title = |text: &str| Line::from(Span::styled(text.to_owned(), Style::new().fg(theme.accent).add_modifier(Modifier::BOLD)));
    let meters = &app.meters;
    let inner_width = usize::from(area.width.saturating_sub(3));
    let mut lines = vec![title("Session"), Line::from(truncate(meters.name.as_deref().unwrap_or("(unnamed)"), inner_width)), Line::default(), title("Model")];
    lines.push(Line::from(truncate(&meters.model, inner_width)));
    lines.extend(meters.thinking.as_ref().map(|level| Line::from(Span::styled(format!("thinking {level}"), muted))));
    lines.push(Line::default());
    lines.push(title("Context"));
    let fraction = if meters.window > 0 { meters.usage.fraction_of(meters.window).clamp(0.0, 1.0) } else { 0.0 };
    let cells = inner_width.saturating_sub(5).min(20);
    let filled = (fraction * cells as f64).round() as usize;
    let color = if fraction > 0.85 { theme.warning } else { theme.accent };
    lines.push(Line::from(vec![
        Span::styled("█".repeat(filled), Style::new().fg(color)),
        Span::styled("░".repeat(cells - filled), Style::new().fg(theme.border)),
        Span::raw(format!(" {:.0}%", fraction * 100.0)),
    ]));
    lines.push(Line::from(Span::styled(format!("{} of {}", format_tokens(meters.usage.total_tokens), format_tokens(meters.window)), muted)));
    lines.push(Line::default());
    lines.push(title("Usage"));
    let stats = &meters.stats;
    lines.push(Line::from(Span::styled(format!("{} turns · {} tool calls", stats.turn_count, stats.tool_call_count), muted)));
    lines.push(Line::from(Span::styled(format!("{} in · {} out", format_tokens(stats.input_tokens), format_tokens(stats.output_tokens)), muted)));
    lines.extend(stats.cache_hit_rate().map(|rate| Line::from(Span::styled(format!("{:.0}% from cache", rate * 100.0), muted))));
    lines.extend(stats.estimated_cost.map(|cost| Line::from(Span::styled(format!("about {}", format_cost(cost)), muted))));
    if !meters.queued.is_empty() {
        lines.push(Line::default());
        lines.push(title("Queued"));
        lines.extend(meters.queued.iter().map(|text| Line::from(truncate(text.lines().next().unwrap_or_default(), inner_width))));
    }
    if !app.statuses.is_empty() {
        lines.push(Line::default());
        lines.push(title("Extensions"));
        lines.extend(app.statuses.values().map(|text| Line::from(truncate(text, inner_width))));
    }
    let edge = if app.sidebar_left { Borders::RIGHT } else { Borders::LEFT };
    let block = Block::new().borders(edge).border_style(Style::new().fg(theme.border));
    let inner = block.inner(area);
    let content = Rect { x: inner.x + 1, width: inner.width.saturating_sub(1), ..inner };
    if app.session().is_some() && content.height >= 9 {
        let mut links = Vec::new();
        for (index, kind) in resources::KINDS.into_iter().enumerate() {
            let label = format!("› {} ({})", resources::title(kind), app.resource_counts[index]);
            let label = truncate(&label, usize::from(content.width));
            let width = u16::try_from(width_of(&label)).unwrap_or(content.width).min(content.width);
            links.push(Line::from(Span::styled(label, Style::new().fg(theme.accent))));
            app.resource_links[index] = Some(Rect { x: content.x, y: content.y + index as u16, width, height: 1 });
        }
        links.push(Line::default());
        links.extend(lines);
        lines = links;
    }
    frame.render_widget(block, area);
    frame.render_widget(Paragraph::new(lines), content);
}

fn draw_completion(frame: &mut Frame, app: &App, anchor: Rect) {
    let Some(completion) = &app.completion else { return };
    let theme = &app.theme;
    let count = completion.candidates.len().min(MAX_COMPLETIONS);
    let first = completion.selected.saturating_sub(count - 1);
    let shown = &completion.candidates[first..first + count];
    let label_width = shown.iter().map(|candidate| width_of(&candidate.label)).max().unwrap_or(0);
    let width = (shown.iter().map(|candidate| label_width + 2 + width_of(&candidate.detail)).max().unwrap_or(0) + 2).min(usize::from(anchor.width));
    let height = u16::try_from(count).unwrap_or(1);
    let x = anchor.x + (2 + u16::try_from(completion.start_col).unwrap_or(0)).min(anchor.width.saturating_sub(u16::try_from(width).unwrap_or(0)));
    let area = Rect { x, y: anchor.y.saturating_sub(height), width: u16::try_from(width).unwrap_or(anchor.width), height };
    let lines: Vec<Line> = shown
        .iter()
        .enumerate()
        .map(|(index, candidate)| {
            let chosen = first + index == completion.selected;
            let base = if chosen { Style::new().bg(theme.selection_background).fg(theme.selection_text) } else { Style::new().fg(theme.text) };
            let detail = if chosen { base } else { Style::new().fg(theme.muted) };
            let padding = " ".repeat(label_width - width_of(&candidate.label) + 2);
            let room = width.saturating_sub(label_width + 4);
            let mut line =
                Line::from(vec![Span::styled(format!(" {}{padding}", candidate.label), base), Span::styled(truncate(&candidate.detail, room), detail)]);
            if chosen {
                line = line.style(base);
            }
            line
        })
        .collect();
    frame.render_widget(Clear, area);
    frame.render_widget(Paragraph::new(lines), area);
}

fn draw_modal(frame: &mut Frame, app: &mut App, screen: Rect) {
    let held = app.holds_keys();
    let Some(modal) = &mut app.modal else { return };
    let theme = &app.theme;
    let muted = Style::new().fg(theme.muted);
    let width = screen.width.saturating_sub(4).clamp(20, 92);
    let x = screen.x + (screen.width.saturating_sub(width)) / 2;
    // A question that came up by itself takes no keys at first, and looks it.
    let border = Style::new().fg(if held { theme.border } else { theme.accent });
    match modal {
        Modal::Preview(view) => {
            let area = Rect { x, y: screen.y + u16::from(screen.height > 4), width, height: screen.height.saturating_sub(2) };
            let block = Block::bordered().border_style(border).title(format!(" {} ", truncate(&view.title, usize::from(width.saturating_sub(4)))));
            let inner = block.inner(area);
            view.page = usize::from(inner.height.saturating_sub(1)).max(1);
            let lines = wrap_exact(&view.text, Style::new().fg(theme.text), usize::from(inner.width), &[]);
            view.last = lines.len().saturating_sub(view.page);
            view.offset = view.offset.min(view.last);
            let mut visible: Vec<_> = lines.into_iter().skip(view.offset).take(view.page).collect();
            view.confirmable = view.is_confirmation() && view.offset == view.last && inner.height >= 2 && inner.width >= 22;
            let help = if view.confirmable {
                "y confirms · Esc cancels"
            } else if view.is_confirmation() {
                "↓ read more · Esc cancels"
            } else {
                "↑↓ scroll · Esc back"
            };
            visible.push(Line::from(Span::styled(help, muted)));
            frame.render_widget(Clear, area);
            frame.render_widget(block, area);
            frame.render_widget(Paragraph::new(visible), inner);
        }
        Modal::Input { title, value, masked, .. } => {
            let area = Rect { x, y: screen.y + screen.height / 3, width, height: 4.min(screen.height) };
            let block = Block::bordered().border_style(border).title(format!(" {} ", truncate(title, usize::from(width.saturating_sub(4)))));
            let inner = block.inner(area);
            let shown = if *masked { "•".repeat(value.chars().count()) } else { value.clone() };
            let room = usize::from(inner.width.saturating_sub(3));
            // Keep the end in view: that is where the typing happens.
            let tail: String = shown.chars().rev().take(room).collect::<Vec<_>>().into_iter().rev().collect();
            let help = if held { "one moment…" } else { "Enter confirms · Esc cancels" };
            let lines = vec![Line::from(vec![Span::styled("› ", border), Span::raw(tail.clone())]), Line::from(Span::styled(help, muted))];
            frame.render_widget(Clear, area);
            frame.render_widget(block, area);
            frame.render_widget(Paragraph::new(lines), inner);
            if !held {
                frame.set_cursor_position(Position::new(inner.x + 2 + u16::try_from(width_of(&tail)).unwrap_or(0), inner.y));
            }
        }
        Modal::Picker { picker, .. } => {
            let (matching, all) = picker.counts();
            let hint_rows = u16::from(!picker.hint.is_empty());
            let list_rows = u16::try_from(all).unwrap_or(u16::MAX).clamp(1, screen.height.saturating_sub(6 + hint_rows).max(1));
            let height = (list_rows + 4 + hint_rows).min(screen.height);
            let area = Rect { x, y: screen.y + (screen.height.saturating_sub(height)) / 2, width, height };
            let block = Block::bordered().border_style(border).title(format!(" {} ", truncate(&picker.title, usize::from(width.saturating_sub(4)))));
            let inner = block.inner(area);
            let room = usize::from(inner.width);
            let mut lines = match picker.takes_filter() {
                true => vec![Line::from(vec![Span::styled("› ", border), Span::raw(picker.filter().to_owned())])],
                false => vec![Line::default()],
            };
            let rows = picker.visible(usize::from(list_rows));
            let label_width = rows.iter().map(|(item, _)| width_of(&item.label)).max().unwrap_or(0).min(room.saturating_sub(6));
            for (item, chosen) in &rows {
                let base = if *chosen { Style::new().bg(theme.selection_background).fg(theme.selection_text) } else { Style::new().fg(theme.text) };
                let mark = if item.marked { "● " } else { "  " };
                let label = truncate(&item.label, label_width);
                let padding = " ".repeat(label_width.saturating_sub(width_of(&label)) + 2);
                let detail = truncate(&item.detail, room.saturating_sub(label_width + 5));
                let detail_style = if *chosen { base } else { muted };
                let mut line = Line::from(vec![
                    Span::styled(mark, Style::new().fg(theme.accent)),
                    Span::styled(format!("{label}{padding}"), base),
                    Span::styled(detail, detail_style),
                ]);
                if *chosen {
                    line = line.style(base);
                }
                lines.push(line);
            }
            if rows.is_empty() {
                lines.push(Line::from(Span::styled("  nothing matches", muted)));
            }
            lines.resize(usize::from(list_rows) + 1, Line::default());
            if !picker.hint.is_empty() {
                lines.push(Line::from(Span::styled(truncate(&picker.hint, room), muted)));
            }
            let count = if matching == all { format!("{all}") } else { format!("{matching} of {all}") };
            let help = match (held, picker.takes_filter()) {
                (true, _) => "one moment…".to_owned(),
                (false, true) => format!("↑↓ move · Enter chooses · Esc closes · type to filter · {count}"),
                (false, false) => "↑↓ move · Enter chooses · Esc closes".to_owned(),
            };
            lines.push(Line::from(Span::styled(help, muted)));
            frame.render_widget(Clear, area);
            frame.render_widget(block, area);
            frame.render_widget(Paragraph::new(lines), inner);
            if picker.takes_filter() && !held {
                frame.set_cursor_position(Position::new(inner.x + 2 + u16::try_from(width_of(picker.filter())).unwrap_or(0), inner.y));
            }
        }
    }
}

/// Draw the whole interface.
pub fn draw(frame: &mut Frame, app: &mut App) {
    let screen = frame.area();
    let sidebar = if app.sidebar && screen.width >= MIN_WIDTH_FOR_SIDEBAR { SIDEBAR_WIDTH } else { 0 };
    let (main, side) = if app.sidebar_left {
        let [side, main] = Layout::horizontal([Constraint::Length(sidebar), Constraint::Min(20)]).areas(screen);
        (main, side)
    } else {
        let [main, side] = Layout::horizontal([Constraint::Min(20), Constraint::Length(sidebar)]).areas(screen);
        (main, side)
    };
    let (prompt_rows, cursor) = app.editor.display(usize::from(main.width.saturating_sub(2)).max(1));
    let editor_rows = u16::try_from(prompt_rows.len().clamp(1, MAX_EDITOR_ROWS)).unwrap_or(1);
    // Extensions get a strip of their own, one row each, between the status line and the input.
    // It is a separate band rather than text appended to the status line because a status line has
    // one owner -- Tau -- and an extension that shares it would be fighting the model name for the
    // same row on every redraw.
    let widgets = app.widget_lines(usize::from(main.width));
    let widget_rows = u16::try_from(widgets.len()).unwrap_or(0).min(MAX_WIDGET_ROWS);
    // `split` rather than `areas` because the band's height is not known at compile time.
    let areas = Layout::vertical(vec![
        Constraint::Min(1),
        Constraint::Length(1),
        Constraint::Length(widget_rows),
        Constraint::Length(1),
        Constraint::Length(editor_rows),
        Constraint::Length(1),
    ])
    .split(main);
    let (transcript, status, strip, rule, editor, foot) = (areas[0], areas[1], areas[2], areas[3], areas[4], areas[5]);

    draw_transcript(frame, app, transcript);
    frame.render_widget(Paragraph::new(status_line(app)), status);
    if widget_rows > 0 {
        let muted = Style::new().fg(app.theme.muted).add_modifier(Modifier::ITALIC);
        let lines: Vec<Line> = widgets.iter().map(|line| Line::from(Span::styled(line.clone(), muted))).collect();
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), strip);
    }
    frame.render_widget(Paragraph::new("─".repeat(usize::from(rule.width))).style(Style::new().fg(app.theme.border)), rule);
    draw_editor(frame, app, editor, &prompt_rows, cursor);
    frame.render_widget(Paragraph::new(footer(app, usize::from(foot.width))), foot);
    app.resource_links = [None; 4];
    if sidebar > 0 {
        draw_sidebar(frame, app, side);
    }
    draw_completion(frame, app, rule);
    draw_modal(frame, app, screen);
    app.dirty = false;
}
