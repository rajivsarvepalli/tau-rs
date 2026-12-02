//! Helpers for testing extensions and frontends without a model or a network.
//!
//! Enable the `testing` feature to use them:
//!
//! ```toml
//! [dev-dependencies]
//! tau-coding = { version = "0.5", features = ["testing"] }
//! ```
//!
//! A scripted session is a real `CodingSession` in a temporary directory whose model is a
//! list of answers you write. Everything else is the real thing: tools run, the session file
//! is written, events are emitted.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tau_ai::providers::fake::{FakeProvider, FakeTurn};

/// The scripted model and its answers, re-exported so tests need only this crate.
pub use tau_ai::providers::fake;

use crate::catalog::Catalog;
use crate::config::Config;
use crate::events::SessionEvent;
use crate::extensions::Extension;
use crate::paths::TauPaths;
use crate::session::{CodingSession, PromptOptions, SessionError, SessionOptions};

const SCRIPTED_PROVIDER: &str = "[[providers]]\nname = \"scripted\"\ndisplay_name = \"Scripted answers\"\nkind = \"openai-compatible\"\n\
                                 base_url = \"http://127.0.0.1:1\"\nmodels = [\"scripted-model\"]\ndefault_model = \"scripted-model\"\n";

/// Options for a session under `root` whose model is `provider`. The Tau home is
/// `root/home/.tau` and the working directory `root/project`; nothing outside `root` is read
/// or written. Session naming and model discovery are off, so the script is not disturbed.
pub fn scripted_options(root: &Path, provider: &FakeProvider) -> Result<SessionOptions, SessionError> {
    // Resolved, then in the plain spelling, because that is what a session keeps: a test that
    // compares what a session says about its own directory against the canonicalized path is
    // comparing it against one platform's habit. The two are the same path on Unix, which is why
    // this only shows up on Windows.
    let root = crate::fsutil::plain_path(&root.canonicalize().map_err(|error| SessionError::Setup(error.to_string()))?);
    let cwd = root.join("project");
    std::fs::create_dir_all(&cwd).map_err(|error| SessionError::Setup(error.to_string()))?;
    let (parsed, _) = Config::parse(SCRIPTED_PROVIDER, "testing").map_err(|error| SessionError::Setup(error.0))?;
    let catalog = Catalog::builtin().and_then(|catalog| catalog.with_user_tables(parsed.providers)).map_err(|error| SessionError::Setup(error.0))?;
    let config = Config { session_naming: Some(false), offline: Some(true), ..Config::default() };
    let mut options = SessionOptions::new(TauPaths::new(root.join("home/.tau"), root.join("home/.agents")), cwd, config, catalog);
    options.provider = Some("scripted".to_owned());
    options.provider_override = Some(Arc::new(provider.clone()));
    Ok(options)
}

/// A session with a scripted model, in a directory that is removed when this is dropped.
#[derive(Debug)]
pub struct ScriptedSession {
    pub session: CodingSession,
    /// The scripted model: `requests()` shows what the session sent it.
    pub provider: FakeProvider,
    /// The session's working directory.
    pub cwd: PathBuf,
    _root: tempfile::TempDir,
}

impl ScriptedSession {
    /// Open a session that answers with `turns`, in order, and has these extensions.
    pub async fn open(turns: Vec<FakeTurn>, extensions: Vec<Arc<dyn Extension>>) -> Result<Self, SessionError> {
        Self::open_with(turns, |options| options.extensions = extensions).await
    }

    /// Like [`open`](Self::open), with a chance to change the options first.
    pub async fn open_with(turns: Vec<FakeTurn>, change: impl FnOnce(&mut SessionOptions)) -> Result<Self, SessionError> {
        let root = tempfile::tempdir().map_err(|error| SessionError::Setup(error.to_string()))?;
        let provider = FakeProvider::new(turns);
        let mut options = scripted_options(root.path(), &provider)?;
        change(&mut options);
        let cwd = options.cwd.clone();
        let session = CodingSession::open(options).await?;
        Ok(Self { session, provider, cwd, _root: root })
    }

    /// Send a prompt and return every event up to `agent_settled`.
    pub async fn ask(&self, text: &str) -> Result<Vec<SessionEvent>, SessionError> {
        let mut events = self.session.subscribe();
        self.session.prompt(text, PromptOptions::default()).await?;
        Ok(events.until_settled().await)
    }

    /// The text of every tool result in the conversation, with whether it is an error.
    pub fn tool_results(&self) -> Vec<(String, bool)> {
        self.session.messages().iter().filter_map(|message| message.as_tool_result()).map(|result| (result.text(), result.is_error)).collect()
    }
}
