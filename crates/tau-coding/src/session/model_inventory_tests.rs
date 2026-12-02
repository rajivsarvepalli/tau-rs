use super::*;
use crate::config::Config;
use crate::credentials::{Credential, CredentialStore, OAuthCredential};
use crate::paths::TauPaths;
use crate::session::{SessionOptions, SessionTarget};
use tau_ai::providers::codex::parse_model_catalog;

fn login(store: &CredentialStore, account: &str, expires: i64) {
    store
        .set(
            CODEX,
            Credential::OAuth(OAuthCredential {
                access: "test-access".into(),
                refresh: "test-refresh".into(),
                expires,
                account_id: Some(account.to_owned()),
                metadata: tau_ai::JsonObject::new(),
            }),
        )
        .unwrap();
}

#[tokio::test]
async fn an_account_list_changes_choices_without_changing_the_model_or_persisting_the_list() {
    let root = tempfile::tempdir().unwrap();
    let paths = TauPaths::new(root.path().join("tau"), root.path().join("agents"));
    let store = CredentialStore::new(paths.credentials_file());
    login(&store, "account-one", i64::MAX);
    let config = Config { session_naming: Some(false), ..Config::default() };
    let mut options = SessionOptions::new(paths.clone(), root.path(), config, Catalog::builtin().unwrap());
    options.provider = Some(CODEX.to_owned());
    options.target = SessionTarget::Ephemeral;
    let mut reopen = options.clone();
    reopen.provider = None;
    let session = CodingSession::open(options).await.unwrap();
    let active = session.model();
    let rows = parse_model_catalog(&serde_json::json!({"models": [
        {"slug": "account-preview", "display_name": "Account preview", "visibility": "list", "context_window": 90000,
         "effective_context_window_percent": 80, "input_modalities": ["text"], "supported_reasoning_levels": [{"effort": "none"}, {"effort": "high"}]},
        {"slug": "gpt-5.6", "visibility": "list"}
    ]}));
    let snapshot = |account: &str| AccountModels { account_id: account.to_owned(), rows: rows.clone() };
    session.install_account_models(&mut session.core(), Some(snapshot("other-account")));
    assert!(!session.model_choices().iter().any(|choice| choice.model == "account-preview"));
    session.install_account_models(&mut session.core(), Some(snapshot("account-one")));
    assert_eq!(session.model(), active);
    let choices = session.model_choices();
    assert!(choices.iter().any(|choice| choice.current && choice.unlisted && choice.model == active.model));
    assert!(choices.iter().any(|choice| choice.model == "account-preview" && choice.name == "Account preview" && choice.usable));
    assert!(!choices.iter().any(|choice| choice.provider == CODEX && choice.model == "gpt-5.6"));
    assert!(!paths.models_cache_file().exists());
    assert!(!paths.state_file().exists());
    assert!(!paths.home.join("codex-models-store.json").exists());
    assert!(!std::fs::read_to_string(paths.credentials_file()).unwrap().contains("account-preview"));

    assert_eq!(session.set_model_spec(&active.key()).await.unwrap(), active);
    let picked = session.set_model_spec("account-preview").await.unwrap();
    assert_eq!(picked.model, "account-preview");
    assert_eq!(session.context_window(), (72_000, "provider"));
    assert_eq!(session.available_thinking_levels(), [ThinkingLevel::Off, ThinkingLevel::High]);
    assert!(session.catalog().provider(CODEX).unwrap().metadata(&picked.model).is_none(), "the listing is not part of the durable catalog");
    let reopened = CodingSession::open(reopen).await.unwrap();
    assert_eq!(reopened.model(), picked);
    assert_eq!(reopened.context_window().1, "default");
    assert!(reopened.model_choices().iter().any(|choice| choice.current && choice.unlisted));
    login(&store, "account-two", i64::MAX);
    let choices = session.model_choices();
    assert!(!choices.iter().any(|choice| choice.model == "account-preview" && !choice.unlisted));
    assert_ne!(session.context_window(), (72_000, "provider"));
    assert_eq!(session.model(), picked);
}

#[tokio::test]
async fn optional_account_inventory_does_not_renew_a_login() {
    let root = tempfile::tempdir().unwrap();
    let store = CredentialStore::new(root.path().join("credentials.json"));
    login(&store, "account-one", 1);
    let before = std::fs::read(store.path()).unwrap();
    let catalog = Catalog::builtin().unwrap();
    let result = discover_codex_inventory(catalog.provider(CODEX).unwrap(), &store).await.unwrap_err();
    assert!(result.0.contains("will renew on your next"));
    assert_eq!(std::fs::read(store.path()).unwrap(), before);
}

#[tokio::test]
async fn offline_refuses_refresh_even_when_a_public_cache_and_a_codex_login_are_enabled() {
    let root = tempfile::tempdir().unwrap();
    let paths = TauPaths::new(root.path().join("tau"), root.path().join("agents"));
    login(&CredentialStore::new(paths.credentials_file()), "account-one", i64::MAX);
    let config = Config { offline: Some(true), ..Config::default() };
    let mut options = SessionOptions::new(paths.clone(), root.path(), config, Catalog::builtin().unwrap());
    options.provider = Some(CODEX.to_owned());
    options.target = SessionTarget::Ephemeral;
    options.use_public_model_cache = true;
    let session = CodingSession::open(options).await.unwrap();
    assert!(!session.can_refresh_model_choices());
    assert!(session.refresh_model_choices(&CancellationToken::new()).await.is_empty());
    assert!(!paths.models_cache_file().exists());
}
