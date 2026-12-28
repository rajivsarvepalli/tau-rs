//! Local models in the terminal: present choices and confirm an exact router operation.

use super::*;
use tau_coding::local::{self, LocalModel, ModelStatus};

impl App {
    pub(super) fn open_local(&mut self) {
        let (paths, config) = self.local_settings();
        let endpoint = match Endpoint::from_config(config) {
            Ok(endpoint) => endpoint,
            Err(error) => return self.note(NoticeLevel::Error, error.to_string()),
        };
        let mut items = vec![item("Status", "Read the cached list without contacting the server", "status")];
        let online = !config.model_discovery_offline();
        if online {
            items.extend([item("Refresh", "Ask the server what it has", "refresh"), item("Search Hugging Face", "Find public GGUF repositories", "search")]);
        }
        let snapshot = Snapshot::cached(paths, &endpoint);
        if online && snapshot.as_ref().is_some_and(|snapshot| snapshot.managed) {
            items.push(item("Download a GGUF model…", "Download on the server", "download"));
        }
        if let Some(snapshot) = &snapshot {
            items.extend(snapshot.models.iter().enumerate().map(|(index, row)| {
                let name = row.name.as_deref().filter(|name| *name != row.id).map_or_else(String::new, |name| format!("{name} · "));
                let transfer = row.transfer.map_or_else(String::new, |transfer| format!(" · {}", local::format_transfer(transfer)));
                item(&row.id, format!("{name}{}{transfer}", row.status.as_str()), index.to_string())
            }));
        }
        let title = format!("Local models · {}", endpoint.root());
        let hint = if snapshot.is_none() { "No cached models" } else { "Last known server status" };
        self.show(Modal::Picker { picker: Picker::new(title, items).with_hint(hint), purpose: Purpose::Local { endpoint, snapshot } });
    }

    pub(super) fn choose_local(&mut self, endpoint: Endpoint, snapshot: Option<Snapshot>, value: &str) {
        match value {
            "status" => self.begin_local(LocalCommand::Status),
            "refresh" => self.begin_local(LocalCommand::Refresh),
            "search" | "download" => {
                let title = if value == "search" { "Hugging Face GGUF search" } else { "Hugging Face owner/repository[:quantization]" };
                self.show(Modal::Input { title: title.to_owned(), value: String::new(), masked: false, purpose: InputPurpose::LocalQuery(value == "search") });
            }
            _ => {
                let Some((snapshot, index)) = snapshot.zip(value.parse::<usize>().ok()) else { return };
                let Some(row) = snapshot.models.get(index).cloned() else { return };
                self.open_local_model(endpoint, snapshot.managed, row);
            }
        }
    }

    fn open_local_model(&mut self, endpoint: Endpoint, managed: bool, row: LocalModel) {
        let (_, config) = self.local_settings();
        let mut entries = Vec::new();
        if row.status.selectable() {
            entries.push(item("Use this model", "", "use"));
        }
        if managed && !config.model_discovery_offline() {
            match row.status {
                ModelStatus::Loaded | ModelStatus::Sleeping => entries.push(item("Unload", "Release server memory", "unload")),
                ModelStatus::Unloaded | ModelStatus::Failed => entries.push(item("Load", "May use substantial server memory", "load")),
                ModelStatus::Downloading => entries.push(item("Cancel download", "Ask the server to stop it", "cancel-download")),
                _ => {}
            }
        }
        if entries.is_empty() {
            return self.note(NoticeLevel::Info, format!("{} is {}. Refresh to see a new status.", row.id, row.status.as_str()));
        }
        self.show(Modal::Picker { picker: Picker::new(&row.id, entries), purpose: Purpose::LocalModel { endpoint, model: row.id } });
    }

    pub(super) fn choose_local_model(&mut self, endpoint: Endpoint, model: String, action: &str) {
        let (_, config) = self.local_settings();
        if Endpoint::from_config(config).ok().as_ref() != Some(&endpoint) {
            return self.note(NoticeLevel::Warning, "The local endpoint changed. Reopen /local before choosing a model.");
        }
        let op = match action {
            "use" => return self.begin_local(LocalCommand::Use(model)),
            "load" => Operation::Load,
            "unload" => Operation::Unload,
            "cancel-download" => Operation::CancelDownload,
            _ => return,
        };
        self.begin_local(LocalCommand::Mutate(op, model));
    }

    fn local_settings(&self) -> (&tau_coding::paths::TauPaths, &tau_coding::config::Config) {
        self.session.as_ref().map_or((&self.options.paths, &self.options.config), |session| (session.paths(), session.config()))
    }

    pub(super) fn begin_local(&mut self, command: LocalCommand) {
        if self.local_work.is_some() {
            return self.note(NoticeLevel::Info, "A local command is already in progress. Esc stops waiting.");
        }
        if self.opening && (command.needs_network() || matches!(&command, LocalCommand::Use(_))) {
            return self.note(NoticeLevel::Info, "Wait for the session to open before using local models.");
        }
        let (_, config) = self.local_settings();
        if command.needs_network() && config.model_discovery_offline() {
            return self.note(NoticeLevel::Warning, "Local model discovery and management are disabled in offline mode.");
        }
        if let LocalCommand::Use(model) = &command
            && self.session.is_none()
        {
            self.options.provider = Some(local::PROVIDER.to_owned());
            self.options.model = Some(model.clone());
            self.options.thinking = None;
            return self.open_session();
        }
        match command.mutation(config) {
            Ok(Some(mutation)) => {
                self.show(Modal::Preview(resources::Preview::confirm_local(mutation)));
            }
            Ok(None) => self.start_local(command, None),
            Err(error) => self.note(NoticeLevel::Error, error.to_string()),
        }
    }

    pub(super) fn start_local(&mut self, command: LocalCommand, confirmed: Option<Mutation>) {
        if self.local_work.is_some() {
            return self.note(NoticeLevel::Info, "A local command is already in progress. Esc stops waiting.");
        }
        if self.opening && (confirmed.is_some() || command.needs_network()) {
            return self.note(NoticeLevel::Info, "Wait for the session to open before using local models.");
        }
        let (paths, config) = self.local_settings();
        if (confirmed.is_some() || command == LocalCommand::Refresh) && config.providers.iter().any(|table| table.name.trim() == local::PROVIDER) {
            return self.note(NoticeLevel::Error, "A manually configured provider uses the name llama.cpp. Rename it before using local management.");
        }
        let (paths, config) = (paths.clone(), config.clone());
        let session = self.session.clone();
        let signal = CancellationToken::new();
        self.local_work_generation = self.local_work_generation.wrapping_add(1);
        let generation = self.local_work_generation;
        self.local_work = Some(PendingWork { generation, signal: signal.clone() });
        if confirmed.is_some() || command.needs_network() {
            self.note(NoticeLevel::Info, "Waiting for local model information. Esc stops waiting.");
        }
        self.spawn_or(AppMessage::LocalFinished(generation, Err("The local model command failed inside Tau.".to_owned())), async move {
            let result = match (session, confirmed) {
                (Some(session), Some(mutation)) => session.run_confirmed_local(mutation, &signal).await.map_err(|error| error.to_string()),
                (Some(session), None) => session.run_local(command, &signal).await.map_err(|error| error.to_string()),
                (None, Some(mutation)) => local::apply(&paths, &config, mutation, &signal).await.map(|result| result.text).map_err(|error| error.to_string()),
                (None, None) => local::inspect(&paths, &config, command, &signal).await.map(|result| result.text).map_err(|error| error.to_string()),
            };
            AppMessage::LocalFinished(generation, result)
        });
    }
}
