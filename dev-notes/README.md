# Build journal

How the rewrite was built, phase by phase: what was added, why, how it maps to the Python
version, and how to try it. These notes are for people who work on Tau. The documentation
for people who use it is in [docs](../docs/quickstart.md).

The reference was the Python version at release 0.4.12 (commit `775ed05`), with its open
issues and pull requests read beforehand. The differences that came out of it are listed in
[How this differs from the Python version](../docs/upstream.md).

## The brief, and three answers

The task: rewrite Tau in Rust, fix the issues found on the way, add improvements, and keep
Tau's principles consistent throughout.

Three things were asked back before starting, and answered:

| Question | Answer | What it led to |
|---|---|---|
| Must the files on disk match the Python version's? | "Different files are fine." | Tau's own formats where they are better (one `config.toml`, session files with a header). Later, the files both versions would write to the same place were made to match after all: see phase 9. |
| How are extensions written? | In Rust, not as separate processes. | Extensions are crates compiled into the binary; `tau install` builds it. |
| May a real model be called? | Once, on Bedrock. | Everything is tested on scripted models; one run against the real service at the end. |

## Phases

### 1. `tau-ai`: providers

The messages every layer shares, the stream events, and one adapter per wire protocol:
OpenAI Chat Completions, OpenAI Responses, the Codex backend, Anthropic, Gemini, Mistral and
(new) Bedrock.

- An adapter does not build events by hand. It tells a `StreamBuilder` what the vendor sent,
  and the builder keeps the message so far and emits consistent events. This is where "a
  stream that ends early is an error" and "ids survive empty fragments" are implemented once
  for all adapters.
- `providers/driver.rs` holds what every HTTP adapter shares: sending, retrying, reading the
  stream, cancelling.
- Bedrock needs request signing and the AWS event-stream framing. Both are written here
  (`aws.rs`, `eventstream.rs`) instead of pulling in the AWS SDK, which is larger than the
  rest of Tau together.
- In the Python version these types live in the agent package and the provider package
  imports them. Here they live in `tau-ai`, and `tau-agent` depends on it: one direction.

Try it: `cargo test -p tau-ai`. The HTTP tests start a local server per test.

### 2. `tau-agent`: the brain

Tools with argument checking, the agent loop, the harness, repair of tool history, and what
a session *is* (entries, the tree, replay, a storage trait).

- A run is a task that feeds a channel. Dropping the reader cancels the run, and the task
  still finishes: tool calls get their results and listeners hear `agent_end`. Saving is done
  by a listener, so a cancel cannot lose what happened.
- Hooks (`AgentHooks`) are where a host steps in: before a request (this is how compaction
  runs inside a long run), before and after a tool call, at the end of a turn.

Try it: `cargo run -p tau-agent --example harness`.

### 3. `tau-coding`: the coding agent

In this order: the four tools; resources (skills, prompt templates, instruction files) and
the system prompt; the catalog, configuration, state and credentials; logins and the provider
runtime; then the session: context accounting, compaction, trust, the session manager,
events, extensions, commands, statistics and export.

- The catalog is the Python version's `catalog.toml`, with Bedrock added.
- `CodingSession` is one type with its code split by concern (`session/`: opening, running,
  the model, the tree, commands, resources).

Try it: `cargo run -p tau-coding --example session --features testing`.

### 4. `tau-cli`: the command

The command line, print mode, RPC mode and the housekeeping commands. The crate is a
library with a five-line `main`, so that a `tau` with extensions is another five-line `main`.

### 5. `tau-tui`: the interface

Written on `ratatui`. `app.rs` turns keys into calls on the session, `transcript.rs` turns
events into what is on screen, `view.rs` draws. It is tested by sending keys to the app and
reading the screen of an in-memory terminal.

### 6. Extensions and `tau install`

The `Extension` trait, the example extensions, and `tau install`, which writes a small crate
under `~/.tau/extensions/host` whose `main` passes the installed extensions to Tau, builds
it, and puts the binary at `~/.tau/bin/tau`. The `tau` you run hands over to that binary.

The `testing` feature came with it: an extension's test opens a real session whose model is
a script.

### 7. Diagnostics

A log of failed model requests, without the conversation, and `tau doctor`.

### 8. Documentation, held to the code

The README, the guides, the references and the internals pages. Then tests that compare
them with the code, because "documentation follows implementation" does not hold by itself:
see [testing](../docs/internals/testing.md). Writing these tests found real differences
between what the docs said and what the code did, in both directions.

### 9. The comparison pass

Last, the Python version's documentation was read again, page by page, against what had been
built, to write the list of differences honestly. That reading found things no test had:

- **A shared home.** Both versions use `~/.tau`, and `credentials.json` and `trust.json`
  have the same names in both. With formats of its own, this version would have read the
  Python version's files as empty and then replaced them: saved logins and trust decisions
  gone, and the Python version unable to read what was left. Both files now have the Python
  version's format, entries that are not understood are kept as they are, and a file that
  cannot be read is never replaced.
- **Sessions of the Python version.** They are listed and opened, and they were being
  appended to in this version's format, which the Python version cannot read. Now such a
  session continues in a copy. The Python version's `index.jsonl` was being listed as a
  session; it is skipped.
- **A tool gate that fails.** An extension's `before_tool_call` that panicked let the call
  through. It now blocks it, as the Python version does.
- **Things that were simply missing**: the sixth example extension (`permission-gate`), the
  resume hint on exit, bookmarks and summary instructions in `/tree`, taking back a queued
  message with Up, the `$` marker for shell commands, `--session-id`,
  `--auto-compact-threshold`, the names Pi's RPC clients use, and telling the agent where
  Tau's own documentation is.
- **Tests that waited for time to pass.** A few tests slept and then assumed something had
  happened. They now wait for the thing itself.

What is still different is in [the list](../docs/upstream.md#not-here).

### 10. The review

Then the whole tree was reviewed by readers who had not written it: three read the code for
ways to lose data or to do something nobody asked for, four compared
[the list of differences](../docs/upstream.md) with the Python source, statement by
statement. They found more than a hundred things. What changed because of them:

- **The run loop.** A hook of an extension that panicked while it was being called, not
  only while its future ran, ended the run with no result. A session could stay busy for
  good after a panic or after a race between a run that ends and a message that arrives. A
  cancel between two runs stopped nothing. Hooks that filter (input, the messages of a
  request, a tool's result) now fail closed: what they were handling does not pass.
- **Sessions.** An id chosen with `--session-id` could be taken twice. A file that was no
  session could be opened and written to. Entries that a failed write still owed were
  dropped at close. A session of the Python version lost its name and its directory when it
  was copied, could be archived (which moved a file the Python version finds by its path),
  and was not listed as archived when the Python version had archived it.
- **Trust and credentials.** `trust.json` was read without the lock the Python version
  holds while it writes. A trust file that could not be read still led to a question, whose
  answer went over a "no" nobody could see. A credential the Python version would refuse
  could be saved, which makes that version reject the whole file.
- **The interface.** The trust question opened on "Trust this folder" and took the next
  Enter. A question replaced the one on screen, whose asker then waited for ever. A queued
  message that was taken back was dropped when the prompt was not empty. A panic that Tau
  caught still switched the terminal back under the interface. Leaving waited without limit
  for the session to close.
- **Print mode and the command line.** Piped text that began with `!` ran as a shell
  command. An unknown name after `--tools` silently removed tools.
- **The example gate.** It stopped a harmless command when a later word looked like a flag,
  and missed a guarded one inside a substitution.
- **The list of differences.** Of 36 rows about problems of the Python version, 4 were
  removed: two are no longer true of release 0.4.12, and two could not be shown from its
  code. Most of the others were reworded to say exactly what its code does. Three of the
  reviewers' own verdicts did not hold when the source was read again (`edit` and CRLF, the
  reported context window, models outside the catalog), and those rows stayed. Things listed
  as new that the Python version already has were moved to "The same".
- **What had no test.** Four provider adapters had never been run over HTTP. The `tau`
  binary had never been run by a test. Both are now, and the binary tests found a bug of
  their own: over RPC, the session's last event could be lost when the input ended.
- **Closer to the Python version**, where the difference had no reason: the level a session
  starts at, the summary prompts (four texts differed in wording), hidden files after `@`,
  the sources `tau install` takes, the names for logins, the keys of the suggestion list, a
  high-contrast theme, `since` in `get_entries`, a dropped file pasted as its path, the Git
  branch in the footer.

A fourth round, after the fixes above, read the same ground again plus the parts of the run
loop the first round had not reached in depth. What changed because of it:

- **A wait that could wait on itself.** An extension that starts the next thing (a run, a
  compaction, closing the session) from inside its own `agent_settled` handler relied on
  waiting for the extensions after it to be told first; that wait had no bound of its own,
  unlike a wait for the same telling from outside it, so an extension after it that never
  came back held the caller — the extension's own call to close the session, or to compact,
  or to send a message — for good. The same caller's wait for the session to go idle could
  also be reached from inside its own handler for the very session it would wait on, and
  waited on itself the same way. Both now return, or give the rest of the telling to another
  task, within their grace instead of past it. A telling that nothing had started driving
  yet, because the task that would was doing something else first, looked to a wait for it
  like one about to start any moment, with a deadline that kept moving out as long as
  nothing had started; it is now measured from when the telling was made instead.
- **Messages lost to a panic in a hook.** A host hook that panicked while taking steering or
  follow-up messages lost them: they had already left the queue, and were recorded as taken
  only after the hook that could panic ran. A run's own end-of-run guard cleared what it had
  taken and its own busy flag under two separate locks, with a gap a new run could start and
  take its own message into; the guard now clears both under the one lock the new run's own
  start also takes.
- **A name silently skipped.** A panic while reading the model's answer for a session's name
  used to skip the fallback (naming it from the first words) entirely, leaving the session
  unnamed with nothing said; the read is now inside a `catch_unwind`, so a panic is read the
  same as any other way the model fails to answer. Giving up on a slow model separately used
  to wait, with no limit, for a save or an announcement already under way; it is given the
  same grace once more now, with a notice if that runs out too.
- **A folder two sources could share.** Two different sources could end up with the same
  clone folder, by a few different routes (a 64-bit hash past the length limit, `.git`
  stripped from one but not the other, a case-folding file system, an older build's
  different naming scheme), and the second source would silently build and run in the
  first's clone. Installing now checks a clone that is already there against the source it
  is about to use it for, and refuses if they do not match.
- **A wait that overflowed to infinity read as nothing.** A `Retry-After` number too large
  for an f64 to hold parses to infinity, not an error; that was read as "not a number" and
  fell back to a short retry instead of the long wait, or outright failure, the module's own
  rule asks for. Two related panics, found while reading the same kind of code: a device-
  code login could panic on a value a server sent outside what a duration can hold; a
  provider's own timeout or retry-delay setting in `config.toml` could do the same to every
  request of that provider.
- **A login that lost its own slot.** Starting a new login while one was already in flight,
  or saving an API key for an unrelated provider, could clear the one login's cancel button
  without actually cancelling it, leaving it running with no way to stop it from the
  interface. Each login attempt is now numbered, and only its own result clears its slot.
- **Keys.** An arrow key held with a modifier moved through the prompt's lines or its history
  the same as the plain key, but left the list of suggestions open on text it had already
  moved past. The list now also stays shut, as the guide already said, while only the cursor
  moves after a history recall, not only while nothing changes at all. The offer to quit
  named Ctrl+C even when `clear` was bound to another key, and a paste did not end it though
  it changes the prompt under it.
- **A real result announced as interrupted.** A listener that panicked on the end of a tool
  that had run well left the loop without the tool's result message, and the closing of the
  run then gave the call an "interrupted" result over the one the reader had already been
  given. The closing now writes and announces the result the tool ended with.
- **The moment a session closes.** A shell command could be started, a custom message
  written, and a prompt's input hooks run on a session that had already said
  `session_shutdown`; an event that was being told when the session closed could still reach
  the extensions after the one that held it up. Each is now refused or stopped at the point
  where it would cross the close.
- **Two panics at once.** A panic whose own value panics again when it is dropped cut the
  closing of a run short, and an extension whose `name` panicked kept an event from the
  extensions after it. Both are passed over now.
- **The naming grace.** It ran from the end of a compaction after the run, not from the end
  of the run, and a run that failed inside Tau left the request for a name running, which
  could rename the session after it had settled. The grace runs from the end of the run, and
  the request is dropped when the run fails.

The review of those fixes (`79b5a3a`) found remaining races. Closing now has one task and
one result, independent of the first waiter; callbacks can request close without waiting on
themselves. The session stops admitting work, drains the active run, retries pending writes,
and gives shutdown handlers one shared deadline. A title request returns a candidate only:
it can time out during compaction, and cannot save a name while the run that asked for it
is still able to fail. Recovery uses the current turn and call order, even with reused IDs.

### 12. A search tool

The four built-in tools can read a file, write one, edit one and run a command. They cannot
answer "where is this name?", which is the first thing one wants in a codebase one has not
seen. `bash` with `grep` was the only way, and it depends on what the machine happens to have:
this repository's own machine has no `rg` installed.

[extensions/search](../extensions/search/src/lib.rs) is the answer, and it stays an extension:
the four tools are what this version shares with the Python one, and a fifth would be a change
to what the model is told about every project. Two tools and a command:

- `search` -- a regular expression over the text of the project, `path:line: text`, with
  `mode` for names-only or counts, `glob` to narrow the walk, and context lines. It skips what
  `.gitignore` skips (whether or not the directory is a git repository, because a `.gitignore`
  says what a directory does not want looked at), never walks into `.git`, does not open a file
  over 8 MB, counts a binary file instead of printing it, and stops at 200 matches while saying
  that it did.
- `find_files` -- the same walk by name: a glob when the pattern has glob characters, a part of
  a name when it does not.
- `/search` -- the same answer for the person at the keyboard, with no request to the model.

The walk is sorted before any file is opened, so the same question gives the same answer twice;
a model that sees two different first matches for one pattern learns nothing from either. The
work runs on a thread of its own, as the costly parts of `read` do. A cancelled search returns
what it had found and says it was interrupted.

It brings in `ignore` (which the interface already uses for `@` completion) and `regex`, and it
is tested against this repository itself: a search for `fn kind\(&self\)` over `*.rs` finds the
two files that have it and no path under `.git` or `target`.

### 13. Checkpoints and `/undo`

An agent that edits files gets it wrong sometimes, and the cost of getting it wrong is the thing
it overwrote. The session file holds every diff, so a change could be read back out and put in
by hand; nothing put it back. [extensions/checkpoints](../extensions/checkpoints/src/lib.rs)
does, for the two tools whose arguments name the one file they change:

- `before_tool_call` copies the file aside, on a thread of its own, before `write` or `edit`
  runs; `after_tool_call` hashes the file again and keeps the pair only if the two differ. A
  write of the bytes that were already there, and an edit that failed before it wrote, leave
  nothing behind.
- `/undo [count]` puts files back newest first, so a chain of changes to one file unwinds in
  order. A file that holds something other than what the tool left is one a person has edited
  since: it is skipped and named, and `--force` is what overrides that. A checkpoint of a file
  that did not exist is undone by removing it.
- The undo is written to the session file as a `checkpoint_undo` entry, which the model does not
  see. The conversation says the model wrote the file; only that entry says the person took it
  back, and a session read next week has to show both.
- `bash` is not checkpointed: a command can change anything, and there is no promise to keep.
- A snapshot that cannot be taken is reported and the tool runs anyway. A gate holds work back;
  a safety net does not.

It needs one thing the extension API did not have: which session it is part of, so that two
sessions in one directory do not share one set of files. `ExtensionSession::session_id()` is
that, and it is in the guide's table of what an extension can reach.

### 14. Background commands

`bash` waits. That is right for a build and wrong for a dev server: the command does not finish,
so the tool call does not, so the run sits there until the model interrupts it -- which kills the
server it wanted to keep. [extensions/background](../extensions/background/src/lib.rs) adds
`bg_start`, `bg_output`, `bg_wait`, `bg_stop` and `bg_list`: a command that outlives the question,
read by line number, stopped by id.

It needed a change in the core, and only because the alternative was copying policy. Commands are
started through `tau_coding::tools::bash::start_command`, which is what `bash` itself uses: the
same shell, the same non-interactive environment (no terminal, no pager, no credential prompt
drawing over the interface -- see issue #1), the working directory and `shell_command_prefix`, a
process group of its own, and a guard that kills the group instead of only the shell. A tool that
built a `Command` of its own would get some of that wrong, quietly. The `bash` tool now starts its
command through the same function; its eleven tests did not change.

Two things the tests insist on:

- **`bg_stop` stops what the command started.** One test starts `sleep 0.4 && touch late.txt &`
  with `sleep 30` in the foreground, stops it, and then lets the time pass: no file may arrive.
  Killing the child alone leaves that grandchild to write it. The test was checked against a
  build that used `start_kill` instead of the group kill, and fails there.
- **A command is stopped when the session closes**, because an extension that leaves a server
  running after its session is gone has leaked a process into the user's machine. Between turns it
  is left alone; that is what it is for.

An answer distinguishes four kinds of quiet: no output yet, no new output, a command that printed
nothing, and a command whose every line has already been read. They are different facts, and the
model draws a different conclusion from each.

### 15. Plan mode

The agent's first answer to an unfamiliar problem is sometimes an edit. [extensions/plan-mode](../extensions/plan-mode/src/lib.rs) is `/plan`: while it is on, `write` and `edit` are held back by
`before_tool_call`, and the block reason tells the model what to do instead -- name the file, the
place, and the text, and let the person decide. A refusal without an alternative gets the same call
again.

Two decisions in it are worth stating, because they are the ones that could have gone the other
way:

- **`bash` runs, and is announced.** Working out what a project does often means running
  something; holding every command back would make the mode about not doing anything rather than
  about not changing files. So a command the model asks for produces a notice first, and the
  person can interrupt. What the mode does not claim is to be a sandbox: a command can write a
  file, and the guide says so and points at `permission-gate` for holding commands back.
- **The mode change is a message in the conversation.** A mode the model cannot see is a mode the
  model keeps trying to work around, and a session re-read next week should show when the rules
  changed. `send_custom_message` with `display: true` does both in one call.

`/plan` with no word toggles and says which way; `/plan maybe` is refused rather than guessed at,
because guessing wrong about a mode switch is a surprise in the worst direction. A reload rebuilds
what is registered, and the mode a person switched is deliberately not one of those things.

## Decisions worth knowing

These were made during the build without asking. Each can be made the other way.

| Decision | Instead of |
|---|---|
| One `config.toml` that Tau never writes, plus `state.json` for what Tau remembers. | The Python version's four settings files. |
| A configured default model wins over the model used last. | Last used wins. |
| Extensions cannot rewrite a tool call's arguments, only block the call. | Rewriting, as in the Python version. |
| Independent llama.cpp server, bounded catalog refresh, and no binary self-update. | Starting a local server or depending on a Python release channel. |
| Offline HTML with opt-in attachments; read-only resource browsers. | Embedding full JSONL by default and editing prompt templates inside the interface. |
| Request signing for Bedrock written by hand. | The AWS SDK. |
| `ratatui` for the interface. | Any other terminal library. |
| The version is 0.5.0. | Continuing the Python version's numbering. |
| The trust question opens on "Not now" and takes no key for a moment. | Opening on "Trust this folder", as the Python version does. |
| Without a terminal, a prompt is answered in print mode. | Refusing to start without `-p`, as the Python version does. |
| A hook of an extension that fails blocks what it was handling. | Letting it pass. |
| RPC `fork` copies into a new session, like `/fork`. | Going back in place, as the Python version's `fork` does. That is `branch` here. |
| Leaving the interface waits at most five seconds for the session to close. | Waiting until it has. |
| An extension has three seconds for `agent_settled`; then Tau goes on without it and says so. | Waiting for it as long as it takes, as the Python version does. |
| A session name the model has not given 20 seconds after the run is made from the first words. | Waiting for the name without limit, as the Python version does. |
| A session that has closed refuses a message, a compaction or a shell command. | Starting a run that nobody sees. |
| A key binding that cannot work (the key of another action, Ctrl+J) is refused and said. | Accepting it, with the first action in the table winning. |
| In print mode, a Ctrl+C that comes when the run is over and only the session's closing is left ends Tau at once. | Waiting up to ten seconds for the close, or for a second Ctrl+C. |

## What was run by hand

The tests are the record of what works. These were run by hand in addition, on macOS:

| What | How | Result |
|---|---|---|
| The path a Bedrock request takes | The release binary against a stand-in for Bedrock on this machine. The stand-in checks every request with botocore, AWS's own library: the signature, and the shape of the request body. Two scripts with tool calls; five runs, the last with the credentials coming from a profile's `credential_process`, as on a real account. | 17 of 18 requests were accepted. The one that was not showed that a blank text block is refused; that is fixed and tested, and the three runs after the fix had no refusal. |
| That Tau can reach the real endpoint | One request without credentials, through Tau's own HTTP client. | The service answered (404, `UnknownOperationException`, over HTTP/2). No model was called. |
| That the account may use the model | The AWS command line: the profile's credentials, and the model's availability. | Authorized and available. No model was called. |
| `tau install` from end to end | The test `crates/tau-cli/tests/install.rs`, on 30 November 2026, also from a fresh clone. | Passed, in about 34 seconds with the dependencies already built: built, the tool of the installed extension answered, uninstalled. |
| That the fixture is what its script makes of the Python source | The test `the_fixture_is_what_the_script_makes_of_the_python_versions_source`, on 1 December 2026, against a checkout of commit `775ed05`. | Passed: the script's output is the fixture, byte for byte. |

## Against real services

The one live run this project is authorized to make against a real model was made on 1
December 2026, 09:28:37 to 09:28:40, with the release binary of the frozen commit
(`830a7fd48047cceb5de24255561d3aae66f4a6dd`, release binary sha256
`83c141e8f4f9d1132f311170e864f7b6736565836feb7459fe189f345659224c`), through Amazon Bedrock,
using an approved development profile, model `global.anthropic.claude-haiku-4-5-20251001-v1:0`, against
a synthetic scratch project: a prompt asking Tau to read three numbers from a file, add them,
write the sum to a new file, and say the sum in a sentence.

Three turns, three requests to the model. Tau called `read` once, then `write` once, then
answered. The written file holds `100`; the answer was "The sum of the numbers in numbers.txt
is 100."; both are right (12 + 30 + 58). Token usage by turn (input, output, total): (2022,
125, 2147), (2164, 100, 2264), (2301, 16, 2317); summed, 6487 input, 241 output, 6728 total.
The run exited 0, with nothing on standard error. The request-signing code written for this
(see "Decisions worth knowing") is proven against the real service by this run, not only
against the local stand-in the rehearsals before it used.

The reliability changes after that run were not checked against the real service: the one
authorized run had already been made. The release binary of `79b5a3a` (sha256
`ebf6cb45553c8be41040893b42bc8c8e090614c9ac66bd7ad72d0218fda7294f`) was run against the
local stand-in with the same script instead: four requests, every signature accepted by
botocore, the same sum written.

Account logins (Codex, Anthropic, Copilot) have not been tried against the real services at
all; that was out of scope for the one run this project is authorized to make.

## Checks

```bash
cargo fmt --all --check
cargo test --workspace
cargo clippy --workspace --all-targets
cargo test -p tau-cli --test install -- --ignored    # builds a second tau; minutes
TAU_PYTHON_SOURCE=/path/to/tau cargo test -p tau-coding --lib -- --ignored the_fixture_is_what_the_script
```

The first three are clean. The code is written wide (one thought on one line where it
fits), and `rustfmt.toml` says so, so that `cargo fmt` keeps that style instead of
rewrapping it.
