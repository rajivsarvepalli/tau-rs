//! Browse the resources already loaded by the session. Looking at one never executes it,
//! reads a new file, or goes around the session's trust decision.

use std::fmt::Write;
use std::path::Path;

use super::{App, Modal, Picker, PickerItem, Purpose, item};
use tau_coding::CodingSession;
use tau_coding::commands::Picker as PickerKind;
use tau_coding::events::NoticeLevel;
use tau_coding::local::{LocalCommand, Mutation};

pub(crate) const KINDS: [PickerKind; 4] = [PickerKind::Tools, PickerKind::Skills, PickerKind::Prompts, PickerKind::Instructions];
const MAX_VIEW_BYTES: usize = 128 * 1024;

#[derive(Debug)]
pub struct Preview {
    pub(crate) title: String,
    pub(crate) text: String,
    pub(crate) offset: usize,
    pub(crate) page: usize,
    pub(crate) last: usize,
    pub(crate) confirmable: bool,
    finish: PreviewAction,
}

#[derive(Debug)]
enum PreviewAction {
    Back(Box<Modal>),
    Confirm(Mutation),
}

impl Preview {
    fn new(title: String, text: String, finish: PreviewAction) -> Self {
        Self { title, text, finish, offset: 0, page: 1, last: 0, confirmable: false }
    }

    pub(super) fn confirm_local(mutation: Mutation) -> Self {
        let text = format!(
            "Action: {}\nModel: {}\nServer: {}",
            mutation.operation().as_str(),
            exact_label(mutation.target()),
            exact_label(mutation.endpoint().root())
        );
        Self::new("Confirm local model operation".to_owned(), text, PreviewAction::Confirm(mutation))
    }

    pub(crate) fn is_confirmation(&self) -> bool {
        matches!(self.finish, PreviewAction::Confirm(_))
    }

    pub(super) fn scroll(&mut self, by: isize) {
        self.offset = self.offset.saturating_add_signed(by).min(self.last);
        self.confirmable = false;
    }
}

fn hidden_control(ch: char) -> bool {
    ch.is_control() || matches!(ch, '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
}

pub(super) fn clean(text: &str, multiline: bool) -> String {
    text.chars().filter(|&ch| !hidden_control(ch) || (multiline && matches!(ch, '\n' | '\t'))).collect()
}

/// In a confirmation never silently drop part of the ID the server will receive.
fn exact_label(value: &str) -> String {
    let mut shown = String::new();
    for ch in value.chars() {
        if hidden_control(ch) {
            shown.extend(ch.escape_unicode());
        } else if ch == '\\' {
            shown.push_str("\\\\");
        } else {
            shown.push(ch);
        }
    }
    shown
}

fn bounded(text: &str) -> String {
    let mut limit = text.len().min(MAX_VIEW_BYTES);
    while !text.is_char_boundary(limit) {
        limit -= 1;
    }
    let mut shown = clean(&text[..limit], true);
    if limit < text.len() {
        shown.push_str("\n\n[Preview truncated. Open the named file to see the rest.]");
    }
    shown
}

pub(crate) fn title(kind: PickerKind) -> &'static str {
    match kind {
        PickerKind::Tools => "Tools",
        PickerKind::Skills => "Skills",
        PickerKind::Prompts => "Prompt templates",
        PickerKind::Instructions => "Instruction files",
        _ => "Resources",
    }
}

/// What one tool costs the model on every request: its name, its description and its argument
/// schema, in the same estimate `/session` uses for the rest of the context. It is a number rather
/// than a feeling on purpose — a list of twenty tools is only trimmable when you can see which two
/// are expensive, and the description is where the weight usually is.
fn tool_cost(tool: &tau_agent::AgentTool) -> String {
    format!("~{} tok", tau_coding::context_window::estimate_tool_tokens(tool))
}

/// The same for a whole list, written the way a title reads.
fn cost_of(tools: &[tau_agent::AgentTool]) -> String {
    let total: u64 = tools.iter().map(tau_coding::context_window::estimate_tool_tokens).sum();
    if total < 1000 { format!("~{total} tok") } else { format!("~{:.1}k tok", total as f64 / 1000.0) }
}

fn filename(path: &Path) -> String {
    path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_else(|| path.display().to_string())
}

fn items(session: &CodingSession, kind: PickerKind) -> Vec<PickerItem> {
    let row = |label: &str, detail: &str, key: String| item(clean(label, false), clean(detail.lines().next().unwrap_or_default(), false), key);
    match kind {
        PickerKind::Tools => {
            let sources = session.tool_sources();
            session
                .tools()
                .into_iter()
                .map(|tool| {
                    let source = sources.get(&tool.name).map_or("built-in", String::as_str);
                    row(&tool.name, &format!("{} [{source}] {}", tool_cost(&tool), tool.description), tool.name.clone())
                })
                .collect()
        }
        PickerKind::Skills => session
            .skills()
            .into_iter()
            .map(|skill| row(&format!("/skill:{}", skill.name), skill.description.as_deref().unwrap_or_default(), skill.name))
            .collect(),
        PickerKind::Prompts => session
            .prompt_templates()
            .into_iter()
            .map(|template| row(&format!("/{}", template.name), template.description.as_deref().unwrap_or_default(), template.name))
            .collect(),
        PickerKind::Instructions => session
            .context_files()
            .into_iter()
            .enumerate()
            .map(|(index, file)| row(&filename(&file.path), &file.path.display().to_string(), index.to_string()))
            .collect(),
        _ => Vec::new(),
    }
}

fn content(session: &CodingSession, kind: PickerKind, key: &str) -> Option<(String, String)> {
    let file = |label: String, path: &Path, body: &str| (label, format!("{}\n\n{}", path.display(), bounded(body)));
    match kind {
        PickerKind::Tools => {
            let tool = session.tools().into_iter().find(|tool| tool.name == key)?;
            let source = session.tool_sources().get(&tool.name).cloned().unwrap_or_else(|| "built-in".to_owned());
            let mut text = format!(
                "{}
Sent to the model on every request, in its own words: {}

",
                tool_cost(&tool),
                source
            );
            text.push_str(&bounded(&tool.description));
            if let Ok(schema) = serde_json::to_string_pretty(&tool.parameters) {
                let _ = write!(text, "\n\nArguments\n{}", bounded(&schema));
            }
            Some((tool.name, text))
        }
        PickerKind::Skills => session.skills().into_iter().find(|skill| skill.name == key).map(|skill| file(skill.name, &skill.path, &skill.content)),
        PickerKind::Prompts => {
            session.prompt_templates().into_iter().find(|template| template.name == key).map(|template| file(template.name, &template.path, &template.content))
        }
        PickerKind::Instructions => session
            .context_files()
            .into_iter()
            .nth(key.parse::<usize>().ok()?)
            .map(|instruction| file(filename(&instruction.path), &instruction.path, &instruction.content)),
        _ => None,
    }
}

impl App {
    pub(super) fn open_resources(&mut self, kind: PickerKind) {
        let Some(session) = &self.session else { return };
        let items = items(session, kind);
        if items.is_empty() {
            return self.note(NoticeLevel::Info, format!("{}: none loaded.", title(kind)));
        }
        // The Tools title carries what all of them cost together, because the question a person
        // asks here is "should some of these not be installed", and that is unanswerable without
        // the total.
        let heading = match kind {
            PickerKind::Tools => format!("Tools ({} · {} total)", items.len(), cost_of(&session.tools())),
            _ => title(kind).to_owned(),
        };
        let hint = if matches!(kind, PickerKind::Skills | PickerKind::Prompts) { "Enter inserts · Right reads" } else { "Enter reads the selected item" };
        let picker = Picker::new(heading, items).with_hint(hint);
        self.show(Modal::Picker { picker, purpose: Purpose::Resources(kind) });
    }

    /// Return true when a resource browser takes the key. The previous list stays intact
    /// behind a preview, including its search and highlighted row.
    pub(super) fn resource_shortcut(&mut self, code: crossterm::event::KeyCode) -> bool {
        use crossterm::event::KeyCode;
        if let Some(Modal::Preview(view)) = &mut self.modal {
            let page = isize::try_from(view.page).unwrap_or(isize::MAX).max(1);
            match code {
                KeyCode::Esc | KeyCode::Left => {
                    if let Some(Modal::Preview(Preview { finish: PreviewAction::Back(back), .. })) = self.modal.take() {
                        self.show(*back);
                    }
                }
                KeyCode::Char('y') if view.is_confirmation() && view.confirmable => {
                    if let Some(Modal::Preview(Preview { finish: PreviewAction::Confirm(mutation), .. })) = self.modal.take() {
                        self.start_local(LocalCommand::Status, Some(mutation));
                    }
                }
                KeyCode::Up => view.scroll(-1),
                KeyCode::Down => view.scroll(1),
                KeyCode::PageUp => view.scroll(-page),
                KeyCode::PageDown => view.scroll(page),
                KeyCode::Home => view.scroll(isize::MIN),
                KeyCode::End => view.scroll(isize::MAX),
                _ => {}
            }
            return true;
        }
        let Some(Modal::Picker { picker, purpose: Purpose::Resources(kind) }) = &self.modal else { return false };
        if code != KeyCode::Right && code != KeyCode::Enter {
            return false;
        }
        let Some(key) = picker.selected().map(|item| item.value.clone()) else { return true };
        if code == KeyCode::Enter && matches!(kind, PickerKind::Skills | PickerKind::Prompts) {
            let prefix = if *kind == PickerKind::Skills { "/skill:" } else { "/" };
            self.editor.set_text(&format!("{prefix}{key} "));
            self.modal = None;
            self.refresh_completion();
            return true;
        }
        let Some((title, text)) = self.session.as_ref().and_then(|session| content(session, *kind, &key)) else { return true };
        if let Some(previous) = self.modal.take() {
            self.show(Modal::Preview(Preview::new(clean(&title, false), clean(&text, true), PreviewAction::Back(Box::new(previous)))));
        }
        true
    }

    pub(super) fn update_resource_counts(&mut self) {
        self.resource_counts = self
            .session
            .as_ref()
            .map_or([0; 4], |session| [session.tools().len(), session.skills().len(), session.prompt_templates().len(), session.context_files().len()]);
    }
}
