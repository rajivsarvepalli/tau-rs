#![allow(clippy::unwrap_used)]
use serde_json::{Value, json};
use std::sync::Arc;
use tau_coding::catalog::Catalog;
use tau_coding::config::Config;
use tau_coding::paths::TauPaths;
use tau_coding::rpc::serve;
use tau_coding::session::{CodingSession, SessionOptions};
use tau_coding::testing::fake::{FakeProvider, FakeTurn};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader, duplex};

async fn session(root: &std::path::Path) -> CodingSession {
    std::fs::create_dir_all(root.join("project")).unwrap();
    let providers = "[[providers]]\nname = \"fake\"\nkind = \"openai-compatible\"\nbase_url = \"http://localhost:1\"\nmodels = [\"fake-model\"]\n";
    let (parsed, _) = Config::parse(providers, "test").unwrap();
    let catalog = Catalog::builtin().unwrap().with_user_tables(parsed.providers).unwrap();
    let config = Config { session_naming: Some(false), offline: Some(true), ..Config::default() };
    let mut options = SessionOptions::new(TauPaths::new(root.join(".tau"), root.join(".agents")), root.join("project"), config, catalog);
    options.provider = Some("fake".to_owned());
    options.provider_override = Some(Arc::new(FakeProvider::new(vec![FakeTurn::text("ok")])));
    CodingSession::open(options).await.unwrap()
}

#[tokio::test]
async fn probe_bad_utf8() {
    let root = tempfile::tempdir().unwrap();
    let session = session(root.path()).await;
    let (mut client, server_input) = duplex(1 << 16);
    let (server_output, mut client_output) = duplex(1 << 16);
    let server = tokio::spawn(serve(session, BufReader::new(server_input), server_output));
    let sent = client.write_all(&[0xff, 0xfe, b'\n']).await;
    println!("PROBE sent bad bytes: {sent:?}");
    let _ = client.flush().await;
    println!("PROBE after flush");
    let line = json!({"type": "get_commands", "id": "one"});
    match client.write_all(format!("{line}\n").as_bytes()).await {
        Ok(()) => println!("PROBE first command written"),
        Err(error) => println!("PROBE first command NOT written: {error}"),
    }
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let line = json!({"type": "get_state", "id": "two"});
    match client.write_all(format!("{line}\n").as_bytes()).await {
        Ok(()) => println!("PROBE second command written"),
        Err(error) => println!("PROBE second command NOT written: {error}"),
    }
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    drop(client);
    match tokio::time::timeout(std::time::Duration::from_secs(20), server).await {
        Err(_) => println!("PROBE server never finished"),
        Ok(joined) => println!("PROBE server joined: {:?}", joined.map(|r| r.map(|()| "ok").map_err(|e| e.to_string()))),
    }
    let mut text = String::new();
    client_output.read_to_string(&mut text).await.unwrap();
    let ids: Vec<Value> =
        text.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).filter(|v| v["id"] != Value::Null).map(|v| v["id"].clone()).collect();
    println!("PROBE answered ids: {ids:?}");
}
