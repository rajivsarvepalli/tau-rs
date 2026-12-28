use super::*;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio::time::{Duration, timeout};

const PROPS: &str = r#"{"role":"router","build_info":"b10000-abc"}"#;

#[derive(Debug)]
struct Call {
    line: String,
    auth: Option<String>,
    body: Vec<u8>,
}

async fn call(socket: &mut TcpStream) -> Call {
    let mut reader = BufReader::new(socket);
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    let mut length = 0;
    let mut auth = None;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).await.unwrap() == 0 || header == "\r\n" {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap();
            }
            if name.eq_ignore_ascii_case("authorization") {
                auth = Some(value.trim().to_owned());
            }
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).await.unwrap();
    Call { line, auth, body }
}

struct Reply {
    status: &'static str,
    body: String,
    extra: String,
}

fn reply(body: impl Into<String>) -> Reply {
    Reply { status: "200 OK", body: body.into(), extra: String::new() }
}

fn list(state: &str) -> Reply {
    reply(json!({"data": [{"id": "example.gguf", "context_window": 32768, "status": {"value": state}}]}).to_string())
}

async fn serve(replies: Vec<Option<Reply>>) -> (Endpoint, JoinHandle<Vec<Call>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = Endpoint::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let task = tokio::spawn(async move {
        let mut calls = Vec::new();
        for reply in replies {
            let Ok(Ok((mut socket, _))) = timeout(Duration::from_secs(4), listener.accept()).await else { break };
            let call = timeout(Duration::from_secs(4), call(&mut socket)).await.unwrap();
            calls.push(call);
            if let Some(reply) = reply {
                let bytes =
                    format!("HTTP/1.1 {}\r\nContent-Length: {}\r\nConnection: close\r\n{}\r\n{}", reply.status, reply.body.len(), reply.extra, reply.body);
                let _ = socket.write_all(bytes.as_bytes()).await;
            }
        }
        calls
    });
    (endpoint, task)
}

fn scratch() -> (tempfile::TempDir, TauPaths) {
    let root = tempfile::tempdir().unwrap();
    let paths = TauPaths::new(root.path().join("tau"), root.path().join("agents"));
    (root, paths)
}

#[test]
fn endpoint_validation_and_key_names_are_bound_to_one_server() {
    let one = Endpoint::parse("http://127.0.0.1:4940/proxy/v1/").unwrap();
    let same = Endpoint::parse("http://127.0.0.1:4940/proxy").unwrap();
    let other = Endpoint::parse("http://127.0.0.1:4941/proxy").unwrap();
    assert_eq!(one, same);
    assert_ne!(one.credential_name(), other.credential_name());
    assert_eq!(Endpoint::parse("http://[::1]:8080/v1").unwrap().root(), "http://[::1]:8080");
    for invalid in [
        "http://example.invalid",
        "https://user@example.invalid",
        "https://example.invalid?q=x",
        "https://example.invalid/a#b",
        "https://exam\nple.invalid",
        "file:///home/model",
    ] {
        assert!(Endpoint::parse(invalid).is_err(), "{invalid}");
    }
    let encoded = serde_json::to_string(&one).unwrap();
    assert_eq!(serde_json::from_str::<Endpoint>(&encoded).unwrap(), one);
    assert!(serde_json::from_str::<Endpoint>(r#""http://example.invalid""#).is_err());
    let (_root, paths) = scratch();
    let credentials = CredentialStore::new(paths.credentials_file());
    credentials.set(&one.credential_name(), crate::credentials::Credential::ApiKey { key: "fixture-one".to_owned() }).unwrap();
    assert_eq!(credentials.api_key(&same.credential_name()).as_deref(), Some("fixture-one"));
    assert_eq!(credentials.api_key(&other.credential_name()), None);
}

#[test]
fn transfer_progress_is_readable_and_never_exceeds_one_hundred_percent() {
    assert_eq!(format_transfer([0, 2048]), "0% · 0 B / 2.0 KiB");
    assert_eq!(format_transfer([1024, 2048]), "50% · 1.0 KiB / 2.0 KiB");
    assert_eq!(format_transfer([4096, 2048]), "100% · 2.0 KiB / 2.0 KiB");
    assert_eq!(format_transfer([0, 0]), "0 B / 0 B");
}

#[tokio::test]
async fn no_startup_probe_and_only_usable_rows_go_into_the_catalog() {
    let (_root, paths) = scratch();
    let endpoint = Endpoint::parse("http://127.0.0.1:48007").unwrap();
    let rows = [
        LocalModel {
            id: "ready".into(),
            name: Some("Ready model".into()),
            images: true,
            context_window: Some(64000),
            status: ModelStatus::Sleeping,
            transfer: None,
        },
        LocalModel { id: "unready".into(), name: None, images: false, context_window: None, status: ModelStatus::Unloaded, transfer: None },
    ];
    let config = Config { llama_base_url: Some(endpoint.root().to_owned()), offline: Some(true), ..Config::default() };
    let snapshot = Snapshot::new(endpoint, true, Some(10000), true, rows.to_vec(), timestamp()).save(&paths, &CancellationToken::new()).await.unwrap();
    let catalogue = with_cached_provider(Catalog::builtin().unwrap(), &config, &paths);
    let entry = catalogue.provider(PROVIDER).unwrap();
    assert_eq!(entry.models, ["ready"]);
    assert!(entry.supports_images("ready"));
    assert_eq!(entry.context_window("ready"), Some(64000));
    let replaced = Config { llama_base_url: Some("http://127.0.0.1:48008".to_owned()), ..config };
    let catalogue = with_cached_provider(Catalog::builtin().unwrap(), &replaced, &paths);
    assert!(catalogue.provider(PROVIDER).unwrap().models.is_empty());
    let bytes = std::fs::read_to_string(paths.local_models_file()).unwrap();
    assert!(!bytes.contains("apiKey"));
    assert_eq!(Some(snapshot.clone()), Snapshot::cached(&paths, &snapshot.endpoint));
}

#[tokio::test]
async fn a_confirmed_retry_after_failed_load_sends_one_post_then_reads_status() {
    let (_root, paths) = scratch();
    let failed = reply(r#"{"data":[{"id":"example.gguf","status":{"value":"unloaded","failed":true}}]}"#);
    let (endpoint, requests) =
        serve(vec![Some(reply(PROPS)), Some(failed), Some(reply(r#"{"success":true}"#)), Some(reply(PROPS)), Some(list("loading"))]).await;
    CredentialStore::new(paths.credentials_file())
        .set(&endpoint.credential_name(), crate::credentials::Credential::ApiKey { key: "local-fixture".to_owned() })
        .unwrap();
    let confirmed = Mutation::new(endpoint, Operation::Load, "example.gguf").unwrap();
    let (message, snapshot) = perform(&paths, confirmed, &CancellationToken::new()).await.unwrap();
    assert!(message.contains("accepted load") && message.contains("reports: loading"));
    assert_eq!(snapshot.unwrap().models[0].status, ModelStatus::Loading);
    let requests = requests.await.unwrap();
    let methods: Vec<_> = requests.iter().map(|request| request.line.trim()).collect();
    assert_eq!(methods, ["GET /props HTTP/1.1", "GET /models HTTP/1.1", "POST /models/load HTTP/1.1", "GET /props HTTP/1.1", "GET /models HTTP/1.1"]);
    let body: Value = serde_json::from_slice(&requests[2].body).unwrap();
    assert_eq!(body, json!({"model": "example.gguf"}));
    assert!(requests.iter().all(|request| request.auth.as_deref() == Some("Bearer local-fixture")));
    assert!(!std::fs::read_to_string(paths.local_models_file()).unwrap().contains("local-fixture"));
}

#[tokio::test]
async fn old_or_malformed_router_is_read_only_and_ambiguous_post_is_not_replayed() {
    let (_root, paths) = scratch();
    let signal = CancellationToken::new();
    for (properties, models, expected) in [
        (r#"{"role":"router","build_info":"b5000"}"#, r#"{"data":[{"id":"example.gguf"}]}"#, "management needs"),
        (PROPS, r#"{"data":[{"id":"example.gguf","status":{"value":"unrecognized"}}]}"#, "unknown model status"),
    ] {
        let (endpoint, requests) = serve(vec![Some(reply(properties)), Some(reply(models))]).await;
        let confirmed = Mutation::new(endpoint, Operation::Unload, "example.gguf").unwrap();
        let error = perform(&paths, confirmed, &signal).await.unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
        assert!(requests.await.unwrap().iter().all(|request| request.line.starts_with("GET ")));
    }
    let (endpoint, requests) = serve(vec![Some(reply(PROPS)), Some(list("unloaded")), None]).await;
    let confirmed = Mutation::new(endpoint, Operation::Load, "example.gguf").unwrap();
    let error = perform(&paths, confirmed, &signal).await.unwrap_err();
    assert!(error.to_string().contains("outcome is unknown"), "{error}");
    assert_eq!(requests.await.unwrap().iter().filter(|request| request.line.starts_with("POST ")).count(), 1);
    assert!(!paths.local_models_file().exists());
}

#[tokio::test]
async fn redirects_are_not_followed_and_a_failed_list_never_replaces_the_cache() {
    let (_root, paths) = scratch();
    let signal = CancellationToken::new();
    let second = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let redirect =
        Reply { status: "307 Temporary Redirect", body: String::new(), extra: format!("Location: http://{}/elsewhere\r\n", second.local_addr().unwrap()) };
    let (endpoint, requests) = serve(vec![Some(redirect)]).await;
    let first = Snapshot::new(endpoint.clone(), false, None, false, Vec::new(), 0).save(&paths, &signal).await.unwrap();
    let before = std::fs::read(paths.local_models_file()).unwrap();
    let error = refresh(&paths, endpoint, &signal).await.unwrap_err();
    assert!(error.to_string().contains("307"), "{error}");
    assert!(error.to_string().contains("Check that llama-server is running"), "{error}");
    assert_eq!(requests.await.unwrap().len(), 1);
    assert!(timeout(Duration::from_millis(80), second.accept()).await.is_err());
    assert_eq!(std::fs::read(paths.local_models_file()).unwrap(), before);
    assert_eq!(Snapshot::cached(&paths, &first.endpoint), Some(first));
}

#[tokio::test]
async fn public_search_calls_only_the_fixture_and_never_sends_a_key() {
    let (endpoint, requests) = serve(vec![
        Some(reply(r#"[{"id":"sample/site","private":false},{"id":"bad\nname"}]"#)),
        Some(reply(r#"{"siblings":[{"rfilename":"fixture-Q4_K_M.gguf","size":1024}]}"#)),
    ])
    .await;
    let origin = Url::parse(endpoint.root()).unwrap();
    let client = router::client_builder().timeout(Duration::from_secs(3)).build().unwrap();
    let result = search::search(&client, &origin, "small code", &CancellationToken::new()).await.unwrap();
    assert_eq!(result[0].id, "sample/site");
    assert_eq!(result[0].variants[0].quantization, "Q4_K_M");
    let requests = requests.await.unwrap();
    assert!(requests[0].line.starts_with("GET /api/models?search=small+code&filter=gguf"));
    assert!(requests[1].line.starts_with("GET /api/models/sample/site?blobs=true"));
    assert!(requests.iter().all(|request| request.auth.is_none()));
}

#[tokio::test]
async fn explicit_discovery_opens_an_offline_selection_and_inference_uses_its_exact_id() {
    use crate::session::{CodingSession, PromptOptions, SessionOptions, SessionTarget};
    let (root, paths) = scratch();
    let answer = concat!("data: {\"choices\":[{\"delta\":{\"content\":\"local fixture answer\"},\"finish_reason\":\"stop\"}]}\n\n", "data: [DONE]\n\n",);
    let (endpoint, received) = serve(vec![
        Some(reply(r#"{"role":"model","modalities":{"vision":true}}"#)),
        Some(reply(r#"{"data":[{"id":"code model.gguf","context_length":16000}]}"#)),
        Some(Reply { status: "200 OK", body: answer.to_owned(), extra: "Content-Type: text/event-stream\r\n".to_owned() }),
    ])
    .await;
    let credentials = CredentialStore::new(paths.credentials_file());
    credentials.set(&endpoint.credential_name(), crate::credentials::Credential::ApiKey { key: "local-session-fixture".to_owned() }).unwrap();
    let config = Config { llama_base_url: Some(endpoint.root().to_owned()), offline: Some(true), session_naming: Some(false), ..Config::default() };
    refresh(&paths, endpoint, &CancellationToken::new()).await.unwrap();
    let mut options = SessionOptions::new(paths.clone(), root.path(), config, Catalog::builtin().unwrap());
    options.use_public_model_cache = true;
    options.provider = Some(PROVIDER.to_owned());
    options.model = Some("code model.gguf".to_owned());
    options.target = SessionTarget::Ephemeral;
    let session = CodingSession::open(options).await.unwrap();
    assert_eq!(session.model().model, "code model.gguf");
    assert_eq!(session.context_window(), (16000, "catalog"));
    let signal = CancellationToken::new();
    assert!(session.run_local(LocalCommand::Refresh, &signal).await.unwrap_err().to_string().contains("offline mode"));
    let mut events = session.subscribe();
    session.prompt("Say hello", PromptOptions::default()).await.unwrap();
    let settled = timeout(Duration::from_secs(10), events.until_settled()).await.unwrap();
    assert!(settled.iter().any(|event| matches!(event, crate::events::SessionEvent::AgentSettled)));
    assert_eq!(session.messages().last().unwrap().text(), "local fixture answer");
    let calls = received.await.unwrap();
    assert_eq!(
        calls.iter().map(|call| call.line.trim()).collect::<Vec<_>>(),
        ["GET /props HTTP/1.1", "GET /v1/models HTTP/1.1", "POST /v1/chat/completions HTTP/1.1"]
    );
    let body: Value = serde_json::from_slice(&calls[2].body).unwrap();
    assert_eq!(body["model"], "code model.gguf");
    assert!(body.get("store").is_none());
    assert_eq!(calls[2].auth.as_deref(), Some("Bearer local-session-fixture"));
    session.close().await.unwrap();
}
