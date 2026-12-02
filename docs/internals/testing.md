# Testing

```bash
cargo test --workspace
cargo clippy --workspace --all-targets
cargo fmt --all --check
```

All three must be clean before a change is done. The tests need no network, no account and no
model: they run the same on a plane.

`.github/workflows/ci.yml` runs them on every push to `main` and on every pull request, on
Linux, macOS and Windows. The lint job turns clippy's warnings into errors, so one cannot be
scrolled past. The `tau install` test, which builds a second Tau in release mode, is ignored by
default and runs on a merge to `main` and on a manual run (`gh workflow run ci.yml`).

CI sets no provider key and asks for no model. It does not set `TAU_OFFLINE` either, because a
session's offline state comes from its own `Config`: a test that wants one sets it there, and
the run is the same whichever way a shell happens to be configured. That switch is not a wall — it
is a setting, and a session that reads it stops asking its provider for the model's limits, so a
test that asserts what happens when the answer arrives would be asserting something that never
happened.

## The network is shut off, and said to be shut off

Believing "no test uses the network" is the same mistake as believing "no test writes outside its
directory": one test that does makes every later run depend on someone else's service, and the
failure shows up weeks later in a job that has nothing to do with the change.

So the test step of CI points every proxy variable — `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY` — at a
port where nothing listens, and keeps loopback direct through `NO_PROXY`, because the suite's own
scripted servers bind to `127.0.0.1` and talking to one of them is not using the network. A request
that tries to leave the machine now fails in a moment with *connection refused* rather than
succeeding, or hanging on a timeout far away.

The same step asks first whether the guard works, and **fails the job if the request succeeds**:
`cargo test -p tau-ai --test network_guard -- --ignored` asks [`tau_ai::http::client`](../../crates/tau-ai/tests/network_guard.rs),
the builder every provider request in this repository goes through, whether it can reach
`https://example.com`. A guard that does not bite is worse than no guard, because the green check
that follows would be evidence of something that was never tested.

The probe is made with that client rather than with `curl` for a reason. The first version asked
`curl`, and on Windows the runner answered `curl` through its own system proxy while the environment
said otherwise: the step printed that the network was out of reach, and a client on the machine
disagreed. `reqwest` is built here with `system-proxy`, so it is the client whose behaviour matters,
and the one question worth asking is whether *it* can leave.

Two things this catches and one thing it does not. It catches a test that reaches a real provider,
and a test that reaches a model-config URL someone added to a fixture. It does not catch a test that
talks to an address outside loopback *without* going through the proxy environment — nothing here
intercepts that, and a firewall rule would need root on the runner. What it does make impossible is
the accident: the ordinary mistake of writing `https://api.example.com` into a test and having it
work on your machine.

## How that is possible

Every layer is tested against the layer below it, and the bottom is scripted.

| Crate | What its tests stand on |
|---|---|
| `tau-ai` | Local HTTP servers (`tests/common/mod.rs`) that answer the way each vendor does: whole streams, streams cut short, errors, rate limits. Every adapter talks to `127.0.0.1` in at least one test (`tests/driver_http.rs`, `tests/adapters_http.rs`, `tests/bedrock_http.rs`). |
| `tau-agent` | The scripted provider. The loop, the tools and the harness are real. |
| `tau-coding` | The scripted provider, in a temporary directory. Tools touch real files; sessions are written to real files. |
| `tau-tui` | A scripted session and an in-memory terminal: keys go in, the screen comes out (`tests/interface.rs`). Time is a clock the test moves, so a test of "the keyboard has been still for a moment" does not wait. |
| `tau-cli` | The `tau` binary itself, run on a script in a scratch home (`tests/cli.rs`): print mode, RPC mode, commands, sessions on disk, the flags that are refused. On Unix, the interface in a pseudo-terminal (`tests/terminal.rs`). |
| `extensions/*` | A scripted session with the extension loaded. |

What this cannot catch is a vendor changing its API. The adapters are tested against the
shape of each vendor's stream as it was when the adapter was written. Only a run against the
real service shows a change there.

## The scripted provider

`FakeProvider` (in `tau-ai`) is a model whose answers you write. Each request takes the next
answer from the list, and the provider keeps every request it was sent, so a test can check
what the model was told as well as what happened next.

In Rust an answer is a `FakeTurn`:

```rust
FakeTurn::text("All done.")
FakeTurn::tool_call("read", json!({"path": "README.md"}))
FakeTurn::text("Let me look.").with_tool_call("bash", json!({"command": "ls"}))
FakeTurn::error("overloaded")
FakeTurn::hang()        // streams nothing more and waits to be cancelled
```

An answer streams the way a real one does: text arrives in small pieces, a tool call's
arguments arrive in two halves. So a test of a frontend sees deltas, not just whole messages.

When the list runs out, the next request fails with "fake provider has no scripted response
left". A test that asks for more than it scripted fails loudly.

## A scripted session

With the `testing` feature, `tau-coding` gives you a whole session over a scripted provider:

```toml
[dev-dependencies]
tau-coding = { version = "0.5", features = ["testing"] }
```

```rust
let turns = vec![FakeTurn::tool_call("write", json!({"path": "notes.txt", "content": "remember"})), FakeTurn::text("Saved.")];
let scripted = ScriptedSession::open(turns, Vec::new()).await.unwrap();
let events = scripted.ask("save a note").await.unwrap();
assert_eq!(std::fs::read_to_string(scripted.cwd.join("notes.txt")).unwrap(), "remember");
assert_eq!(events.last().unwrap().kind(), "agent_settled");
assert_eq!(scripted.provider.requests().len(), 2);
```

It is a real `CodingSession`. Its Tau home and its working directory are inside one temporary
directory, which is removed when the value is dropped; nothing outside it is read or written.
Session naming and model discovery are off, so nothing else takes an answer from the script.

| Member | What it is |
|---|---|
| `ScriptedSession::open(turns, extensions)` | A session that answers with `turns` and has these extensions. |
| `ScriptedSession::open_with(turns, change)` | The same, with a closure that changes the `SessionOptions` first. |
| `ask(text)` | Sends a prompt and returns every event up to `agent_settled`. |
| `tool_results()` | The text of every tool result so far, with whether it is an error. |
| `session` | The `CodingSession`, for everything else. |
| `provider` | The scripted provider: `requests()` is what the session sent it. |
| `cwd` | The working directory. |

This is how the example extensions are tested, and how to test your own: see
[the extension guide](../guides/extensions.md).

## The real program, scripted

Set `TAU_FAKE_PROVIDER` to the path of a JSON file and the `tau` binary itself runs on a
script. The file is a list of answers:

```json
[
  {"toolCalls": [{"name": "bash", "arguments": {"command": "ls"}}]},
  {"thinking": "Two files.", "text": "There is a README and a src directory."}
]
```

```bash
TAU_FAKE_PROVIDER=script.json tau -p "what is in this directory"
TAU_FAKE_PROVIDER=script.json tau          # the interface, on the same script
```

Everything but the model is real: the command runs, the session is saved under your Tau home.
Point `TAU_HOME` at a scratch directory to keep it out of your own sessions.

The tests of the `tau` binary are written this way. One of them is not part of
`cargo test --workspace`, because it builds a second `tau` in release mode: `tau install`
from end to end, with an example extension, a run on a script, and the uninstall.

```bash
cargo test -p tau-cli --test install -- --ignored
```

One more test runs only when asked for, because it needs Python and a checkout of the Python
version of Tau. The texts this version shares with that one (the prompts, the tools as the
model sees them, the command names, the catalog) are held to a fixture, and this test holds
the fixture to what its script makes of that checkout:

```bash
TAU_PYTHON_SOURCE=/path/to/tau cargo test -p tau-coding --lib -- --ignored the_fixture_is_what_the_script
```

While the variable is set, every request is answered from the script, whichever model is
selected. Tau adds a provider named `fake` with the model `fake-model` and starts on it unless
you name another (to see how the interface shows a particular model, for example). It does
not ask a model to name sessions, which would take an answer from the script.

| Field of an answer | Meaning |
|---|---|
| `text` | The text of the answer. |
| `thinking` | Thinking that streams before the text. |
| `toolCalls` | Tool calls: each has a `name`, `arguments` (an object), and an `id` if you want to choose it. |
| `error` | The answer fails with this message when its content has streamed. |
| `hang` | `true`: the answer never ends. It waits until the run is cancelled. |
| `delayMs` | A pause before each streamed piece, to watch streaming happen. |
| `stopReason` | `length` for an answer cut off by the output limit. The default is a normal stop. |
| `usage` | Token counts to report: `input`, `output`, `cacheRead`, `cacheWrite`, `totalTokens`. |

A field Tau does not know is an error, so a typo in a script does not pass silently.

## Tests of the documentation

"Documentation follows implementation" is a rule that decays unless something enforces it.
So the docs are tested where they can drift from the code:

| Test | What it holds |
|---|---|
| `tau-coding/tests/docs.rs` | Every slash command, setting, provider key and event is in its reference, and the slash command reference lists no command that does not exist. Every TOML example parses and names real models. The code the guides show is code that compiled and ran in the test. The figures in the guides are the constants in the code. The script format above is the one the scripted provider reads. The files reference names Tau's files and lock files as the code names them, its two example lines are a header and an entry, and its table has every entry type with the fields such an entry is written with. Every link leads to a file, and the README links every page. |
| `tau-coding/src/rpc.rs` | The RPC reference lists every command and no other. It compares names, not the fields of the answers. |
| `tau-tui/tests/docs.rs` | The key reference lists every action with its default key, and nothing that is not an action. Its examples of rebinding work. The theme guide names every color a theme can set, and its example theme loads. |
| `tau-cli/tests/docs.rs` | The command-line reference names every option and command, and none that does not exist. The `main` function the extension guide shows is the one `tau install` writes. |
| `tau-coding/src/python_reference.rs` | What [the list of differences](../upstream.md) calls the same is the same: the system prompt, the requests for summaries and names, the four tools and the catalog are compared with a fixture made from the Python version's source, and every slash or RPC command that only this version has is named on that page. |

When you add a command, a setting, an event or a key, one of these fails until the docs have it.

## Conventions

- A test's name says what must be true:
  `a_run_whose_reader_goes_away_is_cancelled_but_finishes_for_listeners`.
- A test waits for the event (`until_settled`) or for the state it needs. It does not assume
  that something has happened because some time has passed, so a busy machine makes a test
  slower, not wrong. The exception is a test that something does *not* happen (a command that
  was killed writes no file later): that can only be seen by letting its time pass.
- A test owns a temporary directory and nothing else. No test reads `~/.tau`, and no test
  depends on the API keys in your environment: a test about missing credentials defines its
  own provider.
- A test never blocks the thread that runs it on something another task of the same test
  must do first: a file lock, a pipe nobody has written to. That work goes on a thread of
  its own, with a time limit, so that a mistake fails the test instead of hanging it.
- A test that needs a process to end badly makes it end in an orderly way that only the bad
  path reaches. A process the system has to kill leaves a crash report behind on some
  systems.
- `unwrap` is a clippy warning in library code, so there is none; tests may use it.

## No merge conflict markers may be committed

A `git add -A` after a half-resolved conflict commits the markers as content, and a text file
with `<<<<<<<` in it compiles and passes every test. This has happened. The docs tests read
Markdown as text and do not object, and neither does anything else, because the marker is valid
prose to every tool in the chain.

`crates/tau-coding/tests/docs.rs` therefore checks that no tracked file contains a conflict
marker, and it is the only test in the repository that looks at the shape of the text rather
than its meaning. Run `git grep -n '^<<<<<<< '` before any commit that follows a rebase.
