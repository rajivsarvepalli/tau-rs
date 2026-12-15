//! `tau install` from end to end: a real build of a `tau` that has an example extension in
//! it. It takes minutes and several hundred megabytes, so it is not part of the default run:
//!
//! ```text
//! cargo test -p tau-cli --test install -- --ignored
//! ```

#![allow(clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap()
}

/// Where the user's cargo or Rust toolchains are. The run has a home of its own, and the
/// build must still find them.
fn tool_home(variable: &str, folder: &str) -> PathBuf {
    std::env::var_os(variable).map(PathBuf::from).unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap()).join(folder))
}

/// Run the stock `tau` in a scratch home. With `script`, the model is that script.
fn tau(base: &Path, script: Option<&Path>, arguments: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_tau"));
    command
        .args(arguments)
        .current_dir(base.join("project"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", base.join("user"))
        .env("TAU_HOME", base.join("user/.tau"))
        .env("TAU_SOURCE", workspace())
        .env("CARGO_HOME", tool_home("CARGO_HOME", ".cargo"))
        .env("RUSTUP_HOME", tool_home("RUSTUP_HOME", ".rustup"))
        // Everything the build needs was fetched when Tau itself was built.
        .env("CARGO_NET_OFFLINE", "true")
        .stdin(Stdio::null());
    if let Some(script) = script {
        command.env("TAU_FAKE_PROVIDER", script);
    }
    command.output().unwrap()
}

fn said(output: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr))
}

#[test]
#[ignore = "builds tau in release mode; run it with --ignored"]
fn an_installed_extension_is_in_the_tau_that_runs_from_then_on() {
    let root = tempfile::tempdir().unwrap();
    let base = root.path().canonicalize().unwrap();
    std::fs::create_dir_all(base.join("project")).unwrap();
    let home = base.join("user/.tau");
    let extension = workspace().join("extensions/examples/hello-tool");

    let installed = tau(&base, None, &["install", extension.to_str().unwrap()]);
    assert!(installed.status.success(), "{}", said(&installed));
    assert!(said(&installed).contains("Installed tau-ext-hello-tool."), "{}", said(&installed));
    assert!(home.join("bin/tau").is_file());
    // The build started from the versions Tau itself was built with.
    let locked = std::fs::read_to_string(home.join("extensions/host/Cargo.lock")).unwrap();
    let ours = std::fs::read_to_string(workspace().join("Cargo.lock")).unwrap();
    let versions = |lock: &str, name: &str| -> Vec<String> {
        let packages = lock.split("[[package]]").filter(|package| package.contains(&format!("name = \"{name}\"\n")));
        packages.filter_map(|package| package.lines().find_map(|line| line.strip_prefix("version = ")).map(str::to_owned)).collect()
    };
    for name in ["tokio", "serde", "reqwest", "ratatui"] {
        assert!(!versions(&ours, name).is_empty() && versions(&locked, name) == versions(&ours, name), "{name}");
    }

    let listed = tau(&base, None, &["extensions"]);
    assert!(said(&listed).contains("In this tau: hello-tool") && said(&listed).contains("  tau-ext-hello-tool  "), "{}", said(&listed));

    // The model calls the extension's tool, and the tool answers. The `tau` that is started
    // is the stock one: it hands over to the build that was just made.
    let script = base.join("script.json");
    std::fs::write(&script, r#"[{"toolCalls": [{"name": "hello", "arguments": {"who": "Ada"}}]}, {"text": "Done."}]"#).unwrap();
    let greeted = tau(&base, Some(&script), &["--mode", "json", "-p", "greet Ada"]);
    assert!(greeted.status.success(), "{}", said(&greeted));
    assert!(String::from_utf8_lossy(&greeted.stdout).contains("Hello, Ada!"), "{}", said(&greeted));
    // For once without extensions: the tool is not there, and the model is told so.
    let without = tau(&base, Some(&script), &["--no-extensions", "--mode", "json", "-p", "greet Ada"]);
    assert!(!String::from_utf8_lossy(&without.stdout).contains("Hello, Ada!"), "{}", said(&without));

    let removed = tau(&base, None, &["uninstall", "tau-ext-hello-tool"]);
    assert!(removed.status.success(), "{}", said(&removed));
    assert!(!home.join("bin/tau").exists(), "nothing is left to add, so the stock tau is the whole story again");
    assert!(said(&tau(&base, None, &["extensions"])).contains("Installed: none."));
}
