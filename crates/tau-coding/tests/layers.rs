//! The layering the design principles promise, read off the manifests.
//!
//! Cargo already refuses a cycle between the crates. It does not refuse a terminal library in
//! the session, or an HTTP client in the agent brain. These tests do.

#![allow(clippy::unwrap_used)]

use std::path::Path;

/// The crates, lowest layer first.
const LAYERS: [&str; 5] = ["tau-ai", "tau-agent", "tau-coding", "tau-tui", "tau-cli"];

/// What a crate depends on when it is built for use, on any platform. What only its tests need
/// is left out.
fn dependencies(name: &str) -> Vec<String> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(name).join("Cargo.toml");
    let manifest: toml::Table = std::fs::read_to_string(&path).unwrap().parse().unwrap();
    let mut tables = vec![manifest.get("dependencies")];
    let targets = manifest.get("target").and_then(toml::Value::as_table);
    tables.extend(targets.into_iter().flat_map(|targets| targets.values()).map(|target| target.get("dependencies")));
    let mut names: Vec<String> = tables.into_iter().flatten().filter_map(toml::Value::as_table).flat_map(|table| table.keys().cloned()).collect();
    names.sort();
    names
}

#[test]
fn a_crate_depends_only_on_the_layers_below_it() {
    for (index, name) in LAYERS.iter().enumerate() {
        let dependencies = dependencies(name);
        assert!(!dependencies.is_empty(), "{name} has no dependencies: was its manifest read?");
        for above in &LAYERS[index..] {
            assert!(!dependencies.iter().any(|dependency| dependency == above), "{name} depends on {above}, which is not below it");
        }
    }
}

#[test]
fn nothing_below_the_frontends_knows_a_terminal_or_a_command_line() {
    for name in &LAYERS[..3] {
        let dependencies = dependencies(name);
        for library in ["ratatui", "crossterm", "clap", "unicode-width"] {
            assert!(!dependencies.iter().any(|dependency| dependency == library), "{name} depends on {library}: drawing and flags belong to a frontend");
        }
    }
}

/// "The core stays portable." The brain has the loop, tools, events and session primitives:
/// no HTTP client, no configuration format, no terminal. A new dependency here is a decision.
/// Make it on purpose, and change this list with it.
#[test]
fn the_brain_depends_on_the_provider_layer_and_on_nothing_an_application_brings() {
    let expected = ["async-stream", "futures-core", "futures-util", "serde", "serde_json", "tau-ai", "thiserror", "tokio", "tokio-util", "uuid"];
    assert_eq!(dependencies("tau-agent"), expected);
}
