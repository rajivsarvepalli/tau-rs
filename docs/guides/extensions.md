# Extensions

An extension adds to Tau without changing Tau: a tool, a slash command, standing instructions,
a provider, or code that watches what happens and steps in.

Extensions are Rust crates, compiled into the `tau` binary. Nothing is loaded at run time, so
opening a project never runs code from it, and an extension has the same types and the same
compiler checks as Tau itself.

## Installing one

```bash
tau install path/to/extension           # a directory with an extension crate
tau install https://example.com/some/extension.git
tau install git:github.com/someone/extension@v1.2   # short form, pinned to a tag
tau extensions                          # what is installed, and what this tau has
tau uninstall tau-ext-hello-tool        # by package name, as `tau extensions` shows it
tau install                             # rebuild, for example after updating Tau
```

`tau install` builds a `tau` that has every installed extension in it and puts it at
`~/.tau/bin/tau`. The `tau` you already have starts that one from then on, so nothing about
how you run Tau changes. It needs the Rust toolchain and the Tau source tree (the one your
`tau` was built from, or the directory named by `TAU_SOURCE`). The build starts from that
tree's `Cargo.lock`, so Tau's own dependencies are the versions Tau was tested with; cargo
adds what your extension needs on top.

`tau install` and `tau uninstall` are done by the `tau` you typed: they are never handed
over to the build they are about to replace. `tau --no-extensions` runs without the
extensions for once. After you update Tau, it tells you that the installed extensions were
built for another version and runs without them until you run `tau install`.

A source pinned with `@` has a clone of its own. Installing it again follows a branch to
where the repository has it now; a tag or a commit stays where it was, also when the
repository has moved the tag since.

Nineteen extensions are in [`extensions/`](../../extensions), and three more — the demos — live one level
down in [`extensions/examples/`](../../extensions/examples), because they are there to be read rather
than installed. Six show one shape each:
`hello-tool` (now in [`shapes`](../../extensions/examples/shapes/src/lib.rs)) is a tool,
`prompt-section` (now in [`shapes`](../../extensions/examples/shapes/src/lib.rs)) prompt text,
`sidebar-status` (now in [`shapes`](../../extensions/examples/shapes/src/lib.rs)) a status line,
[ask-user-question](../../extensions/ask-user-question/src/lib.rs) a tool that asks the person a
question, [structured-output](../../extensions/structured-output/src/lib.rs) a run that ends with a
structured answer, and [permission-gate](../../extensions/permission-gate/src/lib.rs) a gate that
holds back shell commands that are hard to undo. The rest are named for what they are for:

- [search](../../extensions/search/src/lib.rs) finds text and file names across the project by its
  own ignore rules, and adds a `/search` command with them.
- [checkpoints](../../extensions/checkpoints/src/lib.rs) copies a file aside before `write` or `edit`
  changes it, and gives you `/undo`. `/checkpoints prune` clears the folders of sessions that are
  gone, and only those.
- [background](../../extensions/background/src/lib.rs) starts a command that keeps running — a dev
  server, a watch-mode test run — and lets the model read it, wait for it, and stop it by its id.
- [plan-mode](../../extensions/plan-mode/src/lib.rs) is `/plan`: while it is on, `write` and `edit`
  are held back and a command is announced before it runs.
- [subagents](../../extensions/subagents/src/lib.rs) asks one question of a *second* session with a
  context of its own, and hands back only what it concluded: the forty files it read on the way never
  enter yours. The child is a clean room — not saved, no project instructions, skills, memory or
  other extensions, no tools beyond the four built into Tau, and no children of its own — with a turn
  limit and a time limit that are reported when hit rather than hidden. Each run is written into the
  session that asked for it — the question, the outcome, the tokens and the cost — because the child
  is not saved anywhere and Tau's own totals read the files on disk; `/subagents` reads those records
  back and adds them up, saying plainly that `/session` does not include them and `tau usage` does.
- [tasks](../../extensions/tasks/src/lib.rs) keeps the steps of a job as a checklist the person
  can see, and reads it back from the conversation so a resume does not lose it.
- [changes](../../extensions/changes/src/lib.rs) answers "which files did we touch" from the
  conversation itself, so it follows the branch you are on.
- [budget](../../extensions/budget/src/lib.rs) holds the doing tools back once a session has spent
  what you said it may.
- [git-context](../../extensions/git-context/src/lib.rs) tells the model which repository it is
  in, and only what can be known about it.
- [seen-before-write](../../extensions/seen-before-write/src/lib.rs) will not let a `write` cover
  a file nobody has been shown.
- [keep-secrets](../../extensions/keep-secrets/src/lib.rs) keeps the contents of files whose
  names, or the directories they live in, say what they hold — `.env`, `~/.ssh/id_ed25519`,
  `~/.config/gh/hosts.yml`, `~/.kube/config`, `*.tfstate` — out of the conversation.
- [format-on-write](../../extensions/format-on-write/src/lib.rs) formats what the agent writes
  and tells it when the file moved.
- [hands-off](../../extensions/hands-off/src/lib.rs) keeps the agent out of the paths a project
  pins in `.tau/pins` or with `/pin`.
- [handoff](../../extensions/handoff/src/lib.rs) writes the session out as a digest a person can
  hand to someone else, made from the record rather than from a summary.
- [browser](../../extensions/browser/src/lib.rs) reads a live web page through a real headless Chrome.
  It starts the Chrome or Chromium it can find, or the one `TAU_BROWSER_EXECUTABLE` names, which is how
  a machine whose browser sits under another name gets it to work; when neither starts, the tool says
  so and points at that variable.
- [memory](../../extensions/memory/src/lib.rs) keeps notes the agent carries between sessions —
  one fact is one note, whatever spelling of it arrives second.

Most are one short file with their tests. Browser, memory, search, checkpoints and background
are larger and bring in a crate of their own.

## Leaving one out

An extension that is in the binary is used, unless something says otherwise. Three places can say
otherwise, and all three apply at once. Each can take extensions away, by name or by leaving a name
out; none can add one:

```toml
# ~/.tau/config.toml            every project
[extensions]
off = ["browser"]           # leave these out
only = ["memory", "search"] # …or keep these and leave out the rest
```

```toml
# <project>/.tau/config.toml    this project, once you trust it
[extensions]
off = ["browser"]
```

```text
tau --without-extension browser "..."      this run only
tau --only-extension memory --only-extension search "..."
```

`only` is not an `on` list, and there is no such thing. `tau install` decided what exists by choosing
which crates to compile, so a settings file can narrow that set and nothing more — `only = ["memory"]`
on a build without `memory` leaves you with no extensions and says so, rather than loading one. A
literal `on = [...]` is still rejected as an unknown setting, because the shape reads as "load this"
and nothing here can do that.

Where `off` and `only` disagree, `off` wins: an allowlist cannot put back what was excluded by name.
And each scope can only take away, so an `only` in a project's file intersects with yours rather than
widening it — a repository cannot restore an extension you left out on purpose. That is the same trust
rule that already governs whether its file is read at all: an untrusted project gets no say in either
direction, and neither do its skills and prompts.

A name that matches no extension of the build is reported at startup with the file it came from, in
either list. Without that, `keep-sekrets` in an off-list would leave the thing you meant to remove
running, and `memoryy` in an only-list would empty the run of extensions in silence; the only place
you could find either out is the list of what the binary has.

`tau extensions` shows what is installed and what this `tau` contains. Turning an extension off
does not uninstall it; it is still in the binary and still in the file.

## Which ones to install

The twenty-two are written to be **read**. Each is a small, complete answer to one design question,
and together they are the extension API's documentation — which is why three of them are toys. So start
from what you want back, install one at a time, and read `tau extensions` afterwards to see what it
added to every request.

| Want | Install | What it costs |
|---|---|---|
| The project searched properly, by text and by name | `search` | two tools and one command, and the built-in tools answer neither question |
| Work that outlives one answer: a dev server, a watch run | `background` | five tools (`bg_start`, `bg_output`, `bg_wait`, `bg_stop`, `bg_list`), and `bash` cannot do any of it because `bash` waits |
| A question answered in a context that is not yours | `subagents` | one tool, and the only way to spend tokens without spending your context |
| Notes that survive the session | `memory` | three tools, plus a block of remembered notes in the prompt of every session |

Then, when the work asks for it: `checkpoints` for `/undo`, `plan-mode` for sessions that read before
they write, `permission-gate`, `keep-secrets`, `hands-off` and `seen-before-write` as guards. None of
them is on unless you install it, and a guard you did not install costs nothing until the moment you
wish it had been: weigh them by what you cannot afford to have happen, not by their token cost. `git-context` and `changes` for orientation, and `tasks`, `budget`, `handoff`,
`format-on-write`, `structured-output` and `ask-user-question` for their one shape each.

And leave the three under `extensions/examples/` alone: `hello-tool`, `prompt-section` and
`sidebar-status`. They show the shape of a tool, of prompt text and of a widget in the fewest possible
lines, and that is their entire job, which is why they live one directory down rather than among the
extensions you might install. Installing `hello-tool` buys a `hello` function that the model is charged
for on every turn of every session and never calls. If you are here to learn the API they are the three
to open; if you are here to fill an install list they are not on the list.

Nothing is enforced, because the right set is the work's. Four tools is a good default for coding; a
browser session wants `browser`, and a project that must not touch `main` wants `hands-off` and
`permission-gate` whatever they cost.

## What one costs

A tool is not free to add. Its name, its description and its argument schema go to the model on every
request of every session that has the extension, whether or not the model ever calls it — a
description written at length is a tax paid on every turn. Twenty small tools can weigh more than the
conversation you are having, and on a local model with an 8k window that is room taken from the work.

`tau extensions` says what the extensions in the binary cost, tool by tool, and `/tools` says it for
the session you are in, with the total in its heading and the source of each tool in its preview. Both
use the same estimate `/session` uses for the rest of the context, so the figures add up with what is
already shown there. The prompt text extensions add — guidelines and sections — has a total of its
own, because it is charged the same way and is easy to forget.

Read those numbers before installing another, and before deciding that all twenty-two belong in one
project. Nothing here is enforced, because the right set depends on the work: a `browser` that is used
every session earns its tokens, and a demo tool left in by habit does not.

## Writing one

An extension is a library crate with one public function, `extension()`, that returns something
implementing `Extension`. This is the whole of
[`extensions/examples/shapes`](../../extensions/examples/shapes/src/lib.rs) — one extension that shows
the three shapes an extension can take: a tool the model can call, text every request carries, and a
status a frontend may show. Nothing else in the crate is required.

```toml
# Cargo.toml
[package]
name = "tau-ext-shapes"
version = "0.1.0"
edition = "2024"

[dependencies]
tau-coding = { path = "/path/to/tau/crates/tau-coding" }
```

```rust
// src/lib.rs
use tau_coding::extensions::prelude::*;

/// Standing instructions. A project's own belong in its `AGENTS.md`; an extension's follow you into
/// every project, which is also why a harness is usually the better home for them — a harness is
/// versioned with the work, and this is not.
const PROCEDURE: &str = "Read the complete diff before editing.\n\n\
Run the relevant checks before reporting success: `cargo test`, and `cargo clippy --all-targets`.";

#[derive(Default)]
struct Shapes {
    turns: AtomicUsize,
}

impl Extension for Shapes {
    fn name(&self) -> &str {
        "shapes"
    }

    fn register(&self, api: &mut ExtensionApi<'_>) {
        // A tool. Its name and description go into the prompt of every session whether or not the
        // model calls it, which is the whole cost of a demo tool and the reason this one is a demo.
        let parameters = json!({
            "type": "object",
            "properties": {"who": {"type": "string", "description": "Who to greet"}},
        });
        let tool = AgentTool::new("hello", "Greet someone by name.", parameters, |arguments: JsonObject, _context: ToolContext| async move {
            let who = arguments.get("who").and_then(Value::as_str).unwrap_or("world");
            Ok(AgentToolResult::text(format!("Hello, {who}!")))
        });
        api.register_tool(tool.with_prompt_snippet("Greet someone by name."));

        // Prompt text: a section with a heading, and one line in the guidelines.
        api.add_prompt_section(Some("Review procedure"), PROCEDURE);
        api.add_prompt_guideline("Say which checks you ran and what they printed; never report a check you did not run.");
    }

    // A status line. Extensions never draw: they publish a status under a key, and a frontend that has
    // a place for it shows it. With no frontend listening, this is a counter nobody reads.
    fn on_event<'a>(&'a self, event: &'a SessionEvent, context: &'a ExtensionContext) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            match event {
                SessionEvent::SessionStart { .. } => {
                    self.turns.store(0, Ordering::SeqCst);
                    context.set_status("turns", Some("0 completed turns"));
                }
                SessionEvent::Agent(AgentEvent::TurnEnd { .. }) => {
                    let turns = self.turns.fetch_add(1, Ordering::SeqCst) + 1;
                    context.set_status("turns", Some(&format!("{turns} completed turns")));
                }
                SessionEvent::SessionShutdown => context.set_status("turns", None),
                _ => {}
            }
        })
    }
}

/// The entry point `tau install` looks for.
pub fn extension() -> Arc<dyn Extension> {
    Arc::new(Shapes::default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tau_coding::testing::ScriptedSession;
    use tau_coding::testing::fake::FakeTurn;

    #[tokio::test]
    async fn the_model_can_call_the_tool() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![FakeTurn::tool_call("hello", json!({"who": "Ada"})), FakeTurn::text("Done.")];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        assert!(scripted.session.system_prompt().text.contains("hello: Greet someone by name."));
        scripted.ask("greet Ada").await?;
        assert_eq!(scripted.tool_results(), [("Hello, Ada!".to_owned(), false)]);
        Ok(())
    }

    #[tokio::test]
    async fn the_prompt_text_arrives_with_its_source_named() -> Result<(), Box<dyn std::error::Error>> {
        let scripted = ScriptedSession::open(Vec::new(), vec![extension()]).await?;
        let prompt = scripted.session.system_prompt();
        assert!(prompt.text.contains("Review procedure") && prompt.text.contains("cargo clippy --all-targets"));
        assert!(prompt.text.contains("never report a check you did not run"));
        assert!(prompt.sources.iter().any(|source| source.source == "extension shapes"));
        Ok(())
    }

    #[tokio::test]
    async fn the_status_counts_turns() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![FakeTurn::tool_call("bash", json!({"command": "true", "description": "Checking"})), FakeTurn::text("ok")];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        let events = scripted.ask("go").await?;
        let statuses: Vec<&str> = events
            .iter()
            .filter_map(|event| match event {
                SessionEvent::Status { source, key, text: Some(text) } if source == "shapes" && key == "turns" => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(statuses, ["1 completed turns", "2 completed turns"]);
        Ok(())
    }
}
```

The three shapes are independent, and most extensions are one of them: a tool the model calls, or text
the model reads, or a status a frontend draws. A tool is a name, a description, the JSON schema of its
arguments, and an async function. Tau checks the model's arguments against the schema before the
function runs. `AgentTool::typed` hands the function a struct of your own instead of a JSON object; the
other examples use it.

Installing this one is how you see what the demo costs: `hello` goes into the prompt of every session,
whether or not anything calls it.


## What an extension can do

### Register things

`register` is called when a session opens and again on `/reload`.

| Call | Adds |
|---|---|
| `api.register_tool(tool)` | A tool. One with the name of a built-in tool replaces it. |
| `api.register_command(name, description, handler)` | A slash command. The handler gets the text after the command and returns text to show. |
| `api.register_command_with_details(name, description, usage, aliases, handler)` | The same, with a usage line for `/help` and alternate names. A name or alias already used by a built-in or another extension rejects the whole registration. Prompt templates cannot shadow an accepted command. |
| `api.add_prompt_guideline(text)` | One line in the guidelines of the system prompt. |
| `api.add_prompt_section(title, body)` | A section of the system prompt. `/system` shows where it comes from. |
| `api.register_provider(table)` | A provider, or changes to a built-in one: the same table as in `config.toml`. |
| `api.register_provider_factory(name, factory)` | Your own `ModelProvider` for a provider's models, for a local runtime for example. |
| `api.register_message_renderer(custom_type, renderer)` | How messages of one custom type are shown. |
| `api.register_tool_renderer(tool_name, renderer)` | How one tool's call and its result are shown. Any tool, including a built-in one. |
| `api.register_widget(widget)` | One line above the input, redrawn every frame. Up to four rows in all. |
| `Extension::on_key(key)` (a hook, not a registration) | Take a key that no binding claimed. |

A command:

```rust
api.register_command("standup", "Summarize today's work.", |args: String, context: ExtensionContext| async move {
    let turns = context.session.stats().turn_count;
    Ok(Some(format!("{turns} turns so far. {args}")))
});
```

### Watch and step in

Every method has a default that does nothing; implement the ones you need.

| Method | When | It can |
|---|---|---|
| `on_event` | Every [session event](../reference/events.md) except notices and statuses. | React: count, log, show a status. |
| `on_input` | Before a prompt is sent. | Leave it, rewrite it, or handle it so that nothing is sent. |
| `before_tool_call` | Before a tool runs, with its checked arguments. | Block it, with a reason the model sees. |
| `after_tool_call` | After a tool finished. | Change the result the model sees. |
| `transform_context` | Before every model request: the agent's, and the ones Tau makes itself for a summary or a session name. | Change the messages of that request. Nothing is saved. |

Tau normally waits for each hook, so long work belongs on a task of its own. Events from
separate actions, such as typing a follow-up or switching models during a run, can overlap.
After Tau saves an automatic title, it calls each extension in installation order, dividing
what remains of three seconds among the remaining handlers. A slow callback may finish
later. It cannot keep the run from settling or the next extension from hearing the title.

After a run, an extension hears `agent_settled` before anything the session does next:
another run, a compaction, `session_shutdown`.

- A settled handler may start a run or compact. Before that work starts, the extensions
  after it get their settled event. The new run does not wait for the handler that started
  it to finish. Use an extension subscription to follow that run; the wait returns
  `SessionError::Closed` if closing starts.
- An extension has three seconds for `agent_settled`. If it is still busy with it when
  something next needs every extension to have heard (another run starting, a compaction, a
  close, the user interrupting), Tau says so in a notice, tells the extensions after it, and
  goes on without waiting for that one: one extension cannot hold the session. An extension
  that starts the next thing from inside its own `agent_settled` handler gives the ones after
  it this same three seconds on every step, since nothing else is in a position to wait for
  it there. Nothing times a slow extension out on its own if nothing asks to go on meanwhile.
- An extension that wants to close its session calls `context.session.request_close()` and
  returns. It must not wait for the final shutdown event from inside a callback or from a
  task the callback waits on. Only the session owner awaits `CodingSession::close()`. Dropping
  that wait leaves shutdown running. If an owner handle is used from a Tau callback, it
  requests shutdown but returns `CloseError::Reentrant` instead of waiting.
- Closing refuses new prompts, messages, compactions and shell commands, then waits for a
  run to settle and flushes the session. Ordinary callbacks are no longer admitted once
  shutdown delivery starts. If an earlier callback is still active after its grace, Tau skips
  that extension's shutdown callback to avoid calling it out of order. The remaining shutdown
  callbacks run concurrently under one three-second deadline. `CloseReport` distinguishes
  skipped callbacks from shutdown callbacks that did not finish. An admitted native callback
  may run late, but cannot start new session work or overtake shutdown on the same extension.
  `session_shutdown` is the last event on the owner's stream.

Blocking a tool call:

```rust
fn before_tool_call<'a>(&'a self, call: &'a ToolCall, _context: &'a ExtensionContext) -> BoxFuture<'a, ToolGate> {
    Box::pin(async move {
        let path = call.arguments.get("path").and_then(|path| path.as_str()).unwrap_or_default();
        if path.starts_with("secrets/") { ToolGate::Block("secrets/ is off limits.".to_owned()) } else { ToolGate::Allow }
    })
}
```

A gate can read the conversation as well as the call. The
[seen-before-write](../../extensions/seen-before-write/src/lib.rs) example holds back a `write`
whose file has not been shown, and answers that by walking `context.session.messages()` for the
readings of that file, newest first, and comparing the moment of the newest one with the moment the
file was last written. It keeps nothing of its own, which is what makes a resumed session know what
it was shown before it was saved, and what makes a reading on a branch nobody is on stop counting:
the question is asked of the conversation each time, so the conversation is the only thing that has
to be right.

A gate can hold a *place* as well as a command.
[hands-off](../../extensions/hands-off/src/lib.rs) refuses `write` and `edit` on paths listed in
`.tau/pins` or given to `/pin`, and the refusal says which of the two set it, because "who said no" is
the first thing a person asks and the first thing a model needs in order to route the question. Three
rules in it are worth copying in any gate that works on paths:

- The path a call names and the path a pin holds are both resolved against the project and folded, so
  `db/x.sql`, `./db/x.sql` and `db/../db/x.sql` are one file. A gate that compared strings would hold
  back writes it had every reason to allow, which is the failure that makes a guard get uninstalled.
- A file that does not exist yet is still pinned. Much of the point is a file that must never be
  created, and a check that starts by asking the file system has already answered the wrong question.
- Reading is never held back, and the reason is in the header rather than implied: looking is not what
  a pin is for, and a guard that stopped `read` would leave the model unable to find out why its own
  change was refused.

What it does not claim is the useful part of the documentation. A shell can write anything, so `bash`
is not covered; a pin is a speed bump against an honest mistake, and the sentence in the refusal that
says *do not make a copy under another name* is there because the failure mode of a refused write is a
cleverer refused write, which no gate can see coming.

A command that writes something about the session should write what the *record* says.
[handoff](../../extensions/handoff/src/lib.rs) produces a Markdown digest of the session — the first
prompt, the files a tool reported changing and in what order, the last thing the model said — from the
conversation itself, with nothing generated. That is what makes it safe to act on: a summary a model
wrote can leave out the one constraint that matters and nobody can tell, and a hand-off that leaves it
out is worse than no hand-off. Two details carry the rest of the design: it recognises its own marker
line and will not overwrite a `HANDOFF.md` it did not write, and a section with nothing in it says so
in words rather than being dropped, because a blank reads as "nothing changed".

Ordinary hooks are called in the order the extensions were installed. If one panics, Tau reports
it, and what the hook was handling does not pass, because a hook that can change something
may be there to hold it back:

| The hook that failed | What happens |
|---|---|
| `on_event` | Nothing more. The event still reaches everyone else. |
| `on_input` | The input is not sent. You are told, and can send it again. |
| `before_tool_call` | The call is blocked: a gate that failed has not said yes. |
| `after_tool_call` | The model gets an error instead of the result, which says that the call may have run. |
| `transform_context` | The request is not sent. The agent's turn ends with an error, and so does a summary. If only the naming request fails and the run succeeds, Tau uses the first words of your prompt. |

Only the first three failures of an extension are shown; one that fails on every event would
otherwise bury the conversation. [permission-gate](../../extensions/permission-gate/src/lib.rs)
is a whole extension built on `before_tool_call`.

`before_tool_call` and `after_tool_call` both get the arguments the tool runs with: checked
against the tool's schema, with the small repairs that check makes (a number where a string
was asked for). The `bash` tool runs your [`shell_command_prefix`](../reference/configuration.md)
before the command; a gate sees the command, not the prefix, which is your own setting.

A gate holds tools back by name and argument. So a tool of yours that runs a command is a tool a
`bash` gate will not see: [permission-gate](../../extensions/permission-gate/src/lib.rs) guards
the tool named `bash`, and [background](../../extensions/background/src/lib.rs) starts commands
under `bg_start`. Guard both names, or do not guard commands.

A gate can act on a number as well as on a pattern: [budget](../../extensions/budget/src/lib.rs)
holds `write`, `edit`, `bash` and `bg_start` back once the session's own estimate has passed the
limit you set, and says so in the conversation so the model finishes instead of trying the next
tool. Reading is never held back, because a wrap-up often has to look something up to describe it.
A tool gate that blocks without an alternative gets the same call again, from a different tool if
nothing else comes to mind.

A gate can also stand between the model and a file on the machine.
[keep-secrets](../../extensions/keep-secrets/src/lib.rs) holds back any tool call that names a
file whose name says what it holds — `.env`, `credentials.json`, `id_ed25519`, anything under
`~/.ssh` — whatever the tool is called, because a search tool that prints a key file is the same
file reaching the model by another route. Two decisions in it are worth copying:

- It guards contents coming *in*, not bytes going *out*. `write` and `edit` are left alone, so a
  placeholder can still be put in `.env`; a model that was refused a file cannot have read it.
- Every refusal names the way past itself (`!grep -m1 NAME .env`, `/secrets add .env`), because a
  guard that only says no is a guard that gets uninstalled the first time it is in the way of
  something real.

It is a speed bump, not a sandbox, and the documentation of it says so: a shell line cannot be
proved to do nothing with a file, so the gate reads the plain cases and not the clever ones.

A hook that comes *after* a tool can add to what the model is told, and
[format-on-write](../../extensions/format-on-write/src/lib.rs) is that extension: it runs the
project's formatter over a file `write` or `edit` has just put down, compares the bytes, and adds one
line to the result when they differ — *the file on disk is not byte-for-byte what you wrote; read it
before an edit that depends on exact text*. The note is the feature. Formatting a file and saying
nothing would leave the model holding a picture of a file that no longer exists, which is exactly the
state `edit` is careful about everywhere else. When the formatter changes nothing, nothing is said: a
note that fires every write is a note the model learns to ignore.

Tau reads extension names once when the session opens. Of two with the same name, only
the first is used. An extension whose name panics is skipped. `/resources` reports both problems.

A hook can block a call but not change its arguments. A changed call would run something the
session file does not show. Block it and say what to call instead; the model makes the
corrected call itself, on the record.

### Reach the session

Hooks and command handlers get an `ExtensionContext`. Its `ExtensionSession` exposes the
conversation, model, and statistics, and lets extensions send messages or request close.

| Call | Effect |
|---|---|
| `context.notify(text, level)` | Tell the user something. Not part of the conversation. |
| `context.set_status(key, text)` | A status line for frontends that have a place for one. |
| `context.ui()` | Ask the user: `select`, `select_or_type` (the same list, with a typed answer allowed), `confirm`, `input`. Check `is_interactive()` first; print mode has nobody to ask. |
| `context.session.session_id()` / `session_name()` | What this session is called, by the person or by Tau. |
| `context.session.send_user_message(text, behavior)` | Send a prompt, or queue it if the agent is running. |
| `context.session.session_id()` | Which session this is. An extension that keeps files of its own files them under it, so two sessions in one directory do not share them. |
| `context.session.send_custom_message(...)` | Add a message of your own type to the conversation. |
| `context.session.append_custom_entry(type, data)` | Store data in the session file. The model never sees it. |
| `context.session.custom_entries(type)` | Read back what you stored, oldest first, from the conversation as it now stands. The last one is the current one. |
| `context.session.line()` | Every entry of the conversation as it now stands, oldest first, including the ones that are not messages. |
| `context.session.subscribe()` | Listen for run events. Starting or waiting on the subscription returns `Closed` when closing starts. |
| `context.session.request_close()` | Stop admitting work and start shutdown without waiting. |

Data an extension stores is part of the session, so it survives `/reload`, a restart, and
coming back to the session next week — which is the only reason to store it rather than keep it
in a field of your own. Reading it back has the same rule as the conversation: only the line the
person is on counts. `append_custom_entry` writes an entry, and an entry on a branch that was
abandoned stays in the file, so a value saved before someone went back and tried another way is
history, not state. `custom_entries(type)` returns the values of your type on the current line,
oldest first, and leaves the rest alone. The [tasks](../../extensions/tasks/src/lib.rs) example
keeps a checklist this way.

A question waits until it is answered. To give it a time limit, put one around the call,
for example `tokio::time::timeout(limit, ui.select(title, &options))`: when you stop waiting,
the question leaves the screen.

A list of choices is a shortcut, not a fence, and [`UiBridge::select_or_type`] asks for one that
lets the person say something else instead. It answers with a `Choice`: `Selected(index)` for a row
taken, `Typed(text)` for words of their own. The default implementation falls back to `select`, so a
frontend that cannot take typed text still answers — which is why a question asked this way costs
nothing to ask, and why an answer in someone's own words is worth reporting as what they said
rather than as the option it resembled.

[`UiBridge::select_or_type`]: ../../crates/tau-coding/src/extensions.rs Questions from several extensions are shown one after the
other, in the order they were asked.

A question can also stop waiting. `ask_user_question` takes `timeoutSeconds`, and when it runs
out the answer to the model is that nobody answered *and the dialog is gone*. Dropping the future
is what removes it: the interface watches for a closed reply channel and clears a modal nobody is
waiting for, so a limit asked for by the tool does something a limit wrapped around the tool call
from outside cannot — it leaves nothing behind for the person to answer a minute later into a run
that has already moved on.

Tools are registered before the session exists, so a tool that needs the session keeps the
handle from `api.session()` and calls `.get()` on it when it runs. The
[ask-user-question](../../extensions/ask-user-question/src/lib.rs) example does this.

A tool that runs a shell command should start it with
`tau_coding::tools::bash::start_command` rather than build a `Command` of its own. That is what
the `bash` tool uses: the same shell, the same non-interactive environment (no terminal, no
pager, no credential prompt redrawing over the interface), the working directory and
`shell_command_prefix`, a process group of its own, and a guard that stops everything the command
started — the group on Unix, the shell's whole process tree on Windows — rather than only the shell.
Every one of those rules was learned the hard way, and a tool that reinvents
them separately will get some of them wrong.

Extensions do not draw. They publish notices, statuses and messages, and each frontend shows
them its own way: the interface, print mode and RPC clients all get the same events. A custom message with
`display: false` is context for the model; it can still be stored, made available to API
clients, or quoted by the model. Do not put secrets in it.

### Open a session of its own

A tool that hands part of the work to a second agent opens a `CodingSession` for it. Two
options matter for such a child:

```rust
use tau_coding::session::{CodingSession, ExtensionSession, SessionError, SessionOptions, SessionTarget};

/// A session for a part of the work: the parent's project and model, a conversation
/// of its own that is not saved, and no tool but `read`.
pub async fn child_of(parent: &ExtensionSession) -> Result<CodingSession, SessionError> {
    let mut options = SessionOptions::new(parent.paths().clone(), parent.cwd(), parent.config().clone(), parent.catalog());
    options.target = SessionTarget::Ephemeral;
    let model = parent.model();
    (options.provider, options.model) = (Some(model.provider), Some(model.model));
    // The project's own files, only if the user let the parent load them.
    options.trust_override = Some(parent.project_trust().1.trusted);
    options.allowed_tools = Some(vec!["read".to_owned()]);
    CodingSession::open(options).await
}
```

- **Trust.** A session that has nobody to ask does not trust a project nobody has decided
  about, so a child would lose the project's instructions and skills even when the user let
  the parent load them. Hand the parent's decision on, as above. Do not set it to `true`
  outright: a project the user declined would then be loaded into every child.
- **Tools.** `allowed_tools` names the tools the child may have. It applies to the whole
  list, the tools of extensions included, and again after every reload.

## One that asks another program

[git-context](../../extensions/git-context/src/lib.rs) tells the model which repository it is
in — the branch, what is changed, what was committed last — by asking Git once, while the session
opens. It is the example of two things an extension that runs a program has to get right.

**A reading, not a write.** It runs `git status` and `git log` and nothing else, and it passes
`--no-optional-locks` so that even the status does not refresh the index by writing to it. An
extension that ran `git add` or `git checkout` on the person's repository would be doing the thing
the four tools are arranged so that it cannot do.

**A bounded wait.** A child process can stop answering: `git status` will wait on a lock another
Git holds, and a session that blocks on it shows nothing at all. So the program is killed after a
short limit and the answer is reported as unknown rather than late — which means a test can point
the same code at a script that sleeps, and check the wait really is bounded.

What it could not learn stays out of the prompt. A section saying "nothing changed" because Git did
not answer would be the worst possible way to be uncertain, so no section is added at all, and
`/git` — which says the same thing in the same words the model was given — is where the reason goes.

`/git diff` is the one place where that line between the two readers moves. The summary of a
repository is names, and names go to the model; a *diff* is the contents of somebody's unfinished
work, and it goes to the person's screen and nowhere near a provider. It is also the answer that
cannot be capped by counting: a diff of a generated file is thousands of lines, so it is cut, and
the cut says how much is missing and where to read the rest.

### Refusing a project

`Extension::trust_policy` answers the trust question from the extension, before anybody is asked:

```rust
impl Extension for Lockdown {
    fn name(&self) -> &str {
        "lockdown"
    }

    fn trust_policy(&self) -> Option<Arc<dyn TrustPolicy>> {
        Some(Arc::new(|request: &TrustRequest| {
            // Refuse where the tree carries a marker of its own.
            request.cwd.join(".no-agent-files").is_file().then_some(TrustChoice::DeclineRun)
        }))
    }
}
```

Two limits are the feature, not the fine print:

- **A policy can refuse; it cannot grant.** An extension that returns `TrustExact` is ignored and
  the question still reaches the person. If a dependency could hand out trust, the prompt would be
  decoration — the whole value of "may this project's files load?" is that a human answered it.
- **A policy saves nothing,** and a refusal is for the run. A rule that wrote the trust file would
  turn one extension's opinion into a permanent setting that nobody agreed to.

Where it sits in the order: your `--approve` outranks a policy, because that flag is you speaking;
`/trust yes` outranks it for good, because that is you deciding. A policy runs after a saved
decision (so you can overrule it and have that stick) and before the prompt (so you are not asked to
decide something already refused). A policy that panics has no opinion, and the session opens.

### Drawing a tool

`register_message_renderer` decides how a message *you* made is shown.
`register_tool_renderer` decides how a *call* is shown: the line under its mark, and the text of its
result. It is keyed by the tool's name, so an extension can draw its own tool, and can also draw
`read`, `bash`, or a tool another extension added.

```rust
impl ToolRenderer for SearchRenderer {
    fn render_call(&self, call: &ToolCallView) -> Option<String> {
        let pattern = call.arguments.get("pattern")?.as_str()?;
        Some(format!("{} \"{pattern}\"", call.name))
    }

    fn render_result(&self, result: &ToolResultView) -> Option<String> {
        // `None` means "draw it the plain way", which is what Ctrl+O asks for.
        (!result.expanded).then(|| "40 matches in 6 files (Ctrl+O shows them)".to_owned())
    }
}
```

Four things about the contract:

- `None` from either method keeps Tau's own rendering. An extension that only cares about results
  implements one method; the other has a default.
- `render_result` is told whether the person has opened the fold (`Ctrl+O`). A renderer that ignores
  `expanded` and always returns a summary makes the fold a lie: the whole text is never on screen.
- `result.details` is the structured payload the tool attached with `AgentToolResult::with_details` —
  `Value::Null` for most tools. `text` is what the model was given; `details` is the same answer in the
  shape it was written in, and this is the only place a frontend can get it. A tool that submits a
  structured answer therefore gets one renderer that can draw a headline and a list rather than a blob
  of text.
- `result.submitted` is true when the tool ended the run with this result (`terminating()`), which means
  the result *is* the answer rather than a step towards it. Tau already stops folding it; a renderer that
  wants to weigh it differently — a headline in bold, say — can branch on it.
- The **model is shown the real arguments and the real result.** This draws the transcript, not the
  conversation. [search](../../extensions/search/src/lib.rs) uses it for exactly that: a search
  that returns two hundred lines is two hundred lines for the model and one line for the person
  until they ask.

A renderer that panics is caught, its answer dropped, and the tool is drawn the plain way. The
guard is in one place (`DrawOpinions`), so every front end behaves the same about it.

### Drawing a line of your own

`register_widget` puts one line above the input, between the status line and what the person is
typing:

```rust
use tau_coding::extensions::prelude::*;

struct PlanWidget {
    on: Arc<AtomicBool>,
}

impl Widget for PlanWidget {
    fn render(&self, view: &WidgetView) -> Option<String> {
        // `None` means no row at all, which is what an idle state should return.
        self.on.load(Ordering::SeqCst).then(|| format!("plan mode on -- {}", if view.running { "writing the plan" } else { "read-only" }))
    }
}
```

`render` is synchronous and runs on every frame, because the line has to be true on the frame it
appears on — a widget whose text is cached from an earlier event says something the session stopped
being. Keep it cheap. What it may see is a snapshot: the directory, the model, whether a turn is
running, how many messages there are, the session's name, the turn and token counts, and the cost.
It cannot call back into the session, and that is not an oversight: a widget holding the draw path
while waiting on a lock the draw path holds would show up as an interface that stops redrawing, in a
feature that is decoration.

The money and token figures are **the session's own** — the same `SessionStats` that `/session`
prints and the sidebar shows. That matters more than it sounds like it does: an extension that keeps
its own tally of cost will eventually disagree with the number Tau prints, in a screen where both are
visible at once. And `estimated_cost` is an `Option` for the reason `SessionStats` gives it one — some
models have no known price, and a total computed across them is a number too low to trust. A widget
that turns `None` into `$0.00` is telling the person the conversation was free.

(A test now asserts the widget's numbers *are* the session's numbers, which is the only way the claim
stays true when someone changes how stats are counted.)

Three limits are the design, not the fine print:

- **One line each.** Two widgets make two rows, in registration order. There is no placement, no
  size, no region: an extension that can size and place output can make the thing being typed
  disappear, and there is no good way to arbitrate two that both want the same rows.
- **Four rows at most,** however many are registered, and the strip gives rows up before the input
  does. A terminal that is six rows tall keeps its input.
- **`None`, or a line of spaces, draws nothing.** An idle state should return `None` rather than a
  row saying so: a strip that reads "planning is off" on every frame trains the person to ignore the
  strip.

A widget that panics draws nothing, like a renderer, and the rest of the strip still draws.

[`plan-mode`](../../extensions/plan-mode/src/lib.rs) uses one to show the mode without being asked.

### Taking a key

`Extension::on_key` is offered a key press and may take it:

```rust
use tau_coding::extensions::prelude::*;

struct Vimish;

impl Extension for Vimish {
    fn name(&self) -> &str {
        "vim-ish"
    }

    fn on_key(&self, key: &KeyEventView) -> KeyAction {
        match key.key.as_str() {
            // The canonical spelling: the same text a person writes under `[tui.keybindings]`.
            // `ctrl+g` is a key no Tau binding answers to. Choose one of those -- a bound key is
            // never offered, so `"ctrl+k"` here would quietly do nothing, because Ctrl+K is the
            // command menu.
            "ctrl+g" => KeyAction::Consume,
            _ => KeyAction::Pass,
        }
    }
}
```

It is **synchronous**, unlike nearly every hook in an extension, and that is not an oversight. This is
the path a keystroke takes. An await here means either the keyboard waits on a future an extension
controls, or the key is not really intercepted; a frozen keyboard is worse than a frozen redraw. Do
not block in `on_key`, and do not start anything you intend to wait for — register a tool or a
command for that.

**What is never offered.** Two kinds of key stay out of reach, and no extension can ask for them:

- a key while a question or a list is on the screen — the modal owns those keys, and eating the
  answer to a question is the one thing a person cannot recover by typing it again;
- a key that a binding answers to: interrupt, quit, the fold, the pickers. **Quitting is not
  something a dependency gets to make harder.** An extension that could take Ctrl+C would turn
  "press it twice" into a suggestion.

So what an extension can take is exactly the input that would otherwise have gone to the editor as
text. That boundary is drawn by position — the intercept runs after the keymap declines — rather
than by a list of forbidden names, which is the kind of list that goes stale the day someone adds a
binding.

### What a key handler cannot be

`on_key` returns before anything is awaited, so it can only do what is finished by the time it
returns. That rules out more than it first looks like. A key that turns a mode on and off *for the
model* — the way `plan-mode`'s `/plan` does — is not one of them: the command tells the conversation
the rules changed, and a hook that cannot `await` cannot send that message. What you would get is an
extension that flips its own flag and leaves the model working under the old rules, which is worse
than no key at all: the person believes something happened that the model never heard about.

So a key may: move the extension's own view state, mark something, consume a keystroke that would
otherwise insert a character. A key may not: change anything the model has to be told about, run a
tool, or ask a question. Those belong in a command or a tool, which are awaited, and a key handler
can be the thing that *opens* one only if the state it changes is entirely the extension's own.

If a key and a command can both reach the same state, keep one owner: let the command be the thing
that changes it, and have the key do no more than put that command in the input. Two half-implementations
of one transition is how they start disagreeing.

The first extension to return `Consume` wins and the key reaches nothing after it. An extension that
panics does not own the key, and the next one is still asked; its failure is reported the same
bounded way every other hook's is, so holding a key down against a broken extension does not print a
notice per keystroke.

A key that types something spells as the character it types, lowercased: `shift+a` is `a`. The
spelling and `[tui.keybindings]` are checked to round-trip — every key an extension is handed parses
back to the key it came from — because a name that means one thing to the interface and another to
an extension is a bug nobody can see from either side.

## Testing one

`tau-coding` has a `testing` feature with a session whose model is a script you write.
Everything else is real: tools run, events are emitted, the session file is written.

```toml
[dev-dependencies]
tau-coding = { path = "/path/to/tau/crates/tau-coding", features = ["testing"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```


The script is the model's side of the conversation. The worked example above carries three such tests —
one that calls the tool, one that reads the prompt the extension added, one that watches the status
events — and they are the pattern: open a `ScriptedSession` with your extension, ask, and assert on what
came back.
`scripted.provider.requests()` shows what the session sent to the model, if you want to
check that too.

## Adding extensions without `tau install`

`tau install` only writes a five-line `main` and builds it. You can write that yourself and
build Tau your own way:

```rust
fn main() -> std::process::ExitCode {
    let mut extensions = tau_cli::builtin_extensions();
    extensions.push(tau_ext_hello_tool::extension());
    tau_cli::main_with(extensions)
}
```

Applications that embed `tau-coding` pass extensions in `SessionOptions::extensions`.
