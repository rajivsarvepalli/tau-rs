//! Colors.
//!
//! The default theme uses only the terminal's own sixteen colors, so it follows whatever
//! palette the user has chosen, light or dark. The other built-in themes set exact colors.
//! A user theme is a TOML file in `~/.tau/themes` (or a trusted project's `.tau/themes`) that
//! names a base theme and overrides the colors it wants to change.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use ratatui::style::Color;
use serde::Deserialize;

/// The colors of the interface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Theme {
    pub name: String,
    pub text: Color,
    /// Secondary text: hints, timestamps, tool output.
    pub muted: Color,
    /// The prompt marker, the spinner, selected items.
    pub accent: Color,
    pub user: Color,
    pub thinking: Color,
    pub tool: Color,
    pub success: Color,
    pub warning: Color,
    pub error: Color,
    pub heading: Color,
    pub code: Color,
    pub link: Color,
    pub border: Color,
    pub selection_background: Color,
    pub selection_text: Color,
}

impl Theme {
    /// The terminal's own colors.
    pub fn ansi() -> Self {
        Self {
            name: "ansi".to_owned(),
            text: Color::Reset,
            muted: Color::DarkGray,
            accent: Color::Cyan,
            user: Color::Blue,
            thinking: Color::DarkGray,
            tool: Color::Cyan,
            success: Color::Green,
            warning: Color::Yellow,
            error: Color::Red,
            heading: Color::Magenta,
            code: Color::Yellow,
            link: Color::Blue,
            border: Color::DarkGray,
            selection_background: Color::Blue,
            selection_text: Color::White,
        }
    }

    pub fn dark() -> Self {
        Self {
            name: "dark".to_owned(),
            text: Color::Rgb(0xe6, 0xe8, 0xeb),
            muted: Color::Rgb(0x8b, 0x94, 0x9e),
            accent: Color::Rgb(0x79, 0xb0, 0xff),
            user: Color::Rgb(0x9c, 0xc4, 0xff),
            thinking: Color::Rgb(0x7d, 0x85, 0x90),
            tool: Color::Rgb(0x56, 0xd4, 0xdd),
            success: Color::Rgb(0x7e, 0xe7, 0x87),
            warning: Color::Rgb(0xe3, 0xb3, 0x41),
            error: Color::Rgb(0xff, 0x7b, 0x72),
            heading: Color::Rgb(0xd2, 0xa8, 0xff),
            code: Color::Rgb(0xf0, 0xc6, 0x74),
            link: Color::Rgb(0x79, 0xb0, 0xff),
            border: Color::Rgb(0x3b, 0x41, 0x4a),
            selection_background: Color::Rgb(0x1f, 0x4b, 0x8f),
            selection_text: Color::Rgb(0xff, 0xff, 0xff),
        }
    }

    pub fn light() -> Self {
        Self {
            name: "light".to_owned(),
            text: Color::Rgb(0x1f, 0x23, 0x28),
            muted: Color::Rgb(0x6b, 0x72, 0x80),
            accent: Color::Rgb(0x1f, 0x5f, 0xd6),
            user: Color::Rgb(0x1f, 0x5f, 0xd6),
            thinking: Color::Rgb(0x7a, 0x82, 0x8e),
            tool: Color::Rgb(0x0b, 0x7a, 0x86),
            success: Color::Rgb(0x1a, 0x7f, 0x37),
            warning: Color::Rgb(0x9a, 0x67, 0x00),
            error: Color::Rgb(0xb4, 0x23, 0x18),
            heading: Color::Rgb(0x6f, 0x42, 0xc1),
            code: Color::Rgb(0x95, 0x38, 0x00),
            link: Color::Rgb(0x1f, 0x5f, 0xd6),
            border: Color::Rgb(0xd0, 0xd4, 0xda),
            selection_background: Color::Rgb(0xcf, 0xe0, 0xff),
            selection_text: Color::Rgb(0x1f, 0x23, 0x28),
        }
    }

    /// Pure white on a dark terminal, and colors that stand well apart.
    pub fn high_contrast() -> Self {
        Self {
            name: "high-contrast".to_owned(),
            text: Color::Rgb(0xff, 0xff, 0xff),
            muted: Color::Rgb(0xd0, 0xd0, 0xd0),
            accent: Color::Rgb(0xff, 0xb4, 0x54),
            user: Color::Rgb(0x00, 0xb7, 0xff),
            thinking: Color::Rgb(0xd0, 0xd0, 0xd0),
            tool: Color::Rgb(0xff, 0xd0, 0x00),
            success: Color::Rgb(0x9c, 0xff, 0xb1),
            warning: Color::Rgb(0xff, 0xd0, 0x00),
            error: Color::Rgb(0xff, 0x4f, 0x4f),
            heading: Color::Rgb(0xff, 0xb4, 0x54),
            code: Color::Rgb(0x7f, 0xff, 0xd4),
            link: Color::Rgb(0x80, 0xd8, 0xff),
            border: Color::Rgb(0x88, 0x88, 0x88),
            selection_background: Color::Rgb(0x7f, 0xff, 0xd4),
            selection_text: Color::Rgb(0x00, 0x00, 0x00),
        }
    }

    pub fn builtin(name: &str) -> Option<Self> {
        match name {
            "ansi" => Some(Self::ansi()),
            "dark" => Some(Self::dark()),
            "light" => Some(Self::light()),
            "high-contrast" => Some(Self::high_contrast()),
            _ => None,
        }
    }

    fn slot(&mut self, key: &str) -> Option<&mut Color> {
        COLORS.iter().find(|(name, _)| *name == key).map(|(_, slot)| slot(self))
    }
}

type ColorSlot = fn(&mut Theme) -> &mut Color;

/// Every color of a theme, by the name a theme file uses for it.
const COLORS: [(&str, ColorSlot); 15] = [
    ("text", |theme| &mut theme.text),
    ("muted", |theme| &mut theme.muted),
    ("accent", |theme| &mut theme.accent),
    ("user", |theme| &mut theme.user),
    ("thinking", |theme| &mut theme.thinking),
    ("tool", |theme| &mut theme.tool),
    ("success", |theme| &mut theme.success),
    ("warning", |theme| &mut theme.warning),
    ("error", |theme| &mut theme.error),
    ("heading", |theme| &mut theme.heading),
    ("code", |theme| &mut theme.code),
    ("link", |theme| &mut theme.link),
    ("border", |theme| &mut theme.border),
    ("selection_background", |theme| &mut theme.selection_background),
    ("selection_text", |theme| &mut theme.selection_text),
];

/// The names of the colors a theme file can set.
pub fn color_names() -> Vec<&'static str> {
    COLORS.iter().map(|(name, _)| *name).collect()
}

pub const BUILTIN_THEMES: [&str; 4] = ["ansi", "dark", "light", "high-contrast"];

/// `#rrggbb`, or the name of one of the terminal's colors.
pub fn parse_color(value: &str) -> Option<Color> {
    let value = value.trim().to_lowercase();
    if let Some(hex) = value.strip_prefix('#') {
        if hex.len() != 6 {
            return None;
        }
        let part = |index: usize| u8::from_str_radix(&hex[index..index + 2], 16).ok();
        return Some(Color::Rgb(part(0)?, part(2)?, part(4)?));
    }
    Some(match value.as_str() {
        "default" | "reset" => Color::Reset,
        "black" => Color::Black,
        "red" => Color::Red,
        "green" => Color::Green,
        "yellow" => Color::Yellow,
        "blue" => Color::Blue,
        "magenta" => Color::Magenta,
        "cyan" => Color::Cyan,
        "gray" | "grey" => Color::Gray,
        "darkgray" | "darkgrey" | "dark_gray" => Color::DarkGray,
        "lightred" | "light_red" => Color::LightRed,
        "lightgreen" | "light_green" => Color::LightGreen,
        "lightyellow" | "light_yellow" => Color::LightYellow,
        "lightblue" | "light_blue" => Color::LightBlue,
        "lightmagenta" | "light_magenta" => Color::LightMagenta,
        "lightcyan" | "light_cyan" => Color::LightCyan,
        "white" => Color::White,
        _ => return None,
    })
}

#[derive(Debug, Deserialize)]
struct ThemeFile {
    #[serde(default)]
    base: Option<String>,
    #[serde(default)]
    colors: BTreeMap<String, String>,
}

/// Parse a theme file. `name` is the theme's name: the file's stem.
pub fn parse_theme(name: &str, text: &str) -> Result<Theme, String> {
    let file: ThemeFile = toml::from_str(text).map_err(|error| format!("theme {name}: {error}"))?;
    let base = file.base.as_deref().unwrap_or("ansi");
    let mut theme = Theme::builtin(base).ok_or_else(|| format!("theme {name}: unknown base theme {base}; use one of {}", BUILTIN_THEMES.join(", ")))?;
    theme.name = name.to_owned();
    for (key, value) in &file.colors {
        let color = parse_color(value).ok_or_else(|| format!("theme {name}: {key} = {value:?} is not a color; write #rrggbb or a color name"))?;
        *theme.slot(key).ok_or_else(|| format!("theme {name}: unknown color {key}"))? = color;
    }
    Ok(theme)
}

/// The themes available: the built-in ones, then every `*.toml` in the directories, later
/// directories winning. Files that cannot be used are reported and skipped.
pub fn load_themes(directories: &[PathBuf]) -> (Vec<Theme>, Vec<String>) {
    let mut themes: Vec<Theme> = BUILTIN_THEMES.iter().filter_map(|name| Theme::builtin(name)).collect();
    let mut problems = Vec::new();
    for directory in directories {
        let Ok(entries) = std::fs::read_dir(directory) else { continue };
        let mut files: Vec<PathBuf> =
            entries.flatten().map(|entry| entry.path()).filter(|path| path.extension().is_some_and(|extension| extension == "toml")).collect();
        files.sort();
        for file in files {
            let name = file.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default();
            match std::fs::read_to_string(&file).map_err(|error| format!("theme {name}: {error}")).and_then(|text| parse_theme(&name, &text)) {
                Ok(theme) => {
                    themes.retain(|existing| existing.name != theme.name);
                    themes.push(theme);
                }
                Err(problem) => problems.push(problem),
            }
        }
    }
    (themes, problems)
}

/// The directories themes are read from.
pub fn theme_directories(home: &Path, project: Option<&Path>) -> Vec<PathBuf> {
    let mut directories = vec![home.join("themes")];
    directories.extend(project.map(|project| project.join(".tau").join("themes")));
    directories
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_are_hex_or_named() {
        assert_eq!(parse_color("#1f2328"), Some(Color::Rgb(0x1f, 0x23, 0x28)));
        assert_eq!(parse_color(" Cyan "), Some(Color::Cyan));
        assert_eq!(parse_color("default"), Some(Color::Reset));
        assert_eq!(parse_color("#fff"), None);
        assert_eq!(parse_color("chartreuse"), None);
    }

    #[test]
    fn a_theme_file_overrides_part_of_a_base_theme() {
        let theme = parse_theme("mine", "base = \"dark\"\n[colors]\naccent = \"#ff0000\"\nmuted = \"gray\"\n").unwrap();
        assert_eq!(theme.name, "mine");
        assert_eq!(theme.accent, Color::Rgb(0xff, 0, 0));
        assert_eq!(theme.muted, Color::Gray);
        assert_eq!(theme.text, Theme::dark().text);
        assert!(parse_theme("bad", "[colors]\naccent = \"nope\"\n").unwrap_err().contains("is not a color"));
        assert!(parse_theme("bad", "[colors]\nglow = \"red\"\n").unwrap_err().contains("unknown color glow"));
        assert!(parse_theme("bad", "base = \"neon\"\n").unwrap_err().contains("unknown base theme"));
    }

    #[test]
    fn user_themes_join_the_built_in_ones_and_bad_files_are_reported() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("ocean.toml"), "base = \"dark\"\n[colors]\naccent = \"#00aaff\"\n").unwrap();
        std::fs::write(directory.path().join("broken.toml"), "[colors]\naccent = 3\n").unwrap();
        std::fs::write(directory.path().join("dark.toml"), "base = \"light\"\n").unwrap();
        let (themes, problems) = load_themes(&[directory.path().to_path_buf(), directory.path().join("missing")]);
        let names: Vec<&str> = themes.iter().map(|theme| theme.name.as_str()).collect();
        assert_eq!(names, ["ansi", "light", "high-contrast", "dark", "ocean"]);
        assert_eq!(themes[3].text, Theme::light().text, "a user theme may replace a built-in one");
        assert_eq!(problems.len(), 1);
    }
}
