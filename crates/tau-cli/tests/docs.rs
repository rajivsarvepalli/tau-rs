//! The command line reference, checked against the command line.

#![allow(clippy::unwrap_used)]

use std::path::Path;

use clap::CommandFactory;
use tau_cli::Cli;

fn doc(relative: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").join(relative);
    std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

#[test]
fn the_reference_names_every_option_and_command() {
    let reference = doc("docs/reference/cli.md");
    let command = Cli::command();
    for argument in command.get_arguments() {
        if let Some(long) = argument.get_long() {
            assert!(reference.contains(&format!("`--{long}")), "--{long} is missing from the command line reference");
        }
        if let Some(short) = argument.get_short() {
            assert!(reference.contains(&format!("`-{short}`")), "-{short} is missing from the command line reference");
        }
    }
    for subcommand in command.get_subcommands() {
        let name = subcommand.get_name();
        let row = reference
            .lines()
            .find(|line| line.starts_with(&format!("| `tau {name}")))
            .unwrap_or_else(|| panic!("tau {name} is missing from the command line reference"));
        for argument in subcommand.get_arguments() {
            if let Some(long) = argument.get_long() {
                assert!(row.contains(&format!("--{long}")), "tau {name} --{long} is missing from the command line reference");
            }
        }
    }
}

#[test]
fn the_reference_names_no_option_that_does_not_exist() {
    let reference = doc("docs/reference/cli.md");
    let command = Cli::command();
    let known: Vec<String> = command
        .get_arguments()
        .chain(command.get_subcommands().flat_map(|subcommand| subcommand.get_arguments()))
        .flat_map(|argument| argument.get_long().into_iter().chain(argument.get_all_aliases().unwrap_or_default()).map(str::to_owned).collect::<Vec<_>>())
        .chain(["help".to_owned(), "version".to_owned()])
        .collect();
    let is_option = |word: &&str| word.strip_prefix("--").is_some_and(|name| name.starts_with(|ch: char| ch.is_ascii_alphabetic()));
    for word in reference.split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '-')).filter(is_option) {
        assert!(known.iter().any(|long| long == &word[2..]), "the command line reference mentions {word}, which is not an option");
    }
}

#[test]
fn the_extension_guide_shows_the_main_function_tau_install_writes() {
    // The library's own documentation example is compiled; the guide must show the same calls.
    let guide = doc("docs/guides/extensions.md");
    for call in ["tau_cli::builtin_extensions()", "tau_cli::main_with(extensions)"] {
        assert!(guide.contains(call), "the extension guide does not show {call}");
        assert!(include_str!("../src/lib.rs").contains(call));
        assert!(include_str!("../src/install.rs").contains(call));
    }
}
