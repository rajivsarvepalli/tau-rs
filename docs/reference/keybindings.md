# Keys

`/hotkeys` shows the keys in effect.

## Actions you can rebind

| Action | Default | Does |
|---|---|---|
| `submit` | Enter | Send the prompt. While Tau works, send it as steering: the agent reads it after its current step. |
| `newline` | Shift+Enter | Start a new line. Ctrl+J always does too, in every terminal. |
| `follow_up` | Alt+Enter | While Tau works, queue the prompt as a follow-up: it runs when the agent would otherwise stop. Otherwise, a new line. |
| `interrupt` | Esc | Interrupt Tau. Queued messages come back to the prompt. |
| `clear` | Ctrl+C | Clear the prompt. On an empty prompt: interrupt Tau if it is working, otherwise press twice to quit. |
| `quit` | Ctrl+D | Quit, when the prompt is empty. Otherwise delete the character under the cursor. |
| `toggle_thinking` | Ctrl+T | Show or hide the model's thinking. |
| `toggle_tool_output` | Ctrl+O | Show tool output and summaries in full, or cut short. |
| `next_model` | Ctrl+P | Switch to the next favorite model. |
| `previous_model` | Alt+P | Switch to the previous favorite model. |
| `next_thinking_level` | Shift+Tab | Step to the next thinking level. |
| `resume_session` | Ctrl+R | List the sessions to resume. |
| `command_menu` | Ctrl+K | List the commands. |
| `scroll_up` | PageUp | Scroll the conversation up. |
| `scroll_down` | PageDown | Scroll it down. |
| `scroll_top` | Ctrl+Home | Jump to the start. |
| `scroll_bottom` | Ctrl+End | Jump to the end and follow new output again. |
| `redraw` | Ctrl+L | Redraw the screen. |
| `accept_completion` | Tab | In the list of suggestions: take the highlighted one. |
| `completion_next` | Down | In the list of suggestions: go to the next one. |
| `completion_previous` | Up | In the list of suggestions: go to the previous one. |

The last three apply only while the list of suggestions is open, and come first there. So a
key can be bound to one of them and to another action: it does the other thing when no
suggestions are shown.

Change them under `[tui.keybindings]` in `~/.tau/config.toml`:

```toml
[tui.keybindings]
toggle_thinking = "f2"
previous_model = "f3"
follow_up = "ctrl+g"
```

A key is written as modifiers and a key name joined with `+`:

- modifiers: `ctrl`, `alt`, `shift`;
- names: a single character, `enter`, `esc`, `tab`, `space`, `backspace`, `delete`, `up`,
  `down`, `left`, `right`, `home`, `end`, `pageup`, `pagedown`, `f1` to `f12`, and `plus`
  for the `+` key, since `+` joins the parts.

Three kinds of binding cannot work, and Tau refuses them:

- A key that types a character (a letter, a digit, a sign or `space`, with or without
  `shift`) by itself: typing that character would stop working. Put `ctrl` or `alt` in front
  of it. With one of them, `shift` makes no difference for such a key.
- A key that another action has. A key does one thing, so give the other action another key
  first, in the same file. Two actions can swap their keys that way.
- `ctrl+j` for anything but `newline`: it starts a new line whatever is bound to it, except
  for the three actions of the list of suggestions (`accept_completion`, `completion_next`,
  `completion_previous`): while the list is open, one of them bound to `ctrl+j` does what it
  does there, not a new line; the list is never open and empty of its own actions' bindings
  at once, so a new line is always one key press away.

A binding Tau refuses is reported when the interface starts, and the action keeps its
default key.

Whether a key reaches Tau depends on the terminal. Shift+Enter needs a terminal with the kitty
keyboard protocol, and Alt needs the terminal to send Option or Alt as Meta. When a default
does not work in your terminal, bind the action to a key that does.

## Editing the prompt

These keys have no action name and cannot be moved to other keys. A key from this table that
you bind to an action does that action from then on, and no longer edits.

| Key | Does |
|---|---|
| Left, Right | Move by character. |
| Alt+Left, Alt+Right, Alt+B, Alt+F | Move by word. |
| Ctrl+A, Home | Go to the start of the line. |
| Ctrl+E, End | Go to the end of the line. |
| Up, Down | Move between the lines of the prompt; from its first or last line, go through earlier prompts. While Tau works and the prompt is empty, Up takes back a queued message: the follow-up queued last, or the steering message queued last when no follow-up waits. While suggestions are shown, the keys bound to `completion_previous` and `completion_next` move in the list instead. |
| Shift+arrow, Shift+Home, Shift+End | Extend a selection in the prompt. Add Alt to Shift+Left or Shift+Right to select by word. |
| Backspace, Delete | Delete the selection, or a character if nothing is selected. Typing or pasting replaces the selection. |
| Ctrl+W, Alt+Backspace | Delete the word before the cursor. |
| Ctrl+U | Delete to the start of the line. |
| Ctrl+K | Delete to the end of the line, once `command_menu` is bound to another key. |

## In a list

| Key | Does |
|---|---|
| Up, Down, PageUp, PageDown, Home, End | Move. |
| Typing | Filter the list. Backspace removes a character of the filter. The question about trusting a project takes no filter. |
| Enter | Choose. In the favorites list, mark or unmark. Nothing, while no row matches the filter. |
| Esc, Ctrl+C | Close without choosing. |
