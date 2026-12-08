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
| `forget` | Remove a line by its text, or by its start when only one line begins that way. |
| `list_memories` | Show every remembered line. |

Reproducing a note to remove it is a strange demand when a note may be 400 characters
long, so `forget` also takes the start of one — `tau-rs: always gate merges` — as long as only one
note begins that way. Two notes can begin alike, and then it removes nothing and says which two; a
note that merely *contains* the words is never removed on that, because quoting the middle of a
sentence is how you ask for one note and how you would lose another. Neither tool cares how the line
is capitalised or what punctuation it carries: letters and digits decide, so `- User prefers tabs`
is found by `user prefers tabs`.

The same rule runs the other way when a note is saved. Re-`remember`ing one moves it to the newest
end instead of writing a second copy, and a second *spelling* of it is treated the same way: the tool
names the wording in the file, says the new one was not saved, and moves the note along. Words still
decide — `cargo test` and `cargo nextest` are two claims about one thing, and only one of them can be
right, so both are kept.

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

The file is folded into the system prompt of every session, so keep it short. There are four
limits, and each one says out loud what it did:

| Limit | Past it |
|---|---|
| 400 characters in a note | `remember` refuses it and names its length. Nothing is cut off mid-sentence, because a note that ends early reads as complete. |
| 200 notes in the file | The oldest is dropped, and the answer names it. Re-remembering a note — or writing it again in other letters — moves it to the newest end, so "oldest" means longest unconfirmed rather than first written down. |
| 8,000 characters in the prompt | The prompt carries the newest notes that fit and says how many are not shown. `list_memories` reads the whole file, so nothing is lost by leaving some out of the prompt. |
| 256 KB of file | Tau reads nothing from it **and writes nothing to it**: the tools say the file is too big and leave it byte for byte as it was. A file Tau cannot read is not a file with no notes in it, and saving one note over the top of it is how notes are lost. |

A tool that answered `Remembered:` about a note it had just discarded was the reason for the
second row: a full file used to drop the newcomer in silence, so the note you most recently wrote
down was the one that never arrived.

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
