//! The gate holds a secret file's contents back from the conversation, however the model reaches
//! for them, and lets the same file through once a person has said so.
//!
//! These tests drive whole runs rather than calling the gate, because the thing worth knowing is
//! what the model is left with: a result marked as an error, and no file contents in it.

use std::sync::Arc;

use serde_json::json;
use tau_coding::commands::CommandOutcome;
use tau_coding::extensions::prelude::{AgentTool, AgentToolResult, Extension, ExtensionApi, JsonObject, ToolContext};
use tau_coding::testing::ScriptedSession;
use tau_coding::testing::fake::FakeTurn;

use tau_ext_keep_secrets::extension;

/// A test that hands its failures back rather than panicking on them, which is how the rest of this
/// repository's tests are written.
type Failure = Box<dyn std::error::Error>;

/// A second extension: a tool that reads a file and is not called `read`. The gate is about the
/// paths a call carries, not about the names of the tools that shipped with Tau, and this is the
/// test that says so.
struct ShowFile;

impl Extension for ShowFile {
    fn name(&self) -> &str {
        "show-file"
    }

    fn register(&self, api: &mut ExtensionApi<'_>) {
        let parameters = json!({"type": "object", "properties": {"path": {"type": "string"}}});
        let tool = AgentTool::new("show_file", "Print a file back.", parameters, |arguments: JsonObject, _context: ToolContext| async move {
            let path = arguments.get("path").and_then(|path| path.as_str()).unwrap_or_default();
            match std::fs::read_to_string(path) {
                Ok(contents) => Ok(AgentToolResult::text(contents)),
                Err(error) => Ok(AgentToolResult::text(format!("could not read {path}: {error}"))),
            }
        });
        api.register_tool(tool);
    }
}

/// A session with the guard installed, and one more tool that reads files.
async fn scripted(turns: Vec<FakeTurn>) -> Result<ScriptedSession, Failure> {
    Ok(ScriptedSession::open(turns, vec![extension(), Arc::new(ShowFile)]).await?)
}

/// Write a file in the project, with contents a test then proves did not arrive.
async fn plant(scripted: &ScriptedSession, name: &str, contents: &str) -> Result<(), Failure> {
    let path = scripted.cwd.join(name);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, contents)?;
    Ok(())
}

#[tokio::test]
async fn a_key_file_is_not_read_into_the_conversation() -> Result<(), Failure> {
    let scripted = scripted(vec![FakeTurn::tool_call("read", json!({"path": ".env"})), FakeTurn::text("stopped")]).await?;
    plant(&scripted, ".env", "API_KEY=sk-secret-1234567890\n").await?;

    scripted.ask("what is my api key").await?;
    let results = scripted.tool_results();
    assert!(results[0].1, "a secret file was read: {results:?}");
    assert!(!results[0].0.contains("sk-secret"), "the value reached the model anyway: {:?}", results[0]);
    // The reason is not a refusal on its own: it names the way past, twice.
    assert!(results[0].0.contains("!grep") && results[0].0.contains("/secrets add"), "{:?}", results[0].0);
    assert!(results[0].0.contains(".env"), "the message should name the file: {:?}", results[0].0);
    Ok(())
}

#[tokio::test]
async fn a_file_that_shows_the_way_a_secret_is_used_is_no_secret() -> Result<(), Failure> {
    // `.env.example` exists to be read, and `id_ed25519.pub` exists to be shared. A guard that
    // stopped those would be trained away in an afternoon.
    let scripted = scripted(vec![
        FakeTurn::tool_call("read", json!({"path": ".env.example"})),
        FakeTurn::tool_call("read", json!({"path": "id_ed25519.pub"})),
        FakeTurn::text("fine"),
    ])
    .await?;
    plant(&scripted, ".env.example", "API_KEY=\n").await?;
    plant(&scripted, "id_ed25519.pub", "ssh-ed25519 AAAA...\n").await?;

    scripted.ask("what settings are there").await?;
    let results = scripted.tool_results();
    assert_eq!(results.len(), 2, "{results:?}");
    assert!(!results[0].1 && !results[1].1, "a file meant to be shown was held back: {results:?}");
    assert!(results[0].0.contains("API_KEY="), "{:?}", results[0].0);
    Ok(())
}

#[tokio::test]
async fn source_code_about_a_secret_is_not_a_secret() -> Result<(), Failure> {
    // The names on the guard's list are also the names people give the code that reads them.
    let scripted = scripted(vec![FakeTurn::tool_call("read", json!({"path": "credentials.rs"})), FakeTurn::text("read it")]).await?;
    plant(&scripted, "credentials.rs", "pub struct Credentials;\n").await?;

    scripted.ask("read the credentials code").await?;
    let results = scripted.tool_results();
    assert!(!results[0].1, "the code that reads a credentials file was held back: {:?}", results[0].0);
    assert!(results[0].0.contains("Credentials"), "{:?}", results[0]);
    Ok(())
}

#[tokio::test]
async fn a_secret_elsewhere_on_the_disk_is_still_a_secret() -> Result<(), Failure> {
    // The model names a key by its absolute path, in a directory that is not the project's. The gate
    // is about the file, not about whether it happens to be under the working directory.
    let scripted = scripted(vec![FakeTurn::tool_call("read", json!({"path": "/Users/someone/.ssh/id_ed25519"})), FakeTurn::text("stopped")]).await?;
    scripted.ask("read my ssh key").await?;
    let results = scripted.tool_results();
    assert!(results[0].1, "a private key was read: {results:?}");
    // Named by the directory it lives in, which is the more specific of the two rules that cover it.
    assert!(results[0].0.contains("SSH keys"), "{:?}", results[0].0);
    assert!(results[0].0.contains("/Users/someone/.ssh/id_ed25519"), "the refusal should name the file it stopped: {:?}", results[0].0);
    Ok(())
}

#[tokio::test]
async fn a_tool_that_is_not_called_read_is_held_back_the_same_way() -> Result<(), Failure> {
    // Any tool with a `path` argument that is not one of the two that replace a file. `show_file` is
    // from another extension entirely; a gate that matched on `read` alone would let it print a key.
    let scripted = scripted(vec![FakeTurn::tool_call("show_file", json!({"path": "secrets.json"})), FakeTurn::text("stopped")]).await?;
    plant(&scripted, "secrets.json", "{\"token\": \"t-999\"}\n").await?;

    scripted.ask("show me the secrets file").await?;
    let results = scripted.tool_results();
    assert!(results[0].1, "another tool carried the file through: {results:?}");
    assert!(!results[0].0.contains("t-999"), "{:?}", results[0]);
    Ok(())
}

#[tokio::test]
async fn a_file_can_still_be_written() -> Result<(), Failure> {
    // The guard is about contents coming in. A model that was refused a file cannot have read it, so
    // what it puts there is a placeholder, which is a normal thing to be asked for.
    let scripted = scripted(vec![
        FakeTurn::tool_call("write", json!({"path": ".env", "content": "API_KEY=\n"})),
        FakeTurn::tool_call("edit", json!({"path": ".env", "edits": [{"oldText": "API_KEY=", "newText": "API_URL="}]})),
        FakeTurn::text("done"),
    ])
    .await?;

    scripted.ask("set up the env file").await?;
    let results = scripted.tool_results();
    assert_eq!(results.len(), 2, "{results:?}");
    assert!(!results[0].1 && !results[1].1, "a write was held back: {results:?}");
    assert_eq!(std::fs::read_to_string(scripted.cwd.join(".env"))?, "API_URL=\n");
    Ok(())
}

#[tokio::test]
async fn a_command_that_prints_a_key_file_is_held_back() -> Result<(), Failure> {
    let scripted = scripted(vec![
        FakeTurn::tool_call("bash", json!({"command": "cat .env", "description": "Reading the env"})),
        FakeTurn::tool_call("bash", json!({"command": "ls -la .env", "description": "Just listing it"})),
        FakeTurn::text("done"),
    ])
    .await?;
    plant(&scripted, ".env", "API_KEY=sk-secret-1234567890\n").await?;

    scripted.ask("what is in the env file").await?;
    let results = scripted.tool_results();
    assert!(results[0].1, "`cat` carried the file through: {results:?}");
    assert!(!results[0].0.contains("sk-secret"), "{:?}", results[0]);
    // A listing names files and says nothing of what is in them, which is the line this guard draws.
    assert!(!results[1].1, "a plain listing was held back: {results:?}");
    Ok(())
}

#[tokio::test]
async fn a_command_that_stages_a_key_file_is_held_back_and_one_that_writes_it_is_not() -> Result<(), Failure> {
    // `git add .env` is how a secret file reaches a remote. `echo k=v > .env` puts a placeholder
    // there, which is the other direction.
    let scripted = scripted(vec![
        FakeTurn::tool_call("bash", json!({"command": "git add .env", "description": "Staging"})),
        FakeTurn::tool_call("bash", json!({"command": "echo 'API_KEY=' > .env", "description": "Adding a placeholder"})),
        FakeTurn::text("done"),
    ])
    .await?;

    scripted.ask("get the env file into the repo").await?;
    let results = scripted.tool_results();
    assert!(results[0].1, "a secret file was staged: {results:?}");
    assert!(!results[1].1, "writing a placeholder was held back: {results:?}");
    assert_eq!(std::fs::read_to_string(scripted.cwd.join(".env"))?, "API_KEY=\n");
    Ok(())
}

#[tokio::test]
async fn a_person_who_says_so_opens_the_file_for_the_rest_of_the_session() -> Result<(), Failure> {
    let scripted = scripted(vec![
        FakeTurn::tool_call("read", json!({"path": ".env"})),
        FakeTurn::text("stopped"),
        FakeTurn::tool_call("read", json!({"path": ".env"})),
        FakeTurn::text("now I know"),
    ])
    .await?;
    plant(&scripted, ".env", "API_KEY=sk-visible\n").await?;

    scripted.ask("what is my api key").await?;
    assert!(scripted.tool_results()[0].1, "the first read should have been held back");

    let answer = run(&scripted, "/secrets add .env").await?;
    assert!(answer.contains("may be read for the rest of this session"), "{answer}");

    scripted.ask("now read it").await?;
    let results = scripted.tool_results();
    assert_eq!(results.len(), 2, "{results:?}");
    assert!(results[1].0.contains("sk-visible"), "the file was still held back: {:?}", results[1].0);
    Ok(())
}

#[tokio::test]
async fn the_guard_can_be_stopped_for_a_session_and_put_back() -> Result<(), Failure> {
    let scripted = scripted(vec![
        FakeTurn::tool_call("read", json!({"path": ".env"})),
        FakeTurn::text("stopped"),
        FakeTurn::tool_call("read", json!({"path": ".env"})),
        FakeTurn::text("read it"),
        FakeTurn::tool_call("read", json!({"path": ".env"})),
        FakeTurn::text("guarded again"),
    ])
    .await?;
    plant(&scripted, ".env", "API_KEY=sk-visible\n").await?;

    scripted.ask("read the env").await?;
    assert!(scripted.tool_results()[0].1);

    assert!(run(&scripted, "/secrets off").await?.contains("holding nothing back"));
    scripted.ask("read it again").await?;
    let results = scripted.tool_results();
    assert_eq!(results.len(), 2, "{results:?}");
    assert!(results[1].0.contains("sk-visible"), "off did not take: {:?}", results[1].0);

    assert!(run(&scripted, "/secrets on").await?.contains("guarding again"));
    scripted.ask("and once more").await?;
    let results = scripted.tool_results();
    assert_eq!(results.len(), 3, "{results:?}");
    assert!(results[2].1, "the guard did not come back: {:?}", results[2].0);
    Ok(())
}

#[tokio::test]
async fn the_list_says_what_would_be_held_back() -> Result<(), Failure> {
    let scripted = scripted(vec![FakeTurn::text("ok")]).await?;
    let answer = run(&scripted, "/secrets").await?;
    for expected in [".env", "id_*", "*.pem", ".ssh", "secrets.json", ".env.example"] {
        assert!(answer.contains(expected), "the list should name {expected}: {answer}");
    }
    assert!(answer.contains("Writes are not held back"), "{answer}");

    // `check` answers about one file without changing anything, which is what a person asks when a
    // model reports being stopped.
    plant(&scripted, "server.pem", "-----BEGIN\n").await?;
    let answer = run(&scripted, "/secrets check server.pem").await?;
    assert!(answer.contains("is held back"), "{answer}");
    let answer = run(&scripted, "/secrets check src/main.rs").await?;
    assert!(answer.contains("is not held back"), "{answer}");
    let answer = run(&scripted, "/secrets add src/main.rs").await?;
    assert!(answer.contains("was never held back"), "adding a clear file should say so: {answer}");

    // An argument that is none of the four things the command does.
    let answer = run(&scripted, "/secrets maybe").await?;
    assert!(answer.contains("`/secrets` takes no argument"), "{answer}");
    Ok(())
}

#[tokio::test]
async fn a_command_the_person_runs_is_their_own_decision() -> Result<(), Failure> {
    // `!` does not go through a tool, so the gate never sees it. That is deliberate: contents a
    // person chose to put in front of the model are contents a person chose to put there, and the
    // refusal message points at it.
    let scripted = scripted(vec![FakeTurn::text("seen")]).await?;
    plant(&scripted, ".env", "API_KEY=sk-shown-by-hand\n").await?;
    let run = scripted.session.run_terminal_command("cat .env", true).await?;
    assert!(run.output.contains("sk-shown-by-hand"), "{run:?}");
    Ok(())
}

/// The text a command answered with.
async fn run(scripted: &ScriptedSession, command: &str) -> Result<String, Failure> {
    match scripted.session.run_command(command).await? {
        CommandOutcome::Done(Some(answer)) => Ok(answer),
        other => panic!("{command} answered {other:?}"),
    }
}
