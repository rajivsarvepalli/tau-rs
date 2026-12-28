# Tau, in Rust

**Tau is a coding agent that lives in your terminal.** You ask for things like "explain this
repo", "add tests" or "fix this stack trace"; Tau reads files, edits code, runs commands, and
keeps a durable history of the session while it shows you what it is doing.

Tau is also meant to be read. It is a small codebase for understanding how a coding agent is put
together: five crates, each readable on its own — the portable harness is under 5,000 lines, and
the coding application built on it, the largest of the five, is about 30,000.

This repository is a rewrite in Rust of [Tau](https://github.com/huggingface/tau), which is
written in Python (release 0.4.12 was the reference). It keeps Tau's design and its principles,
fixes a number of the Python version's open issues, and changes a few things where Rust or
hindsight made a better choice possible. [docs/upstream.md](docs/upstream.md) lists the
differences that are known, including what the rewrite does not have.

The two can share `~/.tau`: logins, trust decisions, skills and prompt templates carry over,
and the Python version's sessions can be read and continued without being changed.

## The shape of it

```text
tau (the command) ─▶ tau-tui ─▶ tau-coding ─▶ tau-agent ─▶ tau-ai
```

| Crate | What it is |
|---|---|
| `tau-ai` | Translates model providers into one provider-neutral event stream. |
| `tau-agent` | The portable brain: messages, tools, events, the agent loop, the harness, session primitives. |
| `tau-coding` | The coding agent as an application: file and shell tools, providers and models, project instructions, skills, sessions on disk, compaction, extensions, RPC. |
| `tau-tui` | The interactive terminal interface. One frontend among others. |
| `tau-cli` | The `tau` command: the interface, print mode, RPC mode and the housekeeping commands. |

The boundary that matters:

```text
AgentHarness  = reusable brain
CodingSession = coding-agent environment
the interface = one possible frontend
```

The core knows nothing about terminals, config directories, slash commands or drawing.
Frontends read events.

## Build and install

You need a recent Rust toolchain. Tau was built and tested with Rust 1.100, on current stable.
The code uses no language or library feature newer than Rust 1.89, which is what the manifests
declare, but no release older than 1.97 was tried.

The workspace builds and its tests pass on Linux, macOS and Windows. The interface has been driven
by hand on macOS only; the platform notes are under
[what is not here](docs/upstream.md#not-here).

```bash
cargo build --release              # the binary is target/release/tau
cargo install --path crates/tau-cli   # or put `tau` on your PATH
```

## Quickstart

```bash
tau login                 # connect a provider (or set an API key, see below)
tau                       # the interactive interface
tau "fix the failing test"            # start it with a first prompt
tau -p "what does this repo do"       # answer once and exit
git diff | tau -p "review this"       # read more input from a pipe
tau -c                    # continue the last session of this directory
tau sessions              # list sessions
tau usage                 # what the saved sessions cost, by model, day or project
tau completions zsh       # a script that teaches your shell the commands (bash, elvish, fish, powershell, zsh)
```

A provider needs credentials. Any of these works:

- `tau login`, for an account login (OpenAI Codex, Anthropic, GitHub Copilot) or to save an
  API key in `~/.tau/credentials.json`;
- an environment variable such as `ANTHROPIC_API_KEY`, `OPENAI_API_KEY` or `GEMINI_API_KEY`
  (`tau providers` shows the name for each provider);
- for Amazon Bedrock, your AWS credentials: `AWS_PROFILE=my-profile tau --provider bedrock`;
- `tau login local --url http://localhost:11434/v1 --model <id>`, for any OpenAI-compatible server
  of your own, local or hosted.

`tau doctor` tells you what is set up and what is missing. When that is not enough,
[when it does not work](docs/guides/troubleshooting.md) starts from the message you actually saw.

## What Tau can do

### Talking to Tau

- **Three interfaces, one event stream.** The interactive terminal interface; print mode for
  scripts and pipes (`tau -p`, with `--mode text`, `json` or `transcript`); and RPC mode
  (`--mode rpc`), where another program sends JSON lines — prompts, steering, shell commands,
  images, every slash command — and reads the same events the interface draws. The interface is one
  frontend among others, and [writing your own](docs/internals/custom-frontend.md) is a page, not a
  project.
- **You are not locked out while it works.** Enter sends a *steering* message, which the agent reads
  after its current step; Alt+Enter queues a *follow-up* to run when the agent would otherwise stop;
  `/later` hands a prompt in for when the session is quiet, and that outlives the run and Tau closing
  it. Esc interrupts, and the tool calls that were in flight are given results that keep the
  conversation valid. What was queued comes back to the prompt rather than being dropped.
- **A run can be bounded from outside**: `--max-turns`, a print-mode `--timeout` that stops a run and
  exits 124, `--tools` and `--no-tools`, `--system-prompt` and `--append-system-prompt`, an answer
  written to a file with `--output`, and [exit statuses](docs/reference/cli.md#exit-status) a script
  can branch on.

### The tools

- **Four, and they are enough**: `read` (text cut to a bound that says how to continue from, images
  for models that take them, other binary files refused rather than dumped into the context),
  `write`, `edit` — exact-text replacements that must match once, keep line endings and a byte-order
  mark, and come back with a diff — and `bash`, which streams its output, never has a terminal of its
  own, and stops everything it started when it is interrupted or runs out of time — the process
  group on Unix, the shell's whole process tree on Windows.
- **Several at once.** The tools one answer asks for run together and are handed back in the order
  they were asked for; `write` and `edit` on the same file take turns.
- **Commands you type yourself**: `!git status` runs a shell command and shows the model its output,
  `!!git status` keeps the same command out of the model's context.
- Extensions add tools, replace one of the four, or hold one back with a reason the model reads. The
  four are in the [tools reference](docs/reference/tools.md); what an extension can put on top of
  them is in [the guide](docs/guides/extensions.md).

### The interface

- A multiline prompt that takes pastes, [images](docs/guides/tui.md#images) attached by their path,
  and a file dragged into the terminal as its path. `@` completes files and directories of the
  project, following `.gitignore`, from an index built in the background; `/` completes commands,
  skills and prompt templates.
- A scrollback you can get around: PageUp and PageDown, the mouse wheel, Ctrl+Home and Ctrl+End, and
  `/find <words>` to search the whole conversation — thinking and collapsed tool output included —
  and go to the thing that said it.
- Thinking and tool output are folded until you ask (Ctrl+T, Ctrl+O), the calls of one answer are
  grouped under one headline, and `/copy` puts an answer on the clipboard.
- A sidebar (`/sidebar`) with the session's name, the model, how full the context is, tokens, cost,
  what is queued and status lines from extensions; the status line shows the same while the window
  waits, and the tab title carries a moving mark while a run is still out with the session.
- Four built-in themes and your own ([themes](docs/guides/themes.md)), every interface action
  rebindable ([keys](docs/reference/keybindings.md)), a bell or a desktop notification when a long
  run finishes, and questions over the conversation that take a choice or an answer typed in place of
  one.

### Sessions, and what they cost

- Every session is append-only JSONL under `~/.tau/sessions/`, one file per session, and the history
  is a tree rather than a line: `/tree` goes back to an earlier point without deleting anything,
  `/retry` asks the last thing again from just before it, `/fork` copies the conversation into a new
  session, `/label` bookmarks a point, and `/export` writes a standalone HTML, Markdown or JSONL
  file. Compaction and branching change what the model sees, never the record.
- A session is named from its first message, can be renamed (`/name`, `tau rename`), and opens by id,
  an id prefix, a path or that name (`tau -c`, `tau -r`, `/resume`).
- From the command line: `tau sessions` lists them, across projects with `--all`, by what was said in
  them with `--query` (best match first, so a bookmark or a sentence said beats a build log that
  repeats the words), by age with `--older-than`; `tau archive` and `tau unarchive` hide one and
  bring it back; `tau delete` removes one, or a group by age, listing the group before anything goes;
  `tau export` writes a file; and `tau usage` adds up what the saved sessions spent, by model, day or
  project. Inside a session, `/session` shows the same totals as they stand.
- The Python version's session files are read and continued without being changed.
  [Sessions](docs/guides/sessions.md) has the details, and
  [files on disk](docs/reference/files.md) says what lives where.

### Providers and models

- **Twenty-nine built-in providers**: Anthropic, OpenAI, Google, Mistral, DeepSeek, Groq, Cerebras,
  OpenRouter, Hugging Face, Together, Fireworks, xAI, NVIDIA, Moonshot, Kimi, MiniMax, Xiaomi,
  OpenCode, GitHub Copilot, Amazon Bedrock and the rest, as `tau providers` lists them. The catalog
  is the Python version's 28 providers as data, unchanged, plus Bedrock — the Converse API and request
  signing, with credentials from the environment, a profile's keys or a profile's
  `credential_process`.
- **Log in, or just set a key.** Account logins for OpenAI Codex, Anthropic and GitHub Copilot
  (`tau login`), API keys saved in `~/.tau/credentials.json` or read from the environment, and any
  OpenAI-compatible endpoint of your own, added as a `[[providers]]` table or by
  `tau login local --url`. The same table corrects a provider's models, its context window and its
  thinking levels.
- **Local models.** An independently running llama.cpp server is a provider of its own, and
  `tau local setup` guides the connection, while `tau local` asks it what is loaded, searches Hugging
  Face for GGUF files, and downloads, loads and unloads them ([local models](docs/guides/local-models.md)).
- **Choosing what answers.** `-m provider/model` and `/model`; thinking levels from `off` to `max`
  (`-t`, `/thinking`, Shift+Tab); favorite models that Ctrl+P and Alt+P step through (`/favorites`);
  `tau update --models` to refresh the public lists; `tau models --probe` to ask an OpenAI-compatible
  server what its models can do and be shown what to write down; and `--offline`, or `TAU_OFFLINE`,
  which leaves model discovery and router management off and keeps the network for the model requests
  themselves.

### Context, and what it costs

- **Project instructions** from `AGENTS.md` — or `CLAUDE.md`, where a directory has no `AGENTS.md` —
  from the repository root down to the working directory, plus user-level files and the `.agents`
  directories shared with other agents. A project's own files load only once you trust it (`/trust`,
  `tau trust`, `--approve`, and a default that asks).
- **Skills** — a directory with a `SKILL.md`, offered to the model when the task calls for one — and
  **prompt templates**, sent by name or put in the input to change before you send them with `/edit`,
  from `~/.tau`, `~/.agents`, `.tau` and `.agents`. `/skill:<name>` expands one into a message, and a
  skill can say it is never offered to the model.
- **A harness** — `--harness DIR` — keeps a whole arrangement as one directory you can read, check,
  copy and diff: its prompt, guardrails, memory and tool guidance, its skills, subagents, scripts and
  the extensions it expects. `tau harness components` says what is in one and what it costs every
  request; [harness components](docs/guides/harness-components.md) is the guide.
- **It says what the context is made of**: `/system` for the assembled prompt and where each part came
  from, `/context` for each instruction file and about how much it takes, `/resources` for every skill
  and template that loaded, what it costs and when that is paid, and what was wrong with any that did
  not load. `/reload` reads them all again.
- **Compaction** by hand with `/compact [instructions]`, where the instructions tell the summarizer
  what to pay attention to; automatically when the context fills up, including in the middle of a
  long run; and as recovery when a request still does not fit, down to the summary alone. A second
  compaction *updates* the earlier summary rather than summarizing it again, and a summary request
  that fails changes nothing.
- **Compaction you can turn off for one run.** `--no-auto-compact` refuses it without touching your
  settings: `/session` then says `Automatic compaction: off`, a run that fills up stops rather than
  quietly losing detail, and `/compact` and the recovery after an overflow still work, because those
  are decisions you or a failure made. `--auto-compact-threshold <TOKENS>` moves the threshold for
  one run instead.

### Extensions

- An extension is a Rust crate compiled into the binary. It adds tools, slash commands, providers,
  sections and lines of the system prompt, a rendering for one tool's call or for a kind of message, a
  widget above the input, and a key handler; it watches every event, rewrites input before it is sent,
  blocks a tool call with a reason the model reads, changes the messages of one request, asks the
  person a question, and can open a session of its own with fewer tools and the parent's trust
  decision.
- `tau install` builds a `tau` with an extension in it and `tau uninstall` takes it out again;
  `tau extensions` says which are in the binary; `--without-extension`, `[extensions] off` in your own
  settings and the same table in a trusted project's `.tau/config.toml` say which are out of a run.
- Twenty worked examples are in [extensions](extensions), from a two-minute tool to a headless
  browser. Among them: `search` and `find_files` over the project, `checkpoints` with `/undo`,
  `background` for commands that keep running, `plan-mode`, `budget`, `subagents`, `tasks`, `changes`,
  `git-context` and `memory` across sessions, `handoff`, and the guards — `permission-gate`,
  `keep-secrets`, `hands-off` with `/pin`, `seen-before-write`, `format-on-write`. None of them is on
  by default, and they are written to be read as much as installed: [which ones to
  install](docs/guides/extensions.md#which-ones-to-install) names four worth having first, and
  `tau extensions` says what each one costs the model on every request.

### When something goes wrong

- A failure in a part the rest can do without — an extension, a background task — is an error row in
  the conversation rather than text printed across the screen, and a failure that ends the interface
  is printed once the terminal is back. A panic says where it happened.
- A session that cannot be written (a full disk, a lost mount) keeps going, says so once, and writes
  what it owes, in order, when writing works again.
- A command typed slightly wrong is answered with the one it resembled, a mistyped model name with the
  name it meant, and a number a command cannot read is a refusal rather than a guess.
- `tau doctor` reads the whole setup — paths, configuration, credentials, the sessions it counts — and
  names the files it will not write over. A session file that has stopped being a session is reported,
  not skipped.

## Philosophy

Tau follows a few rules, and so does this rewrite:

- **Small layers beat magic.** Each crate has one job and can be read alone. The dependency
  arrows point one way, and the compiler enforces it.
- **Events are the contract.** Providers, renderers, the interface, RPC clients and extensions
  meet at a typed event stream.
- **The core stays portable.** The harness does not depend on the command line, the interface
  or Tau's files on disk.
- **Tools are ordinary typed functions.** A tool is a name, a JSON schema and an async function
  that returns a structured result.
- **Sessions are durable and inspectable.** History is append-only JSONL you can read by hand;
  compaction changes what the model sees without rewriting the record.
- **Documentation follows implementation.** The docs describe what the code does, and tests
  check the parts that can drift (commands, keys, flags, settings, events, the files on disk, the
  README's own links and counts). `dev-notes/` keeps the build journal.

## Use it as a library

The harness is the reusable part. It runs the loop and emits events; what you do with them is
up to you:

```rust
use std::sync::Arc;
use futures_util::StreamExt;
use tau_agent::{AgentHarness, AgentHarnessConfig, AgentMessage};

let harness = AgentHarness::new(AgentHarnessConfig::new(provider, "my-model", "You are a helpful coding agent."));
let mut events = harness.prompt(AgentMessage::user("Explain this package"))?;
while let Some(event) = events.next().await {
    println!("{}", event.kind());
}
```

A whole coding session, with tools, a session file and compaction, is `CodingSession` in
`tau-coding`. Runnable versions of both are in
[crates/tau-agent/examples](crates/tau-agent/examples) and
[crates/tau-coding/examples](crates/tau-coding/examples).

## Development

```bash
cargo test --workspace
cargo clippy --workspace --all-targets
cargo fmt --all --check
```

All three run on every push and every pull request, on Linux, macOS and Windows, in
[`.github/workflows/ci.yml`](.github/workflows/ci.yml). The same checks are what a change has
to pass by hand before it is done.

No test uses the network or a real model: providers are tested against local mock servers, and
everything above them runs on a scripted provider. Set `TAU_FAKE_PROVIDER` to a JSON script to
drive the real `tau` binary the same way (see [docs/internals/testing.md](docs/internals/testing.md)).

## Documentation

- [Quickstart](docs/quickstart.md) and [concepts](docs/concepts.md)
- Guides: [the interface](docs/guides/tui.md), [print mode](docs/guides/print-mode.md),
  [sessions](docs/guides/sessions.md), [context and compaction](docs/guides/context.md),
  [providers and models](docs/guides/providers-and-models.md), [local models](docs/guides/local-models.md),
  [project instructions](docs/guides/project-instructions.md),
  [remembered notes](docs/guides/memory.md),
  [project trust](docs/guides/project-trust.md),
  [skills and prompt templates](docs/guides/skills-and-prompts.md),
  [harness components](docs/guides/harness-components.md),
  [extensions](docs/guides/extensions.md), [themes](docs/guides/themes.md),
  [when it does not work](docs/guides/troubleshooting.md)
- Reference: [command line](docs/reference/cli.md), [configuration](docs/reference/configuration.md),
  [slash commands](docs/reference/slash-commands.md), [keys](docs/reference/keybindings.md),
  [tools](docs/reference/tools.md), [events](docs/reference/events.md), [RPC](docs/reference/rpc.md),
  [files on disk](docs/reference/files.md)
- Internals: [architecture](docs/internals/architecture.md), [the agent loop](docs/internals/agent-loop.md),
  [providers, from the inside](docs/internals/providers.md),
  [writing a frontend](docs/internals/custom-frontend.md), [testing](docs/internals/testing.md),
  [design principles](docs/internals/design-principles.md)
- [How this differs from the Python version](docs/upstream.md)

## License

MIT, like the project it is a rewrite of. See [LICENSE](LICENSE). The provider catalog and the
prompts come from the Python version.
