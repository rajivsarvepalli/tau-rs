//! Connecting a provider: saving an API key, or running its OAuth login.
//!
//! Frontends supply the user interaction through [`LoginUi`]; what gets saved, and where, is
//! decided here so the command line, the TUI and RPC clients all behave the same.

use tau_ai::CancellationToken;

use crate::catalog::ProviderEntry;
use crate::credentials::{Credential, CredentialStore};
use crate::oauth::{LoginUi, OAuthProvider};

/// A way to authorize a provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginMethod {
    /// A browser or device-code login with an account.
    OAuth,
    ApiKey,
}

impl LoginMethod {
    pub fn label(self) -> &'static str {
        match self {
            Self::OAuth => "Log in with an account",
            Self::ApiKey => "Enter an API key",
        }
    }

    /// The name used in events and RPC: `oauth` or `api_key`.
    pub fn wire_name(self) -> &'static str {
        match self {
            Self::OAuth => "oauth",
            Self::ApiKey => "api_key",
        }
    }
}

/// Names people type for one way of logging in to a provider: the provider, and the way.
const LOGIN_ALIASES: [(&str, &str, LoginMethod); 6] = [
    ("codex", "openai-codex", LoginMethod::OAuth),
    ("chatgpt", "openai-codex", LoginMethod::OAuth),
    ("claude", "anthropic", LoginMethod::OAuth),
    ("copilot", "github-copilot", LoginMethod::OAuth),
    ("anthropic-subscription", "anthropic", LoginMethod::OAuth),
    ("anthropic-api", "anthropic", LoginMethod::ApiKey),
];

/// The provider a name given to a login command means, and the way of logging in the name
/// asks for: `claude` is Anthropic with an account, `anthropic-api` is Anthropic with an API
/// key, `anthropic` leaves the choice open.
pub fn resolve_login_name(name: &str) -> (String, Option<LoginMethod>) {
    let wanted = name.trim().to_lowercase();
    match LOGIN_ALIASES.iter().find(|(alias, ..)| *alias == wanted) {
        Some((_, provider, method)) => ((*provider).to_owned(), Some(*method)),
        None => (wanted, None),
    }
}

/// The names [`resolve_login_name`] understands besides the providers' own.
pub fn login_aliases() -> Vec<&'static str> {
    LOGIN_ALIASES.iter().map(|(alias, ..)| *alias).collect()
}

/// The ways Tau can save credentials for a provider, the preferred one first.
pub fn login_methods(entry: &ProviderEntry) -> Vec<LoginMethod> {
    let has = |method: &str| entry.auth_methods.iter().any(|candidate| candidate == method);
    let mut methods = Vec::new();
    if has("oauth") && OAuthProvider::for_provider(&entry.name).is_some() {
        methods.push(LoginMethod::OAuth);
    }
    if has("api_key") {
        methods.push(LoginMethod::ApiKey);
    }
    methods
}

/// Save an API key for a provider. The key is stored in `credentials.json`, readable by the
/// user only.
pub fn save_api_key(credentials: &CredentialStore, entry: &ProviderEntry, key: &str) -> Result<(), String> {
    let key = key.trim();
    if key.is_empty() {
        return Err("The API key is empty.".to_owned());
    }
    credentials.set(entry.credential_key(), Credential::ApiKey { key: key.to_owned() }).map_err(|error| error.to_string())
}

/// Run the OAuth login of a provider and save the tokens.
pub async fn login_with_oauth(credentials: &CredentialStore, entry: &ProviderEntry, ui: &dyn LoginUi, signal: &CancellationToken) -> Result<(), String> {
    let flow = OAuthProvider::for_provider(&entry.name).ok_or_else(|| format!("{} has no account login.", entry.display_name))?;
    let credential = flow.login(ui, signal).await.map_err(|error| error.0)?;
    credentials.set(entry.credential_key(), Credential::OAuth(credential)).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Catalog;

    #[test]
    fn methods_follow_the_catalog_and_keys_are_saved_under_the_credential_name() {
        let catalog = Catalog::builtin().unwrap();
        let anthropic = catalog.provider("anthropic").unwrap();
        assert_eq!(login_methods(anthropic), [LoginMethod::OAuth, LoginMethod::ApiKey]);
        assert_eq!(login_methods(catalog.provider("openai-codex").unwrap()), [LoginMethod::OAuth]);
        assert_eq!(login_methods(catalog.provider("openai").unwrap()), [LoginMethod::ApiKey]);
        assert_eq!(resolve_login_name(" Claude "), ("anthropic".to_owned(), Some(LoginMethod::OAuth)));
        assert_eq!(resolve_login_name("anthropic"), ("anthropic".to_owned(), None));
        assert_eq!(resolve_login_name("anthropic-subscription"), ("anthropic".to_owned(), Some(LoginMethod::OAuth)));
        assert_eq!(resolve_login_name("anthropic-api"), ("anthropic".to_owned(), Some(LoginMethod::ApiKey)));
        for alias in login_aliases() {
            assert!(catalog.provider(&resolve_login_name(alias).0).is_some(), "{alias}");
        }

        let directory = tempfile::tempdir().unwrap();
        let credentials = CredentialStore::new(directory.path().join("credentials.json"));
        assert!(save_api_key(&credentials, anthropic, "  ").is_err());
        save_api_key(&credentials, anthropic, " sk-test \n").unwrap();
        assert_eq!(credentials.api_key(anthropic.credential_key()).as_deref(), Some("sk-test"));

        // A provider from config.toml that names no credential: a saved key is found again.
        let (config, _) =
            crate::config::Config::parse("[[providers]]\nname = \"gateway\"\nkind = \"anthropic\"\nbase_url = \"http://x\"\nmodels = [\"m\"]\n", "test")
                .unwrap();
        let catalog = catalog.with_user_tables(config.providers).unwrap();
        let gateway = catalog.provider("gateway").unwrap();
        assert_eq!(crate::provider_runtime::auth_status(gateway, &credentials), crate::provider_runtime::AuthStatus::NotRequired);
        save_api_key(&credentials, gateway, "gw-key").unwrap();
        assert_eq!(crate::provider_runtime::auth_status(gateway, &credentials), crate::provider_runtime::AuthStatus::SavedKey);
    }
}
