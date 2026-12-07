# Architecture

Tau is five crates. Each has one job, and each depends only on the ones to its right:

```text
tau-cli ─▶ tau-tui ─▶ tau-coding ─▶ tau-agent ─▶ tau-ai
 the        the        the coding     the           model
 command    interface  application    agent brain   providers
```

The arrows are dependencies in `Cargo.toml`, so the compiler enforces them: `tau-agent`
cannot mention a session file or a terminal, because it cannot see the crates that have them.

## tau-ai: providers

One job: turn a vendor's API into Tau's event stream.

```rust
pub trait ModelProvider: Send + Sync {
    fn stream(&self, request: StreamRequest, signal: CancellationToken) -> EventStream;
}
```

(Two more methods, with defaults, let a provider report the models an account can use and
their limits.) A request goes in (model, system prompt, messages, tools). A stream of
`AssistantMessageEvent`s comes out: `start`, deltas of text, thinking and tool calls, and
exactly one `done` or `error` at the end. A failure is an event, not a Rust error, so every
consumer handles it the same way it handles success.

| File | What is in it |
|---|---|
| `message.rs` | The messages every layer shares: user, assistant, tool result; content blocks; usage. |
| `event.rs` | The stream events. |
| `provider.rs` | `ModelProvider`, `StreamRequest`, `Reasoning`. |
| `builder.rs` | `StreamBuilder`: adapters report what the vendor sent; the builder keeps the message so far and emits consistent events. |
| `providers/driver.rs` | What every HTTP adapter shares: sending, retrying, reading the stream, cancelling. |
| `providers/*.rs` | One adapter per protocol: OpenAI Chat Completions, OpenAI Responses, the Codex backend, Anthropic, Gemini, Mistral, Bedrock. And `fake.rs`, a scripted provider for tests. |
| `sse.rs`, `eventstream.rs` | The two streaming formats: server-sent events, and AWS event streams. |
| `providers/aws.rs` | AWS request signing and the credential chain. |
| `http.rs`, `retry.rs`, `json.rs`, `convert.rs`, `model.rs` | The HTTP client, the retry policy, parsing half-received JSON, helpers for message conversion, and what a provider can report about its models. |

An adapter is small because the builder and the driver do the bookkeeping: it maps the
vendor's request format, and feeds the vendor's stream fragments to the builder.
**[Providers, from the inside](providers.md)** follows one request through that machinery: what the
stream contract obliges an adapter to emit, what the driver retries and when it refuses to, and how
a new protocol gets in.

## tau-agent: the brain

One job: run the agent loop over a conversation, and say what happens.

| File | What is in it |
|---|---|
| `agent_loop.rs` | The loop: ask the model, run the tools it calls, repeat. [The agent loop](agent-loop.md) walks through it. |
| `harness.rs` | `AgentHarness`: a conversation, its settings, message queues and listeners, and runs over them. The reusable brain. |
| `tool.rs`, `schema.rs` | `AgentTool`, and checking a model's arguments against a tool's JSON schema. |
| `tool_exec.rs` | Running the tool calls of one response: in parallel or one by one, with live progress. |
| `event.rs` | `AgentEvent`: the contract with everything that watches a run. |
| `hooks.rs` | `AgentHooks`: where a host can step in. Before a request, before and after a tool call, at the end of a turn. |
| `message.rs` | `AgentMessage`: the three model roles plus the roles only an application has, such as a summary. |
| `tool_history.rs` | Keeping a conversation valid to send: every tool call has exactly one result. |
| `session/` | What a session *is*: entries, the tree they form, replaying a branch, and a storage trait with a JSONL and an in-memory implementation. |

Nothing here knows where a session file lives, what a slash command is, or that there is a
screen. A different application (a service, a bot, a batch job) can use this crate as it is.

### A session storage of your own

Where a session is kept is behind one trait, `SessionStorage`, with two calls: `append` adds
entries and `read` returns them all. Tau has a JSONL file and an in-memory implementation. A
service that keeps its sessions in a database writes a third and gives it to the session
(`SessionOptions.storage` in `tau-coding`). The rules for an implementation:

- `read` returns every entry that was appended, in the order it was appended, exactly as it
  was given.
- The entries of one `append` are stored together and in their order, or the call fails and
  says so. A session that gets an error keeps going and gives the same entries again later.
  A storage that had kept some of them then holds those twice, which is allowed: the session
  keeps the first of each, so a failed `append` need not take anything back.
- A later `append` never changes or removes what is stored, and an `append` of no entries
  stores nothing, whether it succeeds or not. There is no call that could change an entry.
- The header, when the storage has one, is the same at every read.

`tau_agent::session::check_storage` tests an implementation against these rules; call it from
a test of your own with a storage that is still empty. Tau's own two storages pass it in
`crates/tau-agent/src/session/storage.rs`.

## tau-coding: the coding agent

One job: be a coding agent someone can run. `CodingSession` wraps an `AgentHarness` with the
coding environment.

| Area | Files |
|---|---|
| The session | `session/`: opening, running, model and thinking, the tree, commands, loading resources. |
| Tools | `tools/`: `read`, `write`, `edit`, `bash`. |
| Models | `catalog.rs` and `data/catalog.toml` (the providers, as data), `provider_runtime.rs` (from a catalog entry to a `ModelProvider`), `credentials.rs`, `oauth.rs`, `login.rs`, `thinking.rs`. |
| Context | `context_window.rs` (how full is it), `compaction.rs` (what to summarize, and asking for the summary). |
| What the agent is told | `system_prompt.rs`, `context_files.rs` (`AGENTS.md`), `skills.rs`, `prompt_templates.rs`, `resources.rs`. |
| On disk | `paths.rs`, `config.rs`, `state.rs`, `trust.rs`, `session_manager.rs`, `fsutil.rs`, `diagnostics.rs`. |
| For frontends | `events.rs` (`SessionEvent`), `commands.rs`, `render.rs` (print mode), `rpc.rs`, `export.rs`, `stats.rs`. |
| For extensions | `extensions.rs`, `testing.rs`. |

The session decides *what happens*: when to compact, what to save, what a command does. It
never decides *how it looks*.

## tau-tui and tau-cli: frontends

`tau-tui` is the interactive interface. It holds no session logic:

```text
keys ──▶ App ──▶ CodingSession ──▶ events ──▶ Transcript ──▶ view
```

`app.rs` turns keys into calls on the session, `transcript.rs` turns events into what is on
screen, `view.rs` draws it. The rest are the parts: `editor.rs`, `completion.rs`, `picker.rs`,
`markdown.rs`, `wrap.rs`, `theme.rs`, `keys.rs`, and `bridge.rs` for questions the session's
side asks the user.

`tau-cli` parses the command line and starts one of three frontends over the same session:
the interface, print mode (`print.rs`, with the renderers in `tau-coding`), or RPC. It also
has the housekeeping commands (`subcommands.rs`), `tau login` (`login.rs`) and `tau install`
(`install.rs`).

## Where a feature goes

| If it is about | It belongs in |
|---|---|
| A vendor's wire format | `tau-ai` |
| How any agent loops, calls tools, or stores a conversation | `tau-agent` |
| Coding, files on disk, models and their settings, when things happen | `tau-coding` |
| How it looks or which key does it | `tau-tui` |
| Flags and commands of the `tau` program | `tau-cli` |
| Something only you want | An [extension](../guides/extensions.md) |

When a change needs a frontend to know something new, the answer is a new event or a new
field on one, never a call from the session into the frontend.
