use std::io::ErrorKind;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use super::*;
use crate::catalog::ProviderTable;

fn model(name: &str) -> Value {
    json!({ "name": name, "tool_call": true, "modalities": {"input": ["text", "image"], "output": ["text"]},
        "limit": {"context": 120000, "output": 12000}, "cost": {"input": 1.5, "output": 3.0}, "reasoning": true,
        "api": "unused", "base_url": "https://example.invalid", "headers": {"authorization": "unused"} })
}

fn document() -> Value {
    let mut not_tools = model("No tools");
    not_tools["tool_call"] = json!(false);
    let mut no_inputs = model("No text");
    no_inputs["modalities"]["input"] = json!(["image"]);
    let mut no_outputs = model("Non-text output");
    no_outputs["modalities"]["output"] = json!(["image"]);
    let mut missing_outputs = model("Missing output");
    missing_outputs["modalities"].as_object_mut().unwrap().remove("output");
    json!({
        "openai": { "models": {
            "new-model": model("New"), "gpt-5.4": model("Retain shipped correction"),
            "no-tools": not_tools, "no-inputs": no_inputs, "no-outputs": no_outputs, "missing-outputs": missing_outputs,
            "invalid/model\nname": model("Bad ID"), "retired": { "tool_call": true, "status": "deprecated" }
        } },
        "togetherai": { "models": { "other/new": model("Together") } },
        "nvidia": { "models": { "new/a_1": model("Allowed"), "new/b": model("Not NIM"), "google/gemma-3n-e4b-it": model("Excluded") } },
        "openai-codex": { "models": { "not-an-account-model": model("Private inventory must come from authenticated endpoint") } },
        "github-copilot": { "models": { "unknown-protocol": model("Do not guess the protocol") } },
        "novendor": { "models": { "irrelevant": model("No known transport") } }
    })
}

fn allowlist() -> Value {
    json!({ "data": [{"id": "NEW/A.1"}, {"id": "google/gemma-3n-e4b-it"}] })
}

fn response(status: &str, tag: Option<&str>, body: &[u8]) -> Vec<u8> {
    let mut headers = format!("HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n", body.len());
    if let Some(tag) = tag {
        headers.push_str(&format!("ETag: {tag}\r\n"));
    }
    headers.push_str("\r\n");
    let mut result = headers.into_bytes();
    result.extend_from_slice(body);
    result
}

fn ok(tag: &str, value: Value) -> Vec<u8> {
    response("200 OK", Some(tag), &serde_json::to_vec(&value).unwrap())
}

async fn request(socket: &mut TcpStream) -> String {
    let mut read = BufReader::new(socket);
    let mut request = String::new();
    loop {
        let mut line = String::new();
        let count = read.read_line(&mut line).await.unwrap();
        if count == 0 || line == "\r\n" {
            return request;
        }
        request.push_str(&line);
        assert!(request.len() < 16384);
    }
}

async fn reply(bytes: Vec<u8>) -> (String, JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/models", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let received = request(&mut socket).await;
        let _ = socket.write_all(&bytes).await;
        received.to_ascii_lowercase()
    });
    (url, task)
}

fn client(timeout: Duration) -> reqwest::Client {
    tau_ai::http::install_crypto_provider();
    reqwest::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none()).timeout(timeout).build().unwrap()
}

async fn exchange(paths: &TauPaths, a: Vec<u8>, b: Vec<u8>) -> (Result<RefreshReport, RefreshError>, [String; 2]) {
    let (models, a) = reply(a).await;
    let (nvidia, b) = reply(b).await;
    let result = refresh(paths, true, &CancellationToken::new(), &client(Duration::from_secs(3)), [&models, &nvidia]).await;
    let inspect = |outcome: Result<String, tokio::task::JoinError>| outcome.unwrap();
    let joined = tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(a, b) }).await;
    (result, joined.map_or_else(|_| [String::new(), String::new()], |(a, b)| [inspect(a), inspect(b)]))
}

fn setup() -> (tempfile::TempDir, TauPaths) {
    let root = tempfile::tempdir().unwrap();
    let paths = TauPaths::new(root.path().join("tau"), root.path().join("agents"));
    (root, paths)
}

#[tokio::test]
async fn refresh_splices_model_facts_only_and_uses_two_etags() {
    let (_root, paths) = setup();
    let (result, asked) = exchange(&paths, ok(r#""m1""#, document()), ok(r#"W/"n1""#, allowlist())).await;
    let RefreshReport::Replaced { models_dev, nvidia } = result.unwrap() else { panic!("expected first snapshot") };
    assert!(models_dev.added > 1);
    assert_eq!(nvidia.added, 2);
    for request in &asked {
        assert!(request.starts_with("get /models http/1.1"), "{request:?}");
        assert!(!request.contains("if-none-match:") && !request.contains("authorization:") && !request.contains("cookie:"));
    }
    let first = Cache::read(&paths.models_cache_file()).unwrap();
    let saved = std::fs::read_to_string(paths.models_cache_file()).unwrap();
    for excluded in [
        "base_url",
        "example.invalid",
        "authorization",
        "no-inputs",
        "no-outputs",
        "missing-outputs",
        "no-tools",
        "not-an-account-model",
        "novendor",
        "irrelevant",
    ] {
        assert!(!saved.contains(excluded), "retained {excluded}");
    }
    let catalog = with_cached_models(Catalog::builtin().unwrap(), &paths);
    let openai = catalog.provider("openai").unwrap();
    assert!(openai.has_model("gpt-5.4"));
    assert_eq!(openai.context_window("gpt-5.4"), Some(272000));
    assert_eq!(openai.model_name("gpt-5.4"), "GPT-5.4");
    assert!(openai.has_model("new-model"));
    assert_eq!(openai.base_url_for("new-model"), "https://api.openai.com/v1");
    assert!(openai.headers_for("new-model").is_empty());
    assert_eq!(openai.context_window("new-model"), Some(120000));
    assert_eq!(openai.max_tokens("new-model"), Some(12000));
    assert!(openai.supports_images("new-model"));
    assert_eq!(openai.cost_for("new-model", 100).unwrap().output, 3.0);
    let nvidia = catalog.provider("nvidia").unwrap();
    assert!(nvidia.has_model("new/a_1") && !nvidia.has_model("new/b") && !nvidia.has_model("google/gemma-3n-e4b-it"));
    assert!(catalog.provider("together").unwrap().has_model("other/new"));
    assert!(!catalog.provider("github-copilot").unwrap().has_model("unknown-protocol"));
    assert!(catalog.provider("novendor").is_none());

    let unchanged = response("304 Not Modified", None, b"");
    let (result, asked) = exchange(&paths, unchanged.clone(), unchanged).await;
    assert_eq!(
        result.unwrap(),
        RefreshReport::Replaced {
            models_dev: Changes { not_modified: true, ..Changes::default() },
            nvidia: Changes { not_modified: true, ..Changes::default() },
        }
    );
    assert!(asked[0].contains("if-none-match: \"m1\"\r\n"), "{}", asked[0]);
    assert!(asked[1].contains("if-none-match: w/\"n1\"\r\n"), "{}", asked[1]);
    let second = Cache::read(&paths.models_cache_file()).unwrap();
    assert_eq!(first.models_dev.data, second.models_dev.data);
    assert_eq!(first.nvidia.data, second.nvidia.data);
    assert!(second.models_dev.checked_at >= first.models_dev.checked_at);
    assert_eq!(refresh(&paths, false, &CancellationToken::new(), &client(Duration::from_secs(1)), ["unused", "unused"]).await.unwrap(), RefreshReport::Fresh);
}

#[tokio::test]
async fn changes_replace_only_feed_rows_while_user_and_manual_models_win() {
    let (_root, paths) = setup();
    exchange(&paths, ok("\"m1\"", document()), ok("\"n1\"", allowlist())).await.0.unwrap();
    let mut next = document();
    let rows = next["openai"]["models"].as_object_mut().unwrap();
    rows.remove("new-model");
    rows.insert("added".to_owned(), model("Added"));
    rows.get_mut("gpt-5.4").unwrap()["name"] = json!("Edited");
    let report = exchange(&paths, ok("\"m2\"", next), ok("\"n2\"", allowlist())).await.0.unwrap();
    let RefreshReport::Replaced { models_dev, .. } = report else { panic!("expected replacement") };
    assert_eq!(models_dev, Changes { added: 1, changed: 1, removed: 1, not_modified: false });
    let base = Catalog::builtin().unwrap();
    let catalog = with_cached_models(base.clone(), &paths);
    let entry = catalog.provider("openai").unwrap();
    assert!(entry.has_model("added") && !entry.has_model("new-model") && entry.has_model("gpt-5.4"));
    let overrides = vec![
        ProviderTable {
            name: "openai".to_owned(),
            models: Some(vec!["my-model".to_owned()]),
            removed_models: Some(vec!["added".to_owned()]),
            context_windows: Some(BTreeMap::from([("gpt-5.4".to_owned(), 84_000)])),
            ..ProviderTable::default()
        },
        ProviderTable { name: "together".to_owned(), base_url: Some("http://127.0.0.1:1/v1".to_owned()), ..ProviderTable::default() },
    ];
    let catalog = with_cached_models(base.with_user_tables(overrides).unwrap(), &paths);
    let entry = catalog.provider("openai").unwrap();
    assert!(entry.has_model("my-model") && !entry.has_model("added"));
    assert_eq!(entry.context_window("gpt-5.4"), Some(84_000));
    assert!(!catalog.provider("together").unwrap().has_model("other/new"));
}

#[tokio::test]
async fn failed_and_partial_snapshots_cannot_replace_a_complete_cache() {
    let (_root, paths) = setup();
    let fail_nvidia = response("503 Unavailable", None, b"not read");
    assert!(exchange(&paths, ok("\"m1\"", document()), fail_nvidia.clone()).await.0.is_err());
    assert!(!paths.models_cache_file().exists());
    exchange(&paths, ok("\"m1\"", document()), ok("\"n1\"", allowlist())).await.0.unwrap();
    let previous = std::fs::read(paths.models_cache_file()).unwrap();
    let reject = |result: Result<RefreshReport, RefreshError>| {
        assert!(result.is_err());
        assert_eq!(std::fs::read(paths.models_cache_file()).unwrap(), previous);
    };
    reject(exchange(&paths, ok("\"m2\"", document()), fail_nvidia).await.0);
    let partial = json!({ "nvidia": {"models": { "new/a_1": model("Allowed") }} });
    reject(exchange(&paths, ok("\"m2\"", partial), ok("\"n2\"", allowlist())).await.0);
    reject(exchange(&paths, ok("\"m2\"", document()), ok("\"n2\"", json!({ "data": [{"id": "only/a-different-model"}] }))).await.0);
    reject(exchange(&paths, ok("\"m2\"", json!({"openai": { "models": [] }})), ok("\"n2\"", allowlist())).await.0);
    reject(exchange(&paths, b"HTTP/1.1 200 OK\r\nContent-Length: 12345\r\n\r\n{}".to_vec(), ok("\"n2\"", allowlist())).await.0);
    let large = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", MAX_BYTES + 1).into_bytes();
    reject(exchange(&paths, large, ok("\"n2\"", allowlist())).await.0);
}

#[tokio::test]
async fn a_stalled_body_times_out_or_can_be_cancelled_and_offline_writes_nothing() {
    let (_root, paths) = setup();
    let file = paths.models_cache_file();
    assert!(matches!(refresh_public_models(&paths, true, true, &CancellationToken::new()).await, Err(RefreshError::Offline)));
    for cancel in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/models", listener.local_addr().unwrap());
        let (wrote, started) = tokio::sync::oneshot::channel();
        let (stop, finish) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            request(&mut socket).await;
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n{").await.unwrap();
            let _ = wrote.send(());
            let _ = finish.await;
        });
        let signal = CancellationToken::new();
        let (nvidia, _) = reply(ok("\"n1\"", allowlist())).await;
        let client = client(Duration::from_millis(if cancel { 3000 } else { 250 }));
        let (result, ()) = tokio::join!(refresh(&paths, true, &signal, &client, [&url, &nvidia]), async {
            if cancel {
                let _ = tokio::time::timeout(Duration::from_secs(3), started).await.unwrap();
                signal.cancel();
            }
        });
        let _ = stop.send(());
        let _ = tokio::time::timeout(Duration::from_secs(3), server).await;
        assert!(if cancel { matches!(result, Err(RefreshError::Cancelled)) } else { matches!(result, Err(RefreshError::Source("models.dev", _))) });
        assert_eq!(std::fs::metadata(&file).unwrap_err().kind(), ErrorKind::NotFound);
    }
}

#[test]
fn a_corrupt_or_newer_cache_is_ignored() {
    let (_root, paths) = setup();
    let base = Catalog::builtin().unwrap();
    for content in [b"[".as_slice(), br#"{"version":99,"modelsDev":{},"nvidia":{}}"#] {
        write_private_atomic(&paths.models_cache_file(), content).unwrap();
        assert_eq!(with_cached_models(base.clone(), &paths), base);
    }
}
