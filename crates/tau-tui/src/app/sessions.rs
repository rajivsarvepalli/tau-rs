//! The resume picker keeps file paths, not just IDs: legacy sessions can share an ID.

use super::*;
use tau_coding::session_manager::{SessionInfo, SessionManager};

const HINT: &str = "Tab: project or all · F2: active or archived · Delete: archive or restore";

#[derive(Debug, Default)]
pub struct SessionBrowser {
    all: bool,
    archived: bool,
    generation: u64,
    rows: Vec<SessionInfo>,
}

impl SessionBrowser {
    fn title(&self) -> String {
        let scope = if self.all { "all projects" } else { "this project" };
        let list = if self.archived { "Archived sessions" } else { "Resume a session" };
        format!("{list} · {scope}")
    }

    pub(super) fn selected(&self, value: &str) -> Option<&SessionInfo> {
        self.rows.get(value.parse::<usize>().ok()?)
    }
}

impl App {
    pub(super) fn open_sessions(&mut self) {
        let browser = SessionBrowser::default();
        self.show(Modal::Picker { picker: Picker::new(browser.title(), Vec::new()), purpose: Purpose::Sessions(browser) });
        self.load_sessions(None);
    }

    fn session_list_location(&self) -> (SessionManager, std::path::PathBuf) {
        self.session.as_ref().map_or_else(
            || (SessionManager::new(self.options.paths.clone()), self.options.cwd.clone()),
            |session| (session.session_manager().clone(), session.cwd().to_path_buf()),
        )
    }

    fn load_sessions(&mut self, moving: Option<SessionInfo>) {
        let (manager, cwd) = self.session_list_location();
        let Some(Modal::Picker { picker, purpose: Purpose::Sessions(browser) }) = &mut self.modal else { return };
        self.session_list_generation = self.session_list_generation.wrapping_add(1);
        browser.generation = self.session_list_generation;
        let moved = moving.is_some();
        self.session_move_pending |= moved;
        browser.rows.clear();
        picker.title = browser.title();
        picker.replace_items(Vec::new());
        picker.hint = if self.session_move_pending { "Moving session…" } else { "Reading sessions…" }.to_owned();
        if self.session_move_pending && !moved {
            // A reopened picker reads only after the move. Its result will refresh this list.
            return;
        }
        let (generation, all, archived) = (browser.generation, browser.all, browser.archived);
        let failed = AppMessage::SessionList { generation, rows: Vec::new(), notice: Some(Err("Could not read sessions.".to_owned())), moved };
        self.spawn_or(failed, async move {
            let outcome = tokio::task::spawn_blocking(move || {
                let notice = moving.map(|info| {
                    let moved = if info.archived { manager.unarchive(&info) } else { manager.archive(&info) };
                    moved.map(|_| format!("{} {}.", if info.archived { "Restored" } else { "Archived" }, info.id))
                });
                let rows = match (all, archived) {
                    (false, false) => manager.list(&cwd),
                    (false, true) => manager.list_archived(&cwd),
                    (true, false) => manager.list_all(),
                    (true, true) => manager.list_all_archived(),
                };
                (rows, notice)
            })
            .await;
            let (rows, notice) = outcome.unwrap_or_else(|error| (Vec::new(), Some(Err(format!("Could not read sessions: {error}")))));
            AppMessage::SessionList { generation, rows, notice, moved }
        });
    }

    pub(super) fn sessions_loaded(&mut self, generation: u64, rows: Vec<SessionInfo>, notice: Option<Result<String, String>>, moved: bool) {
        if moved {
            self.session_move_pending = false;
        }
        if let Some(notice) = notice {
            match notice {
                Ok(text) => self.note(NoticeLevel::Info, text),
                Err(text) => self.note(NoticeLevel::Error, text),
            }
        }
        let current = self.session.as_ref().and_then(|session| Some((session.session_id(), session.session_file()?)));
        let Some(Modal::Picker { picker, purpose: Purpose::Sessions(browser) }) = &mut self.modal else { return };
        if browser.generation != generation {
            if moved {
                self.load_sessions(None);
            }
            return;
        }
        let items = rows
            .iter()
            .enumerate()
            .map(|(index, row)| {
                let project = if browser.all { row.cwd.as_deref().unwrap_or("unknown directory") } else { "" };
                let model = row.model.as_deref().unwrap_or("unknown model");
                let detail = format!("{project} · {model} · {} · {} msgs · {}", format_time(row.updated_at), row.message_count, row.id);
                let active = current.as_ref().is_some_and(|(id, path)| *id == row.id && row.refers_to_file(path));
                item(resources::clean(row.title(), false), resources::clean(detail.trim_start_matches(" · "), false), index.to_string()).marked(active)
            })
            .collect();
        browser.rows = rows;
        picker.replace_items(items);
        picker.hint = HINT.to_owned();
    }

    pub(super) fn sessions_shortcut(&mut self, key: KeyEvent) -> bool {
        let Some(Modal::Picker { picker, purpose: Purpose::Sessions(browser) }) = &mut self.modal else { return false };
        if self.session_move_pending && matches!(key.code, KeyCode::Tab | KeyCode::F(2) | KeyCode::Enter | KeyCode::Delete) {
            return true;
        }
        match key.code {
            KeyCode::Tab if key.modifiers.is_empty() => browser.all = !browser.all,
            KeyCode::F(2) if key.modifiers.is_empty() => browser.archived = !browser.archived,
            KeyCode::Delete | KeyCode::Enter if key.code == KeyCode::Delete || key.modifiers.contains(KeyModifiers::CONTROL) || browser.archived => {
                let selected = picker.selected().and_then(|item| browser.selected(&item.value)).cloned();
                if let Some(selected) = selected {
                    self.confirm_session_move(selected);
                }
                return true;
            }
            _ => return false,
        }
        self.load_sessions(None);
        true
    }

    fn can_move_session(&mut self, selected: &SessionInfo) -> bool {
        let reason = if self.opening || self.session_switch_pending || self.session_move_pending {
            "Wait for the current session change to finish."
        } else if self.session.as_ref().and_then(CodingSession::session_file).is_some_and(|path| selected.refers_to_file(&path)) {
            "Close this session before archiving it."
        } else if selected.python_format {
            "Use the Python version of Tau to move this session."
        } else {
            return true;
        };
        self.note(NoticeLevel::Warning, reason);
        false
    }

    fn confirm_session_move(&mut self, selected: SessionInfo) {
        if !self.can_move_session(&selected) {
            return;
        }
        let Some(previous) = self.modal.take() else { return };
        let title = format!("{} {}?", if selected.archived { "Restore" } else { "Archive" }, resources::clean(selected.title(), false));
        let actions = vec![item("Cancel", "", "no"), item("Confirm", resources::clean(&selected.id, false), "yes")];
        self.show(Modal::Picker {
            picker: Picker::new(title, actions).without_filter(),
            purpose: Purpose::ConfirmSessionMove { selected: Box::new(selected), previous: Box::new(previous) },
        });
    }

    pub(super) fn finish_session_move(&mut self, selected: SessionInfo, previous: Modal, confirmed: bool) {
        self.show(previous);
        if confirmed && self.can_move_session(&selected) {
            self.load_sessions(Some(selected));
        }
    }

    // Switching by typed command or by file and moving a file are mutually exclusive.
    pub(super) fn switch_session(&mut self, work: impl Future<Output = Result<CommandOutcome, String>> + Send + 'static) {
        if self.opening || self.session_switch_pending || self.session_move_pending {
            return self.note(NoticeLevel::Info, "Wait for the current session change to finish.");
        }
        self.session_switch_pending = true;
        let failed = AppMessage::SessionSwitched(Err("Tau failed while changing sessions.".to_owned()));
        self.spawn_or(failed, async { AppMessage::SessionSwitched(work.await) });
    }

    pub(super) fn resume_file(&mut self, info: &SessionInfo) {
        if info.archived {
            return;
        }
        if let Some(session) = self.session.clone() {
            if !session.session_file().is_some_and(|path| info.refers_to_file(&path)) {
                let target = SessionTarget::File(info.path.clone());
                self.switch_session(async move {
                    session.switch_to(target).await.map(|next| CommandOutcome::Frontend(FrontendAction::SwitchSession(next))).map_err(|error| error.to_string())
                });
            }
        } else if self.opening || self.session_move_pending {
            self.note(NoticeLevel::Info, "Wait for the current session change to finish.");
        } else {
            self.options.target = SessionTarget::File(info.path.clone());
            self.options.session_id = None;
            self.open_session();
        }
    }
}
