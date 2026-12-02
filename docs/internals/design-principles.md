# Design principles

Tau follows a few rules. They come from the Python version unchanged, and they are the reason
the code stays small enough to read. This page says what each rule means here, and what keeps
it true: the compiler where that is possible, a test where it is not.

## Small layers beat magic

Each crate has one job. `tau-ai` streams models, `tau-agent` runs the loop, `tau-coding` is
the coding application, `tau-tui` and `tau-cli` are frontends. You can read and test any one
without understanding the ones above it. See [the architecture](architecture.md).

In the Python version this was a convention between packages of one distribution, and it had
slipped: the agent layer and the provider layer had come to import each other. Here the layers
are crates, and a crate cannot use what it does not depend on.

**Held by:** the dependency graph in the manifests, and `tau-coding/tests/layers.rs`, which
fails if a crate depends on a layer above it, or if anything below the frontends depends on a
terminal or command-line library.

## Events are the contract

The agent says what it is doing through a stream of typed events. A frontend draws from those
events and from nothing else: not from a vendor's chunks, not from the session's internals.
That is why the interface, print mode, RPC mode and your own frontend can share one core. See
[the agent loop](agent-loop.md) and [the events reference](../reference/events.md).

Three things follow from taking this seriously:

- A failure is an event. A provider that fails ends its stream with `error`; a run that fails
  still ends with `agent_end`. A frontend has one path, not a happy one and an exceptional one.
- When a frontend needs to know something new, it gets a new event or a new field. The
  session never calls into a frontend.
- An event carries what happened, once. The JSON form of a streaming update is the delta, not
  the whole message so far, so the output of a long answer grows in step with its length.

**Held by:** the event types are enums, so a frontend's `match` is checked by the compiler when
an event is added. A test holds the events reference to the list of events in the code.

## The core stays portable

`tau-agent` knows nothing about terminals, the command line, configuration files, where
sessions live on disk, slash commands or skills. Those belong to `tau-coding`, which wraps
the core from outside. Another application (a service, a bot, a batch job) can use the brain
as it is: [this example](../../crates/tau-agent/examples/harness.rs) is a whole agent in one
file, with no file on disk.

**Held by:** `tau-coding/tests/layers.rs` pins what `tau-agent` depends on. Adding a
dependency to the brain means changing that list on purpose.

## Tools are ordinary typed functions

A tool is a name, a description, a JSON schema for its arguments, and an async function that
returns a structured result. There is nothing else to learn: no base class, no registry, no
macro. See [the tools reference](../reference/tools.md).

```rust
AgentTool::new("hello", "Greet someone by name.", parameters, |arguments: JsonObject, _context: ToolContext| async move {
    let who = arguments.get("who").and_then(Value::as_str).unwrap_or("world");
    Ok(AgentToolResult::text(format!("Hello, {who}!")))
});
```

The loop checks the model's arguments against the schema before the function runs, and tells
the model exactly what to fix when they do not fit. So the function can trust its input.
`AgentTool::typed` goes one step further and hands the function its own argument type.

**Held by:** the type of `AgentTool`. The built-in tools and an extension's tools are made the
same way, by the same two constructors.

## Sessions are durable and inspectable

A conversation is an append-only JSONL file you can read by hand. History is a tree: you can
go back to an earlier point and continue from there, and the old branch stays. Compaction
changes what the model is sent, by appending a summary entry; it does not rewrite the record.
See [sessions](../guides/sessions.md) and [files on disk](../reference/files.md).

A run finishes its bookkeeping when its reader goes away. Tau keeps a batch pending until
storage acknowledges it, and retries a failed or interrupted write in order. On read, a line
cut short by a crash is skipped, and a retried entry with the same ID is counted once.

**Held by:** the storage interface has two operations, `append` and `read`. There is no call
that rewrites a session. The files themselves are the index of what exists, so there is no
second record to fall out of step with them.

## Small product divergences are explicit

The Python version follows [Pi](https://pi.dev) and names the places where it does not. This
version follows the Python version the same way. Where it differs (a file format, a command,
a feature left out) the difference is written down, with the reason:
[How this differs from the Python version](../upstream.md).

Convenience that is not agent behavior stays out of the core. Naming a session after its
first prompt is an example: it is in `tau-coding`, as it is in the Python version.

## Documentation follows implementation

The docs describe what the code does. Where the two can drift, a test compares them: every
command, setting, event, key and flag is in its reference, the configuration examples load,
and the code the guides show is code that compiled and ran. See [testing](testing.md).

The notes on how the rewrite was built, phase by phase, are in
[dev-notes](../../dev-notes/README.md).

## What the rules look like together

| Rule | Kept by the compiler | Kept by a test |
|---|---|---|
| Small layers | A crate cannot use a crate it does not depend on. | `layers.rs`: no dependency points upward. |
| Events are the contract | Event enums; exhaustive matches. | The events reference lists every event. |
| The core stays portable | `tau-agent` cannot see `tau-coding`. | `layers.rs`: the dependency list of `tau-agent` is pinned. |
| Tools are typed functions | The type of `AgentTool`. | Argument checking, in `tau-agent`. |
| Sessions are durable | Storage has `append` and `read` only. | Cancelled runs, failed saves, torn lines, branches. |
| Divergences are explicit | | The README must link every page, this one's list included. |
| Docs follow implementation | The guides' code is compiled. | The `docs.rs` tests of three crates. |
