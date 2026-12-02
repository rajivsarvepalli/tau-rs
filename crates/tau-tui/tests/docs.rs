//! The interface's documentation, checked against the code where the two can drift apart.

#![allow(clippy::unwrap_used)]

use std::path::Path;

use tau_coding::config::Config;
use tau_tui::keys::{Keymap, actions, parse_key};
use tau_tui::theme::{BUILTIN_THEMES, color_names, parse_color, parse_theme};

fn doc(relative: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").join(relative);
    std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// The fenced `toml` blocks of a Markdown document.
fn toml_blocks(markdown: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut current: Option<String> = None;
    for line in markdown.lines() {
        match &mut current {
            None if line.trim() == "```toml" => current = Some(String::new()),
            None => {}
            Some(block) if line.trim() == "```" => blocks.push(std::mem::take(block)),
            Some(block) => {
                block.push_str(line);
                block.push('\n');
            }
        }
        if line.trim() == "```" {
            current = None;
        }
    }
    blocks
}

/// The words written in backticks in a piece of text.
fn backticked(text: &str) -> Vec<&str> {
    text.split('`').skip(1).step_by(2).collect()
}

#[test]
fn the_key_reference_lists_every_action_with_its_default() {
    let reference = doc("docs/reference/keybindings.md");
    let rows: Vec<Vec<&str>> = reference.lines().filter(|line| line.starts_with("| `")).map(|line| line.split('|').map(str::trim).collect()).collect();
    for (name, default, _) in actions() {
        let row = rows.iter().find(|row| row[1] == format!("`{name}`")).unwrap_or_else(|| panic!("the key reference has no row for {name}"));
        assert_eq!(parse_key(row[2]).unwrap(), parse_key(default).unwrap(), "the default of {name}");
    }
    let known: Vec<String> = actions().map(|(name, _, _)| format!("`{name}`")).collect();
    for row in &rows {
        assert!(known.iter().any(|name| name == row[1]), "{} is in the key reference but is not an action", row[1]);
    }
    // The examples of rebinding work as written, here and in the guide.
    for document in [reference, doc("docs/guides/tui.md"), doc("docs/reference/configuration.md")] {
        for block in toml_blocks(&document).iter().filter(|block| block.contains("[tui.keybindings]")) {
            let (config, _) = Config::parse(block, "docs").unwrap();
            let (_, problems) = Keymap::new(&config.tui.keybindings);
            assert!(problems.is_empty(), "{problems:?} in:\n{block}");
        }
    }
}

#[test]
fn the_theme_guide_describes_the_theme_format() {
    let guide = doc("docs/guides/themes.md");
    for name in color_names().into_iter().chain(BUILTIN_THEMES) {
        assert!(guide.contains(&format!("`{name}`")), "the theme guide does not mention {name}");
    }
    // The example theme is a theme.
    let examples: Vec<String> = toml_blocks(&guide).into_iter().filter(|block| block.contains("[colors]")).collect();
    assert!(!examples.is_empty());
    for example in examples {
        parse_theme("example", &example).unwrap();
    }
    // Every color word the guide offers is one a theme file may use.
    let paragraph = guide.split("\n\n").find(|paragraph| paragraph.starts_with("A color is")).unwrap();
    let words: Vec<&str> = backticked(paragraph).into_iter().filter(|word| *word != "#rrggbb").collect();
    assert!(words.len() > 10, "{words:?}");
    for word in words {
        assert!(parse_color(word).is_some(), "{word} is offered by the theme guide but is not a color");
    }
}
