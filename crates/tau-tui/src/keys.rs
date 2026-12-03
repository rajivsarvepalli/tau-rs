//! Key bindings: which key does what, and how a user changes that.
//!
//! Bindings are data. `[tui.keybindings]` in `config.toml` maps an action name to a key such
//! as `ctrl+t`, `alt+enter` or `f2`.

use std::collections::BTreeMap;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// Something a key can do outside the text editing itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Submit,
    Newline,
    /// Send as a follow-up while the agent works; a new line otherwise.
    FollowUp,
    Interrupt,
    /// Clear the prompt; with an empty prompt, stop the agent or get ready to quit.
    Clear,
    Quit,
    ToggleThinking,
    ToggleToolOutput,
    NextModel,
    PreviousModel,
    NextThinkingLevel,
    ResumeSession,
    CommandMenu,
    ScrollUp,
    ScrollDown,
    ScrollTop,
    ScrollBottom,
    Redraw,
    /// In the list of suggestions: take the highlighted one.
    AcceptCompletion,
    CompletionNext,
    CompletionPrevious,
}

impl Action {
    /// Whether the action belongs to the list of suggestions. Its key is an ordinary key
    /// while the list is closed.
    fn is_for_suggestions(self) -> bool {
        matches!(self, Self::AcceptCompletion | Self::CompletionNext | Self::CompletionPrevious)
    }
}

const ACTIONS: [(&str, Action, &str, &str); 21] = [
    ("submit", Action::Submit, "enter", "send the prompt (while Tau works: steer it)"),
    ("newline", Action::Newline, "shift+enter", "new line (Ctrl+J always works too)"),
    ("follow_up", Action::FollowUp, "alt+enter", "send as a follow-up while Tau works; otherwise a new line"),
    ("interrupt", Action::Interrupt, "esc", "interrupt Tau"),
    ("clear", Action::Clear, "ctrl+c", "clear the prompt; twice on an empty prompt to quit"),
    ("quit", Action::Quit, "ctrl+d", "quit, when the prompt is empty"),
    ("toggle_thinking", Action::ToggleThinking, "ctrl+t", "show or hide thinking"),
    ("toggle_tool_output", Action::ToggleToolOutput, "ctrl+o", "show tool output and summaries in full"),
    ("next_model", Action::NextModel, "ctrl+p", "next favorite model"),
    ("previous_model", Action::PreviousModel, "alt+p", "previous favorite model"),
    ("next_thinking_level", Action::NextThinkingLevel, "shift+tab", "next thinking level"),
    ("resume_session", Action::ResumeSession, "ctrl+r", "resume a session"),
    ("command_menu", Action::CommandMenu, "ctrl+k", "list the commands"),
    ("scroll_up", Action::ScrollUp, "pageup", "scroll up"),
    ("scroll_down", Action::ScrollDown, "pagedown", "scroll down"),
    ("scroll_top", Action::ScrollTop, "ctrl+home", "jump to the start"),
    ("scroll_bottom", Action::ScrollBottom, "ctrl+end", "jump to the end"),
    ("redraw", Action::Redraw, "ctrl+l", "redraw the screen"),
    ("accept_completion", Action::AcceptCompletion, "tab", "take the highlighted suggestion"),
    ("completion_next", Action::CompletionNext, "down", "the next suggestion"),
    ("completion_previous", Action::CompletionPrevious, "up", "the previous suggestion"),
];

/// Every action that can be bound: its name in `[tui.keybindings]`, its default key, and
/// what it does.
pub fn actions() -> impl Iterator<Item = (&'static str, &'static str, &'static str)> {
    ACTIONS.iter().map(|(name, _, default, what)| (*name, *default, *what))
}

/// A key with its modifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Key {
    pub code: KeyCode,
    pub modifiers: KeyModifiers,
}

impl Key {
    /// The key of a terminal event, with the modifiers that matter.
    pub fn of(event: &KeyEvent) -> Self {
        let mut modifiers = event.modifiers & (KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT);
        let code = match event.code {
            // Shift+Tab arrives as its own key code.
            KeyCode::BackTab => {
                modifiers |= KeyModifiers::SHIFT;
                KeyCode::Tab
            }
            KeyCode::Char(ch) => {
                // Shift is part of the character itself. The fold is the same one `parse_key`
                // runs the written form through (`str::to_lowercase`), so a key with a
                // non-ASCII letter matches a binding however it is pressed or written.
                modifiers -= KeyModifiers::SHIFT;
                KeyCode::Char(ch.to_lowercase().next().unwrap_or(ch))
            }
            code => code,
        };
        Self { code, modifiers }
    }
}

/// The canonical spelling of a key, in the form [`parse_key`] accepts.
///
/// Not [`label`], which spells for a human reading `/hotkeys` (`Ctrl+O`, `A`): an extension names a
/// key the way a person writes it under `[tui.keybindings]`, and one spelling for both is the whole
/// reason this function exists. A round-trip test keeps them from drifting.
fn spell(key: &Key) -> String {
    let mut parts = Vec::new();
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        parts.push("ctrl");
    }
    if key.modifiers.contains(KeyModifiers::ALT) {
        parts.push("alt");
    }
    // `Key::of` and `parse_key` both take shift off a character key -- it is part of the character
    // -- so a spelled key never carries it, and `shift+t` and `t` stay the same key.
    if key.modifiers.contains(KeyModifiers::SHIFT) && !matches!(key.code, KeyCode::Char(_)) {
        parts.push("shift");
    }
    let name = match key.code {
        KeyCode::Char(' ') => "space",
        KeyCode::Enter => "enter",
        KeyCode::Esc => "esc",
        KeyCode::Tab => "tab",
        KeyCode::Backspace => "backspace",
        KeyCode::Delete => "delete",
        KeyCode::Up => "up",
        KeyCode::Down => "down",
        KeyCode::Left => "left",
        KeyCode::Right => "right",
        KeyCode::Home => "home",
        KeyCode::End => "end",
        KeyCode::PageUp => "pageup",
        KeyCode::PageDown => "pagedown",
        KeyCode::Insert => "insert",
        // The sign that joins the parts of a key cannot stand for itself.
        KeyCode::Char('+') => "plus",
        KeyCode::F(number) => return if parts.is_empty() { format!("f{number}") } else { format!("{}+f{number}", parts.join("+")) },
        KeyCode::Char(ch) => {
            // A key that types something spells as the character it types, lowercased the same way
            // `Key::of` folds what arrives.
            let folded = ch.to_lowercase().next().unwrap_or(ch);
            return if parts.is_empty() { folded.to_string() } else { format!("{}+{folded}", parts.join("+")) };
        }
        other => {
            return if parts.is_empty() { format!("{other:?}").to_lowercase() } else { format!("{}+{}", parts.join("+"), format!("{other:?}").to_lowercase()) };
        }
    };
    parts.push(name);
    parts.join("+")
}

/// A key event as an extension sees it: the same spelling `/hotkeys` shows and
/// `[tui.keybindings]` accepts, so a person can bind a key and name it to an extension in one
/// breath. `Key::of` runs first, which is what makes the two agree on shift and on letters that
/// arrive folded.
pub fn view_of(event: &KeyEvent) -> tau_coding::extensions::KeyEventView {
    let key = Key::of(event);
    let character = match key.code {
        KeyCode::Char(ch) => Some(ch),
        _ => None,
    };
    tau_coding::extensions::KeyEventView {
        key: spell(&key),
        character,
        control: key.modifiers.contains(KeyModifiers::CONTROL),
        alt: key.modifiers.contains(KeyModifiers::ALT),
        shift: key.modifiers.contains(KeyModifiers::SHIFT),
    }
}

/// Parse a key written as `ctrl+t`, `alt+enter`, `shift+tab`, `f5`, `pageup`.
pub fn parse_key(text: &str) -> Result<Key, String> {
    let mut modifiers = KeyModifiers::NONE;
    let lower = text.trim().to_lowercase();
    let mut parts: Vec<&str> = lower.split('+').map(str::trim).collect();
    let name = parts.pop().filter(|name| !name.is_empty()).ok_or_else(|| format!("{text:?} is not a key"))?;
    for part in parts {
        modifiers |= match part {
            "ctrl" | "control" => KeyModifiers::CONTROL,
            "alt" | "option" | "meta" => KeyModifiers::ALT,
            "shift" => KeyModifiers::SHIFT,
            other => return Err(format!("{other:?} in {text:?} is not a modifier; use ctrl, alt or shift")),
        };
    }
    let code = match name {
        "enter" | "return" => KeyCode::Enter,
        "esc" | "escape" => KeyCode::Esc,
        "tab" => KeyCode::Tab,
        "space" => KeyCode::Char(' '),
        "backspace" => KeyCode::Backspace,
        "delete" | "del" => KeyCode::Delete,
        // The sign that joins the parts of a key cannot stand for itself.
        "plus" => KeyCode::Char('+'),
        "up" => KeyCode::Up,
        "down" => KeyCode::Down,
        "left" => KeyCode::Left,
        "right" => KeyCode::Right,
        "home" => KeyCode::Home,
        "end" => KeyCode::End,
        "pageup" | "pgup" => KeyCode::PageUp,
        "pagedown" | "pgdn" => KeyCode::PageDown,
        name if name.chars().count() == 1 => KeyCode::Char(name.chars().next().unwrap_or(' ')),
        name => match name.strip_prefix('f').and_then(|number| number.parse::<u8>().ok()) {
            Some(number @ 1..=12) => KeyCode::F(number),
            _ => return Err(format!("{name:?} in {text:?} is not a key")),
        },
    };
    // Shift is part of a character itself, and is taken off a character key that is pressed
    // too: `shift+t` names the key `t`.
    if matches!(code, KeyCode::Char(_)) {
        modifiers -= KeyModifiers::SHIFT;
    }
    Ok(Key { code, modifiers })
}

/// Parse the key of a binding. A key that types a character cannot be bound by itself:
/// typing that character would stop working.
fn bindable_key(text: &str) -> Result<Key, String> {
    let key = parse_key(text)?;
    if matches!(key.code, KeyCode::Char(_)) && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) {
        return Err(format!("{text:?} types a character, so it cannot be bound by itself; put ctrl or alt in front of it"));
    }
    Ok(key)
}

/// The bindings in effect.
#[derive(Debug, Clone)]
pub struct Keymap {
    bindings: Vec<(Key, Action)>,
}

/// A key the way a person reads it: `Ctrl+C`, `Shift+Tab`, `F5`, `Space`.
fn label(key: &Key) -> String {
    let mut parts = Vec::new();
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        parts.push("Ctrl".to_owned());
    }
    if key.modifiers.contains(KeyModifiers::ALT) {
        parts.push("Alt".to_owned());
    }
    if key.modifiers.contains(KeyModifiers::SHIFT) {
        parts.push("Shift".to_owned());
    }
    parts.push(match key.code {
        KeyCode::Char(' ') => "Space".to_owned(),
        KeyCode::Char(ch) => ch.to_uppercase().to_string(),
        KeyCode::F(number) => format!("F{number}"),
        code => format!("{code:?}"),
    });
    parts.join("+")
}

/// Ctrl+J is a line feed in every terminal: a new line that needs no special protocol.
const LINE_FEED: Key = Key { code: KeyCode::Char('j'), modifiers: KeyModifiers::CONTROL };

impl Keymap {
    /// The default bindings with the user's changes. Changes that cannot be used are
    /// reported and ignored: the action keeps its default key.
    pub fn new(overrides: &BTreeMap<String, String>) -> (Self, Vec<String>) {
        let mut problems = Vec::new();
        let default_key = |default: &str| parse_key(default).unwrap_or(Key { code: KeyCode::Null, modifiers: KeyModifiers::NONE });
        // The key of each action, and whether the user chose it.
        let mut bindings: Vec<(Key, Action, bool)> = Vec::new();
        for (name, action, default, _) in ACTIONS {
            let chosen = overrides.get(name).map(|text| {
                bindable_key(text).and_then(|key| {
                    // Outside the list of suggestions this key never reaches a binding.
                    let taken = key == LINE_FEED && !action.is_for_suggestions() && action != Action::Newline;
                    if taken { Err(format!("{text:?} always starts a new line, so it cannot do anything else")) } else { Ok(key) }
                })
            });
            match chosen {
                Some(Ok(key)) => bindings.push((key, action, true)),
                Some(Err(problem)) => {
                    problems.push(format!("tui.keybindings.{name}: {problem}"));
                    bindings.push((default_key(default), action, false));
                }
                None => bindings.push((default_key(default), action, false)),
            }
        }
        // A key does one thing: of two actions on one key only the first would ever happen.
        // So a chosen key that another action has is refused. (An action of the list of
        // suggestions and one outside it can share a key: they are never both in reach.)
        loop {
            let clash = (0..bindings.len()).rev().find_map(|later| {
                let (key, action, chosen) = bindings[later];
                let other = bindings
                    .iter()
                    .position(|(other_key, other, _)| *other != action && *other_key == key && other.is_for_suggestions() == action.is_for_suggestions())?;
                // Of two that were both chosen, the later one in the table gives way.
                let gives_way = if chosen && (!bindings[other].2 || other < later) { later } else { other };
                bindings[gives_way].2.then_some((gives_way, if gives_way == later { other } else { later }))
            });
            let Some((refused, holder)) = clash else { break };
            let (name, _, default, _) = ACTIONS[refused];
            let written = overrides.get(name).map_or("", String::as_str);
            problems.push(format!("tui.keybindings.{name}: {written:?} is the key for {}; give that action another key first", ACTIONS[holder].0));
            bindings[refused] = (default_key(default), bindings[refused].1, false);
        }
        for name in overrides.keys().filter(|name| !ACTIONS.iter().any(|(known, ..)| known == name)) {
            let known: Vec<&str> = ACTIONS.iter().map(|(name, ..)| *name).collect();
            problems.push(format!("tui.keybindings.{name}: unknown action; the actions are {}", known.join(", ")));
        }
        (Self { bindings: bindings.into_iter().map(|(key, action, _)| (key, action)).collect() }, problems)
    }

    pub fn action(&self, event: &KeyEvent) -> Option<Action> {
        let key = Key::of(event);
        if key == LINE_FEED {
            return Some(Action::Newline);
        }
        self.bindings.iter().find(|(bound, action)| *bound == key && !action.is_for_suggestions()).map(|(_, action)| *action)
    }

    /// What a key does in the list of suggestions, if it does something there. These
    /// bindings come first while the list is open.
    pub fn suggestion_action(&self, event: &KeyEvent) -> Option<Action> {
        let key = Key::of(event);
        self.bindings.iter().find(|(bound, action)| *bound == key && action.is_for_suggestions()).map(|(_, action)| *action)
    }

    /// The key bound to one action, written the way a person reads it (`Ctrl+C`, `F5`).
    pub fn key_for(&self, action: Action) -> String {
        self.bindings.iter().find(|(_, bound)| *bound == action).map_or_else(|| "(none)".to_owned(), |(key, _)| label(key))
    }

    /// The bindings as text, for `/hotkeys`.
    pub fn describe(&self) -> String {
        let mut lines = vec!["Keys:".to_owned()];
        for ((key, _), (_, _, _, what)) in self.bindings.iter().zip(ACTIONS) {
            lines.push(format!("  {:<14} {what}", label(key)));
        }
        lines.push("  Up / Down      earlier and later prompts, when no suggestions are shown".to_owned());
        lines.push("  @              complete a file path; / completes a command".to_owned());
        lines.push("  !cmd, !!cmd    run a shell command: shown to the model, or kept private".to_owned());
        lines.push("Change them under [tui.keybindings] in config.toml.".to_owned());
        lines.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn keys_are_written_the_way_people_say_them() {
        assert_eq!(parse_key("Ctrl+T").unwrap(), Key { code: KeyCode::Char('t'), modifiers: KeyModifiers::CONTROL });
        assert_eq!(parse_key("alt + enter").unwrap(), Key { code: KeyCode::Enter, modifiers: KeyModifiers::ALT });
        assert_eq!(parse_key("shift+tab").unwrap(), Key { code: KeyCode::Tab, modifiers: KeyModifiers::SHIFT });
        assert_eq!(parse_key("f5").unwrap().code, KeyCode::F(5));
        assert_eq!(parse_key("pgup").unwrap().code, KeyCode::PageUp);
        assert!(parse_key("hyper+x").unwrap_err().contains("not a modifier"));
        assert!(parse_key("ctrl+").is_err());
        assert!(parse_key("f99").is_err());
        // Shift with a character is that character, as it is for a key that is pressed.
        assert_eq!(parse_key("shift+t").unwrap(), parse_key("t").unwrap());
        assert_eq!(parse_key("ctrl+shift+t").unwrap(), parse_key("ctrl+t").unwrap());
    }

    #[test]
    fn a_key_that_types_a_character_cannot_be_bound_by_itself() {
        for written in ["t", "shift+t", "space", "/"] {
            let overrides = BTreeMap::from([("toggle_thinking".to_owned(), written.to_owned())]);
            let (keymap, problems) = Keymap::new(&overrides);
            assert_eq!(problems.len(), 1, "{written}: {problems:?}");
            assert!(problems[0].starts_with("tui.keybindings.toggle_thinking: ") && problems[0].contains("types a character"), "{problems:?}");
            // Typing still types, and the default key still does what it did.
            assert_eq!(keymap.action(&press(KeyCode::Char('t'), KeyModifiers::NONE)), None);
            assert_eq!(keymap.action(&press(KeyCode::Char('T'), KeyModifiers::SHIFT)), None);
            assert_eq!(keymap.action(&press(KeyCode::Char('t'), KeyModifiers::CONTROL)), Some(Action::ToggleThinking));
        }
        let overrides = BTreeMap::from([("toggle_thinking".to_owned(), "alt+shift+t".to_owned())]);
        let (keymap, problems) = Keymap::new(&overrides);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(keymap.action(&press(KeyCode::Char('T'), KeyModifiers::ALT | KeyModifiers::SHIFT)), Some(Action::ToggleThinking));
    }

    #[test]
    fn a_key_does_one_thing() {
        let keymap_of = |pairs: &[(&str, &str)]| Keymap::new(&pairs.iter().map(|(name, key)| ((*name).to_owned(), (*key).to_owned())).collect());
        let ctrl = |ch: char| press(KeyCode::Char(ch), KeyModifiers::CONTROL);
        // No two defaults share a key, so nothing is reported for a keymap nobody changed.
        assert!(Keymap::new(&BTreeMap::new()).1.is_empty());

        // The key of another action: refused, said, and both actions keep their keys.
        let (keymap, problems) = keymap_of(&[("toggle_thinking", "ctrl+c")]);
        assert_eq!(problems, ["tui.keybindings.toggle_thinking: \"ctrl+c\" is the key for clear; give that action another key first"]);
        assert_eq!((keymap.action(&ctrl('c')), keymap.action(&ctrl('t'))), (Some(Action::Clear), Some(Action::ToggleThinking)));

        // Once the other action has another key, the key is free. Two actions can swap.
        let (keymap, problems) = keymap_of(&[("toggle_thinking", "ctrl+c"), ("clear", "ctrl+x")]);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!((keymap.action(&ctrl('c')), keymap.action(&ctrl('x'))), (Some(Action::ToggleThinking), Some(Action::Clear)));
        let (keymap, problems) = keymap_of(&[("toggle_thinking", "ctrl+o"), ("toggle_tool_output", "ctrl+t")]);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!((keymap.action(&ctrl('o')), keymap.action(&ctrl('t'))), (Some(Action::ToggleThinking), Some(Action::ToggleToolOutput)));

        // Two actions given the same key: the first in the table has it.
        let (keymap, problems) = keymap_of(&[("toggle_thinking", "f2"), ("redraw", "f2")]);
        assert_eq!(problems, ["tui.keybindings.redraw: \"f2\" is the key for toggle_thinking; give that action another key first"]);
        assert_eq!(keymap.action(&press(KeyCode::F(2), KeyModifiers::NONE)), Some(Action::ToggleThinking));
        assert_eq!(keymap.action(&ctrl('l')), Some(Action::Redraw));

        // Ctrl+J starts a new line whatever is bound to it, so nothing else can be.
        let (keymap, problems) = keymap_of(&[("toggle_thinking", "ctrl+j"), ("newline", "ctrl+j"), ("accept_completion", "ctrl+j")]);
        assert_eq!(problems, ["tui.keybindings.toggle_thinking: \"ctrl+j\" always starts a new line, so it cannot do anything else"]);
        assert_eq!((keymap.action(&ctrl('j')), keymap.action(&ctrl('t'))), (Some(Action::Newline), Some(Action::ToggleThinking)));
        assert_eq!(keymap.suggestion_action(&ctrl('j')), Some(Action::AcceptCompletion));
    }

    #[test]
    fn defaults_apply_and_overrides_replace_them() {
        let (keymap, problems) = Keymap::new(&BTreeMap::new());
        assert!(problems.is_empty());
        assert_eq!(keymap.action(&press(KeyCode::Enter, KeyModifiers::NONE)), Some(Action::Submit));
        assert_eq!(keymap.action(&press(KeyCode::Enter, KeyModifiers::SHIFT)), Some(Action::Newline));
        assert_eq!(keymap.action(&press(KeyCode::Char('j'), KeyModifiers::CONTROL)), Some(Action::Newline));
        assert_eq!(keymap.action(&press(KeyCode::BackTab, KeyModifiers::SHIFT)), Some(Action::NextThinkingLevel));
        assert_eq!(keymap.action(&press(KeyCode::Char('T'), KeyModifiers::CONTROL | KeyModifiers::SHIFT)), Some(Action::ToggleThinking));
        assert_eq!(keymap.action(&press(KeyCode::Char('x'), KeyModifiers::NONE)), None);
        // The keys of the list of suggestions are ordinary keys everywhere else.
        assert_eq!(keymap.action(&press(KeyCode::Up, KeyModifiers::NONE)), None);
        assert_eq!(keymap.suggestion_action(&press(KeyCode::Up, KeyModifiers::NONE)), Some(Action::CompletionPrevious));
        assert_eq!(keymap.suggestion_action(&press(KeyCode::Tab, KeyModifiers::NONE)), Some(Action::AcceptCompletion));
        assert_eq!(keymap.suggestion_action(&press(KeyCode::Enter, KeyModifiers::NONE)), None);

        let overrides =
            BTreeMap::from([("toggle_thinking".to_owned(), "f2".to_owned()), ("quit".to_owned(), "banana+q".to_owned()), ("fly".to_owned(), "f3".to_owned())]);
        let (keymap, problems) = Keymap::new(&overrides);
        assert_eq!(keymap.action(&press(KeyCode::F(2), KeyModifiers::NONE)), Some(Action::ToggleThinking));
        assert_eq!(keymap.action(&press(KeyCode::Char('t'), KeyModifiers::CONTROL)), None);
        assert_eq!(keymap.action(&press(KeyCode::Char('d'), KeyModifiers::CONTROL)), Some(Action::Quit), "a bad override keeps the default");
        assert_eq!(problems.len(), 2);
        assert!(keymap.describe().contains("F2             show or hide thinking"));
        // The sign that joins the parts of a key is written as a word.
        assert_eq!(parse_key("ctrl+plus").unwrap(), Key { code: KeyCode::Char('+'), modifiers: KeyModifiers::CONTROL });
        // A key may do one thing in the list of suggestions and another outside it.
        let overrides = BTreeMap::from([("accept_completion".to_owned(), "ctrl+t".to_owned())]);
        let (keymap, problems) = Keymap::new(&overrides);
        assert!(problems.is_empty());
        let ctrl_t = press(KeyCode::Char('t'), KeyModifiers::CONTROL);
        assert_eq!((keymap.suggestion_action(&ctrl_t), keymap.action(&ctrl_t)), (Some(Action::AcceptCompletion), Some(Action::ToggleThinking)));
        assert_eq!(keymap.suggestion_action(&press(KeyCode::Tab, KeyModifiers::NONE)), None);
    }
}

#[cfg(test)]
mod spell_tests {
    #![allow(clippy::unwrap_used)]

    use super::{Key, KeyCode, KeyEvent, KeyModifiers, parse_key, spell};
    use crossterm::event::KeyEventKind;

    fn pressed(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent { code, modifiers, kind: KeyEventKind::Press, state: crossterm::event::KeyEventState::NONE }
    }

    #[test]
    fn every_spelled_key_parses_back_to_the_key_it_came_from() {
        // The property, rather than a list of expected strings: what an extension is handed and
        // what a person writes under `[tui.keybindings]` have to name the same key, and the only
        // way to be sure two functions agree is to run one's output through the other.
        let cases = [
            pressed(KeyCode::Char('a'), KeyModifiers::NONE),
            pressed(KeyCode::Char('A'), KeyModifiers::SHIFT),
            pressed(KeyCode::Char('o'), KeyModifiers::CONTROL),
            pressed(KeyCode::Char('O'), KeyModifiers::CONTROL | KeyModifiers::SHIFT),
            pressed(KeyCode::Char('p'), KeyModifiers::ALT),
            pressed(KeyCode::Char(' '), KeyModifiers::NONE),
            pressed(KeyCode::Char('+'), KeyModifiers::NONE),
            pressed(KeyCode::Enter, KeyModifiers::NONE),
            pressed(KeyCode::Esc, KeyModifiers::NONE),
            pressed(KeyCode::BackTab, KeyModifiers::NONE),
            pressed(KeyCode::F(5), KeyModifiers::NONE),
            pressed(KeyCode::F(2), KeyModifiers::CONTROL),
            pressed(KeyCode::PageDown, KeyModifiers::NONE),
            pressed(KeyCode::Up, KeyModifiers::SHIFT),
        ];
        for event in cases {
            let key = Key::of(&event);
            let spelled = spell(&key);
            let again = parse_key(&spelled).unwrap_or_else(|error| panic!("{spelled:?} from {key:?} does not parse: {error}"));
            assert_eq!(again, key, "{key:?} spelled {spelled:?} parsed back as {again:?}");
        }
    }

    #[test]
    fn a_spelling_is_what_a_person_would_type() {
        // The round trip could in principle agree on something unreadable, so the shapes people
        // actually compare against are pinned here as well.
        assert_eq!(spell(&Key::of(&pressed(KeyCode::Char('o'), KeyModifiers::CONTROL))), "ctrl+o");
        assert_eq!(spell(&Key::of(&pressed(KeyCode::Char('A'), KeyModifiers::SHIFT))), "a");
        assert_eq!(spell(&Key::of(&pressed(KeyCode::F(5), KeyModifiers::NONE))), "f5");
        assert_eq!(spell(&Key::of(&pressed(KeyCode::Enter, KeyModifiers::NONE))), "enter");
        assert_eq!(spell(&Key::of(&pressed(KeyCode::Char(' '), KeyModifiers::NONE))), "space");
    }
}
