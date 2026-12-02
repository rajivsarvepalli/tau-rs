# Concepts

Five ideas explain most of Tau.

## Layers

```text
tau-cli ─▶ tau-tui ─▶ tau-coding ─▶ tau-agent ─▶ tau-ai
```

- **tau-ai** turns one vendor's API into Tau's event stream. It knows nothing about agents.
- **tau-agent** runs the loop: send the conversation to the model, run the tools it asks for,
  repeat. It knows nothing about terminals or files on disk.
- **tau-coding** is the application: the coding tools, the session file, models and their
  settings, project instructions, compaction, extensions.
- **tau-tui** and the other frontends show what happens and send what the user types.

Each layer only knows the ones to its right.

## Events

The agent does not draw anything and does not call back into a user interface. It emits
events: a run started, text is arriving, a tool is running, a message is complete. Print mode,
the interface, RPC clients and extensions all read the same stream. If you can read the events,
you can build a frontend. See [events](reference/events.md).

## Tools

A tool is a name, a description, a JSON schema for its arguments, and an async function that
returns a result. The model sees the first three; Tau checks the arguments against the schema
before it runs the function, and a call that does not fit gets an error that tells the model
what to fix. The built-in tools are `read`, `write`, `edit` and `bash`.
See [tools](reference/tools.md).

## Sessions

A session is one JSONL file. Every message, model change, summary and bookmark is a line that
names its parent, so the file is a tree and nothing in it is ever rewritten:

- going back to an earlier point and continuing from there starts a new branch;
- compaction adds a summary entry that says "from here on, read this instead of what came
  before", and the earlier messages stay in the file;
- renaming and bookmarking are entries too.

See [sessions](guides/sessions.md) and [files on disk](reference/files.md).

## Trust

Files inside a project can tell the agent what to do: `AGENTS.md`, skills, prompt templates,
a system prompt. Tau loads them only from a project you have said you trust. This decides what
is *loaded*; it is not a sandbox for what the agent then does with its tools.
See [project trust](guides/project-trust.md).
