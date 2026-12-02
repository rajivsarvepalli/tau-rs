//! `credentials.json`: saved API keys and OAuth tokens.
//!
//! The file is readable by its owner only and replaced atomically. It is not encrypted; it
//! protects against other users of the machine, not against the user's own processes.
//!
//! The format is the Python version's, field for field, so that a login made with either
//! version works in both: one JSON object, from a credential's name to the credential.
//!
//! ```json
//! {
//!   "anthropic": {"type": "api_key", "key": "sk-..."},
//!   "openai-codex": {"type": "oauth", "access": "...", "refresh": "...", "expires": 1790000000000, "account_id": "..."}
//! }
//! ```
//!
//! An entry this version does not understand is left exactly as it is.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tau_ai::{JsonObject, now_ms};

use crate::fsutil::{FileLock, write_private_atomic};

/// Tokens are refreshed this long before they expire.
const EXPIRY_MARGIN_MS: i64 = 60_000;

/// OAuth tokens for one provider.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct OAuthCredential {
    pub access: String,
    pub refresh: String,
    /// Unix milliseconds at which `access` stops working.
    pub expires: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    /// Provider-specific values that are not secret, such as a GitHub Enterprise domain.
    #[serde(default, skip_serializing_if = "JsonObject::is_empty")]
    pub metadata: JsonObject,
}

impl OAuthCredential {
    pub fn is_expired(&self) -> bool {
        now_ms() + EXPIRY_MARGIN_MS >= self.expires
    }
}

impl fmt::Debug for OAuthCredential {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OAuthCredential")
            .field("access", &"<redacted>")
            .field("refresh", &"<redacted>")
            .field("expires", &self.expires)
            .field("account_id", &self.account_id)
            .finish_non_exhaustive()
    }
}

/// One saved credential.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Credential {
    ApiKey {
        key: String,
    },
    #[serde(rename = "oauth")]
    OAuth(OAuthCredential),
}

impl Credential {
    /// A stored value as a credential. The Python version also writes an API key as a bare
    /// string. Anything else that does not fit is not a credential this version can use.
    fn from_stored(value: &Value) -> Option<Self> {
        match value {
            Value::String(key) => Some(Self::ApiKey { key: key.clone() }),
            other => serde_json::from_value(other.clone()).ok(),
        }
    }
}

impl fmt::Debug for Credential {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ApiKey { .. } => formatter.write_str("ApiKey(<redacted>)"),
            Self::OAuth(credential) => credential.fmt(formatter),
        }
    }
}

/// The file as it is stored: names to values, whatever the values are.
type Stored = BTreeMap<String, Value>;

#[derive(Debug, thiserror::Error)]
pub enum CredentialError {
    #[error("could not read or write {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("{path} is not a valid credentials file: {message}")]
    Invalid { path: String, message: String },
    #[error("The credential was not saved: {0}.")]
    Refused(&'static str),
}

/// The credentials file of one Tau home.
#[derive(Debug, Clone)]
pub struct CredentialStore {
    path: PathBuf,
}

impl CredentialStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn io_error(&self, source: std::io::Error) -> CredentialError {
        CredentialError::Io { path: self.path.display().to_string(), source }
    }

    fn invalid(&self, message: impl fmt::Display) -> CredentialError {
        CredentialError::Invalid { path: self.path.display().to_string(), message: message.to_string() }
    }

    fn read(&self) -> Result<Stored, CredentialError> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Stored::new()),
            Err(error) => return Err(self.io_error(error)),
        };
        serde_json::from_str(&text).map_err(|error| self.invalid(error))
    }

    /// Change the file. A file that cannot be read is never replaced: the change fails
    /// instead, so that nothing saved is lost.
    fn update<T>(&self, change: impl FnOnce(&mut Stored) -> T) -> Result<T, CredentialError> {
        let _lock = FileLock::acquire(&self.path).map_err(|error| self.io_error(error))?;
        let mut stored = self.read()?;
        let result = change(&mut stored);
        let mut text = serde_json::to_string_pretty(&stored).map_err(|error| self.invalid(error))?;
        text.push('\n');
        write_private_atomic(&self.path, text.as_bytes()).map_err(|error| self.io_error(error))?;
        Ok(result)
    }

    /// The credential saved under `name`. Unreadable files read as "nothing saved".
    pub fn get(&self, name: &str) -> Option<Credential> {
        Credential::from_stored(self.read().ok()?.get(name)?)
    }

    pub fn api_key(&self, name: &str) -> Option<String> {
        match self.get(name)? {
            Credential::ApiKey { key } => Some(key).filter(|key| !key.is_empty()),
            Credential::OAuth(_) => None,
        }
    }

    pub fn oauth(&self, name: &str) -> Option<OAuthCredential> {
        match self.get(name)? {
            Credential::OAuth(credential) => Some(credential),
            Credential::ApiKey { .. } => None,
        }
    }

    /// Save a credential. One that the Python version would not accept is refused: that
    /// version stops reading the whole file when a single entry in it is not to its liking,
    /// and with it every other login.
    pub fn set(&self, name: &str, credential: Credential) -> Result<(), CredentialError> {
        // What Python's `strip()` leaves nothing of: white space, and the four separator
        // characters U+001C to U+001F, which Rust's `trim()` keeps.
        let blank = |text: &str| text.chars().all(|ch| ch.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&ch));
        let problem = match &credential {
            _ if blank(name) => Some("it has no name"),
            Credential::ApiKey { key } if blank(key) => Some("the key is empty"),
            Credential::OAuth(login) if blank(&login.access) => Some("the login has no access token"),
            Credential::OAuth(login) if blank(&login.refresh) => Some("the login has no refresh token"),
            Credential::OAuth(login) if login.expires <= 0 => Some("the login does not say when it expires"),
            Credential::OAuth(login) if login.account_id.as_deref().is_some_and(blank) => Some("the account id is empty"),
            Credential::OAuth(login) if login.metadata.keys().any(|key| blank(key)) => Some("a detail of the login has no name"),
            _ => None,
        };
        if let Some(problem) = problem {
            return Err(CredentialError::Refused(problem));
        }
        let value = serde_json::to_value(&credential).map_err(|error| self.invalid(error))?;
        self.update(|stored| {
            stored.insert(name.to_owned(), value);
        })
    }

    /// Remove a credential. Returns whether one was saved.
    pub fn remove(&self, name: &str) -> Result<bool, CredentialError> {
        self.update(|stored| stored.remove(name).is_some())
    }

    /// The names credentials are saved under.
    pub fn names(&self) -> Vec<String> {
        self.read().map(|stored| stored.into_keys().collect()).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_credential_the_python_version_would_refuse_is_not_saved() {
        let directory = tempfile::tempdir().unwrap();
        let store = CredentialStore::new(directory.path().join("credentials.json"));
        store.set("openai", Credential::ApiKey { key: "sk-kept".into() }).unwrap();
        let before = std::fs::read_to_string(store.path()).unwrap();
        let login = |access: &str, refresh: &str, expires: i64| OAuthCredential {
            access: access.into(),
            refresh: refresh.into(),
            expires,
            account_id: None,
            metadata: JsonObject::new(),
        };
        let refused = [
            ("codex", Credential::OAuth(login("a", "r", 0)), "the login does not say when it expires"),
            ("codex", Credential::OAuth(login(" ", "r", 5)), "the login has no access token"),
            ("codex", Credential::OAuth(login("a", "", 5)), "the login has no refresh token"),
            ("codex", Credential::OAuth(OAuthCredential { account_id: Some("  ".into()), ..login("a", "r", 5) }), "the account id is empty"),
            ("anthropic", Credential::ApiKey { key: "  ".into() }, "the key is empty"),
            // Python's strip() leaves nothing of these four characters either.
            ("anthropic", Credential::ApiKey { key: "\u{1c}\u{1d} \u{1e}\u{1f}".into() }, "the key is empty"),
            ("codex", Credential::OAuth(login("a", "\u{1f}", 5)), "the login has no refresh token"),
            (" ", Credential::ApiKey { key: "sk".into() }, "it has no name"),
        ];
        for (name, credential, why) in refused {
            let error = store.set(name, credential).unwrap_err();
            assert_eq!(error.to_string(), format!("The credential was not saved: {why}."));
        }
        assert_eq!(std::fs::read_to_string(store.path()).unwrap(), before, "the file is as it was");
        store.set("codex", Credential::OAuth(login("a", "r", 5))).unwrap();
    }

    #[test]
    fn credentials_are_saved_privately_and_never_printed() {
        let directory = tempfile::tempdir().unwrap();
        let store = CredentialStore::new(directory.path().join("credentials.json"));
        assert!(store.get("openai").is_none());
        store.set("openai", Credential::ApiKey { key: "sk-secret".into() }).unwrap();
        let oauth = OAuthCredential {
            access: "access-token".into(),
            refresh: "refresh-token".into(),
            expires: now_ms() + 3_600_000,
            account_id: Some("acct".into()),
            metadata: serde_json::json!({"enterprise_domain": "ghe.example"}).as_object().cloned().unwrap(),
        };
        store.set("github-copilot", Credential::OAuth(oauth.clone())).unwrap();

        assert_eq!(store.api_key("openai").as_deref(), Some("sk-secret"));
        assert_eq!(store.oauth("github-copilot"), Some(oauth.clone()));
        assert!(store.api_key("github-copilot").is_none());
        assert_eq!(store.names(), ["github-copilot", "openai"]);
        assert!(!oauth.is_expired());
        let debug = format!("{:?} {:?}", store.get("openai").unwrap(), oauth);
        assert!(!debug.contains("sk-secret") && !debug.contains("access-token") && !debug.contains("refresh-token"), "{debug}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(store.path()).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let text = std::fs::read_to_string(store.path()).unwrap();
        assert!(text.contains("\"type\": \"api_key\"") && text.contains("\"type\": \"oauth\"") && text.contains("\"enterprise_domain\""));

        assert!(store.remove("openai").unwrap());
        assert!(!store.remove("openai").unwrap());
        assert_eq!(store.names(), ["github-copilot"]);
    }

    #[test]
    fn expiry_has_a_safety_margin() {
        let soon = OAuthCredential { access: "a".into(), refresh: "r".into(), expires: now_ms() + 5_000, account_id: None, metadata: JsonObject::new() };
        assert!(soon.is_expired());
    }

    /// The file below is what the Python version writes: a bare string for one API key, an
    /// object for another, and an OAuth login with its metadata.
    #[test]
    fn a_file_of_the_python_version_is_read_and_changed_without_losing_anything() {
        let python = r#"{
  "anthropic": "placeholder-one",
  "github-copilot": {
    "access": "gh-access",
    "expires": 1790000000000,
    "metadata": {"enterprise_domain": "ghe.example"},
    "refresh": "gh-refresh",
    "type": "oauth"
  },
  "openai": {"key": "placeholder-two", "type": "api_key"},
  "openai-codex": {"access": "a", "account_id": "acct_1", "expires": 1790000000000, "refresh": "r", "type": "oauth"},
  "something-newer": {"type": "passkey", "handle": "h"}
}
"#;
        let directory = tempfile::tempdir().unwrap();
        let store = CredentialStore::new(directory.path().join("credentials.json"));
        std::fs::write(store.path(), python).unwrap();

        assert_eq!(store.api_key("anthropic").as_deref(), Some("placeholder-one"));
        assert_eq!(store.api_key("openai").as_deref(), Some("placeholder-two"));
        let copilot = store.oauth("github-copilot").unwrap();
        assert_eq!((copilot.access.as_str(), copilot.metadata["enterprise_domain"].as_str()), ("gh-access", Some("ghe.example")));
        assert_eq!(store.oauth("openai-codex").unwrap().account_id.as_deref(), Some("acct_1"));
        assert!(store.get("something-newer").is_none(), "a kind of credential this version does not know is not used");

        // Saving one credential leaves every other entry as it was, the unknown one included.
        store.set("mistral", Credential::ApiKey { key: "placeholder-three".into() }).unwrap();
        let before: Stored = serde_json::from_str(python).unwrap();
        let mut after: Stored = serde_json::from_str(&std::fs::read_to_string(store.path()).unwrap()).unwrap();
        assert_eq!(after.remove("mistral"), Some(serde_json::json!({"type": "api_key", "key": "placeholder-three"})));
        assert_eq!(after, before);

        // A file that is not what it should be is never replaced.
        std::fs::write(store.path(), "[1, 2]").unwrap();
        assert!(store.get("openai").is_none());
        assert!(store.set("openai", Credential::ApiKey { key: "k".into() }).is_err());
        assert_eq!(std::fs::read_to_string(store.path()).unwrap(), "[1, 2]");
    }
}
