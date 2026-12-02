//! Apply local model discovery to a session's choices, without changing its active model.

use tau_ai::CancellationToken;

use super::{CodingSession, SessionError};
use crate::local::{self, LocalCommand, LocalError, LocalResult, Mutation};

fn invalid(error: LocalError) -> SessionError {
    SessionError::Invalid(error.to_string())
}

enum LocalWork {
    Inspect(LocalCommand),
    Apply(Mutation),
}

impl CodingSession {
    /// Read local status, refresh the list, search GGUF repositories, or pick a cached model.
    pub async fn run_local(&self, command: LocalCommand, signal: &CancellationToken) -> Result<String, SessionError> {
        if self.is_closed() {
            return Err(SessionError::Closed);
        }
        if let LocalCommand::Use(model) = command {
            let endpoint = local::Endpoint::from_config(self.config()).map_err(invalid)?;
            if let Some(snapshot) = local::Snapshot::cached(self.paths(), &endpoint) {
                snapshot.apply_to_catalog(&mut self.core().catalog).map_err(invalid)?;
            }
            if !self.core().catalog.provider(local::PROVIDER).is_some_and(|entry| entry.managed_local && entry.has_model(&model)) {
                return Err(SessionError::Invalid("That model is not in the usable local list. Use /local refresh first.".to_owned()));
            }
            return self.set_model(local::PROVIDER, &model).await.map(|model| format!("Model: {}", model.key()));
        }
        if command == LocalCommand::Refresh {
            self.check_local_provider()?;
        }
        self.local_result(signal, LocalWork::Inspect(command)).await
    }

    /// Carry out the exact operation the frontend confirmed. Does not select a model.
    pub async fn run_confirmed_local(&self, confirmed: Mutation, signal: &CancellationToken) -> Result<String, SessionError> {
        self.require_idle("changing the local server")?;
        self.check_local_provider()?;
        self.local_result(signal, LocalWork::Apply(confirmed)).await
    }

    fn check_local_provider(&self) -> Result<(), SessionError> {
        if self.core().catalog.provider(local::PROVIDER).is_some_and(|entry| !entry.managed_local) {
            return Err(SessionError::Invalid("A manually configured provider uses the name llama.cpp. Rename it before using local management.".to_owned()));
        }
        Ok(())
    }

    async fn local_result(&self, signal: &CancellationToken, work: LocalWork) -> Result<String, SessionError> {
        // Do not wait behind another operation: a confirmation applies to the server as
        // the user sees it now, before a competing local command changes anything.
        let _turn = self.shared.local_operation.try_lock().map_err(|_| SessionError::Busy("Another local model command is in progress.".to_owned()))?;
        let stop = signal.child_token();
        let _cancel_on_drop = stop.clone().drop_guard();
        let request = async {
            match work {
                LocalWork::Inspect(command) => local::inspect(self.paths(), self.config(), command, &stop).await,
                LocalWork::Apply(confirmed) => local::apply(self.paths(), self.config(), confirmed, &stop).await,
            }
        };
        let result: LocalResult = tokio::select! {
            biased;
            () = self.shared.close_requested.cancelled() => return Err(SessionError::Closed),
            result = request => result.map_err(invalid)?,
        };
        if self.is_closed() {
            return Err(SessionError::Closed);
        }
        if let Some(snapshot) = result.snapshot
            && !signal.is_cancelled()
        {
            let mut core = self.core();
            snapshot.apply_to_catalog(&mut core.catalog).map_err(invalid)?;
        }
        Ok(result.text)
    }
}
