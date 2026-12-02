# Tau, in Rust

**Tau is a coding agent that lives in your terminal.** You ask for things like "explain this
repo", "add tests" or "fix this stack trace"; Tau reads files, edits code, runs commands, and
keeps a durable history of the session while it shows you what it is doing.

Tau is also meant to be read. It is a small codebase for understanding how a coding agent is
put together.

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

You need a recent Rust toolchain. Tau was built and tested with Rust 1.97. The code uses no
language or library feature newer than Rust 1.89, which is what the manifests declare, but no
release older than 1.97 was tried.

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
```

A provider needs credentials. Any of these works:

- `tau login`, for an account login (OpenAI Codex, Anthropic, GitHub Copilot) or to save an
  API key in `~/.tau/credentials.json`;
- an environment variable such as `ANTHROPIC_API_KEY`, `OPENAI_API_KEY` or `GEMINI_API_KEY`
  (`tau providers` shows the name for each provider);
- for Amazon Bedrock, your AWS credentials: `AWS_PROFILE=my-profile tau --provider bedrock`.

`tau doctor` tells you what is set up and what is missing.

## What Tau can do

- An interactive terminal interface, and print mode for scripts and pipes (`text`, `json`,
  `transcript`), and an RPC mode over JSON lines for other programs.
- The four coding tools: `read`, `write`, `edit` and `bash`.
- Durable sessions under `~/.tau/sessions/`: browse across projects, archive and restore,
  branch, bookmark, fork, or export to standalone HTML, Markdown or JSONL.
- Twenty-nine built-in providers, including Bedrock, with account logins, thinking levels and
  favorite models. Refresh public model lists explicitly with `tau update --models`, or use an
  independently running llama.cpp server (see [local models](docs/guides/local-models.md)).
- Project instructions from `AGENTS.md`, skills, prompt templates and themes, loaded from a
  project only when you trust it.
- Context accounting and compaction: by hand, automatically when the context fills up (also in
  the middle of a long run), and as recovery when a request does not fit.
- Extensions written in Rust: tools, commands, prompt text, providers, event hooks.
<<<<<<< HEAD
  `tau install` builds a `tau` with them compiled in. Twelve of them are in
  [extensions](extensions).
=======
  `tau install` builds a `tau` with them compiled in. Nine worked examples are in
  [extensions](extensions), from a two-minute tool to a headless browser.
>>>>>>> 539d902 (README and upstream.md: the examples are nine, and six of them are the same six)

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
  check the parts that can drift (commands, keys, flags). `dev-notes/` keeps the build journal.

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
  [extensions](docs/guides/extensions.md), [themes](docs/guides/themes.md)
- Reference: [command line](docs/reference/cli.md), [configuration](docs/reference/configuration.md),
  [slash commands](docs/reference/slash-commands.md), [keys](docs/reference/keybindings.md),
  [tools](docs/reference/tools.md), [events](docs/reference/events.md), [RPC](docs/reference/rpc.md),
  [files on disk](docs/reference/files.md)
- Internals: [architecture](docs/internals/architecture.md), [the agent loop](docs/internals/agent-loop.md),
  [writing a frontend](docs/internals/custom-frontend.md), [testing](docs/internals/testing.md),
  [design principles](docs/internals/design-principles.md)
- [How this differs from the Python version](docs/upstream.md)

## License

MIT, like the project it is a rewrite of. See [LICENSE](LICENSE). The provider catalog and the
prompts come from the Python version.
