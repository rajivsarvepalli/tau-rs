# Remembered notes

By default Tau keeps nothing between sessions except what it must: your settings, your logins,
the conversation files, and the project instructions you write in `AGENTS.md`. It does not write
down things it learned about you or your project for the next time. The
[memory extension](../../extensions/memory/src/lib.rs) adds that: a short list of notes the
agent keeps for itself and reads back at the start of every session.

It is an extension, not part of the core, because remembering is a choice: install it only where
you want it.

```bash
tau install extensions/memory
```

## How it works

The notes live in one file, `~/.tau/memory.md`, a line each. When a session opens, everything
already in that file is folded into the system prompt under "Remembered notes", so the model
starts the session knowing them. The model changes the file with three tools:

| Tool | What it does |
|---|---|
| `remember` | Save one short line. |
| `forget` | Remove a line by its exact text. |
| `list_memories` | Show every remembered line. |

You can also open `~/.tau/memory.md` and edit it yourself; the agent reads the same file. A line
starting with `#` is a comment, and `-`/`*` at the start of a line is ignored, so a plain
Markdown list works too.

```bash
tau "remember that this project is built and tested with 'cargo nextest run'"
tau "what do you remember about how I like to work?"
```

## What belongs there, and what does not

A remembered note is for something that stays true across sessions: how the project is built, a
convention you always want followed, a preference about how you like answers. It is not a notepad
for the task in front of the model — that is what the conversation and your own files are for.

The file is folded into the system prompt of every session, so keep it short. Tau stores at most
200 notes of at most 400 characters each; the rest are dropped rather than growing the prompt
without bound.

Do not ask the model to remember secrets. The notes are saved as plain text in your home
directory, readable by you, with no encryption, and they are sent to the model with every
request. API keys and passwords belong in `credentials.json` or the environment, not here. The
model is told the same: it will not put a key in a note unless you override that.

## Turning it off

Uninstall the extension to stop the notes from being read or written:

```bash
tau uninstall tau-ext-memory
```

Your `~/.tau/memory.md` is left in place; nothing reads it until the extension is installed
again.
