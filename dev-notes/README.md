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

### 11. Continuous integration

Everything above was built and checked on one machine, running macOS. [The list of
differences](../docs/upstream.md) said it plainly: "This version has been built and run on
macOS only. The code has paths for Linux and for Windows, and nobody has run them."

`.github/workflows/ci.yml` runs the three documented checks on Linux, macOS and Windows on
every push and pull request, with clippy's warnings made errors, and the ignored `tau
install` test on a merge to `main`. Nothing in it contacts a model: the suite is scripted
from end to end, so a run needs no key and no network.

The first run found what that sentence had predicted. On Windows **no file lock could be taken
at all**, and so no session could be written: `File::lock` and `File::lock_shared` go to
`LockFileEx`, which asks the handle for write access and for read access respectively, and Tau
opened every lock file for appending alone. Eight tests in `tau-agent`'s session storage failed
with `Access is denied (os 5)` -- the storage tests, and with them every saved session, every
credential, every remembered state. Lock files are now opened for reading and writing
(`crates/tau-agent/src/session/storage.rs`, `crates/tau-coding/src/fsutil.rs`), and the session
file for writing beside appending, so that the rollback of a failed write can truncate it back
to where it started. None of this shows on Unix, where `flock` never looks at how the handle was
opened; `a_lock_file_takes_both_an_exclusive_and_a_shared_lock` says what the access is for.

Two runs of `tau install` found two more things of the same kind, both about a path being a
different thing in different places.

`Path::canonicalize` answers on Windows with a *verbatim* path (`\\?\C:\...`), which is for the
Win32 file system alone: `git` refuses to make a directory whose name begins with the prefix, so
no Git source could be installed there, and the generated host manifest was full of paths no
other program wanted. `fsutil::plain_path` takes the prefix off when what is left still means the
same thing and keeps it where the old length limit, or a final dot the file system would hide,
needs it. The first version of that helper did nothing at all, because the prefix was written with
the wrong count of backslashes inside a raw string -- and its own test agreed with it, because it
was written against the same wrong literals. The Windows run repeating the same message as before
the fix is what showed it. The manifest now writes `/` between the parts of a path, which Cargo
reads on every platform and a person can read without counting backslashes.

And a clone folder is a path, not only a name: `~/.tau/extensions/src/<the whole source, written
with `%` and hex for everything a file system dislikes>`, with `.git/objects/pack/pack-<40
hex>.keep` git makes inside it. On a CI runner that is past the 260 characters git for Windows
works to by default, with nothing else on the machine being long -- `Filename too long`, and
`git clone failed` saying nothing else, because a git run that was not shown to the terminal
discarded its stderr. So: `git` is called with `core.longpaths=true` (its own answer to its own
limit, ignored on Unix), `LONGEST_CLONE_NAME` is 110 rather than 150 because a name has to be
measured against the path it is the first part of, and a git that was not shown now has what it
said taken back and put into the error message.

Four more failures came from the next Windows run, and it is worth saying which of them were
the program's and which were the tests'.

**The program's: line endings.** The catalog is held to a digest of its own bytes, taken from the
Python version's file. On Windows a checkout rewrites newlines as CRLF, the bytes change without
anyone changing anything, and the test reports that the data differs from the reference. The fix is
`.gitattributes`, not a looser test: the files whose bytes are the point -- the catalog, the
fixtures, the docs the references are compared against -- are stored with `\n` and checked out that
way, everywhere. Rust writes `\n` wherever it runs, so nothing in the program was ever served by
the other spelling.

**The tests'.** `destination_for` was checked against `/tmp`, which is a directory on the two
platforms where the test had been run and a plain word on the third; it uses a temporary directory
now. A trust test wrote its JSON by hand around `path.display()`, which produces `C:\Users\...`,
and backslashes in a JSON string are escapes -- so the file it "read from the Python version" was
not JSON at all, and the test passed only where a path has no backslash in it. The project
directory names are compared against digests read from the Python version *on POSIX paths*, so the
numbers stay where they were read and the rule they illustrate -- a slug of the parts and six hex
characters -- is checked on every platform. And a template test wrote one file per reserved command
name, including `?`, which is an alias of `/help` and not a name Windows allows.

**The bash tool's timeout test** asserted that a killed command reports no exit code and that a
backgrounded child was killed with its group. Both are true on Unix, where the group is killed; on
Windows there are no process groups, the shell itself is stopped and answers with a code. The
assertions are behind `cfg(unix)` now, and [the tools reference](../docs/reference/tools.md) says
what Windows does instead of leaving the reader to find out.

The last Windows failure was the trust test again, and this time it was not the test. A canonicalized
Windows path is written `\\?\\C:\\work\\project`. That is a Win32 spelling, and `canonicalize` answers with
it here. The trust file is *shared* with the Python version, which writes `C:\\work\\project`. So a
decision saved by this version named a directory the other version has never heard of, and a
decision saved there was never found here — the two were silently keeping two sets of rules, one
per spelling. It took a Windows runner to see, because on Unix a path has one spelling and the test
cannot tell whether the code is comparing names or places.

`TrustStore` now keeps paths in the plain spelling on both sides — read, written, and looked up —
and the same change went into where a session records its working directory, which is the other
place a resolved path is written down rather than used. The rule is short: **canonicalize to find
a thing, and drop the prefix before keeping its name.** `fsutil::plain_path` already existed for
exactly that reason (`git` could not make a folder named `\\?\\...`), and this was the same bug in a
second file with a second reader.

A Linux run found a fifth thing, and it is a pattern worth naming: four interface tests waited with
`settle()` and then asserted what they expected to see. `settle()` stops as soon as nothing is in
flight -- and a bookmark confirmation, a branch summary, and the end of an interrupted run are not
"in flight" in the sense it means, so on a busy machine it stopped first and the assertion failed.
They wait for the thing itself now (`until`), which is what the testing page says to do and what
these four had not been told.

Two more came from the next Windows runs, and they are the same bug wearing two faces: **a directory was
recorded in whichever spelling the code that touched it last had.**

A session resumed from a file, or from the Python version's index, resolves the directory it was
started in. Left as `canonicalize` answers it, that becomes the session's working directory in the
verbatim spelling — and a working directory is not merely shown, it is *matched*: against the saved
trust decision for the project, and against the project folder whose `AGENTS.md` is loaded. So a
resumed session sat in the same files as its own project and belonged to no project: no decision
matched, the question was asked a second time, the instructions were not read. The tests that caught
it are exactly those three symptoms (`loads_project_files(&fork)`, "the question was put once"),
which is what makes them worth having.

The other face is in `trust.json` itself. Its entries are sorted by the path *as text*, because that
is the order the Python version writes them in and the file is shared. A fixture that says
`base.join("work/project")` gets a path whose text mixes separators — and `/` is a lower byte than
`\`, so `work/project` sorts *before* `work\a-new-one`, where the same directory named natively
sorts after it. The order in a shared file is part of the shared format, so a hand-written slash in a
test fixture was changing the order the assertions compare. Both fixtures join part by part now, with
a note about why the spelling is the point.

The last Windows failure was neither the program's nor a test's. It was **the CI's own proof of
isolation**, and it failed by passing. The test step points `HTTP_PROXY`, `HTTPS_PROXY` and
`ALL_PROXY` at a port where nothing listens, and used to begin by asking `curl` whether an external
request still worked, failing the job if it did. On Windows that check went the wrong way: the runner
answered `curl` through its own system proxy, the request succeeded, and the step reported that the
network was out of reach while a client on the machine disagreed. Had the guard agreed with itself the
job would have been green and the claim in its comment would have been false — which is the case the
check was written to catch, arriving as a failure of the check rather than of a test.

It asks `tau_ai::http::client` now, the builder every provider request in this repository goes
through, in a test that is `#[ignore]`d because it asserts that a request *fails* and is therefore
untrue on any ordinary machine. `reqwest` is built here with `system-proxy`, so the client and `curl`
can disagree about the same environment, and the client is the one whose agreement matters. The two
directions were both run before this was believed: with the network open the probe fails with
"was reached (status 200 OK)", and with the proxy variables set it passes. A guard that has only ever
been run in the state it hopes for has not been tested.

What it proves is narrower than the first version's comment claimed, and the documentation now says
the narrower thing: a diversion, not a firewall. Nothing intercepts a client that ignores the proxy
environment, and a test that opened a raw socket to an address would sail past this. The claim kept
to is the one that covers every request the suite can make.

**The sixth Windows round found the guard itself lying, and a path written two ways.**

The CI step that proves the suite reaches nothing pointed every proxy variable at a dead port and
asked `curl` whether an external request still worked, failing the job if it did. On Windows the
runner answered `curl` through its own system proxy: the request succeeded, the check went the other
way, and the step printed that the network was out of reach while a client on the machine disagreed.
It asks `tau_ai::http::client` now — the builder every provider request here goes through, built with
`system-proxy`, so it is the client whose agreement matters — in a test that is `#[ignore]`d because
it asserts a request *fails* and is therefore untrue on any ordinary machine. Both directions were run
before this was believed: open network, "was reached (status 200 OK)"; guarded, "refused as it must
be". A guard that has only ever been seen in the state it hopes for has not been tested.

The other one was a dropped file. `written` escaped backslashes inside the quotes it adds, which is
right for a POSIX shell and wrong on the one platform whose paths are made of them: dropping
`C:\work\my shot.png` put `C:\\work\\my shot.png` in the prompt, a path no Windows shell means.
`shell_words` had it right already and declined to treat a backslash as an escape there, so the two
halves of one file disagreed about what a backslash is, and the interface test for a dropped file was
the seam that showed it.

Both are parameterized now — `quoted(path, backslash_escapes)`, `words(text, backslash_escapes)` — the
`cfg!` kept only to choose the argument. That is what lets a macOS machine assert the Windows pair,
which matters here because the mismatch was written on macOS, agreed with its own test on macOS, and
was wrong only where it could be seen. The round-trip test asks both pairs on whichever host runs it.

A third Windows failure was not a bug in the code at all, and is worth keeping because it changed what
the test claims. `a_panic_that_ends_the_process_gives_the_terminal_back_first` watches a child process
that panics twice — the second time from a destructor, while the first panic is still unwinding — and
asserted that the child exits with the code its own panic hook chose, after printing the line that gives
the terminal back. On Unix it does. On Windows the child came back with `0xC0000409` and **nothing on
stderr**: Rust ends a panic-in-unwinding there by aborting the process outright, and a hook is not
reached, so neither the exit code nor the ordering the test was built to check can be observed.

The test now says that, in both directions. It asserts the abort status on Windows, and it asserts that
the hook's own line is *absent* — so the day a Rust release changes this and the hook does run, the test
fails and the claim in these files goes out of date loudly instead of quietly. And the gap it documents
is real rather than rhetorical: that one panic, on that one platform, can leave a terminal in the
alternate screen, which is listed under "Platforms" in the differences rather than left for a user to
find.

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

### 16. Which sessions say it: `session_search`, and `tau sessions --query`

The listing answers *what sessions has this project had*. It does not answer *in which of them did
we talk about the rate limiter*, which is the question a person asks after a few weeks, and which
has an answer only in the text of the files.

The rule took more thought than the code: **every word of the query has to appear in one thing
said.** In one message, one bookmark, one name. Three alternatives were worse. Anywhere in the
file matches almost everything a project has held, because a session that read a file mentioning
the words contains the words. An exact phrase misses "the limiter watches the rate" for
`rate limiter`, which is the kind of thing a person remembers loosely. And a query language —
quoting, negation, `author:` — is a different product, and the question here is one question.

Tool and shell output is searched, because "which session ran the test that fails like that" is a
question about output. But output is not what a list should lead with, so a session where the words
were *said* is listed before one where they only scrolled past, and within a session said matches
are reported before printed ones. The first version of this printed three `toolResult` lines for
every session in the project and was useless; that is what the ordering test is for.

A match carries the entry it was found in, so a caller that wants to open the session *there* can.
The command line does not yet — it prints the line, which is the answer to the question as asked.

`--query` costs a read of every session in the scope, which is why it takes the scope from the
listing rather than having one of its own: one project's folder is quick, `--all` is slower and was
chosen deliberately. The listing's cache does not help here and was not extended; caching message
text is how an index starts, and an index is a thing that can be wrong.

### 17. `bg_wait` answered before the output had arrived

CI went red on all three platforms at once on a test that had passed on my machine every
time: `no_line_is_given_twice_across_reads_of_one_command` said a five-line command had
printed three. That is not a flake, that is a race, and the shape of it — same failure,
every system, only under CI load — is the tell.

`supervise` notified `finished` the moment the process exited, and only awaited the two
pipe readers *after* that. A process ending and its last write arriving are two different
moments; on a fast machine they are close enough that nobody notices, and on a loaded one
they are not. `bg_wait` woke, took its snapshot, and reported "ended cleanly" over a log
missing its tail. Worse than slow: the reader was told it had seen everything, and it had
not.

There are now two signals, because there are two facts. `finished` means the process is
gone, which is what decides whether a command is still running — and it has to stay that
way, because a grandchild that inherited the pipes can hold a reader open for minutes and
a command that exited must not go on being reported alive because of it. `drained` means
the last of the output has been read, and that is what decides whether an *ending* may be
reported. `Snapshot::ended` is `None` until `complete` is set, so no answer can claim how
a command finished while a line of it is still in flight.

The lesson I want kept is about the test, not the code. My first attempt at covering this
was an end-to-end test with a `sleep 0.3` in a backgrounded subshell, written to lose the
race on purpose. It passed — and it passed with the fix removed as well. A test that only
fails on a busy machine is not a test of the ordering, it is a bet on the scheduler, and it
is how a bug like this gets merged in the first place. The version that works builds the
state directly — ended, not yet drained — and asserts what an answer made from it says.
It runs in no time at all, fails without the fix, and passes with it on any machine.

The end-to-end one stayed, renamed to what it actually proves: that output from a child
which outlived its shell is not lost, and that the command is still reported as ended
rather than kept alive by a pipe nobody will close.

### 18. Asking an earlier session from inside this one: `/recall`

`tau sessions --query` answers "where did we talk about the rate limiter" from the command line. The
question does not arrive from the command line; it arrives two prompts into a session, and having to
leave Tau to answer it is the reason it usually goes unanswered.

The extension is a caller of the search it sits on, and that is its interest: `SessionManager`,
`list_all` and `session_search::search` are public, so it opens the home it is in, reads every
project's sessions and prints the rows. No new surface in the core, and the rule about what matches
is the same code, so the two ways of asking cannot drift into giving different answers.

Three things it does that are worth stating.

**It searches every project, including the archived ones.** A conversation someone filed away is
still one they had, and "where did we do that" does not care about the filing. The command line's
listing stays with the directory you are in, because a listing should.

**It does not jump.** A search that also switched sessions would have destroyed the place the person
was typing from, and the top hit is rarely the one you want to be dropped into. It prints the id and
the `/resume` line.

**The current project is not marked as somewhere else.** A session's file records its directory as
it was written when the session started; a running session works in the resolved one. On macOS those
differ for the *same* directory, because `/var` is a link to `/private/var`, and the first version
labelled the person's own project with a path. The comparison resolves both sides and falls back to
saying nothing when a directory is not on disk — a deleted checkout is another project, not this one.

One thing that came out of the shared id rule: a listing used to cut every id to eight characters,
which is right for a uuid and silly for `worker-1.retry` or a test session named after its project.
Prefixes are typeable — `tau -r` takes one — so this was never about correctness; it was about a row
reading like the thing it names. `id_width` now lives in `session_manager`, is shared by the CLI
listing, the picker and this extension, and says the rule in its name: the shortest prefix that
tells them apart, at least eight, and never cutting an id that is already short.

### 19. A checklist the person can see: `tasks`, and reading back what an extension stored

The model can hold four steps in its head. The person cannot, and "how far have you got" had no
answer until the model happened to say. So the steps go somewhere both can read: the session.

The extension is ordinary — one tool, one command, a status line — but it needed something Tau did
not have: **a way to read back what an extension stored.** `append_custom_entry` was there and the
matching read was not, so an extension could remember things only in a field of its own, which dies
with the process. That is not worth storing, so nothing did.

The read is where the interesting part is. The obvious implementation — take the last entry of your
type in the file — is wrong, and wrong in a way that only shows up in a session someone has used for
a while: a session keeps the branches that were left behind, so a checklist saved in a conversation
the person walked away from is still in the file, later than... no, *earlier than or later than* the
current one, and file order cannot tell you which. Walking the parent chain from the leaf can, so
there is now `Session::line()` — the entries of the conversation as it now stands — and
`custom_entries(type)` on the extension's view of a session, which uses it. `entries()` stays what
it always was: everything in the file, all branches, because some things genuinely want the history.

`custom_entries` walks the chain without copying the entries it passes, because it is called before
every model request by anything that uses it for a reminder, and a session can hold ten thousand
entries. The test for the abandoned branch is the one that keeps this honest: it writes a list,
takes a second line of conversation, goes back, and expects the *first* list. It is also the only
test that says out loud what `line()` is for.

The stored form ignores a field it does not know, and the arguments the model sends refuses one.
That is the same choice twice, in the two directions: a list written by a newer Tau should still be
a list when this one reads it back — the alternative, found by putting `deny_unknown_fields` on the
stored type and running the test, is the checklist disappearing in silence on resume, with nothing on
screen to say why — while a model that invents a field is telling you it misunderstood something, and
the schema is where to correct it.

The tool's limits are in its schema and again in its code, which looks like duplication. The schema
is what a model meets (`items: must have at most 12` is the message that came back in a test, and it
is a good message); the code is what a caller meets that assembled arguments some other way — an RPC
client, a future `tau` that replays them. The two are not allowed to disagree, and the test says so.

### 20. The `@` that leaves the project, and the `!` that takes a file

Two lines on the missing list said the same thing about completion: a reference could not go
outside the project, and a shell command could not name a file. Both were true, and both were
true *because of a decision that was right*: the index that answers `@` walks the project in the
background and stops at its edge. A folder with a hundred thousand files in it must not be walked
because someone opened Tau in the middle of one. The mistake was treating "not in the index" as
"not completable".

So there are now two ways to answer a path, and they are honest about being different. Inside the
project: the index, fuzzy, instant. Outside it — `../`, an absolute path, `~/` — one `read_dir` of
the directory the path names, prefix-filtered, directories first. A keystroke pays for one
directory, never a tree walk, and a reference cannot turn into a search of someone's home. The
suggestion is written back as it was typed (`../sibling/`, not `/Users/you/work/sibling/`), because
someone who chose to write it relatively is going to keep reading it that way.

After `!` the rule is narrower on purpose. A word there is an argument to some program, and most
arguments are not paths: `!git ch` is a subcommand, `!ls -l` is a flag. A list of files at that
moment is not a helpful guess, it is noise in front of something being typed. So the list opens for
a word that could not be anything else — one with a slash in it, or starting at `.`, `~` or `/` —
and a quoted word is left alone entirely, because `"my report` may be half a file name or the start
of a sentence handed to another program.

Two things the tests were worth, both on the first run:

- The first version resolved every reference that did not start `~` as an absolute path, so
  `@../si` listed the parent of wherever the test process happened to be, not the project's. The
  test asked for the project's sibling and got nothing, which is the right way to find that out.
  A path with no leading `/` is now taken from the project, and `written_path` has one branch per
  spelling rather than a fallback that guesses.
- The tests were written against `replacement` before they were written against `label`, and the
  two differ on purpose: the label is what the list shows, the replacement is what lands in the
  prompt, with the trailing space and the quotes a path with a space needs. Making the outside
  listings behave like the index's on accept is what surfaced that — three expectations had to be
  re-read, and the tests say something sharper for it.

The two ways of completing a path behave identically on accept — space to go on with, quotes around
a name containing one — because `@src/` and `@../src/` finishing in different places would be felt
as a bug even though both are defensible in isolation.

### 21. A limit that fires: the budget extension, and what a gate is for

Tau already counted tokens and estimated cost. What it did not do was *act* on the number, which
is the use of having one: "stop when this has cost two fifty, and tell me you did."

The extension is three surfaces Tau already had — a command, `before_tool_call`, and
`transform_context`-free conversation writing through `send_custom_message` — and one design
decision worth keeping: **what is held back, and what is not.** `write`, `edit`, `bash` and
`bg_start` stop. `read` and the search tools do not, because a model asked to describe what it has
done frequently needs to look at it one more time, and a wrap-up that cannot read produces a
summary of what the model remembers, which is the thing a person already has.

A gate that blocks without saying what to do instead gets the same call again, from another tool if
nothing else comes to mind. So the limit is announced *in the conversation*, where the model reads
it on its next request — "say what is done, what is not, and what you would do next" — and the
blocked call's reason repeats it in shorter form.

Two things that looked like the same question and are not:

- **A spent limit and an unmeasurable one.** A model with no price in the catalogue and no cost in
  its own responses has `estimated_cost: None`, which is not zero. Treating it as zero makes a cost
  limit that never fires and never explains itself, which is worse than no feature; so a cost limit
  on an unpriceable model says so when you set it, and points at the token limit, which always
  means something. `/budget 2m` is the local-model half of the feature and the reason there are two
  units rather than one.
- **"Is it passed" and "did it just get passed".** The first is the gate; the second is the
  announcement, and it fires once. They were the same call in the first version, which meant the
  limit blocked exactly one tool call — announced itself, shut, and then stood open for everything
  after. `one_crossing_is_said_once_however_many_calls_it_holds_back` asks for three calls and
  expects all three held back *and* one announcement, so the two cannot be merged back together
  again without a test failing.

`/budget` with no argument answers a question rather than refusing, because that is what typing
`/budget` and hitting Enter means. A word that is neither a limit nor `off` is refused with the two
spellings that are accepted — `$` for money, `k`/`m` for tokens — and nothing is changed by a
refusal.

### 22. Two seconds of silence is information: progress for a command that prints nothing

`bash` reported progress from the start, on one rule: *there is something new*. For a build that is
right. For `pnpm install`, or a compile that buffers, or anything whose work is waiting rather than
talking, the rule means the screen does not move at all — and the one thing a person cannot tell
from a still cursor is whether the command is working or has stopped being heard from. Those two
look the same and want opposite responses.

So silence is reported too: after two seconds with nothing printed, the tool row says
`(no output after 2s; still running)` and the count goes up. It stops the moment real output
arrives, because at that point there is something better to show.

Three things were wrong before it was right, and the first two were not about silence at all:

- **Progress was published for commands that had already finished.** The output-tail update did not
  ask whether the shell was still running, so a quick `echo` published a tail and then the result:
  an event drawn for nothing, on every call.
- **An `interval` is ready the first time it is polled.** Fixing the first left a sub-200ms command
  still sending an update, because "every 200ms" starts counting at *now*. `interval_at` one
  interval in the future is the difference between "progress after 200ms" and "progress,
  immediately, forever".
- **A guard that reads the clock loses the tick.** The silence branch began as
  `if still_running && silent && started.elapsed() >= SILENT_AFTER`. A `select!` branch whose guard
  is false is not polled; a timer that is not polled registers no waker. So when the tick arrived a
  moment before the elapsed test turned true — which on a quiet machine it did about half the time,
  because the interval and `started` were read from two slightly different instants — the branch
  was skipped, nothing woke the loop again, and the silent command published *nothing*. Exactly the
  failure the feature exists to prevent, arriving intermittently. The guard is now only about state
  (`still running`, `nothing printed`), the timing lives entirely in the timer, and the timer is
  measured from the same instant as the seconds it prints.

That last one is worth remembering as a shape: **put time in the timer and conditions in the
guard.** A guard that can turn true later is a guard that can silently swallow the only event that
would have woken it.

The three tests together say the whole behaviour: a silent command says it is waiting, a talking
command is never told it is silent, and a fast command sends nothing at all.

### 23. "Which files did we touch", answered from the conversation

`/changes` (an extension, not a command in the core) reads the session's own messages for `write`
and `edit` calls, pairs each with the result that answered it, and lists the files in the order they
were first touched — with the last attempt's outcome said, because "we edited it, then the next edit
failed" is a different truth from "we edited it".

It needs no new surface in Tau, which is the point of writing it as an example: `session.messages()`
is already the conversation, `tool_call_id` already ties an answer to its question, and the tools
already report `created` in their result details. The listing is a fold over things that were always
in the session.

Two decisions in it are about honesty rather than features.

**It follows the branch.** The conversation is what the model is reading, so it is what "what we did"
means. `messages()` is the active path already, and the test goes back over a branch to prove it:
a file written on a line of conversation the person abandoned is not something this session changed.
The file on disk still holds the entry; the answer does not count it.

**One file, however many ways it was named.** A model says `src/a.rs`, then `./src/a.rs`, then the
absolute path, and means one file. Grouping on the words would show three rows — or two, which is
worse, because it looks like a real distinction — and nothing on the screen would tell a person the
rows were the same file. So paths are taken from the session's directory, the parts that say "here"
are dropped, and anything inside the project is shown relative to it. Nothing is resolved through
the file system: a write that failed created nothing to resolve, and the list is about attempts as
much as successes, which is also why it says "last attempt failed" rather than only counting the
ones that worked.

The sentence it ends with is the one that matters most: *what a shell command changed is not here*.
A list of changes that is quietly incomplete is worse than a shorter list that says what it left out.

### 24. `tau delete`: the command the guide used to hand back to you

The sessions guide said, in so many words: *to delete a session, delete its file.* Archiving had a
command, restoring had a command, and removal was left to the person with a shell — which is how a
program ends up with an instruction its own documentation makes you perform by hand.
`SessionManager::delete` had even been written, and no caller existed for it: the code could remove a
session and there was no way to ask it to.

Three things turned out to be the design, and none of them is the `rm` part.

**Asking is only possible with someone there.** Without `--yes` the command shows what is about to be
lost and asks. With no terminal on standard input it *refuses* rather than reading an empty line as
consent — a script that means it types `--yes`, and a script that does not means what the refusal
says. This is the shape `tau local` already uses for a mutation that needs confirmation; the same
rule in a second place is the point of having a rule.

**A session of the Python version is not yours to remove.** Archiving refuses those because that
version finds its sessions by where they are. Deleting has a worse reason: the folder carries an
`index.jsonl` listing those sessions by path, so a file removed here is a broken entry in someone
else's data — and this version has no business editing that index. The refusal comes before anything
is deleted, and the test checks that the person's own session in the same folder is still deletable
afterwards, so the refusal cannot become an excuse for "deleting is broken here".

**A path is a fair way to name a session, and it has to be tried first.** `tau export` accepts one,
so `tau delete` should; but a path is not a valid *id*, and the id rules were checked first — which
made the command answer "Invalid session id: /home/you/.tau/sessions/…/19315e87….jsonl" at someone
holding the file. A test found it by doing the obvious thing.

Two small pieces came out of it and both are shared now. `SessionManager::info_of(path)` is the
listing's own reading of one file, so a command acting on a path knows the same things the listing
knows — whose it is, whether it is archived, whether the Python version wrote it — rather than a
third answer invented at the call site. And the lock file beside a session (`.id.jsonl.lock`) goes
with it: the file is what `ls` shows, and an orphaned lock is a thing nobody will ever remove.

The lock is *held* across the removal, as it is across a move. That does not prove nobody is using
the session — a session locks only while it writes — and the code says so rather than implying the
stronger claim. What it does guarantee is that no append can land on a name that has just been taken
away.

### 25. A 64 KB listing and a 64 KB pipe: a test that failed only when the machine was busy

`a_reader_that_goes_away_ends_a_listing_quietly` is about `tau models --all | head -1`: the reader
closes the pipe, the writes after that fail, and the program dies of `SIGPIPE` with status 141 and
nothing on stderr. It had been in the suite for a while and failed the first time I ran the CLI
tests in parallel with everything else — and then failed four times in a row, which is not a flake
but a rule I had broken.

The listing it piped was **64,769 bytes** and a pipe holds **65,536**. So the child could put the
whole listing into the buffer and exit with status 0 without ever noticing the reader had gone, and
whether it did depended on how quickly the parent got to the `drop` — on scheduling, not on the
behaviour under test. Under load the parent is slow to close, the child finishes, and the assertion
about 141 fails.

The fix is not a sleep. The test now pipes the JSON listing (182 KB, near three buffers, so the
child *must* still be writing), and it checks the size before closing the pipe, with a failure
message that names the byte counts. That last part is the difference between a fixed test and a
fixed-up one: if a change ever makes the listing smaller than a buffer, the test says "the listing
is N bytes; this test needs more than a pipe buffer", which is a fact about the code, rather than
going back to failing under load and looking like the machine's fault.

Worth noticing that this is the third time in a day I wrote the same mistake in a different place:
the background-job test that polled until a job that had already finished, the `bg_wait` test whose
job might finish before the wait was called, and here a pipe that might close after the writing was
done. All three are an assertion about a *race* where the race was never forced. The rule that keeps
them out: make the timing part of the test's preconditions, and let the precondition fail by name
when it stops holding.

### 26. Telling the model which repository it is in, and only what can be known

The four built-in tools read, write, edit and run. None of them is told about Git. A model starting
a session in a repository knows the working directory and nothing else: not the branch, not whether
the tree is clean, not what the last commit looked like. It can find out — that is what `bash` is
for — but "found out by asking" is a tool call and a turn, and a model that does not ask does not
know it is on `main` with somebody else's unfinished work in the files it is about to edit.

`extensions/git-context` asks Git once, while the session opens, and says what it heard in a section
of the system prompt. Three things about that are the design rather than the details.

**A section is a photograph, and it has to say so.** Prompt sections are gathered while a session
opens and again on `/reload`; they are not re-read before every request. So the section is worded as
"as the session opened", and the last line tells the model which of the two readings to believe —
its own `git` output now, the section for where it started. A section written as though it were live
would be a small lie that the tree gets larger every commit.

**A question that could not be asked is not an answer.** No Git, a Git that refuses the directory,
one that did not answer in time: `/git` says which, and the *model is told nothing*. A section
claiming "nothing changed" because nothing could be read is the worst possible way to be uncertain —
it is the shape of a clean tree. The same rule made `/git` and the section share one list of lines,
so what the model was told is always readable by the person who wonders about it.

**Names, not contents, and few of them.** `git status` prints one line per changed file and five
thousand is a normal number to find. Lists are counted in full and cut to six. Nothing reads file
contents: the diff of a working tree can hold a key, a password someone was testing, or a megabyte
of generated JSON, and none of that belongs in a prompt sent to a provider. `--no-optional-locks`
goes on the front of the command — it belongs to `git` and not to `status`, which is a thing I found
by the flag being rejected — so that reading a status cannot take the index lock and make this
session the thing that blocked somebody else's Git.

The format is the *first* porcelain format, not the second, for a reason worth writing down. The v2
record puts a changing number of fields before the path: `git-status(1)` documents a similarity
score for renames, and the Apple-supplied Git 2.54 on this machine does not print it. A parser that
counts fields would read `old name.md` as the name for one of the two, and a summary with a wrong
file name in it is worse than no summary. v1 is two fixed characters, padding, and the path, and it
has been byte-identical for a decade and a half.

Two bugs came out of the fixture rather than the code, and both are the same lesson. A Rust string
`\`-continuation throws away the leading whitespace of the next line — which silently turned
` M working tree.md` (a tree change) into `M working tree.md` (a staged one), so the test asserted
the parser's wrong answer and passed; `concat!` of one line per string keeps the padding. And
`git status` quotes a path that contains a space: the padding after the code is *not* part of the
name, and a parser that trims one space and hands back `"new file.md"` with the quote inside it has
invented a file that does not exist. Both were found by asking real Git what it prints instead of
remembering it.


A follow-up to the same extension added `/git diff`, and writing it turned into a question about
where a *boundary* belongs. The section is names and the names go to the model; a diff is the
contents of somebody's unfinished work. The obvious unification — show the model the diff too, it
is one repository — would put whatever was in the working tree into a request sent to a provider,
which is exactly what the "names, not contents" rule exists to prevent. So the boundary is not a
limitation of the summary; it is the thing the summary is made of, and the second half of the
command sits on the other side of it. What kept it honest is a test that puts a plausible secret in
an uncommitted change, reads `/git diff` as the person, and then asserts the model's own prompt and
the next request do not contain it.

It also changed how the command reads its arguments. `/git README.md` was refused as an unknown
word until I typed it to myself expecting a diff: a word that is not one of the two questions is a
name, and the question a name answers is the diff. A command that makes you read its usage line
before you can ask it a simple thing is a command you stop using.

### 27. A gate that reads the conversation

`extensions/seen-before-write` holds back a `write` whose file nobody in the conversation has been
shown. It is the first extension here whose answer is not in itself: the gate walks
`context.session.messages()` each time and works out what the model was given. What that reading
turned up:

- **A reading says which lines it returned, and how many were there.** A `read` that stopped at its
  limit showed the beginning of a file, not the file, and the rest may have changed in ways the
  beginning cannot show. The details the `read` tool already returns carry the answer, so this needed
  no new field anywhere.
- **The comparison is of time, not of contents.** A tool result carries the moment it was returned;
  a file carries the moment it was last written. Two readings of the same file that differ only in a
  change made in the same millisecond look unchanged, and a file copied in from another machine can
  arrive with a time older than the reading it replaced. Both are said in the reason the model gets,
  because a guard that is sometimes wrong has to at least be honest about it.
- **`cat main.rs` is not `cat src/main.rs`.** The first version of this matched a command against a
  path's last component, which credited one file with readings of another that shared its name. A
  command has to carry the path as this project resolves it, absolute or spelled from the project.
- **A result this program cannot read has shown nothing.** The first version guessed from the fields
  it could see and answered "the beginning of it" for a result shape it did not recognise, which held
  a write back with a reason that was not true. Unrecognised now means unseen.
- **A branch nobody is on stops counting, and says so differently.** After `/tree` moves back past a
  reading, the write that follows is refused as *never shown*, not as *shown and then changed*. The
  conversation is the whole store, which is what makes a resumed session know what it was shown
  before it was saved without anything being kept for the purpose.
- **`!!` shows the person and nothing to the model**, so it opens no file. `!` shows both, so it does.
  The rule is about what the model was given, not about which tool gave it.

Two ways out are in the design rather than added to it: an empty file is nothing to lose, and a
missing one is what `write` is for. A person who finds the guard wrong about their file system has
`tau uninstall tau-ext-seen-before-write`, which is the same way out of `permission-gate`.

### 28. A gate for the files whose names say what they hold

`extensions/keep-secrets` stops the model from reading `.env`, `~/.ssh/id_ed25519`,
`credentials.json` and their like into the conversation, on the argument that a file whose *name*
says what it holds is a file whose contents nobody needs in a model's context in order to do the
work. Four things came out of building it:

- **Guard the direction, not the file.** The first version held `write` back with everything else,
  which made it refuse the commonest real request — "put the new setting in `.env`" — for no gain:
  a model that was refused the file cannot have read it, so what it writes there is a placeholder.
  The rule is now that contents may come *in* no other way than through the guard, and bytes may go
  *out* however they like. That one change is the difference between a guard people keep and one
  they uninstall.
- **Match arguments, not tool names.** Holding back the tool called `read` would have been the easy
  version, and it fails the moment anything else can print a file: the tests install a second
  extension whose tool is called `show_file`, and it is stopped by the same rule, because the rule
  is about the `path` a call carries.
- **A name is not a substring.** `credentials.rs` matches the pattern `credentials.*`, so the
  guard as written held back the code that *reads* a credentials file, along with `keys.ts` and
  `secrets.md`. What clears those is a rule of its own, said in the list rather than slipped into a
  pattern: a file whose extension says it is source code is code about secrets, not a secret. Two of
  the tests that failed on the way here were the tests being wrong about `?` and `*`, which took two
  rounds to notice — an assertion written to match what the code did, rather than what a glob means.
- **Say the way past, in the refusal.** Every message names both `!grep -m1 NAME <file>`, which puts
  one value in front of the model *and* in front of the person, and `/secrets add <file>`, which
  opens the whole file for the session and nothing after it. A guard whose refusals teach is a
  guard that gets argued with less.

What it cannot do is written where a person will read it before relying on it. A shell line is
matched for its plain cases — a guarded file named to `cat`, `cp`, `strings`, `git add` — and no
reading of a command line can prove what else the line does with it, so an encoding or a program not
on the list gets through. `!` and `!!` are not held back at all: those are commands the person chose
to run, and the second spelling is the one the refusal message recommends. A project with a
`sessions/` folder of its own is not guarded; only Tau's `.tau/sessions` is, because that is where
the whole saved conversations of every project live, including the one being read.

### 29. The tab title, which was already set

[The list of differences](../docs/upstream.md) said this version set the terminal's tab title and
did not move it, where the Python version animates it while a run is going. It was wrong in both
halves: the title was written, and nothing about it moved, because the one place that built the
string (`refresh_meters`) ran on *state* changes — a run settling, a model being switched — and not
on the frame the interface already ticks for its own spinner.

The fix is two lines of wiring and one decision about shape: **the title is state, not output.** It
is a function of three values — busy, frame, label — asked of the app by `pub fn tab_title`, and a
separate `queue_title` compares that against the last one asked for and writes only a change. Two
things fall out of that which the old code could not have said. The moving part can be tested without
a terminal, a session or a clock, which is where the rules about its rate belong; and "an idle
interface asks for no titles" becomes an assertion rather than an emergent property of who happened
to call the function.

Three things found on the way:

- **The mark goes at the front.** A tab bar that is narrow cuts from the right, so a title spelled
  `tau · <name> <mark>` loses the name — the one part a person is reading — and keeps the animation.
- **It moves on a slower clock than the transcript's spinner.** The redraw loop runs at thirty frames
  a second; the spinner in the conversation is read close up and the tab is not, and a title rewritten
  thirty times a second is traffic to the terminal for a thing nobody watches that finely. Three
  frames per step, tested by asserting that two frames change nothing and the third does.
- **A question is not "busy".** The first version counted an open question as work in flight, so the
  tab spun while the interface waited for a person. That is the one state where *not* moving is the
  message.

The list of differences moved from "Not here" to "The same", and the interface guide says what the
tab shows, which it had never done — the page described the sidebar, the meters and the keys, and not
the one string visible when the window was not.

### 30. A formatter that tells the model it formatted

`extensions/format-on-write` is a hook on the far side of a tool call: after `write` or `edit` puts a
file down, it runs the project's formatter over it, compares the bytes, and adds a line to the result
the model reads. Tau asks the model to match indentation exactly and `edit` refuses a change whose
text is not in the file; a project that formats on save breaks both quietly, and the model finds out
by failing twice.

Three things came of it that are worth keeping in mind about `after_tool_call` generally:

- **The note is the feature; the formatting is incidental.** Running a formatter and saying nothing
  leaves the model holding a picture of a file that no longer exists. This is the one place in Tau
  where a component *knows* it changed the bytes — it watched — so saying so costs one line and
  removes a class of failure that no amount of prompt wording could.
- **Silence has to be earned.** When the formatter changes nothing the model is told nothing, which is
  the common case: a model that formats as it goes. A note on every write would be a note the model
  learns to skim, and the times it matters are the times it would be drowned.
- **A rule that can be assumed is worth one, not ten.** `rs` is the only built-in rule, because
  `rustfmt` is the only formatter whose presence follows from what Tau is — a Rust program built with
  a Rust toolchain, checked with `cargo fmt`. Every other language goes in a file the person writes.
  A default table of eight formatters would be a table of eight programs that may not be installed,
  and a model told `prettier could not be run` on every third write is a model wasting turns on it.

The failure modes are reported rather than swallowed, and each says what happened to the file: a
formatter that exits non-zero, one that is not installed, and one that hangs long enough to be killed
produce three different sentences, none of which claims the file was formatted.

A test asserts the whole of the real path — the shipped entry point, a Rust file, actual `rustfmt` —
and says plainly which way it went, so that a machine without `rustfmt` on the path reports that fact
instead of reporting a failure of an extension it never got to run.

### 31. A pin, not a sandbox

`extensions/hands-off` refuses `write` and `edit` on paths a project pins in `.tau/pins` or a person
gives to `/pin`. It is the second file-name gate here after `keep-secrets`, and building a second one
is what made the rules worth extracting: three of them were learned the hard way on the first.

- **Compare paths, not strings, and without asking the file system.** `notes.md`, `./notes.md` and
  `src/../notes.md` are one file, and a gate that held back none of them because a pin was written for
  one is not a gate. The obvious tool is `canonicalize`, and it is the wrong one: it needs the file to
  exist, and half of what a pin is for is a file that must never be created — the migration that has
  already run, the lockfile that must not be regenerated. So the fold is done by hand (`simplify`),
  over the components, leaving a `..` that escapes the path standing rather than silently dropping it.
- **A command and the gate have to read from the same place.** The first version loaded the project's
  pins lazily, inside the hook. `/pin` listed from the in-memory set. So `/pin` answered "Nothing is
  pinned" in a project whose `.tau/pins` named two files, and the gate went on refusing writes the
  whole time — a list that was not a lie but was not the truth either, and the only thing a person
  checks before trusting a guard. One function reads and loads, and both paths go through it. The test
  that now covers it asserts the *listing*, not the refusal.
- **A released pin stays released.** Same lazy load, second face: `/unpin` on a project pin removed it
  from the list, and the next call re-read the file and put it back, so unpinning appeared to do
  nothing. The fix is to read once per session and to say plainly in `/unpin`'s answer that a path
  named in the project file will be pinned again next session, which is true and is what the person
  needs to know to go edit the file.

Two things are deliberately *not* done, and both are said in the header rather than left to be
discovered. `bash` is not covered: a shell writes anything, and matching command lines for file names
is a game you lose with confidence. And a refusal ends with *do not make a copy of the file under
another name instead*, because the actual failure mode of a refused write is a cleverer refused write,
which no gate can see coming — the sentence is aimed at the model, and the paragraph is aimed at the
person deciding whether to install this.


### 32. A hand-off written from the record, not from a summary

`extensions/handoff` answers a question that comes up every time a session gets long: how do you start
again without losing what was established? It writes a Markdown digest of the session — the first
prompt, the files a tool reported changing and in what order, the last thing the model said — taken
from the conversation, with nothing generated.

The design decision is the one worth keeping: **a hand-off must be checkable against the record.** A
summary a model writes can leave out the one constraint that matters, and there is no way to tell from
reading it that it did. A digest assembled from tool results cannot leave out a file that was changed,
because the file list *is* the tool results. What it cannot do is explain why, and the header says so
instead of pretending otherwise.

- **A blank section is a lie by omission.** A session that changed no files gets `(no files were
  changed)` written out, not an empty heading: a reader who finds nothing there reads "nothing
  changed", which is a different and worse claim than "this session did not get that far". Same for a
  session that was never asked anything — which happens, and is worth seeing.
- **It recognises its own file.** `HANDOFF.md` is a name a person may have notes under, so the marker
  line decides whether overwriting is what was meant, and an existing file that is not ours is refused
  with the way out in the same sentence. A second `/handoff` in the same session replaces the first,
  because that is what asking twice means.
- **The closing is the newest thing said; the ask stays the oldest.** A test asserted the opposite and
  was wrong: a hand-off that "updated" the original question would be describing a different task than
  the one the next session is picking up.

It needed two accessors on `ExtensionSession` (`session_id`, `session_name`), which is the second time
an extension has wanted the session's own identity — anything that writes a line about a session needs
what it is called — so they were added there rather than worked around.

### 33. `tau rename`: a name is an entry, not a field

The last line in [the files reference](../docs/reference/files.md) that named a Python-version command
with no equivalent here was `tau rename`. It is four lines of argument and one manager method, and the
two decisions in it are the ones worth writing down.

**A rename appends; it does not edit.** Names are stored as `session_info` entries like everything else,
and a session file is append-only by rule — the same rule that makes a half-written rename lose nothing.
The temptation with a "metadata" field is to rewrite the header, which means the file is briefly
something else, and means a rename that fails halfway takes the conversation with it. Reading the file
back through the ordinary loader is also what makes the *last* name win, which is exactly how `/name`
already behaves against a name the model suggested: one rule about names, enforced by the loader rather
than by two writers agreeing.

**A session of the Python version is refused.** This was not a new rule; it is what `archive`,
`unarchive` and `export` already do, and for the same reason — the Python version cannot read what this
appends, and it finds its sessions by the path in its own index, so a renamed file is a session it lists
and can no longer open. `rename` is the first of those commands whose *whole job* is to write to a
closed session, which is why the rule had to be honoured there rather than incidentally.

The test caught the one way this could have been quietly wrong. `find` refuses archived ids on purpose —
resuming has to ask which session you mean — so `tau rename` inherited that refusal and could not name
the very sessions people most want a label on. The assertion for it failed on the first run. A rename
has nowhere else to go, so the command now looks in the archive itself, which is what its own comment had
been promising all along.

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
| The CI network guard asks `tau_ai::http::client`, not `curl`. | A probe whose behaviour on Windows differed from every client the suite uses. |
| A hook of an extension that fails blocks what it was handling. | Letting it pass. |
| The panic-in-a-destructor test asserts Windows's abort status and the hook's absence. | Dropping the assertion on Windows, which would go wrong in silence the other way. |
| Platform-dependent quoting is a parameter, with `cfg!` only choosing what to pass. | A `cfg!` branch, which can only ever be tested on the machine it is not. |
| A `write` over a file nobody was shown is held back by an extension, not by the tool. | Making `write` refuse, which changes what the model is told about every project. |
| The seen-before-write gate compares a result's timestamp with the file's last write, and says so. | Keeping a digest of every reading, which a restart loses and a branch cannot be reasoned about. |
| `keep-secrets` guards reading a file whose name says what it holds, and not writing one. | Holding both ways, which refuses the placeholder a model is usually being asked to add. |
| A source file's extension clears a guarded-looking name in `keep-secrets`. | Narrower patterns, which would still miss the next language someone names their key file in. |
| The tab title is asked from state and written only when it changes. | Writing it wherever a figure was refreshed, which is what left it frozen. |
| The tab title's mark leads the name. | Trailing it, which a narrow tab bar cuts off along with the name. |
| A formatter that changed a file says so in the tool result. | Formatting quietly, which leaves the model editing bytes that are no longer there. |
| Only Rust has a formatter rule in the box. | A default table of formatters for programs this machine may not have. |
| A session digest is assembled from the record, never generated. | A model-written summary, which cannot be checked against what happened. |
| `/pin`, `/unpin` and the gate read through one function. | A lazily loaded list, which let the command say "nothing is pinned" while the gate refused writes. |
| A pinned path is folded by hand, not with `canonicalize`. | Asking the file system, which cannot answer about a file that must never be created. |
| `tau rename` appends a name entry rather than rewriting the header. | Editing the first line, which makes a failed rename a lost conversation. |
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

**Fixed after it merged.** Holding `ended` back until the output was complete made
`stopping_a_command_stops_what_it_started` fail in the full workspace run while passing on
its own: a stopped shell leaves `sleep 30` holding the pipe, so the drain ran to its five
second grace, and `bg_stop` answered *`running for 0.0 seconds`* about a command the person
had just stopped. That is the same mistake pointing the other way.

The two facts really are separate, but only one of them was mine to gate. Whether the
process is gone decides whether the command is *running*, and that was already right. What
may not be claimed before the pipe closes is **completeness**: `everything it printed has
been read`, and the bare `ended cleanly` that implies nothing follows. So `Snapshot` carries
`complete` and those two sentences are qualified by it -- `nothing after line 4 so far; the
command ended and the last of its output is still being read` -- while the ending itself is
reported as soon as it is known. `bg_wait` still holds for the drain, which is where the
original missing lines came from.

The unit test now asserts both halves, because the bug and my first fix were both halves of
one lie: `still being read` must appear, and `running for` must not.

### 34. Two background tests that only passed on a fast machine

The dispatched run on main was the first *completed* CI run since the workflow landed, because
every run before it had been cancelled by the next merge. It said: macOS two failures, Windows one,
Linux none. Both failures were in `extensions/background`.

I wrote, first, that neither was the code. **That was wrong about one of them**, and CI said so by
failing the same test with my fix in place.

`no_line_is_given_twice_across_reads_of_one_command` started a loop printing five lines and read two
of them, and on a loaded runner that read answered `(no output yet)`. My first fix paced the command
and blamed the test. It failed again: the read was not arriving between lines 1 and 3, it was
arriving before **line 1 existed**, because `bg_start` returns the moment the process is forked and
the next scripted turn asks for output inside the microseconds a shell takes to start.

That is not a bad test; it is a bad tool. `(no output yet)` said something true about the schedule
and misleading about the command, and a model reading it may conclude its dev server never started.
So `bg_output` waits now -- up to 400 ms, for the **first** line only, and only when nothing has been
seen and the process is alive. A read after line one answers at once; a command that has already
ended is not waited for at all; a command with nothing to say costs the grace and says so. The tool's
description says it waits, because what `(no output yet)` means has changed: it can no longer be
"I got here first".

`stopping_a_command_stops_what_it_started` killed a shell that had a child due to write a file
0.4 seconds later, then asserted 1.1 seconds after that that the file was not there. On macOS the
stop itself arrived later than 0.4 s after the start -- two fake-model turns on a busy machine --
so the child had written the file before anything was killed, and the assertion that a group kill
works failed because the *schedule* beat it. The child now writes a `ready.txt` marker before it
starts waiting, the test waits for the marker, and only then is anything stopped -- synchronising
beats enlarging, and the same change went into the session-close twin and into
`a_timeout_kills_the_whole_process_group`, whose 1.5 s timeout was racing a child at 3 s.

Fixing these taught me the rule I had written down an hour earlier and then broken myself: **a test
that depends on real time is a test of the scheduler.** Both of these passed 100% of the time on a
quiet machine and failed the moment several crates ran at once, which is the signature. The
`for i in ...; do echo line-$i; done` loop had one more trick in it: quoting the command in the
answer header meant that after I put the words `line-1` into the command, an assertion written as
`!contains("line-1")` was refuted by the header rather than by the output. Assertions about a line
of output now say `1: line-1`, the numbered form, which cannot appear in a command the model typed.

One more thing came out of this: the reason these were still on main is that **main had never
finished a CI run**. `cancel-in-progress` was scoped to pull requests, but rapid merges were
cancelling the push runs anyway, so eight PRs landed with no platform evidence at all. The
branch protection added alongside this names the four checks, and #33's merge had to wait for them.

**Two more of the same, found after CI stayed red.** Widening those two margins was not
enough, because the pattern was in three more places:

- `a_command_is_stopped_when_the_session_closes` was the stop test again with 0.4 s and a
  1.5 s check. It now writes a `ready.txt` marker *before* its child starts waiting, and the
  test waits for the marker. Synchronising beats enlarging: the assertion is no longer a bet
  on how fast the machine starts a shell, it is a statement about a child that is known to
  exist.
- `a_timeout_kills_the_whole_process_group` in the `bash` tool gave itself 1.5 s of timeout
  against a child that leaked at 3 s. The timeout can only start counting after the shell has
  come up, and a loaded runner spends more than 1.5 s doing that occasionally. The child now
  leaks at 6 s and the check waits 7 s.

The widened test was checked to still be a test: removing `killpg` and leaving only
`child.start_kill()` makes it fail with its own message, and putting it back makes it pass in
8.5 seconds. A margin wide enough to survive a slow machine must not be so wide that it stops
proving anything, and the only way to know which you have written is to break the code on
purpose once.

What I would have written differently: `wait_for(marker)` belongs in the first version of
*both* tests, and I fixed one of them twice instead. Three of these five were the same
sentence in different files -- `sleep N && touch file & sleep 30` -- and the rule that
removes the class is "make the test see the thing it depends on", not "make the number
bigger".

### 35. Checking a timing test by breaking the code

Three of the tests written for the background fixes above **passed with the fix removed**, and
only running them that way said so.

- The integration one, because a quiet machine cannot lose that race at all: `echo line-1` is on
  screen before the next tool call, so the read finds it whether or not anything waits.
- A unit test I had written confidently, because it awaited the task that produced the line
  *before* taking the snapshot. The assertion was true whatever the code under test did. Its
  replacement reads first and joins after, and now fails with `wait_for_first_output` stubbed out.
- The "silent command" case, which needs an elapsed-time assertion rather than a content one,
  because both a working wait and a broken one end with the same empty output.

So the check for any test of timing here is: **disable the timing code, run the test, expect it to
fail; restore it, expect it to pass; say which two runs you did in the commit.** A test you have
only seen pass proves nothing, and a test of a race is the easiest kind to write in the direction
that can never lose.

**And the marker was wrong too.** `ready.txt` did not fix
`stopping_a_command_stops_what_it_started`; CI failed it with *"ready.txt never appeared"*
after ten seconds of waiting. Of course it never appeared: the scripted model stops the
command in the same instant it starts it, so `killpg` lands before the shell has exec'd, and
there is no `touch` to wait for. I had moved the race from the assertion into the setup.

What actually synchronises is a **read**. `bg_output` now waits for the first line of output,
so a turn ordered before the stop is a turn that cannot pass until the shell is running -- the
tool does the waiting, and it does it for a reason that is true of the tool anyway. The
command is `echo ready; sleep 2 && touch late.txt & sleep 30`, and the test asserts the read
answered `1: ready` before asserting anything about the kill.

Both tests were checked against a `killpg` removed from `ProcessGroup::kill`: each fails in
about three seconds with its own message, and passes with it restored. Synchronising on
something the tool already has to do is the only version of this that is both deterministic
and still a test.

### 36. Git spells a Windows path one way and Tau spells it another

`a_real_repository_is_described_from_its_own_files` failed only on Windows, at the assertion
that says what the repository root is:

```
left:  "C:/Users/runneradmin/AppData/Local/Temp/.tmpz2AeGK/project"
right: "\\\\?\\C:\\Users\\runneradmin\\AppData\\Local\\Temp\\.tmpz2AeGK\\project"
```

Git returns `C:/...` because Git pretends to be POSIX on Windows. The test compared against
`std::fs::canonicalize`, which returns the *verbatim* `\\?\C:\...` form. Two honest spellings
of one directory, and the extension had been showing the model the Git one.

The reason that matters is not cosmetics. Everything else in the sentence the model is given --
the path of each changed file, the working directory -- comes from a `Path`. A model handed two
spellings of one directory in one message learns that paths in this tool cannot be compared,
and the natural response is to stop comparing them and start guessing.

So `rev-parse --show-toplevel` is now resolved: `canonicalize()`, then `plain_path()` to take
the verbatim prefix back off, which is the spelling the rest of Tau uses and the one that keeps
long paths working. A root that will not resolve is still reported as Git said it, because
dropping it would make a repository look like the directory it was found in -- a wrong answer
of the kind that is invisible.

The lesson for the test is the one this repository already has written down: a Windows-only
assertion written on a macOS machine proves nothing until it runs on Windows. Here the *test*
was also wrong -- it asserted Git's spelling, which is neither spelling Tau uses -- and it had
been passing on macOS only because the two agree when there is no `C:` and no verbatim prefix.

### 37. A pin that held everywhere except where it mattered

`hands-off` failed five of its Windows tests, and the message was the whole diagnosis:

```
a pinned file was written over:
[("Successfully wrote to C:\\...\\project\\db/migrations/0017.sql.", false)]
```

The pin was built with `canonical(&simplify(&joined))`. The write target was built with
`simplify(&resolve(...))`. Both sides folded `.` and `..`, and only one of them canonicalized --
and on Windows `canonicalize` answers with a **verbatim** path, `\\?\C:\work\db\x.sql`, whose
`\\?\` is a different path component from `C:`. So `covers(pin, target)` was false for every
pin, on Windows only, and the guard did nothing at all.

That is the worst shape a platform bug can have. It is not a crash and not a wrong message: it
is a security-flavoured check that passes its own tests on the machine it was written on and
silently declines to protect the machine it ships to. Five tests failed there and none failed
here, and the extension had been merged with all of them green.

The fix is structural rather than another call in the right place: **one function, `shape()`,
and both sides go through it.**

```rust
fn shape(path: &Path) -> PathBuf {
    tau_coding::fsutil::plain_path(&canonical(&simplify(path)))
}
```

`covers` shapes the target itself, so a caller cannot shape one side and forget the other --
which was the bug. `plain_path` takes the verbatim prefix off, which is the spelling Tau
compares paths in everywhere else, including the trust store and the git-root fix.

Checked the sibling that does the same kind of comparison: `seen-before-write` canonicalizes
*both* sides, so verbatim meets verbatim and it is fine. The bug needed exactly one asymmetry.

What I should have done when writing it: the reason `simplify` exists is "the two spellings must
not differ", and I put that function on one side of the comparison. A normalisation applied
to one side is not a normalisation. `#[cfg(windows)]` assertions in the test name the verbatim
form explicitly, so the rule is stated on both machines even though only one can execute it.

**The Windows assertion in this entry was itself broken, by the way it was written.** It
failed on the runner with

```
left:  "C:work\\project\\db\\migrations\u{1}7.sql"
right: "C:\\work\\project\\db\\migrations\u{1}7.sql"
```

Not a bug in `shape` -- the integration suite passed on Windows, which is the proof the fix
holds. A bug in how I generated the file: the Rust source was written by a Python script, in a
**non-raw** string, and Python had already eaten `\\?\` down to `\?\` and turned `\0017.sql`
into octal escape `\001` plus `7.sql`. The compiler faithfully tested a path containing control
character U+0001.

Two rules came out of it. Patch source files from raw strings (`r"..."`) or from a heredoc with
no interpolation, and **look at the written bytes** (`sed -n | cat -v`) before believing a
generated literal. The audit since then is one command:

```
git grep -l -P "[\x00-\x08\x0b-\x1f]" -- '*.rs' '*.md' '*.toml'
```

which found nothing else, so this was the only file corrupted that way. The fixture name is
`readme.sql` now: a path segment that begins with a digit after a backslash is exactly the
shape that gets swallowed, and there is no reason to leave that trap in a test that only runs
on one of three platforms.

### 38. `src\lib.rs` is not a glob you can hand back

Seven of `search`'s tests failed on Windows and none failed here:

```
left:  ["README.md:1: # answer", "src\\lib.rs:1: pub fn answer() -> u32 {"]
right: ["README.md:1: # answer", "src/lib.rs:1: pub fn answer() -> u32 {"]
```

The answer text was fine; the separator was the platform's. That looks cosmetic and is not, for
one reason: **the model's next call is made from what it just read.** A search that shows
`src\lib.rs` teaches the model to write `glob: "src\*.rs"`, which matches nothing -- so the
project looks empty to the one tool that was supposed to describe it, and the model's conclusion
is drawn from a failure it cannot see. The same text is what `.gitignore` uses, what `git status`
prints, and what a project's own docs paste.

Project-relative answers are `/` on every platform now. Paths **outside** the project keep the
operating system's spelling, because those are meant to be opened, and that is the form every
other tool here prints and the form the file system takes. The two rules differ because the two
uses differ, which is the kind of distinction worth writing into a doc comment before someone
"harmonises" them.

The fix is `components().join("/")` rather than a string replace: a backslash in a Unix *file
name* is legal, and `replace("\\", "/")` would rewrite a name that happens to contain one into a
path with a directory in it. Splitting into components cannot invent structure that is not there.

What I want kept from this one: the assertion I first wrote for it
(`shown_path(&cwd.join("fixtures").join("sample.txt"), cwd) == "fixtures/sample.txt"`) **cannot
fail on the machine I wrote it on** -- `join` uses `/` here, so the input never contains the thing
under test. `Path::new("a\\b")` is one component on Unix and two on Windows, so there is no way
to build the Windows input from a Unix box at all. Rather than dress that up as platform-neutral,
the test says what it checks (relative-ness, and that the absolute case is untouched) and names
the seven tests on `Tests (windows-latest)` as the proof. Some platform rules can only be tested
by running the other platform, and a test that pretends otherwise is worse than no test, because
it closes the question.

### 39. A question that stops asking

`ask_user_question` had no time limit, and the upstream note said so with the reason it was a
gap rather than a missing feature: *put one around the call instead; the question then leaves the
screen* — which is the problem, not the solution. A limit wrapped around the tool call from
outside abandons the wait, and the dialog the person is looking at stays there. Answer it a
minute later and the answer goes to a run that moved on, or to nothing.

The extension takes `timeoutSeconds` now, and the interesting part is that making it work needed
no new mechanism at all. `tokio::time::timeout` drops the future it was holding; the future is
`ui.select`; `select` owns the receiving half of a oneshot channel; and the interface already
sweeps for exactly that — `Modal::is_abandoned` asks whether the reply channel is closed, and a
closed one means the question is removed and the next one shown. Dropping the wait *is* taking
the question off the screen.

That is why the two tests added here are in `app.rs` rather than only in the extension. The
extension's test proves the answer the model gets. The claim the whole feature rests on is that
the dialog disappears, and that is the interface's behaviour — which had a `is_abandoned` method
and a sweep calling it, and **no test that the sweep ever removed anything**. Untested, the
timeout would have been a lie on a code path nobody had walked: dropping the receiver is easy to
write and easy to leave unhandled.

The queue behind the modal matters as much as the modal, and is the case a person actually sees:
two extensions ask, the first times out, and the second must not be shown the first's leftover.
The test drops one reply out of two and asserts which survived.

One wording decision: `seconds(90.0)` says *90 seconds* and not *a minute and a half*. A limit
restated in units it was not given in is a limit the model has to convert back, and the answer
should read like the argument.

### 40. An interrupt test that measured the machine instead of the run

`an_interrupt_ends_the_wait_for_a_session_that_is_slow_to_close` exists to prove that a session
which never finishes closing does not hold Tau open: the answer is printed, the run ends, and the
interrupt arrives while the close is hung. The test asserted the answer had been printed. On a
loaded ubuntu runner it failed with `left: ""  right: "an answer\n"` -- and the answer was never
going to appear, because the interrupt had already ended the prompt.

The press was scheduled by `sleep(150ms)`. That number is a guess about how fast the machine is,
and CI is the place where such guesses stop being true. A test that interrupts on a timer is not
testing the interrupt's effect; it is testing that the runner is quicker than 150 ms.

The parked extension now says so:

```rust
self.1.store(true, Ordering::SeqCst);   // I am at the point the run cannot leave
std::future::pending::<()>().await;
```

and the press waits for that flag, bounded so a case that parks on nothing at all (`!sleep 30`,
which is *stopped* rather than stuck) still presses. The interrupt now arrives during the close
because the run said it was in the close, not because a stopwatch said so.

**Proof that the fix does the work, both directions.** With the timer restored and the press fired
at 1 ms -- which is what a runner slower than the timer amounts to -- the test fails with exactly
CI's message. With the park-wait but its budget cut to a single poll, so the press still beats the
park, the same failure. At full budget, it passes. So the assertion is not decorative and the
wait is what carries it.

The general shape: a fixed delay in a test is a claim about hardware. Where the code under test can
be asked whether it has arrived, ask it. This is the fourth time this session a timer-based
synchronization has been replaced by a signal from the thing being timed (`ready.txt`, the
first-line grace, the stop-vs-drain ordering, and now the interrupt), which suggests it wants to be
a rule rather than four repairs.

### 41. The same millisecond is not an ordering

`seen-before-write` asks whether a file moved since the model was shown it, and compared with
`>`: a file whose last write is *newer* than the reading is stale. On a busy ubuntu runner,
`a_file_that_changed_after_it_was_read_is_not_the_file_that_was_read` failed -- the write ran,
over a file the model had never seen in its current state.

The person's editor had saved in the **same millisecond** the read finished. `100 > 100` is
false, so the guard decided the file had not changed, from evidence that says nothing of the
sort.

It is now `>=`, which fails closed, and the reason is that the two directions do not cost the
same thing. Being wrong one way costs one extra `read` in a case measured in milliseconds;
being wrong the other way overwrites a change a person made a heartbeat ago, which is the
entire event this extension was written to prevent. A guard that needs a tie-break should
spend the tie on the side that is hard to undo.

Two notes on the shape of it.

`None` -- a file whose time cannot be read -- is still treated as unchanged, and that is *not*
inconsistent with failing closed: the guard is about overwriting what nobody has seen, and an
unreadable timestamp is not evidence that something was seen. The two `None` decisions look
similar and answer different questions, which is worth writing down because the next reader
will try to make them agree.

And the unit assertion is the cheap one: equality after a *reading* must be `Stale`. The
integration test that caught this can fail to catch it -- it depends on a millisecond collision
a quiet machine never produces -- but the equality case has no such dependence.

**Then my fix broke something else, and Windows said so.** `>=` on its own treats equality after
the model's **own write** as a change too -- but that equality is the ordinary case: writing a
file is exactly what sets its timestamp. So a model editing a file it had just written was
refused by its own earlier edit, in `a_file_the_conversation_wrote_is_a_file_it_knows`. On macOS
the two calls rarely share a millisecond; on Windows they do routinely, which is why only CI
found it -- and why the branch that fixes a data-loss race was itself reverted by a
correctness-free annoyance on the platform it was being tested on.

The rule is now split by *what the last answer was*:

```rust
let moved = written.is_some_and(|written| written > shown || (!wrote_it && written == shown));
```

A reading may have been raced by a save in the same tick, so equality is a change. A write
produced that equality itself, so it is not. Each half is tested against the failure it
prevents: put `>` back and the reading case fails; put `>=` back and the writing case fails.
A rule with a case distinction needs an assertion for each side of it, or the next
simplification looks like progress.

The general shape: `>=` was *failing closed*, which is usually right, and it was still wrong,
because the two kinds of equality mean different things. A tie-break rule is not one decision;
it is one decision per situation that can produce a tie.

### 42. An extension may refuse a project, and may not vouch for one

The gap said *"answering the trust question from an extension"*, which sounds like one
capability and is really two opposite ones. Letting an extension answer means letting it say
*yes* -- and if a dependency three levels down can say yes, the prompt that asks a person
whether this project's files should load is decoration. So `trust_policy` is deliberately
one-directional: **an extension can refuse, and cannot grant.** A policy that returns
`TrustExact` is ignored and the question still goes to the person, and there is a test that
counts how many times the prompt was asked to prove it wasn't short-circuited.

The order was the design question, and it comes out of who is allowed to be overruled by whom:

```
--approve            a person, in this command line    outranks a policy
/trust yes           a person, remembered              outranks a policy
saved decision                                        a policy is not consulted
policy                                                before a person is asked
prompt                                                last
```

A policy runs *after* the saved decision so that "I already said yes to this directory" sticks --
otherwise an extension could reopen a question a person closed. It runs *before* the prompt because
there is no point asking somebody to decide what was already refused. And it never writes the trust
file: a refusal is for the run, because saving one turns one extension's opinion into a permanent
setting nobody agreed to.

One thing the code cannot do and the ordering above depends on: project files are what the
question is *about*, so an extension loaded from a project could not be asked about its own
project. That is fine here for a reason that is a separate gap -- **no extension comes from a
project** (upstream's `--project-extensions` is not implemented) -- and worth writing down before
someone implements that and wonders why a policy loaded from a `.tau/extensions` silently
decides its own trust.

A panic is no opinion. Not because extensions are trusted less, but because the alternative is
a session that fails to open inside someone else's rule.

### 43. Three places that can say "not this one"

The upstream gap list has `-e`, `--extension` and `--project-extensions`, and the reason it is a gap
is the reason it will stay one: extensions here are Rust crates compiled into the binary, and there
is no run-time loader to hand a path to. But the gap's *title* was written over a wish, and the wish
is not "load code from a file" for most people -- it is "this project should not be using that
extension". That part is answerable without changing what an extension is.

So a run can be told, in three places, which compiled-in extensions to leave out:

| Where | Says |
| --- | --- |
| `~/.tau/config.toml` `[extensions] off` | every project of yours |
| `<project>/.tau/config.toml`, same table | this project, once it is trusted |
| `--without-extension NAME` | this run |

There is deliberately no `on` list. Availability was decided when `tau install` chose which crates
to compile; a setting that only subtracts cannot be talked into adding something, and neither can a
project's file. That is the sentence the upstream page needed, rather than the flat "no".

**Where it goes: after trust.** `Session::open` resolves trust, then filters, then registers. A
filter placed before trust would have to either ignore the project's file always -- so the feature
misses its main use -- or read a file from a repository that nobody agreed to listen to. The same
question already decides the project's skills and prompts, and it is answered in one place on
purpose.

**A name that matches nothing is an error worth printing.** The setting's only job is removal, so a
typo (`keep-sekrets`) leaves the thing you meant to remove running, and the file itself cannot show
the mistake -- the truth about what the binary contains lives elsewhere. It is reported with the
*file* the name came from, which is why `Excluded` carries its source instead of the three lists
being merged into a set: two files can both be wrong, and "check your config" is not an instruction.

**A project file is read for one table, and says so about the rest.** `Config::load_project` parses
the whole thing, uses `[extensions]`, and reports every other setting as *not read from a project*.
Someone who writes `default_model` into `.tau/config.toml` will otherwise believe the repository
chose their model. Half-read files that stay quiet are how strange bugs are born.

`tau extensions` shows the exclusions apart from the build's list -- `Left out by your settings:
browser  off in /home/u/.tau/config.toml` -- because that command is where you look to see what the
binary has, and turning something off does not take it out.

Verified by disconnection, as the last few were: with the filter line replaced by a clone, four of
the five session tests fail; with `options.extensions_off` not wired to the flag, the CLI test fails
with `the unmatched name passed without a word: ""`.

The general shape: when a gap cannot be closed as written, find the wish underneath it and close
that, then say plainly in the gap list which half is still open.

### 44. Checkpoints of a session that no longer exists

`checkpoints` capped each session at fifty copies and deleted the snapshots that fell out of the
index, which is the right shape. It never deleted a **folder**: one per session, under
`~/.tau/checkpoints/<id>/`, kept forever. A long stretch of sessions -- this repository's own
merge queue, for instance -- leaves hundreds of folders holding copies of files whose sessions have
been deleted, and nothing reports it.

`/checkpoints prune` removes them, on one rule and one grace.

**The rule is existence, not age.** A folder whose session still exists is kept however old it
is, because `/undo` on a session resumed after a month is exactly what the copies are for, and a
calendar has never been a reason to take away the one thing nobody can redo. Only a session that
is gone -- deleted, or a folder that never belonged to one -- has nothing left to put back. Age
appears only as a grace period (`--older-than`, 30 days by default), and its reason is a race:
**a session being opened writes its first checkpoint before it writes its first entry**, so a
folder can exist for a session the listing does not show yet. Without the grace, a prune started
beside a launching session would eat a live one's copies.

`--older-than 0` is offered for someone clearing a disk, and it still will not touch a folder
whose session exists. The test for that is the interesting one: it asserts both that zero prunes
an old orphan *and* that zero does not prune a live session's folder.

Two things worth keeping about how it was built.

The decision is a pure function -- `prunable(candidates, known, grace_days)` -- and the file
system walk is separate. That is what let me check the tests are real: replacing the filter with
`|_| false` makes all three of them fail (`prune_removes_a_folder...`,
`a_session_that_still_exists...`, `a_folder_younger...`), and restoring it makes them pass. A
retention rule you can only test by creating and deleting things is a rule you have not
formulated yet.

My first version of the end-to-end test built its own `TauPaths` beside the scripted session's,
created a "live" folder there, and passed -- while proving nothing, because the listing it
consulted was an empty store and *both* folders were orphans. Using `scripted.session.paths()`
made the assertion mean what it says. The bug was in the test's world, not its logic, and it is
invisible unless the fixture is asked which store it is really reading.

### 45. A template that waits to be finished

`docs/upstream.md` listed "in-place editing of prompt templates" as missing, with a shrug: the
sidebar shows loaded content, edit the file yourself and `/reload`. That describes looking at a
template, not using one. The wish is smaller and more ordinary than it sounds — *this template is a
first draft, and I want to change it before the model sees it.*

Two ways in, for the two times you want it:

```markdown
---
description: Draft a commit message
edit: true
---
Summarize what changed in $1.
```

- `edit: true` in a template's front matter: typing `/commit src/x.rs` puts the rendered text in the
  input and leaves it there. Enter sends it, after you change it.
- `/edit commit src/x.rs` does the same, once, to any template — no file to touch.

Both route through the *same* parser the bare `/commit` goes through (`parse_invocation`, now shared
by `expand_prompt_template` rather than copied), so quoting and `$1` substitution cannot mean one
thing when sending and another when drafting. That sharing is the reason the second form exists
without a second rule.

**What the flag does not do.** It chooses who sends the text, not what the text is. The expansion is
byte-identical — including the file's trailing newline, which an earlier draft of this feature was
about to trim for the composer. Trimming would have made the composed text differ from the sent one,
which is the one difference a person cannot see from the file.

**`edit: yes` and `edit: 1` mean it; `edit: flase` does not.** A hand-written file invites all three
spellings. The safe reading of a mistake is "no", because what "no" does is send the text — the thing
that already happens today — whereas "yes" on a typo would silently stop a working template from
sending. Failing toward the existing behavior, not toward the new one.

**The front matter is `key: value`, and I did not know.** The first draft of this feature documented
and tested `edit = true`, TOML-style, because `config.toml` is TOML and both files are read by the
same program. The test failed on the first run, and the guide now says `edit: true`. This is worth
writing down as a mistake rather than passing over: a repository with two settings syntaxes is a place
where a plausible-looking document is a wrong document, and the only cure is running the test.

**Print mode has no input box**, so `/edit` there prints the expansion — the same decision `/copy`
made long ago, printing what it would have put on the clipboard. RPC answers `{"action": "compose",
"text": ...}`: a client that has somewhere to put text can put it there, and a client that does not
has the text either way.

**One guard earned its keep.** `python_reference::the_slash_and_rpc_commands_are_the_python_versions_
and_the_page_names_the_rest` failed the moment `/edit` was added: a command that exists only here has
to be *named* in `docs/upstream.md`, in the running text, not merely implemented. Adding a command
without telling the difference-page is exactly the drift that page exists to prevent, and it is
caught by a test rather than by a reviewer remembering.

Verified by disconnection: with the composer path removed, the TUI test fails with
`"Summarize what changed in src/x.rs" is not on screen`; with `/edit`'s `Compose` handler removed, the
other fails the same way for its text. Both assert an empty `provider.requests()` — that the model was
asked nothing — because "it composed instead of sending" is only proved by the absence of the send.

### 46. The calls of one answer, under one headline

`docs/upstream.md` had carried this for as long as it has existed: *"Tool calls of one answer
grouped under one headline. Each call has its own row here."* A model that reads three files
asks for all three in one response, and the transcript drew three rows with nothing to say
they were one thing.

The grouping is an item, not a rendering rule. `Item::ToolGroup { count, summary }` goes in
front of a run of two or more calls and the calls get a `grouped` flag that hangs them off it:

```
┌ 3 tool calls · read ×2, bash
└ ○ read a.rs
└ ○ read b.rs
└ ○ $ ls
```

Three things I want to keep from building it.

**A headline over one row is noise.** The rule is two or more, and it's in the code as
`run.len() < 2` with the reason next to it. The first version grouped every run, and a
transcript of single calls grew a forest of `1 tool call` lines that said nothing.

**Only *consecutive* calls are one group.** A model that says something between two calls is
doing two things; a test asserts that shape makes two groups of one and neither is headed.
Grouping by "the message they came from" would have been the obvious implementation and would
have put a headline over text, which reads as if the text were part of the calls.

**The count is what has arrived, not what is expected.** Streaming replaces the whole
response region on every snapshot, so the headline is rebuilt from what the answer holds at
that moment. A line that promised 2 calls and then grew a third would be a claim about what
the model intended, and it would be wrong. My first test for this applied two `MessageEnd`
events and found a duplicate row -- which is not a bug but an impossible sequence, and the
test was wrong. Real streaming is `MessageStart` then `MessageUpdate`, and the assertion
passes on that.

One substring assertion broke in a way worth writing down because it is the second time this
week. The tool row's own header text is quoted in the answer, so assertions must match the
*rendered form* (`1: line-1`, `└ ✓`) rather than a bare word that could appear anywhere in a
command or a title.

### 47. One line above the input, and what it must not be able to do

`docs/upstream.md` said widgets, key interceptors and replacing the main view were all missing, as
one line. They are three different features with three different risk profiles, and lumping them is
why the line survived so long. This closes the first and says, in the same page, that the other two
remain.

```rust
api.register_widget(PlanWidget { on: Arc::clone(&self.on) });

impl Widget for PlanWidget {
    fn render(&self, view: &WidgetView) -> Option<String> {
        self.on.load(Ordering::SeqCst).then(|| format!("plan mode on -- {}", if view.running { "writing the plan" } else { "read-only" }))
    }
}
```

Three refusals are the design, and each one is a bug not written:

- **One line each, no placement, no size.** An extension that can size and place output can make the
  thing being typed disappear, and two extensions that both want the same rows cannot be arbitrated
  except by a rule nobody reads. Registration order and one row each is arbitrable by construction.
- **Four rows maximum, and the strip gives way to the input.** Tested, not asserted: in a six-row
  terminal the prompt survives and the widgets do not all fit. That fell out of `Layout::vertical`
  clipping the sized constraints in order, which is worth knowing — the priority is a property of
  how ratatui resolves constraints, so a future change to the constraint list can silently invert it.
  The test is the thing that would notice.
- **`render` gets a snapshot, not the session.** A widget holding the draw path while waiting on a
  lock the draw path holds is an interface that stops redrawing, in a feature that is decoration. So
  `WidgetView` is data: cwd, model, running, message count, name. It is *short on purpose* — no
  cost, no token totals, because the session does not expose them and a field a widget reads as zero
  because nobody fills it in is worse than a field that does not exist. `budget` keeps its own tally
  from events, which is the honest way.

**Sync, unlike every other hook.** Because it runs per frame. `ToolRenderer` established that a draw
callback is called at draw time so the fold key still reaches the extension, and the same reason
applies harder here: a cached widget line is a claim about when the last redraw happened. `None` from
`render` — and a string of spaces — draws no row, because an idle state that draws "planning is off"
every frame trains the person to ignore the strip.

`plan-mode` is the dogfood, and it needed no new state: the mode was already an `Arc<AtomicBool>`
shared with the command, so the widget and `/plan` cannot disagree. One test asserts exactly that
pair — turn the mode with the command, and read what the strip says.

**A failure worth keeping:** my first short-terminal test asserted the input was still on screen by
looking for `>`. The glyph is `›`. The test failed, and the screen dump it printed showed the real
behavior was *right* — strip clipped, input intact. An assertion that fails because it mis-spells the
world is cheap; one that passes because it never looked is not.


### 48. A key an extension may have, and the two it may not

`Extension::on_key` — the second of the three features that `docs/upstream.md` had been carrying as
one line ("widgets, key interceptors, replacing the main view"). Widgets landed as #53; this is the
interceptor; replacing the main view stays a gap, and the page says so.

The interesting part is not the hook. It is **what it cannot touch**, and how that is enforced:

```rust
match self.keymap.action(&key) {
    Some(action) => self.act(action),      // interrupt, quit, the fold: never offered
    None if self.took_a_key(&key) => {}    // here, and only here
    None => { /* the editor */ }
}
```

**The boundary is drawn by position, not by a forbidden list.** A list of names an extension may not
take goes stale the day someone adds a binding, and "which keys are protected" becomes a second
source of truth that drifts from the keymap. Placing the intercept *after* the keymap declines means
the keymap is the only definition of what is Tau's, and quitting stays impossible to make harder —
an extension that could take Ctrl+C would turn "press it again" into a suggestion.

Same argument for modals: a question or a list on screen owns every key, because eating the answer to
a question is the one thing a person cannot recover by typing it again. That is why the intercept
sits inside the non-modal branch rather than at the top of `on_key`.

**Synchronous, while nearly every other extension hook is async.** This is the path a keystroke
takes. An await here means the keyboard waits on a future an extension controls — or the key is not
actually intercepted. A frozen keyboard is worse than a frozen redraw, and much worse than a slow
one, so `on_key` cannot block, and the guide says plainly not to start anything from it that has to
be waited for.

**A panicking extension does not own the key**, and the next one is still asked. Failure reporting is
the existing bounded `extension_panicked`, so holding a key down against a broken extension produces
three notices and then quiet, not a notice per keystroke.

**One spelling, proved by round trip.** The view carries `ctrl+o`, `f5`, `enter` — the text a person
writes under `[tui.keybindings]`. My first version reused `label()`, which spells for a *human
reading* `/hotkeys`: `Ctrl+O`, `A`. Caught by the test that compared offered keys and got
`["A", "-", "X", ...]` while the file typed `a-x-b`. So `spell()` was written as the exact inverse of
`parse_key`, and the test asserts the property rather than a table: for fourteen key shapes,
`parse_key(spell(Key::of(event))) == Key::of(event)`. Shift folds out of character keys on both sides
(`shift+a` is `a`), matching how `Key::of` already treats them.

**And one test expectation of mine was simply wrong.** Typing `a-x-b` with `x` consumed sends
`a--b`, not `a-b` — taking a key removes that keystroke and nothing else; it is not a delete-backwards.
The code was right and the assertion was the bug. Worth writing down because the tempting reading of
that failure was "the intercept is eating neighbours".

I also assert the **sent prompt**, not the caret: `said(&provider)` returning `["a--b"]` says the key
was gone where it matters. The in-memory terminal does not draw the editor line in a way a substring
check can reach, and an assertion that depends on that would have been a test of the harness.

Verified by disconnection: disabling the TUI call site sends `a-x-b` (test fails); turning `Consume`
into `continue` in the dispatch fails the ordering and panic tests. Both directions.

### 49. The demo I did not write, and the sentence it left behind

After widgets and key interceptors landed I went to extend `plan-mode` with a key: Ctrl+G toggles
planning, the widget already shows it, one example demonstrating both new surfaces. **The design is
wrong and the reason is the hook's own signature.**

`on_key` is synchronous because a keystroke cannot wait on an extension. But `/plan` does three
things: sets the flag, updates the status, and `await`s a custom message that tells the *model* the
rules changed. A key handler can do the first two. Doing exactly the first two produces an extension
that flips its own state while the conversation goes on believing the old rules — the person pressed
a key, saw the widget change, and the model kept writing files. Worse than not shipping the key, and
worse than a slow UI.

So there is no seventh shape-example for keys, and instead:

- a guide section, *What a key handler cannot be* — a key may change the extension's own view state
  and consume a keystroke; it may not change anything the model has to be told about, run a tool, or
  ask a question;
- if a key and a command can both reach one state, **one of them owns the transition**: the command
  changes it, the key at most puts that command in the input. Two half-implementations of one
  transition is how they start disagreeing;
- the same limit in the trait's own doc comment, where an implementor cannot scroll past it.

**A related mistake in the same guide:** my first example matched `"ctrl+k"`. Ctrl+K is bound — it
opens the command menu — and bound keys are *never offered*, so the example could not have fired,
while looking completely correct. Fixed to `"ctrl+g"` with a sentence saying that a bound key here is
a silent no-op. An example that demonstrates a hook by using a key the hook never sees is the kind of
documentation bug no test catches.

The general shape: when a feature's natural demo turns out to be impossible, that is information
about the feature, and the page describing it is where the finding belongs.

### 50. Asking the last thing again, and a screen that would not un-draw

`/retry` — the last of the "obvious" agent commands that was missing. It goes back to just before the
last user message and says it again, with anything the person adds after the command appended as its
own paragraph. `CodingSession::retry` turned out to be nine lines, because `branch_to` was already
built for this — its doc comment says it hands back the text "so it can be edited and sent again". The
missing piece was never the mechanism.

**What the second attempt does to the first is the design.** Nothing is deleted: the rejected answer
stays in the tree, off the active path. "That was wrong" is a different request from "never show it to
me again", and a retry often produces something worse, in which case the comparison is the thing you
need. `/undo` and `/retry` are the same operation pointed at two different objects — one goes back
before a file changed, one before a question was asked.

**Then the tests caught a screen that would not un-draw.** The transcript is built from events as they
arrive. A command that moves the conversation backwards has already had the abandoned branch drawn,
and no event will un-draw it. My first fix was general: record the leaf before and after each command,
and rebuild whenever it differs. It made my test pass and **broke five existing ones** — because
`transcript.load(messages)` also drops notices, and the leaf legitimately changes on every ordinary
run, so the interface rebuilt itself after every turn and lost the notes in the margin.

The fix was to stop being clever about detection and be honest about the request: `FrontendAction::Resync(Option<String>)`.
A command that moves the conversation says so, and carries the reason with it — a screen that changes
underneath someone needs an explanation attached, which is why the text is part of the action rather
than a separate note printed before it. General detection came back as a *special case per command*,
which is what the tree path already did (`AppMessage::Moved`): the moment I had two ways to notice a
move, I folded them onto one function.

**A wrong expectation of mine, twice over, in the same test file.** Retry starts a run and returns
immediately, so the first draft read the conversation the instant after and asserted a state that had
not happened yet; five tests failed looking like a retry that sent nothing. Then, after adding the
waits, one still failed: I expected the third scripted answer where the retry consumed the second. And
in the TUI I waited on the wrong answer text. Each time the code was right and the assertion was a
story I had told myself about ordering. The general shape: when a test of a *started* operation asserts
*finished* state, the bug is in the test until proven otherwise — so the tests now wait on the settle
event, not on a delay.

Verified by disconnection: skipping the branch-back (feeding `branch_to`'s result by hand) fails four
of the seven session tests, most visibly by the conversation *growing* instead of branching —
`["user","assistant","user","assistant","user","assistant"]`, which is what a retry that is really an
"ask again on top" looks like.

### 51. The cost figures were there all along, and I had written that they were not

`WidgetView` shipped without cost and tokens, and the doc comment explained why: *"Cost and token
totals are not here because the session does not expose them — an extension that wants a cost line
keeps its own tally from the events."* I believed that, wrote it in the code, and repeated it in the
journal.

**It was wrong.** `CodingSession::stats()` returns a full `SessionStats` — `turn_count`,
`input_tokens`, `output_tokens`, `estimated_cost` — and it has been reachable from extensions the
whole time through `context.session.stats()`, which is exactly what `budget` uses. I had grepped two
files, found nothing, and written a design rationale for the absence.

The damage is not just a bad comment. The field's absence pushed a widget toward keeping its own
tally, which is the design that ends with **two numbers for one thing** on the same screen: `$1.40`
above the input and `$1.12` in the sidebar, both "cost so far". That is the actual failure mode of
duplicated derived state, and I had built it into the recommended path while documenting it as a
constraint.

Now:

```rust
pub struct WidgetView {
    // ...
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub estimated_cost: Option<f64>,   // None = a price is unknown, not zero
    pub turn_count: u64,
}
```

filled from `self.stats()` once per frame, and a test that draws a widget and compares its text to
`session.stats()` field by field — because the claim "widgets see the session's numbers" is otherwise
a comment again, and comments are how I got here.

`estimated_cost`'s `Option` is worth its weight in the widget context specifically: `None` means *some
request has no known price*, so a total would be too low to trust. A widget that writes
`format!("${:.2}", cost.unwrap_or_default())` prints `$0.00` for a conversation that cost money — the
most convincing kind of wrong number, since it looks like a measurement.

**The lesson, stated where I will meet it again:** "the API does not expose X" is a claim about the
API, and it costs one more grep to check. I searched for `pub fn cost|pub fn usage` — the two names I
expected — and did not look at what the status line and `/session` are built from, which was the
obvious place to look *first* for figures a UI already displays. Derive the question from the
presentation, not from the field name I would have chosen.

### 52. A shared file the harness truncated between two spawns

`of_several_that_choose_the_same_id_at_once_one_gets_it` failed on `Tests (ubuntu-latest)` with
`expected 5 refusals, got 4` — a session-id concurrency test, on a branch that touches neither
sessions nor ids. The sixth line of the dumped stderr said what actually happened:

```
tau: invalid fake provider script: EOF while parsing a value at line 1 column 0
```

`Sandbox::command()` writes the scripted answers to `root/script.json`, and the test builds six
commands **in a loop that spawns as it goes**. Each write truncates the path before refilling it, so a
child that started between two of them could read an empty file — and then it was neither a win nor a
refusal, just a wrong count with no explanation attached.

Three things came out of it:

**The fix is to skip the write when the file already says this.** The path is the contract — two other
tests write `script.json` themselves after building a command — so a per-process path was the wrong
shape, and atomic rename would have been a Windows hazard with six readers. An identical-content write
is not needed by anything, and skipping it removes the window entirely.

**The test now fails with what each run said.** A count assertion that fires when a run died for an
unrelated reason is a test that hides its own harness. The new assertion classifies stderr first: any
message that is not the refusal is printed. That is the line that turned a five-minute mystery into a
one-glance diagnosis when CI hit it — the harness *had* dumped the outputs, which is why this was
solvable at all; the assertion just hadn't separated "wrong count" from "wrong reason".

**Two tests record the finding, because a fixed race you cannot demonstrate is a story.**
`an_empty_script_file_fails_with_the_message_ci_saw` proves the causal chain by writing the empty file
on purpose and requiring CI's exact message. `building_a_command_twice_with_the_same_answers_leaves_the_
script_alone` proves the fix by mtime, and checks the other half too — a *different* answer set still
rewrites, so this is not "never write again".

I could not reproduce the failure on this machine: ten attempts of the old code under load ran clean,
because every write finished before the next spawn. That is the same asymmetry as the last four
timing bugs — macOS and Linux runners expose races a dev box hides — and it is why the proof here is
the mechanism forced on purpose, not a passing attempt count.

### 53. A dead end that explains itself, and the one thing it must not touch

`/retry` leaves a branch in the tree with nothing saying why it stops. After a few retries that is
several dead ends and no reasons, which is the one thing `/tree` was supposed to make legible. So the
abandoned end now carries a bookmark: `retried`.

```rust
if let Some(entry_id) = abandoned
    && !self.tree().into_iter().any(|row| row.entry_id == entry_id && row.label.is_some())
{
    let _ = self.set_label(&entry_id, Some("retried")).await;
}
```

The guard is the feature. **A label is the one thing on that entry a person wrote themselves** —
`/label before the refactor` — and a tool replacing it to add its own note would be destroying the
annotation it exists to consult. `retried` is a fallback, not a stamp: if the branch has a reason of
its own, that reason is better than mine.

**One assertion of mine was wrong about which row should carry the note.** I wrote that the labelled
row must not be one that was active *before* the retry. But the row that gets the note is exactly the
tip the branch had before — that is what "where the abandoned branch ended" means. What must not
happen is a note on the branch now in use, because `retried` on the row you are looking at reads as
"this answer was retried" about the answer being shown, which is the opposite fact. The failing test
was the test's, not the code's, for the third time this session; the pattern is that I assert about
the moment I was thinking of rather than the one the code is in.

Verified by disconnection, both halves: removing the `set_label` fails the "says why" and the
placement tests; making the no-clobber condition constant-false fails `a_retry_never_overwrites_a_
bookmark_a_person_made` (`the retry replaced a bookmark`).

Ten tests cover `/retry` now: re-ask, rejected answer off the path, guidance appended not replacing,
second retry re-asks the same question, nothing-asked, the `Resync`-not-`NotACommand` contract, busy
refused, the note's presence, the note's placement, and the human label surviving.

### 54. A remembered note that never arrived, and the lie that hid it

I found this one in my own memory file. One note ended mid-parenthesis — `…failures are expected (` —
because `collapse` did `out.chars().take(MAX_NOTE_CHARS)`, and the tool had answered
`Remembered:` about the shortened text as if that were what I had written. The cut is documented;
the silence about it is not: a note trimmed to 400 characters reads exactly like a note that was
always 400 characters, so the loss surfaces a session later, when the fact is needed and is not there.

The second one is worse, and it took reading the code to see it:

```rust
change(&mut notes);
notes.truncate(MAX_NOTES);   // pushes the new note onto the end, then cuts the end off
```

At 200 notes, `remember` threw away the note it had just been given and said `Remembered:` anyway.
**A cap that trims the list from the wrong end is a data-loss bug wearing a config constant**, and
the only symptom is a session that starts without something you are sure you saved.

Now the file keeps its cap by evicting the oldest and naming it, `remember` refuses a note past
400 characters instead of beheading it, and remembering a note again moves it to the newest end so
that "oldest" means *longest unconfirmed* rather than *first written down* — otherwise the fact you
keep re-stating is the first one to go.

The same reading turned up a cost nobody had bounded. `prompt_body` lists every note, and every
`remember` echoed the whole list back, so a full file means 200 × 400 ≈ 80 KB in the system prompt
of every session plus ~8 KB in each tool result — for a section whose own comment says the caps
exist "so it stays worth putting in the prompt". Two more constants make that true: the prompt
section takes the newest notes within 8,000 characters and says how many are left out, and a tool
result echoes the 20 newest. `list_memories` and the result's `details` still have everything; the
model's context is not where the whole file has to be.

Verified by disconnection, all five halves: eviction back to `truncate` fails
`remembering_at_the_cap_evicts_the_oldest_and_names_it`; removing the length check fails
`a_note_past_the_length_cap_is_refused_rather_than_cut`; lifting the prompt budget fails
`the_prompt_section_stays_inside_its_budget_and_says_what_is_left_out`; removing the bump fails
`remembering_a_note_again_moves_it_past_the_evictions`; echoing the whole list fails
`a_tool_result_echoes_the_newest_notes_not_the_whole_file`. Thirteen tests cover the extension now,
and `docs/guides/memory.md` has the three limits as a table of what each one says when it bites.

### 55. A question that would not let you say something else

`ask_user_question` offers two to six options and takes one of them. That is the shape I wanted for
the harness's own questions, and it is the wrong shape for a person who reads the options and thinks
*neither of those*. The only way out was Esc, which the tool reports as "did not select an option" —
so the honest answer you did not give is indistinguishable from giving up on the question.

The fix is a fourth kind of answer in the bridge, not a new widget:

```rust
pub enum Choice {
    Selected(usize),
    Typed(String),
}

fn select_or_type<'a>(&'a self, title: &'a str, options: &'a [String]) -> BoxFuture<'a, Option<Choice>> {
    Box::pin(async move { self.select(title, options).await.map(Choice::Selected) })
}
```

**The default is the part that made this cheap.** Every existing `UiBridge` — the scripted ones in
tests, `NoUi`, print mode — answers `select` only, and keeps answering questions asked the new way:
a frontend that cannot type an option's-worth of text still picks from the list. Only the terminal
and RPC frontends override it.

In the picker the typed answer is a row, and it is a row only while there is text to put in it:

```rust
if self.other.is_some() && !filter.is_empty() {
    self.matches.push(self.items.len());
}
```

That one condition is what keeps the whole thing honest. `Picker` already refused to answer a
question when Enter landed on nothing (`enter_on_a_list_with_nothing_to_choose_does_not_answer_a_
question`), and an always-present "Other" row would have broken it: with an empty filter it would
either answer with the empty string or be a row that does nothing when chosen. A row that exists
only when choosing it means something has no such moment to mishandle. It also means the phantom
row must not leak into `items` — it lives past the end, reached through `row(index)`, so
`replace_items` (a model list refreshing underneath an open question) and `counts()` had to learn
where its boundary is.

The RPC side answers with whatever JSON the client sends: a number is an option, a string is the
person's own words. `allowTyped: true` on the request tells a client that a string is wanted, and a
client that ignores it and sends an index is still correct.

Five new tests, each checked by taking the fix away. The terminal: `a_question_with_choices_also_
takes_the_answer_typed_in_stead` fails without `with_other`, and
`in_a_question_that_takes_text_a_matching_option_is_still_what_enter_picks` fails if the typed row
is put above the matches instead of under them. The picker's three cover the row appearing with
text, disappearing without it, and surviving `replace_items`. The extension's cover a typed answer
reaching the model as the words themselves, an index past the options being "nobody answered"
rather than a panic, and a `select`-only bridge still answering.

### 56. A file Tau would not read, and then wrote over

The memory extension has always refused to read `~/.tau/memory.md` past 256 KB — `load_at` answers
`Vec::new()` for a missing file, an unreadable one and an oversized one, all three, because opening a
session must not fail over a notes file. That is right for a prompt. It was also the only reader, and
the writer used it:

```rust
let mut notes = Self::load_at(&path);   // "no notes" — from a file of 262 KB
change(&mut notes);
write_private_atomic(&path, ...);       // 11 bytes on disk
```

So a person whose notes grew past the cap lost all of them the moment the agent remembered one more
thing, and the tool said `Remembered:`. Reproduced before touching it:

```text
before: 262168 bytes, has fact: true
update said: Ok(Saved { notes: ["a new note"], evicted: [] })
after: 11 bytes, fact still there: false
```

**The fix is a distinction, not a check**: `read_at` answers `Absent`, `Notes` or `Unreadable(why)`,
`load_at` collapses that for the prompt exactly as before, and `update` refuses to write on
`Unreadable`. Three states rather than one, because "there is nothing here" and "I cannot tell what is
here" are different facts and only one of them licenses overwriting.

That is the rule the rest of Tau already follows — `config.rs` maps `NotFound` to defaults and every
other read error to `ConfigError`, `state.rs` returns `StateError::Invalid` rather than a fresh state,
`credentials.rs` refuses to parse a damaged store into an empty one. The extension had drifted from it
because the drift was free at read time and only expensive at write time.

`list_memories` got the same treatment: it used to answer `Nothing remembered yet.` for an oversized
file, which is the worst sentence this tool can produce — it reads as though the notes had never been
worth keeping, exactly when they are all still on the disk and unreachable.

Four tests, each verified by putting the old line back: `a_file_too_big_to_read_is_left_alone_rather_
than_replaced`, `a_file_that_is_not_text_is_left_alone_too` and `forgetting_into_an_unreadable_file_
refuses_as_well` all fail against `Self::load_at(&path)`, and
`listing_says_what_is_wrong_rather_than_that_nothing_is_remembered` fails against `Memory::load`. They
assert on the bytes as well as the message: the file must be byte for byte what it was.

### 57. "2 of 3", for a third choice that was not there

The typed answer row in #62 lives past the end of `Picker::items` and joins `matches` only while
there is text typed. I made `counts()` say so the other way round:

```rust
(self.matches.len(), self.items.len() + usize::from(self.other.is_some()))
```

which is "the row exists in principle", where the number on the screen means "rows you could
choose". A question with two options and an empty filter drew:

```text
↑↓ move · Enter chooses · Esc closes · type to filter · 2 of 3
```

The third choice is nowhere on that screen. It appears when you type something and disappears when
you delete it, so the honest formula is the one that counts it only while it is in `matches` —
the same condition that puts it on the screen, read from the same field.

**I wrote a test that asserted the wrong thing, and it was the bug's accomplice**:
`the_typed_row_is_there_only_while_there_is_text` opened with
`assert_eq!(picker.counts(), (4, 5), "the typed row is a row you could choose, even while nothing is
typed to put in it")` — a sentence that argues with itself. I was asserting my own comment rather
than the screen, and the screen was available: the interface harness draws the frame. So the fix
comes with `assert!(!ui.shows("of 3"), …)` in the question test, which fails against the old formula
for the reason a person would notice, and the unit assertion now says what the number means.

Both halves verified by disconnection: the old `counts()` fails the interface test and the picker
unit test; the restored code passes 72 lib, 60 interface and 2 docs tests in `tau-tui`.

### 58. The option that takes text or a file, and never says which it took

`--system-prompt` and `--append-system-prompt` take "text, or the contents of a file", and the file
is read opportunistically:

```rust
if value.len() < 4096 && !value.contains('\n') && path.is_file() { read it } else { use the text }
```

So `--system-prompt ./promts/review.md` — one letter, in the wrong place — is not an error. The
session runs with the string `./promts/review.md` as its system prompt, which is a sentence a model
will follow about as well as it can, and nothing anywhere says that the file was skipped. I found it
by running the binary with a typo on purpose, because nothing in the test suite had a reason to.

The fix is disclosure rather than a new failure: when the value is a single short line that *only a
path would look like* (`/x`, `./x`, `../x`, `~/x`, `C:\x`, or a bare name ending in `.md`, `.txt`,
`.prompt`, `.toml` …) and no such file is there, `tau` says so on standard error and carries on with
the text it was promised.

**The interesting half is what must not warn.** My first version tested `value.contains('/')`, which
is wrong in the face of the most ordinary prompt there is — `read docs/guides/tui.md first` — and a
warning nobody asked for is not merely noise: it teaches the person to read past the line where the
real one appears. So the rule needs a word count and a list of shapes, and the test asserts the
silent cases as hard as the loud one:

```rust
for text in ["Answer in rhyme.", "read docs/guides/tui.md first", "keep it short", "yes/no", "a/b/c", …] {
    assert!(!reads_as_a_path(text), "{text} does not read as a path");
}
```

`a/b/c` is deliberately *not* warned about: it could be a relative path, and it could be a fragment
of a sentence, and when it is ambiguous the tool stays quiet.

Two tests, and the CLI one checked by deleting the `eprintln!` — `a_prompt_option_that_names_a_missing_
file_says_it_used_the_text` fails against the old silence, and it also asserts the positive halves:
that `--append-system-prompt` names itself rather than the other flag, that `/system` shows the text
really was used, that a file which exists is read without a word, and that mentioning a path in a
prompt buys nothing. `docs/reference/cli.md` now carries the rule beside the flag.

### 59. Naming a note by its front, not all 400 characters of it

`forget` asked for the exact text of the note to remove. That demand got worse with #61, not
better: a note may now be up to 400 characters and is *refused* past that, so the way to delete a
long note was to reproduce it byte for byte from a list the tool only echoes the newest twenty of.

So `forget` takes the start of a note — `tau-rs: always gate merges` — under two rules:

```rust
if let Some(position) = notes.iter().position(|note| note == wanted) { … }        // exact first
let starts: Vec<usize> = notes.iter().enumerate().filter(|(_, note)| note.starts_with(wanted))…;
*self = match starts.as_slice() {
    [] => …containing notes as candidates, if any…,
    [only] => Self::Removed(notes.remove(*only)),
    several => Self::Unclear(…),
};
```

**A note that only *contains* the words is shown and kept.** That is the line between pointing and
guessing: `nextest` appears in the middle of one note and nowhere near another, and removing a note
because someone quoted a word from it is the sort of surprise a memory tool must not be capable of.
Ambiguity answers with the candidates and changes nothing — an unclear name is a question back, not
a failure the model has to interpret.

The decision is made inside the change closure, under the file's lock, so the answer cannot be about
a different file from the removal. Two sessions editing the same notes is not hypothetical — that is
what the lock is there for — and matching before taking it would be the same race in a smaller hat.

Three tests fail against the old exact-match handler
(`the_start_of_one_note_is_enough_when_no_other_note_starts_that_way`,
`a_start_that_fits_two_notes_removes_neither_and_says_which_it_could_be`,
`a_note_that_merely_contains_the_words_is_shown_and_kept`) and two hold the old behaviour in place
alongside it. The message names the *whole* note that went, not the fragment that asked for it: if
you learn what was deleted by reading it back, you should read the real thing.

### 60. The checkpoint folder that deleted the copies it could not read

Same shape as phase 56, one crate over, and with a sharper edge. `Store::load` reads
`index.jsonl` tolerantly — `filter_map(serde_json::from_str(…).ok())`, an unparseable line simply
not there — because opening a session must not fail over a bookkeeping file. `Store::save` then
rewrote the index from what survived and deleted every `.before` file the new list did not name.
So a damaged line cost the person the copy that line described, silently, and the deletion is the
one part of `/undo` you cannot take back.

Reading it again there was a second, worse half: `record` chose the next sequence number as

```rust
let seq = checkpoints.iter().map(|checkpoint| checkpoint.seq).max().unwrap_or(0) + 1;
```

— from the lines that parsed. A line that did not parse had already used a number, and its snapshot
was sitting on disk under it, so the *new* copy was `rename`d over the old one before any pruning.
The test says so in bytes: `000001.before` must still hold `the original x` after a second write.

**What reading it found is now stated rather than assumed**, and stated once:

```rust
enum Index { Absent, Read { checkpoints, damaged: Vec<String> }, Unreadable(String) }
enum Writing { Replace, Keep, Refused }
```

`Replace` means every line was accounted for, so pruning is safe. `Keep` means some were not: the
index is rewritten with the unreadable lines preserved verbatim — they are one JSON object per line
by design, so a person can mend them — and no file is deleted. `Refused` means the index is not
text: `save` returns an error rather than making whatever it holds the only content the file will
ever have again. `next_seq` counts the numbers on disk as well as the ones in the index, which is
the difference between keeping an orphan and overwriting it.

`save` refuses on `Refused` itself rather than leaving it to its callers, because my first version
did leave it to them and a test found the hole: the two call sites checked, and a third added later
would not have.

Also said out loud now, rather than quietly: `/checkpoints` on a folder with unreadable lines used
to answer "No checkpoints yet." — which is what phase 56's memory tool said over a file full of
notes, and wrong for the same reason. It names the lines it could not read and says the copies were
kept. `/undo` appends the same note to "Nothing to undo", because that sentence is about the reader
as much as the files.

Three tests added and one rewritten — the old one asserted the lie, that a folder with a copy in it
has "No checkpoints yet" — and all four are disconnected from the fix:

| Mutation | Test that fails |
|---|---|
| `seq` back to `max(parsed) + 1`, callers always `Replace` | `a_line_that_cannot_be_read_does_not_cost_the_copy_it_described` |
| `save`'s own `Refused` guard removed | `an_index_that_is_not_text_is_left_as_it_is` |
| `save` ignoring `Keep` | `pruning_deletes_what_the_index_no_longer_names_and_keeping_it_does_not` |
| the damage count forced to zero | `an_index_line_that_cannot_be_read_is_said_rather_than_forgotten` |

`only_the_newest_fifty_are_held_and_their_snapshots_with_them` passes under every one of them, which
is the point: pruning a healthy index is the feature, and this change must only stop it from
guessing.

### 61. Deleting a folder because the listing could not see the session

Phase 60 was one file deep; this is the same mistake one level up, in the same extension's most
destructive command. `/checkpoints prune` removes the folders of sessions that no longer exist, and
"no longer exists" was decided by one membership test:

```rust
let known: HashSet<String> = manager.list_all().chain(manager.list_all_archived()).map(|s| s.id).collect();
candidates.iter().filter(|c| !known.contains(&c.id) && c.age_days >= grace_days)
```

`known` is a *listing*, and the listing skips what it cannot read: `list_directory` does `let Ok(text) =
read_to_string(&path) else { continue }`, and a file whose first lines do not scan is dropped the same
way. So a session with a damaged or briefly unreadable file is, to this code, a deleted session — and
its copies go after the grace period, with the report saying "freed 12.3 MB".

The larger version is worse. If `sessions/` itself cannot be read, `project_dirs()` answers empty,
`known` is empty, and **every** folder older than the grace period is prunable. Nothing in the
command noticed that the reason to keep a folder was a set built from a directory it had just failed
to open.

Two checks, both of which ask the files rather than the listing:

```rust
let sessions = paths.sessions_dir();
if !sessions.is_dir() {
    return Err(format!("{} is not a folder that can be read, so nothing was pruned.", sessions.display()));
}
…
let (doomed, hidden) = doomed.into_iter().partition(|candidate| !manager.exists(&candidate.id));
```

`SessionManager::exists` already looked at the files on disk — `<project>/<id>.jsonl` and the
`archive/` beside it — rather than at parsed listings, which is exactly the second opinion this
needed; the command simply had not asked it. A folder kept by the second check is counted in the
report ("N folder(s) belong to a session the listing did not show; the file is there, so it was
kept"), because a folder kept for the right reason and one kept by luck look identical otherwise.

Two tests, each disconnected: a session file of `[0xff, 0xfe, 0xff]` — invalid UTF-8, so the listing
skips it while the file is plainly there — keeps its folder only while the `exists` partition is in
place; and a regular file where `sessions/` should be makes `prune` return an error and leaves the
folder alone, which fails without the guard. `prune_removes_a_folder_whose_session_was_deleted`
passes under both mutations on purpose: a session with no file anywhere is still genuinely gone, and
the command's reason to exist survives this.

### 62. The interrupt tests timed the machine, not the escape

`#66`'s Windows job failed two tests that have nothing to do with memory:

```text
print::tests::a_second_interrupt_ends_a_run_that_did_not_stop_at_the_first  FAILED  (print.rs:375)
print::tests::an_interrupt_ends_the_wait_for_a_session_that_is_slow_to_close FAILED  (print.rs:399)
```

Both assertions are `took < 5 s`, and `took` came from `let started = Instant::now();` placed
*before* `run_with` — so the budget covered opening the session, registering extensions, and the
bounded poll that waits for the run to reach the point it cannot leave (up to 400 × 5 ms = 2 s). The
interrupt itself, which is what the test is about, was a rounding error inside a measurement of the
machine. `#63` ran the same suite on the same runner shape and passed: this is load, not code.

The helper had already been burned by this once — the comment above the poll says a fixed 150 ms
timer used to decide when to press, and "measured the machine, not the run". That was fixed by
raising a flag when the extension actually parks. The clock was the same mistake left over.

So the stamp moved to the first press, and the tests now measure press → exit:

| case (bound) | start → exit, the old measure | press → exit, the new one |
|---|---|---|
| `session_shutdown`, 1 press (5 s) | 24 ms | 0.01 ms |
| `agent_end`, 2 presses (5 s) | 80 ms | 53 ms |
| `!sleep 30`, 1 press (10 s) | **2.95 s** | 6 ms |
| `/name stuck`, 2 presses (5 s) | 62 ms | 54 ms |

That third row is the point: **a quarter of that test's budget was already gone before the run had
done anything measurable**, on a fast machine, and the two failing tests are the ones whose 5 s budget
sat behind the same kind of overhead. The failure mode the bound exists to catch — waiting out the
five-second close grace rather than leaving at once — now stands out against ~50 ms of noise instead
of competing with seconds of it.

Two things to say plainly. I could not reproduce the failure here: three repeats of the interrupt
tests pass on this machine either way, so the argument is the measurement and the table, not a green
run that would have been red before. And the guard the change needed is a Rust one — stamping the
instant inside the spawned presser keeps a `MutexGuard` across an `await`, which makes the future
non-`Send` and fails at `tokio::spawn`; the stamp is scoped in a block now, and the helper panics with
"the test pressed no interrupt, so it measured nothing" rather than quietly reporting a duration of
`Instant::now() - Instant::now()` if a future caller passes `times = 0`.

### 63. The list of installed extensions that install itself deleted

Third time, same mistake, biggest blast radius. `~/.tau/extensions/installed.json` names the
extension crates that `tau install` compiled into `~/.tau/bin/tau`. Reading it was:

```rust
let Ok(text) = read_to_string(&file) else { return Registry::default() };
let value: Value = serde_json::from_str(&text).unwrap_or_default();
```

so a truncated write, a bad merge or a field renamed by a newer tau read as **nothing installed** —
and `install` and `uninstall` both write the registry back after building. One `tau install` of
anything afterwards rewrote the record with that one extension in it, and the rebuild that follows
leaves the person's other extensions out of the binary they now run. Not a lost note, not a lost
copy: a silently smaller tau.

`Registry` now carries what the reader knows about its own reading:

```rust
struct Registry { extensions: Vec<Installed>, unknown: Vec<Value>, built_for: Option<String>, unreadable: Option<String> }
```

- `unreadable` — the file is there and is not JSON, cannot be opened, or lists `extensions` as
  something other than a list. `write_registry` refuses, and says *Nothing was changed: mend that
  file, or move it aside and install again*. Absence still means absence: `NotFound` writes freely,
  or the first install on a clean machine becomes an error.
- `unknown` — an entry that is a JSON object but not a record of this shape. It is kept verbatim and
  written back after the recognised ones, so a tau older than the file's format loses one entry's
  meaning rather than every entry's record. `"extensions": "all of them"` is *not* an empty list, and
  is now reported instead of installing over it.

`tau extensions` used to answer `Installed: none.` for a damaged record — the same sentence as an
empty one, in the one place a person would look to find out. It now prints why, and says that
install and uninstall will change nothing until it is mended; the JSON gets `registryProblem`
alongside `installed`, so a script can tell the two apart too.

Five tests, four disconnected: `a_registry_that_is_not_json_is_not_written_over` and
`a_registry_that_lists_extensions_as_something_else_is_not_read_as_an_empty_one` fail with the
refusal removed (the second also fails with only the not-a-list guard removed);
`an_entry_the_reader_cannot_understand_is_written_back_as_it_was` fails if `unknown` is dropped on
the way out; and `install_refuses_a_damaged_record_before_it_builds_anything` fails while the
early checks are missing -- it stops at the record rather than at the source it was given, and no
`host/` crate appears; the message used to arrive only after a clone and a release build.
`no_registry_file_is_still_nothing_installed_and_writes_fine` passes through every
mutation, because that one is there to keep a first install working. `docs/reference/files.md` now
states the rule for the whole home directory: damaged files a writer could replace are named, and
the caches that are meant to be thrown away are named as the exception.

### 64. The report that says what the writers refused

`tau doctor` checks paths, configuration, credentials, sessions, extensions and exits 1 when
something needs attention. It did not check the three places this session changed behaviour:
`extensions/installed.json`, `providers.json`, and the `sessions/` folder itself. Each of those can
be present and unreadable, and Tau now *stops* rather than writing over them — which is the right
thing to do once and the wrong thing to keep to yourself. The person found out by trying to install
something.

So `doctor` has a section for it, and two small readers to make it possible:

```rust
pub fn registry_problem(paths: &TauPaths) -> Option<String>          // tau-cli
pub fn problem(paths: &TauPaths) -> Option<String>                   // ManagedProviders
```

Both ask the same reader the commands use, so the report cannot drift from the refusal. The output
is one line per file, naming it once — my first version printed the path from `doctor` *and* from the
reader's message, and pasted install-specific advice into a general report:

```text
There and unusable: ~/.tau/extensions/installed.json is not readable JSON: key must be a string at line 1 column 3
There and unusable: ~/.tau/providers.json was written by a newer Tau
  Tau will not write over these files. Mend them, or move them aside and let Tau write new ones.
```

The `sessions/` line is the same mistake in a different register. `list_all` answers an empty list for
a folder it cannot open, so doctor printed **"Sessions: 0 in this directory, 0 in all"** over a tree
that had simply not been readable — an assertion about the person's history derived from a failure to
look. It now says what could not be read, counts nothing, and needs attention. `unreadable_folder`
treats *absence* as ordinary, because that is what a home looks like before the first session; a
report that cries wolf about a fresh install is worse than no report, since the one line that matters
arrives in the same shape as the noise.

Three tests. `doctor_names_the_files_it_refuses_to_write_over` asserts both lines appear, that they
appear exactly twice and not three times (the doubled-path version failed that), and that the damaged
file is still byte-identical afterwards. `doctor_says_when_the_sessions_folder_cannot_be_read_instead_
of_counting_none` fails if the guard is made to always answer "fine".
`doctor_says_nothing_about_files_that_are_simply_not_there` passes under every mutation on purpose: it
is the one that keeps a clean machine reading "Sessions: 0 in this directory, 0 in all", which is
true there.

### 65. The token files whose own names say nothing

`keep-secrets` holds back "files whose names say what they hold", and it does that well: 26 name
patterns, 8 guarded directories, the shell line read for its words. What it missed were the stores
whose *file* has a name that proves nothing and whose *directory* says everything:

```text
/Users/x/.config/gh/hosts.yml   -> None    # the GitHub CLI's OAuth token
/Users/x/.config/hub            -> None    # hub's GitHub token
/Users/x/.kube/config           -> None    # cluster endpoints and their tokens
/repo/infra/prod.tfstate        -> None    # what Terraform created, values included
```

`hosts.yml` and `config` are two of the commonest innocuous names in a project, which is presumably
why nobody put them in `FILES` — and right not to: `config/hosts.yml` beside a project's own
configuration must stay readable, and `deploy/kube/app.yaml` is a manifest, not a credential. The
directory is what carries the meaning, and `holds` already matches a whole directory spelling
(`.config/gcloud` was there all along, so this was an incomplete list rather than a missing idea).
`*.tfstate` is the fourth and the odd case: not a login, but the output of a run — the database
password a provider was given comes back in the state, and people read state files while debugging
without thinking of them as secret.

Held and clear in one test, because a guard's cost is the work it stops:

```text
"config/hosts.yml", "hosts.yml", "deploy/kube/app.yaml", "infra/main.tf", ".config/settings.json"
```

all stay readable. Take the four patterns out and `a_name_says_what_the_file_holds_and_a_clear_name_
says_nothing` fails with `~/.config/gh/hosts.yml should be held back`; leave them in and the same
test still refuses to hold `hosts.yml`. The `/secrets` description the model is given is built from
these arrays, so it learned the four without a line written for it.

### 66. The guard that blocked a sentence about the guard

`keep-secrets` reads a shell line for its words and holds it back when a guarded path is named to a
program that prints or copies. That is right, and it cost me a tool call this session for the
ordinary crime of writing documentation *about* the extension. The command was the shape of:

```text
cat >> notes.md <<'EOF'
The guard covers ~/.ssh/id_ed25519 and .env.
EOF
echo done
```

The words it found, with the body left in:

```text
["cat", "notes.md", "EOF", "The", "guard", "covers", "~/.ssh/id_ed25519", "and", ".env.", "EOF", "echo", "done"]
```

`cat` is a reader and the body names two guarded paths, so the line was held — although the shell
hands that body to `cat` as standard input and no file is opened. A block on the act of describing a
secret is worse than a missed one, by this extension's own argument: the docs say a guard that stops
ordinary work is the one a person switches off, and `terms.off` is one command away.

So `without_heredocs` takes bodies out before the words are read. Three things it deliberately does
not do:

- it does not excuse the line. `cat ~/.ssh/id_ed25519 <<'EOF'` still names the file *outside* the
  body, and is still held;
- it does not trust a command it cannot follow. A body whose terminator never arrives returns the
  original line, held as before — the ambiguity resolves toward the guard, not away from it;
- it does not mistake a herestring for a heredoc. `<<<` hands in one word that sits on the line,
  where it is read, so `heredoc_opening` answers `None` for it.

Two tests, one of them the case above in full, disconnected by making `without_heredocs` hand back
what it was given: the assertion fails printing exactly the word list above, which is the bug's
evidence and the test's reason in one line. `a_herestring_is_not_a_heredoc_and_a_delimiter_is_read_
where_it_is_written` pins the spellings — `<<'EOF'`, `<<-INNER`, `2<<LOG`, `<<<`, and no marker at
all — so the parser cannot quietly start treating a herestring as a body.

### 67. A busy runner is not a broken extension

`windows-latest` failed `the_shipped_extension_formats_a_rust_file_it_was_asked_to_write` on two
branches that touch nothing near it, with the message the test itself wrote:

```text
nothing formatted the file and nothing said so: "… rustfmt was stopped after 10 seconds and the file
was left as you wrote it."
```

The test had two paths. If the file came back formatted, fine; if it came back unchanged, the test
concluded that `rustfmt` was missing from `PATH` and required the words `could not be run`. The
extension has a third answer — the formatter ran out of the ten seconds it is given — and the test
had no branch for it, so an honest note was called a lie. The same test failed on `ubuntu-latest` a
few minutes later with a *different* victim, which is what a loaded runner does to a suite that runs
every test in parallel.

So the unchanged-file path now asks what the note must do rather than which machine fact it
describes: name the formatter, and say the file was left alone. Both real cases satisfy it —
`could not be run … unformatted` and `was stopped after 10 seconds … left as you wrote it` — and a
silent note about an unformatted file still fails, which is the thing the test exists for.

Reproduced locally, not argued: with the assertion restored to the old wording and `LIMIT` forced to
zero so the formatter is stopped the instant it starts, the test fails with exactly CI's message;
with the widened assertion in the same state it passes. Both files were put back afterwards, and the
crate passes as it stands.

The extension itself needed no change, and one thing in it turned out to be load-bearing rather than
cosmetic: the timeout note says *the file was left as you wrote it* rather than "could not be run".
A model reading that note knows whether to try again, and the test now depends on that distinction
being in the message.

### 68. What a project spent, added up once

`/session` answers "what has *this conversation* cost". The question that gets asked at the end of
a week is about all of them at once, and nothing answered it: the sessions could be listed,
searched, exported and deleted, but there was no way to add them up. `tau usage` does it — one row
per model, per local day, or per project, with the answers, the tokens and the estimated cost, and
a total.

Two decisions are the whole design, and both came out of the shape of the files.

**The whole file, not the branch you kept.** `calculate_session_stats` takes a branch path, which
is right for a session on screen: it should say what the conversation you are in cost. A saved
file holds every branch, including the answer you retried away from, and that answer was billed.
So the totals walk the entries the file has, which is why this number and `/session`'s are allowed
to differ.

**A fork is not billed twice.** `/fork` copies its parent's entries *with their ids* — that is how
a fork can be continued, pruned and diffed like any other session. It also means the shared
history sits in two files, and adding the two would bill the same responses twice. The walk keys on
the entry id, lets the first file holding a response speak for it, and reports how many it dropped
as copies in `sharedResponses`. `the_parts_and_the_branch_sum_are_the_same_addition` is the guard
against the other risk: `usage_records` and `calculate_session_stats` walk the same entries for
different shapes, and a test that adds up both from one fixture is what keeps them agreeing when
someone changes what counts as a billed response.

The third thing worth naming is what the command does when it cannot price something. A row with
an unpriced model shows `unknown` and the total shows no figure at all, because a cost that quietly
skipped what it could not price reads as a cheap month. Files it could not read, and lines it could
not parse, are counted and said — a total that is short should say how.

Try it: `tau -p "hello"` twice, then `tau usage`, `tau usage --by day`, `tau usage --all --json`.

### 69. A group of sessions is shown before it is deleted

`tau delete` took one session, asked about it, and removed it. Retention is the other case: forty
sessions nobody has opened since the summer. The only way to do it was `tau sessions --json` and a
loop of one-argument deletes, each of which had to be given `--yes` because there is no terminal to
ask in — a command whose careful prompt becomes the thing a script works around.

`tau sessions --older-than <DAYS>` and `tau delete --older-than <DAYS>` add the group. Age is the
file's last change and not the day the conversation started, because a session opened once and left
is what a retention rule is for. The boundary belongs to the young side: `--older-than 30` is
"more than thirty whole days ago", so a session exactly thirty days old stays.

Two decisions are worth keeping an eye on.

**A group is shown, not asked about one at a time.** The single delete asks because one file can be
read on the screen. Forty cannot, and a prompt in front of them gets a yes that means nothing. So
without `--yes` this lists the rows and stops, which makes the dry run the ordinary first move
rather than a flag someone has to know about. `--yes` is the decision.

**"Not mine to remove" is not the same as "could not remove".** A session the Python version wrote
is left alone by design — that version keeps its own index of the folder. Returning 1 for that on
every run would make the command cry wolf, and a retention job that always fails gets its output
ignored. So it is printed as `Left alone: <id>` and the exit code is 0; something that genuinely
could not be deleted still prints `Not deleted:` and still exits 1, with the rest of the group
having gone.

The rule lives in `session_manager::older_than` with `now_ms` given rather than read, which is what
makes the boundary testable without a clock to wait on; `age_is_the_last_change_and_the_boundary_-
belongs_to_the_young_side` walks it. The end-to-end test moves two session files' modification times
into 2020 with `touch -t` (PowerShell on Windows — the standard library cannot set a modification
time), drops a Python session into the same folder, and checks that the dry run touches nothing,
that `--yes` frees exactly the two, that the Python file is still there, and that its lock file went
with the sessions it belonged to.

### 70. /context says which file is taking the room

`/context` listed the instruction files and nothing else: the paths, in the order they are applied.
That answers "did my file get picked up", which is the question when a file is *missing*. It does not
answer the question people ask when the context meter climbs, which is how much of the context each
of these files is taking — and today that answer means opening every file and guessing by length.

Each row now carries the figure, and the block closes with the total and why it matters: this text
goes with every turn. The share is left off when there is nothing to share out, because "0%" of an
empty context is a number with no meaning in it.

The figure is `estimate_text_tokens`, the same rule the meters use — bytes over four, not a
tokenizer's answer — and using anything else would be the interesting bug here: a `/context` that
said 1.2k while the sidebar said 900 for the same session would make one of them a lie. The test
computes its expectations with the same function rather than hard-coding 95 and 2, so a change to the
estimator moves the assertion with it instead of failing on someone who changed a deliberate
approximation.

One thing the fixture had to learn: instruction files are read from the project root *down to* the
working directory, so an `AGENTS.md` in a directory below the session is nobody's instruction. The
first version of the test wrote the second file there, got one row and 100%, and was right to fail.

### 71. A session opens by the name it was given

`tau -r` took an id, the beginning of one, or a path. Naming a session — `/name`, `tau rename`, the
automatic title a session gets when it finishes — was for the lists and the pickers. To go back to
one from a shell you had to run `tau sessions`, find the row, and copy eight characters, which is
the workflow a name was supposed to remove.

`tau -r "Payments retry"` works now, and so does `/resume Payments retry` inside a session, because
both go through `SessionManager::find`.

The order is the design. Every id rule is asked before any name: a whole id here or anywhere, then
an archived id (which refuses rather than opening something that merely begins the same way), then a
unique prefix here, then one anywhere. Only when all of those have come up empty is the string tried
as a name, this project first and other projects after. So a session called `notes` can never hide a
session whose id is `notes`, and `tau -r 0b6d` means exactly what it meant before.

Two more things were decided rather than left to chance.

**A name is read as it was stored.** Whitespace collapsed and case ignored, which is what
`normalize_session_name` already does on the way in, so `  payments   RETRY ` finds `Payments retry`.
Typing a name is remembering a phrase, and making someone reproduce the exact spacing of a title
they gave a session three weeks ago would be a joke.

**Two sessions with one name decide nothing.** The newest would be the easy answer and the wrong
one; both ids are printed and the person picks, which is exactly how an ambiguous id prefix already
behaves.

One behaviour changed on purpose: a string that is no id, no prefix and no name used to fail the id
grammar check on the way in, so `tau -r "Payments retry"` on a session that does not exist answered
`Invalid session id: "Payments retry". Use letters, digits, '-', '_' and '.'.` — a complaint about
the question. It answers `Unknown session: Payments retry. Tau knows one by its id, the beginning of
an id, the path of its file, or the name it was given.` `FindError::Invalid` is still what
`session_path` returns for an id that cannot be a file name; that is a different claim about a
different thing.

Tests: `a_session_is_found_by_the_name_it_was_given` (names with spaces, sloppy case, another
project's name, and an id that reads like a name still winning), `two_sessions_with_one_name_are_-
decided_by_the_person_and_not_by_the_clock`, and `a_session_opens_by_the_name_it_was_given`, which
runs the real binary through rename, resume-by-name, resume-by-sloppy-name, and the refusal. The
existing `sessions_are_found_by_id_or_unique_prefix` was updated for the new answer to `../etc`,
which is the only place the old behaviour was load-bearing.

### 72. A print-mode run can be given a deadline

`tau -p` had `--max-turns`, which bounds what the agent *does*. Nothing bounded how long it may
take. A model that accepts a request and then says nothing, or a `bash` tool waiting on a command
that waits on a prompt, leaves a CI job hanging until whatever the runner calls long enough, and the
only way to say "not that long" was to wrap Tau in coreutils' `timeout(1)` — which kills the process,
so the session file keeps whatever had been flushed and the closing that saves the rest never runs.

`--timeout <SECONDS>` stops the run from the inside, on the path a stop already uses: it sends the
same `Stop::Interrupt` a Ctrl+C would send, which cancels the run, ends the shell command's process
group with it, and lets the session come to rest and save. The deadline is joined to the interrupt
channel rather than `select`-ed alongside it in the three places stops are heard, because a run has
one idea of what "this was stopped" means and the code that answers it should stay in one piece.

What differs is the answer. A stop that came from the clock carries its own variant
(`Stop::Expired(Duration)`) so that:

- the line on standard error says the limit was reached and that the work is saved, rather than
  nothing, which is what a Ctrl+C prints here today; and
- the status is **124**, the one `timeout(1)` gives a command that outlived its limit, instead of
  130 for "someone pressed a key". A script that treats those as one answer cannot tell its own bug
  from the model's.

Two places refuse the flag instead of ignoring it: the interface, which has no deadline and where
Ctrl+C already means this, and RPC mode, which would be timing out a session its client is still
using. `--timeout 0` is refused by clap's value parser, because zero seconds is not a limit anyone
means.

The test drives a scripted turn that streams nothing at all and waits (`{"hang": true}`), so the
deadline is the only thing that can end the run: it exits 124 in about a second, says which limit it
hit, and `tau sessions --query` still finds what was asked — proof the stop saved rather than killed.
The same test checks a run that finishes far inside its limit says nothing about deadlines, and that
both refusals happen.

### 73. An answer can be written to a file instead of printed

`tau -p "…" > answer.md` works, and does the wrong thing on a rerun: the shell truncates the file
before Tau starts, so a run that fails halfway leaves half an answer where last week's good one was.
The other workaround, `set -o noclobber`, is a shell setting nobody remembers to set. `-o, --output
<PATH>` moves the decision inside the command, where it can be made the way the rest of Tau makes
them.

Three rules, all of them the same instinct the file-moving commands already follow.

**A file that is there stays there.** Without `--force` the answer is "X already exists", the run
never happens, and the exit status is 1. Not a warning and a replacement: an afternoon of notes is
not something to discover a command replaced, and a refusal that still runs the model has already
spent the turn it is apologising for.

**A path that cannot be written is answered before anything runs.** The file is opened before the
session is opened, so a typo in a directory costs nothing. `-o nope/answer.md` has never asked a
model a question.

**What goes to standard output goes to the file, and only that.** Diagnostics, warnings and the
"where it wrote" line stay on standard error, so the file holds the answer and nothing else — for
`--mode json` that means the whole event stream lands in the file, which is what "the answer" is
there. Colour is turned off, because a file is not a terminal.

Two places refuse the flag rather than ignoring it: the interface, which prints no answer to leave,
and RPC mode, whose client takes an answer at a time from the very standard output this would have
taken over.

`tau: could not write the answer: …` is the one new failure mode, and it is reported once and the run
finishes: a full disk is a fact about the machine, and the session is still worth closing. The test
checks each rule against the real binary — the file's exact contents, the untouched file after a
refusal, no session opened for a run that never happened, the event stream in the file, and both
refusals.

### 74. /resources names what loaded and when it costs

`/resources` printed three counts. That answers "did my file load" and nothing else, and the next
three questions are all about money: which ones loaded, how big is each, and does it cost the
context now or only when it is used. A skill folder with sixty files in it and a skill folder with a
problem look identical in a count.

Each one is now a row, with its body's estimate and the sentence that says when the cost is paid —
`tokens when used`, `tokens when expanded` — and a skill whose own file says
`disable-model-invocation: true` says so on its row, because that flag's whole point is invisible in
a count. Instruction files get a total rather than rows: they *are* the text that goes with every
turn, their paths are `/context`'s business, and a person comparing two directories does not want the
same list twice in two formats.

Twenty rows per heading, then `- … and 3 more`. The bound is deliberate: an answer that dumps a
folder turns the interface into `cat`, and the count above the rows is the fact a wall of names was
never going to add.

The estimates are `estimate_text_tokens`, the same bytes-over-four approximation `/context`, the
sidebar and the compaction trigger use. Anything else would make two numbers about one file
disagree, which is worse than either of them being rough.

### 75. tau doctor reads the sessions it counts

`tau doctor` said "Sessions: 12 in this directory, 41 in all" and left it there, which is a report
about names and modification times rather than about conversations. The listing's rule for what
counts as a session is "this file has a header or at least one entry I can read" — a reasonable rule
for a list — and its consequence is that a file holding nothing readable is in no list, no `/resume`
picker, no `tau sessions --all`, and reachable by no command at all. A person who notices their
Tuesday afternoon is gone has no tool that will say *here is the file, it is empty*.

So `SessionManager::session_files()` walks the folder — every `*.jsonl` under the sessions directory
and its project subdirectories, skipping the dot-prefixed lock files and the Python version's
`index.jsonl` / `archive.jsonl`, which are lists of sessions rather than sessions — and
`check_sessions` reads what it finds:

- a file that would not open counts as `unread`;
- a file that opens and holds no entry counts as `empty`, and is the interesting one, because the
  listing has already given up on it;
- lines that are not entries are counted, and are **not** `has_problems()`. The reader is built to
  skip them, a session of the Python version contains lines this version ignores by design, and a
  check that cries wolf about those teaches people to skim the report.

Doctor names up to three of the worst, a file that will not opening ranked above one that is merely
empty: a count without an example is a search the person has to do themselves, and a page of names
from a folder with a thousand sessions is nobody's idea of a check.

One fixture mistake is worth writing down, because the check was right and the test was wrong: the
first `torn.jsonl` was written as `{"id":"a","type":"session_info","name":"torn"}` with no
`timestamp`, so the *first* line was skipped as well as the second, the file had no entries at all,
and doctor reported it as empty — the truth about the file, and not what the test meant to build.
The test now appends the damaged line to a session that was written properly, so it measures one
skipped line in a file that reads.

### 76. A question can be asked in a context of its own

The context is the expensive thing about a session. Asking "how does the retry loop actually work"
halfway through a refactor puts forty reads and greps about code that is not what the rest of the day
is about into the context, where they sit until compaction throws something away to make room.
`extensions/subagents` adds a `subagent` tool that asks a *second* session — same model, same
directory, its own context — and hands back only what it concluded.

The child is a clean room, and each part of that is a decision rather than an omission:

- **not saved** (`SessionTarget::Ephemeral`): it appears in no list and leaves nothing to clean up;
- **no project instructions, no skills, no memory, no other extensions**: its task string is its
  whole brief, which is what makes its cost knowable before it starts, and what keeps a child from
  being able to ask the person a question nobody can see — a tool call waiting on a prompt with no
  interface behind it is a deadlock, not a question;
- **only the four tools built into Tau**, and by default only `read` and `bash`: "go and find out"
  does not mean "change something";
- **never another `subagent`**: one question cannot become a tree of sessions nobody asked for.

Two things had to be added underneath to make the extension honest.

`ExtensionSession::provider_override` — a child has to answer through the provider the person is
already talking to, including one the session was *handed* rather than built from the catalog.
Without it, a subagent extension could not be tested at all (the child would go to the network where
the parent goes to a scripted provider) and would be wrong for anyone behind a proxy.

`tools::built_in_tool_names`, pinned against `coding_tools` by a test that compares the two, so the
list a child is confined to cannot quietly fall out of date when a fifth tool is ever added.

Three bugs came out of writing the tests, which is what they are for:

- asking for `tools: ["read", "edit", "subagent"]` made the *whole child* fail to start, because
  `allowed_tools` validates its names and `subagent` is not one a child can have. Names are now
  partitioned into what was given and what was refused, and the answer says both — a parent that
  asked for a skill's tool is told to rephrase rather than left to guess why nothing ran.
- the partition itself was written wrong at first (`filter` before `partition`), which left the
  "given" list always empty; the test caught it because a child with no tools is an obvious failure.
- a child that stops on its limit used to answer "(nothing to report: answered)", which is true and
  useless. It now carries the run's own words — `Agent stopped after max_turns=1` — so the parent can
  raise the bound instead of concluding that nothing was there to find.

`max_turns` was found, on the way, to be *not* broken: one turn is one model request, counted before
the request and starting at 1, which is what the CLI documents. The test that appeared to disprove it
was reading the shared script wrong — after the child stopped, the *parent* went on consuming the
remaining scripted turns, so counting all requests measured the wrong session. It counts requests
whose system prompt carries the subagent brief instead.

### 77. A command still out with the session is not idle

`main` failed twice on `windows-latest` and once on `ubuntu-latest` with the same line:

```text
"Session renamed: Parser work" is not on screen
```

with the input line empty, the earlier `/session` block still on the screen, and no rename notice
anywhere. Not a Windows bug, and not a broken rename: the notice had not arrived yet.

`App::send` puts every command behind `tokio::spawn` (app.rs), and nothing in the interface recorded
that it was waiting for the answer. The harness's `settle` decided "done" from **eighty milliseconds
of quiet**, broken only by `session.is_running()` — and `is_running` is the agent-run flag
(`session/mod.rs`), which a slash command never sets. So a rename that spent eighty milliseconds
writing its session file on a loaded runner looked exactly like an interface with nothing left to
say. `until(...)` in the same harness already waits for a thing to become true instead of measuring
the machine; `settle` did not, and every test that enters a command uses `settle`.

The fix is the interface's, not the test's: **a call out with the session is work**, which is what
`busy()` is for.

- `App` counts the submissions it has asked for and not been answered (`submitting`), incremented
  before the task exists, since the wait starts when the person pressed Enter;
- `busy()` includes it, so the tab carries the moving mark and an offer to quit is held while a
  command is in flight. That was already the rule for a run and for opening a session; a command was
  simply missing from it;
- the submit call now goes through `spawn_or` rather than `spawn`. A `spawn`ed future that panics
  sends no message, and an interface waiting on that message would wait forever. `spawn_or` exists
  precisely for calls whose answer must arrive, and as a side effect a broken command now says
  "Tau failed while running that." instead of swallowing what was typed;
- `settle` waits for `awaiting_submission()` or a run going, with a 20-second bound and a screen
  dump when it gives up, because a hung test reports worse than a failed one.

A session still *opening* is deliberately not in the harness's condition: three tests sit in exactly
that state on purpose, waiting to answer a trust question, and a question is waited on by answering
it. `busy()` keeps counting it, for the tab.

Both halves were checked to be load-bearing, by forcing the race rather than arguing about it. With
`set_session_name` made to take 600 ms behind an environment variable, the old `settle` fails with
CI's exact message even though the counter is present and correct, and the new `settle` fails with
`awaiting_submission` stubbed to `false`. With both, it passes in about a second. The hook was then
removed — what is left in the tree is `a_command_still_out_with_the_session_is_not_idle`, which
asserts the invariant without a sleep: after Enter and before the answer, `awaiting_submission()` is
true and the tab title is not the idle one; after `settle`, both are back to idle.

`cargo test --workspace` after the change: no failures. The interface suite is 61 tests, up from 60.

### 78. A subagent's cost is written down somewhere

The `subagent` tool had a hole in it the moment it worked: the child is *ephemeral* by design, and
every cost figure in Tau — `/session`, the sidebar, `tau usage` — is added up out of session files on
disk. So a day of questions asked of children was a day of spending with no trace. The answer was not
to save the children (that undoes the clean room, and fills the lists with throwaway sessions); it
was to record in the *asking* session what each one was asked and what it cost.

One custom entry per run (`subagent`), carrying the task text, the outcome, the model, the token
figures, the cost when the catalog knows it, the two limits, the tools given and refused, and whether
the child came to rest when closed. The same structure is the tool call's `details`, so the transcript
and the record cannot tell two stories about one run.

Three things that fall out of putting it there:

- **The question is findable.** `tau sessions --query "rate limiter"` and `/recall` read what a
  session says, and the brief the child was given is now among it. Where did I ask about the gateway?
  answered by the session that asked, not by the vanished one that answered.
- **`/subagents` adds them up**, and follows the rule used everywhere else in Tau: one unpriced run
  takes the cost off the total rather than being counted as free.
- **The record says what it is not.** The last line tells you the children were not saved and that
  `/session` and `tau usage` do not include these figures. A list of costs that reads like *the* costs
  would be worse than no list, because it would be believed.

The tool renderer is the same information shaped for a glance: the question quoted, the bounds that
will bite, and in the collapsed result the header plus the first line of the answer — the finding, not
the whole report. Opening the fold returns the raw text, and a refusal is never folded: every word of
`Not given to the child: …` is the thing the parent has to change.

Two small naming decisions. The command is `/subagents`, plural, while the tool is `subagent`: the
tool asks for one answer and the command lists several, and giving them the same name would make
`/subagent` look like a mistake. And `/subagents extra` answers that it takes no arguments rather
than quietly listing anyway — a command that ignores what you typed is how people lose trust in
flags.

Checked rather than assumed: with the `append_custom_entry` call made conditional on `false`, both
`a_child_run_is_recorded_in_the_session_that_asked_for_it` and
`two_runs_add_up_and_an_unpriced_one_takes_the_total_off` fail; restored, all ten of the extension's
tests pass.

### 79. /find goes back to what scrolled past

The transcript is a scrollback and the useful thing in it is usually above the fold. The interface
had `PageUp`, `Ctrl+Home`, and a scrollbar — everything needed to *get there by hand* — and no way to
say what you were looking for. Searching with `bash` and `grep` cannot work: the conversation is not a
file on disk, and a tool's output is not the same thing as what the transcript drew for it.

`/find <words>` searches the conversation you are in and goes to the thing that said it. Three
decisions in it are worth keeping in mind when it is changed.

**It searches the items, not the drawn lines.** Rendering depends on the width of the frame and on
what is folded, so a search of drawn text would find different things in a narrow window than in a
wide one, and would miss whatever a collapsed tool output is not showing. `Transcript::says` walks
the items — messages, answers, thinking, tool output, shell output, notices, summaries, extension
entries — and each hit carries the *item*, not a line number.

**Every word has to be in one thing said.** The rule `tau sessions --query` already uses across
sessions, deliberately repeated here: two shapes of question that mean different things in two
places is the sort of thing nobody discovers until it has misled them once.

**A jump moves the view and nothing else.** Choosing a row puts that item at the top of the frame; the
conversation is not re-folded, re-sorted or marked up, because what scrolled past is the record of
what happened. The row says what *kind* of thing said it (`answer`, `tool output`, `thinking`, `you`,
`command output, kept out of the model's context`), which is the difference between an answer and a
clue: the words "vault schedule" inside a test's failure output are not a note that the vault
schedule is fine.

`goto_found` repeats the frame's own scroll arithmetic (`start = max_scroll - scroll`) rather than
being told a line number, and that is the reason the item index is what travels: resizing the window
re-wraps every line, so a line number found when the list was built can be three lines off by the time
a row is chosen. The item is the same either way, and its line is looked up after the last layout.

The excerpt is the line that holds the first word, cut around it and marked with `…` at both ends when
it had to be cut. Quoting the *start* of a two-hundred-line tool output would produce rows that are
technically from the match and useless as answers to what someone is looking at — and, said the other
way, an excerpt that loses the matched word is a row about something else. When the words do not share
a line, the whole item is collapsed to one rather than pretending a line was chosen.

Print mode and RPC have no transcript of their own: `needs_interface` says so for `-p`, and RPC hands
the words to its client with `{"action": "find"}`, because a client that drew the conversation can
search what it drew.

Tests: a first answer that has scrolled off is found, named as an `answer`, chosen, and is on the
screen while the tail of the conversation is not (`find_goes_back_to_a_thing_that_scrolled_past`); a
marker on line 151 of a `read` the transcript had collapsed to six lines is found and named as
`tool output`; an empty result says so with the words that were asked, `/find` with no words explains
itself, and two words held by two different things said do not match while one thing saying both does.
`an_excerpt_is_the_line_that_said_it_and_not_the_start_of_the_item` covers the cutting, including that
the cut is marked at both ends.

### 80. One run can refuse to be summarized

`auto_compact = false` exists in the configuration, and `--auto-compact-threshold <N>` exists for one
run, so a script that must not have its context quietly rewritten had… the choice of changing
`~/.tau/config.toml` around the run, or moving the threshold somewhere it would never bite. Both are
workarounds for a switch the program already has.

`--no-auto-compact` is the switch, per run. Two things about it:

**It cannot be combined with `--auto-compact-threshold`, and clap says so.** `--no-auto-compact
--auto-compact-threshold 50000` is not a narrow margin; it is two different answers to what should
happen when the context fills, and the second one winning because of argument order is the kind of
thing a script only discovers when it has already lost the detail it was trying to keep.

**It is the setting, not a far-away number.** The flag sets `config.auto_compact = false` rather than
a threshold of `u64::MAX`, because `/session` reads that switch to say what it will do: with a far-away
threshold the session reports `Automatic compaction: above 18446744073709551k tokens`, which is a
number, not an answer. With the flag it says `Automatic compaction: off`, which is what the next
person to open the transcript needs to know.

Refusing *automatic* compaction is not refusing compaction: `/compact` and the recovery after an
overflow still work, because those are decisions the person or the failure made rather than the
scheduler. The test checks that too — a session too small to compact says so, and does not say
anything is off.

### 81. A typo is answered with the name it resembled

`tau -m anthropic/claudio-sonnet-4-5` answered, until now:

```text
Model claudio-sonnet-4-5 is not configured for provider anthropic. Available models:
claude-2.1, claude-2.1:1, claude-3-5-…, … 63 more
```

A wall to read at the one person who has already made a mistake, with the answer somewhere inside it.
`unknown_provider` and the bare-name path had the same shape.

Now they are answered with what they resembled. Two decisions worth keeping:

**A bound, not a score.** Candidates are those within `len/3 + 1` single-character edits, or a stem of
the name either way round — `sonnet` for `claude-sonnet-4-5`, and `gpt-4o` for `gpt-4o-mini`, which is
what someone typing the short form usually means. Below the bound nothing is said rather than
guessing; above it a "suggestion" is a name the person did not type, confidently presented. Three at
most, nearest first, ties broken by the name so the output is stable.

**The key is measured as well as the model.** The first version compared a bare name to model names
only, and `antropic/claude-sonnet-4-5` — one character from a key that exists — was answered with
`openrouter/anthropic/claude-sonnet-4.5`, because a gateway sells the same model with a dot and
distance-to-model-name ranked it higher. Distance is now the minimum of "how like the model" and "how
like the whole key", which puts the thing the person can actually ask for first. It reads better in
prose than it tested: the test names the exact ranking, because I found the wrong one by hand.

`edits` counts characters, not bytes (`é` against `e` plus a combining acute is two, not the three its
five bytes would say), and the whole comparison is lowercase because no model id in the catalog
distinguishes case in a way anyone wants to think about at a typo.

### 82. A name that fits two sessions asked the clock which one was newer

`two_sessions_with_one_name_are_decided_by_the_person_and_not_by_the_clock` wrote two session
files back to back and expected the listing to answer them newest first:

```text
assertion `left == right` failed
  left:  AmbiguousName { name: "tidy up", matches: ["aaa-1", "bbb-2"] }
  right: AmbiguousName { name: "tidy up", matches: ["bbb-2", "aaa-1"] }
```

It passed on every machine that ran it until the merge of the day landed it on `ubuntu-latest`,
where 372 tests run at once and the two writes came out with the *same* modification time. The
listing orders by that time and falls back to the id when it is equal, which is the right rule and
the opposite answer: the test had made "newest" mean "whichever file the machine happened to write
second", and a millisecond is not a fact about the session.

The test now says the ages it means, with `File::set_modified` — two minutes and one minute ago —
and keeps the ambiguous-name assertion as it was. The equality the race used to hit by accident is
tested on purpose as well: both files set to the same instant, and the answer is `aaa-1` first,
every time. That second half is the one that would have failed before, which is the check that the
mechanism is understood and not merely slept on.

Phase 41 is the same lesson from the other side — *the same millisecond is not an ordering* — and
it applies to a filesystem listing exactly as it does to two tasks finishing at once.

### 83. A command typed slightly wrong names the one it meant

`/resorces` was nobody's command, so it became a prompt: the model read a line beginning with a
slash it had no way to decode, and answered *that*. The person got a reply to a question they had
not asked, about a command they had already mistyped. `run_command`'s fallback has always been
`NotACommand`, and for most of what arrives there it is the right answer — `/etc/hosts are world
readable?` is a sentence about a file, and text that starts with a slash has to reach the model
intact.

So the work was to answer the typo while leaving the sentence alone, which is two rules rather than
one:

**Only a plain word is guessed at.** A name holding a slash, a backslash or a dot is a path or a
file, and no distance measure gets to overrule that.

**Distance alone, without the containment the model list uses.** The `nearest` helper of phase 81
also matches a stem either way round, which is what makes `sonnet` answer with the `claude-sonnet-*`
family. Loose among commands, that answers `/me is tired` with `/memory` — `me` is inside `memory`.
A catalog of four hundred long names and a command list of thirty-five short ones are not the same
problem, so `suggest::closest` is the same bound (`len / 3 + 1` edits, ties broken by the name) with
containment left out. Both now live in one module with the reason written between them, because the
interesting thing about the pair is which list gets which.

The candidates are every name and alias a built-in command answers to plus every extension's, so a
typo of an extension's `/greet` is answered with it, and arguments are carried into the suggestion —
the line to type next is a whole line. An alias is named as the command it belongs to: showing
`/exit or /quit` reads as a choice between two things that are not different.

Five tests, four in `suggest.rs` and one through `run_command`. The disconnection check is
asymmetric in a way worth noting: with `suggest_command` taken out, the mistyped-command assertions
fail — while the five lines that must *not* be answered (`/etc/hosts …`, `/zebra`, `/no-such-command x`,
`/me is tired`, and the existing `/no-such-command x` in the older test) pass with the fix in or out.
A guard that only bites one way is not a guard, so the negatives are pinned in both modules.

Try it: `tau`, then type `/resorces`.

### 84. The commands that take a session take its name too

Phase 71 let `--resume` open a session by the name it was given, and `tau rename` answered it too.
`tau archive`, `tau unarchive` and `tau delete` did not, so one session had two fair ways to be
named and three commands that would only hear one of them:

```text
$ tau archive "Payments retry"
tau: invalid session id: Payments retry
```

An id cannot hold a space, which is precisely why a name can. The grammar rule that exists to stop
`ab` being taken for the beginning of forty ids was being asked of a string that was never trying to
be an id. The fix is phase 71's distinction again — ask the id rules only of something that could be
an id, and reach for the name after the ids are done with, never before. `tau export` and `/resume`
already worked that way; these three were the last ones out of step.

`SessionManager::find` knew the name rule but searches saved sessions and then everything else,
while `tau unarchive "old notes"` has to look in the archive and nowhere else. The pool is the
command's business and the matching is the manager's, so `named(sessions, wanted)` exposes the name
rule over a pool the caller picked. That is what lets each command keep its own refusal, and the
refusals are the part worth writing down:

| typed | answered |
|---|---|
| `tau delete "Payments retry"` while it is archived | it is archived: bring it back with `tau unarchive`, or say `--archived`. Nothing is deleted |
| `tau archive "Payments retry"` when it is already archived | `Session Payments retry is already archived.` |
| either, a name two sessions share | `More than one session is named tidy up: bbb-2, aaa-1. Name one by its id.` Nothing moves |
| `tau archive "old notes"` from the wrong project | `Session old notes belongs to another directory. Run this where the session was made.` |

The ambiguous row is the one that mattered. `tau delete` is the one command here that cannot be
undone, and a name that fits two sessions used to be a grammar error; now it is a refusal that names
both ids and leaves both files where they are. The person decides which conversation to lose, not
whichever one the listing happened to sort first.

Two tests. One walks a session through archive, back out — typed as `  payments   RETRY`, because
that is what typing a name from memory does — and deletion by name, checking the wrong-state
refusals on the way. The other gives two sessions one name and asserts nothing was deleted, nothing
was archived, and that renaming one of them is what unlocks the other. Both fail against the code
before the change: `subcommands.rs` was put back to main's with the tests left in, and they failed
on their first assertions.

Try it: `tau rename <id> three words`, then `tau archive "three words"`.

### 85. A prompt handed in now, run when the session is quiet

Tau already queues a message sent while the agent works — *steering*, which the agent reads after
its current step, and a *follow-up*, which it reads when it would otherwise stop. Both are in memory
and both belong to the run that is going. Two things they cannot do: run something when there is no
run, and outlive `tau` closing. `/later <prompt>` is the third queue — written to the session file,
spent one prompt per settle oldest first, and on reopen it *says* what waits rather than starting a
run nobody asked for.

**The queue is one entry, rewritten.** A custom entry of type `later` holds the prompts still
waiting; the last one on the current line is the queue. Reading it through `custom_data`, which walks
the branch the person is actually on, means an abandoned branch takes its queue with it the way it
takes its messages: a prompt handed in before `/tree` went back is not something the new branch owes
an answer to.

**The drain hangs off the settle, not off a clock.** `release_or_next` is where a run already decides
whether a message is waiting; when nothing was and the session goes free, the next queued prompt is
started the way any other prompt is — through `start_or_queue`, so it claims the session under the
same lock and the driver that just ended ends as it always does. There is no scheduler, no idle
timeout, nothing that wakes up to poll. A settle is a real event in this program, so it is the only
trigger.

**An interrupt spends nothing.** A cancelled run already releases the session without taking a
message, and the drain asks the same signal: an interrupt is the person saying *stop*, and the
in-memory queues hand their messages back to the prompt. The durable queue is not handed back — it
is the person's own note, kept until a settle that was not forced. Checked by taking only that guard
out: `an_interrupted_run_leaves_the_queue_alone` fails and the other six pass, which is the shape of
disconnection test worth having. With the whole drain removed the settle tests do not fail, they
*hang*: they are waiting for a run that will now never start. A test that hangs when the feature is
taken away is a test that would have passed silently against nothing.

**`run` and `clear` are only commands when they stand alone or carry a number**, because the
commonest thing worth queueing is an instruction that starts with a verb: `/later run the tests
before merging` hands in a prompt, it does not start the queue.

**The prompt leaves the file only after its run has started**, so the failure mode of a crash in
between is the same question asked twice — visible in the transcript as a message — rather than one
that vanished in silence.

**It is deliberately not in `QueueUpdate`.** The queue events a frontend draws are messages the
person can take back with Up; this is not one of those, and folding it in would make the interrupt
promise something it does not do. Where it shows instead: `/later`, a line in `/session`, and the
notice a reopened session opens with.

Eight tests — seven in `session/tests/later.rs` over the real run machinery, and one through the
binary, which queues in one process and finds the prompt in the next (`a_prompt_handed_in_with_later_waits_in_the_session_file`).

Try it: `/later check the flaky test`, then ask something else; it runs when that settles. `/later`
lists what waits, `/later run` starts one now, `/later clear` drops them.

### 86. `/copy` says which answer it took

`/copy` read the last assistant message and ignored its arguments. `/copy 3` copied the last answer,
and nothing said so. That is the shape of bug that is not found where it is made: the clipboard *is*
the interface, and what is on it is discovered later, in another program, by someone else.

Two changes, one of them structural:

**The line about what happened travels with the text.** `FrontendAction::Copy(String)` became
`Copy { text, said }`, because the note was written in the terminal frontend — *"Copied the last
answer to the clipboard."* — and once the command can take a number, that sentence is the frontend
guessing about the session. It is the same reason `/export` hands back the path instead of letting a
frontend invent a sentence about where the file went. Print mode says the line on standard error:
standard output is the answer itself, and a script piping it somewhere must not have a note stuck to
the front of it.

**Refuse rather than do something slightly different.** A number nobody has is answered with how many
answers there are and how the counting works; a word where a number goes is quoted back. `/copy` alone
still behaves exactly as it did, including the old "There is no answer to copy yet".

Counting is from the back — `/copy 1` is what `/copy` takes, and `/copy 3` of three is the first thing
the session ever said — because "the last one" is what people reach for, and a number should mean
*how far back* rather than an index into a list nobody has counted. It reads the active branch, so
after `/tree` went back you copy what this branch answers: the same rule `/retry` and the context
figures already follow.

Three tests. The session one covers the numbering, both refusals, and that `/copy 1` and `/copy` take
the same answer. The terminal one (`copying_an_earlier_answer_says_which_one_it_took`) is the reason
for the struct change: it asserts the note on the screen is the note the command sent, which the
frontend used to write for itself. The copy assertions in the older command test now pin the sentence
as well as the text.

Try it: ask two questions, then `/copy 2` — and then `/copy 7`.

### 87. What a subagent spent reaches the totals that read the files

Phase 78 wrote a child's figures into the session that asked for it, and said plainly in the same
breath what that did *not* cover:

> `/session` and `tau usage` count the sessions on disk, so neither includes these figures.

Honest at the time, and the hole it described was still a hole: `tau usage`'s whole claim is what the
saved sessions spent, and a parent session's file does hold what its children spent. A week of
questions asked in clean rooms added up to less than it had cost, with a true sentence explaining why.

**The shape is the convention, not the name.** The obvious version — usage recognises the entry type
`subagent` — would put an extension's name in `tau-coding`, which cannot know which extensions a
build has. So `stats::recorded_spend` reads any custom entry that carries `inputTokens` and
`outputTokens` as numbers, with `responses`, `estimatedCost` and `model` optional beside them, and
that is the whole contract. An extension that writes down what a model answered is counted without
registering with the report; one that writes something else is not mistaken for a bill. A number
spelled as `"8000"` is not a spend record either — guessing at a figure that was reported as text is
how a total starts lying.

**`UsageRecord` grew two fields** rather than gaining a parallel path through the addition, because a
child's run *is* a response to be counted once and priced like any other: `responses` (one for a
message, four for a run of four) and `recorded_elsewhere`, which is what lets the report say how much
of its total came from sessions nobody can open. The existing rules then hold by construction: `--days`
judges by the entry's timestamp, a fork that copies the record is counted once because the id is the
same, and a model the catalog cannot price takes the cost off the row rather than understating it.

**`/session` deliberately still totals only the conversation's own answers.** The child's work is not
part of this branch, and `/subagents` is where it is listed. So the note the extension hands out now
says where the figures *are* rather than only where they are not, and the closing line of
`tau usage` stopped promising that `/session` shows "the same".

Five tests: the child's four answers landing in the row for the model they ran on; a fork carrying the
same record counted once; entries that merely look like figures (text numbers, unrelated data, a
record missing one field) staying out; an unpriced child taking the total's cost off. `the_parts_and_the_branch_sum_are_the_same_addition`
still passes untouched, which is the check that the two additions agree where they are meant to.

Try it: ask a subagent something, then `tau usage` — the note about answers with no session file is
the new line.

### 88. A command that takes nothing says so

`/new take me back to the tests` started a new session. The rest of the sentence was dropped, and
nothing said it had been. `/quit now please` quit, `/session in detail` printed the ordinary totals,
`/hotkeys please` opened the keys. The rule these three shared was the one nobody wrote down: a
command that does not read its arguments throws them away and carries on.

The alternative to dropping them is not `NotACommand` either — that hands the line to the model as a
prompt beginning with a slash, which is a different wrong answer. So the command answers, in the
place the person typed it:

```text
> /new take me back to the tests
/new takes nothing after it, so "take me back to the tests" was not used.
`/help` lists the commands and what each takes.
```

**The rule lives in the usage string, not in a list.** `CommandSpec::takes_arguments` is `usage`
containing a `[` or a `<`, and every command that reads `args` already advertises a placeholder —
`/copy [n]`, `/context [browse]`, `/label [text]`, fifteen of them. That makes `/help` the place the
contract is written rather than a comment somewhere, and one of the tests enforces it both ways: it
walks `BUILTIN_COMMANDS`, and *any* command whose usage advertises nothing must refuse
`/<name> a word`. A command added next week that reads its arguments without saying so in its usage
fails that test, which is the point of writing it that way round.

Echoing what was not used is deliberate. The question a person has when a command refuses is "did it
eat my text?", and a refusal that quotes the text answers it without making them scroll back. An
alias is answered under the name that was typed (`/exit takes nothing after it`), because that is the
word in their prompt, and the command it belongs to is the one they can look up.

Three tests: the refusals and the untouched forms at the session, the whole-list check described
above, and one at the terminal that the line is *shown* rather than swallowed — `is_answered_on_screen`
is its own name because a note that reaches the session and not the person is the same bug wearing a
different hat.

Try it: `/new with a reason`, then `/new`.

### 89. A prune that could not read the number deleted files anyway

`/checkpoints prune --older-than 7x` pruned at thirty days. The `7x` — a hand that slipped on the
number row — failed to parse, and `.unwrap_or(DEFAULT_PRUNE_DAYS)` answered for it. Thirty days is not
what anyone asked, and the difference is files that are gone.

`--older-than -1` was worse. It parsed fine. Negative grace puts the cutoff *after* now, so every
copy the extension has ever kept is older than it, and the command removed them:

```text
> /checkpoints prune --older-than -1
Removed 1 checkpoint folder, freeing 8 bytes.
  deadc0de-0000-4000-8000-000000000000  8 bytes  90 days old
```

That is what the code did yesterday; the test that now refuses it prints the same line only when the
guard is taken out. `/undo` had the same shape: `find_map(parse::<usize>).unwrap_or(1)`, so `/undo l2`
put back *one* change when twelve were asked for, `/undo 0` put back one, and an unknown flag like
`--forcex` meant "not forced" — which is the answer that refuses to overwrite a hand-edited file, so
the mistyped word decided the outcome too.

The rule is the one `/copy` and `/hotkeys` follow, and it is worth stating as the reason rather than a
list of cases: **a command that deletes or overwrites files does not guess at what it was handed.**
`prune_days` and `undo_request` return the parsed request or the sentence to say, and the sentences all
end the same way — *Nothing was pruned*, *Nothing was put back* — because the question a person has
after a refusal is whether anything happened. The default survives where it was always honest: nothing
asked for a grace period. A cap of ten years went in beside the negative check, since a grace of forty
thousand days keeps every copy forever, which looks exactly like working.

One word `prune` does not know is refused rather than read as "just list them": `/checkpoints
everything` used to print the listing, which is a plausible answer to the wrong question. The listing
still answers the bare command, and `prune` still prunes — both asserted in the same tests, because the
cost of a refusal is answering something you meant.

Three tests in the extension, on top of the twenty-three there: the folders that must still exist
after six unreadable forms of `prune`, the file that must still hold `second` after five unreadable
forms of `/undo`, and the unknown word. The first doubles as the end-to-end proof — it plants a
backdated folder for a session id that is not on disk, so it can only pass if the refusal happens
*before* the deletion. (It also taught me the sessions-tree guard from 67 is doing real work: a test
that never prompted was being refused for the wrong reason and I nearly read that as the fix failing.)

Try it: `/checkpoints prune --older-than -1`, then `/checkpoints prune --older-than 30`.

### 90. A refusal is read at a terminal, so it has to fit in one

The install was updated to check the merged work by eye, and this came back:

```text
> /checkpoints prune --older-than -1
/checkpoints failed: `--older-than -1` is a grace period that ends before today, so the cutoff falls
in              the future: every copy this extension keeps is older than it. Nothing was pruned.
```

Right words, wrong shape. Entry 89's three refusals were written as Rust line continuations — `"… falls in \` newline `             the future …"` — and the backslashes were never in the file. The patch that added them was written in Python, where a backslash at the end of a line inside a `'''…'''` string continues *Python's* line, so the next line's indent landed in the middle of the sentence. Rust compiled it happily. Every assertion in the tests checks a substring, and a run of spaces is inside every substring anyone was looking for.

Three things worth separating out:

- **The fix is not interesting**: three strings rewelded, no behaviour changed.
- **How it was found is.** A test suite that all passed while the program printed something broken, and a glance at the binary on the machine, found it. That is the reason the merge run ends with running the thing rather than with `cargo test` green.
- **What went in is the guard, not the repair.** `a_refusal_is_one_sentence_without_a_hole_in_it` asks two questions of each refusal — no double space, and does it end with its full stop — because the hole is invisible to a `contains` assertion and obvious at a terminal. It is a test about shape rather than content, which is unusual enough to be worth a comment saying why.

The same pattern can sit anywhere a message was wrapped this way, so the files the last seven PRs touched were searched for a literal with two spaces between words. Three hits, all here; the rest were test inputs that mean their double spaces (`/name  Parser   work` is checking the trimming).

Try it: `/checkpoints prune --older-than -1`.

### 91. A fork copies the conversation, not the obligation

`/later` writes its queue into the session file, and `/fork` copies a session's entries into a new
file. Those two facts were each fine on their own and monstrous together: the queue was among the
copied entries, so a fork **ran the parent's prompts**, and the parent still had them, so resuming the
parent ran them *again*. Two answers, two bills, and in a session whose prompts edit files, the edits
applied twice. Three keystrokes from a clean session: `/later <prompt>`, `/fork`, and let it settle.

Nothing was wrong with either feature. `/fork` copies entries because a fork that lost the
conversation's shape would be a new session rather than a branch of one; `later` stores its queue as
an entry because the whole point is that it survives Tau closing. The bug was that "is this entry part
of the conversation?" and "does this session owe this prompt?" are different questions, and `/fork`
answered the second one by accident.

**The queue now says who asked for it.** `LaterQueue` carries the `origin` session id alongside the
prompts, and a session loads a queue only when it wrote it. A fork's file still *contains* the parent's
prompts — it is a copy, and rewriting the copy's contents to be empty would mean a `/tree` rewind
inside the fork resurrecting them, which is the same trap through a side door. Instead the copied queue
is simply not the fork's, and the fork says so on opening:

```text
1 queued prompt stays in the session this one was forked from, and will not run here.
Resume that session and /later lists it.
```

Both halves are the point. Quietly dropping the queue would be a prompt vanishing, which is the failure
`/later` exists to prevent; running it twice is worse. So the fork names what stayed behind, in the
same channel a resumed session uses to say what is waiting.

The origin is `#[serde(default)]`: a queue written before this has no origin and is read as belonging
to the file it sits in, because nothing had copied it anywhere. A migration that turns existing work
into a bug is not a migration.

The same reading serves `tau delete`, which had the mirror version of the hole: it reported id, title,
message count and freed bytes for a file that also held questions nobody had asked yet. Queued prompts
are counted **before** the file is removed — after, there is nothing left to ask, and a count taken from
a deleted session is a silent zero, which is how the first draft of this was wrong until the test
pointed at it. The dry run of `--older-than` names them in the column a person reads before adding
`--yes`, and both delete paths say it in the report:

```text
Deleted 0b6d… (3 days ago) — Payments retry, 14 messages, this directory.
1 prompt queued with /later was never run, and went with the file.
```

One test could not be written where I first tried it: the notice is published while a session opens,
and a subscription attached after `fork` returns is on a bus that missed it. So `waiting_note` and
`forked_queue_note` are functions, and the test asserts what they say next to the counts the open path
decides from. A behaviour that cannot be observed from where you are standing is usually a sign to move
where you are standing, not to skip the check.

Tests: the fork owes nothing and still holds the parent's queue (`a_fork_leaves_the_queue_with_the_
session_that_asked`), verified by removing the origin rule — it fails with *and it owes nothing to this
queue*; and the delete naming them (`a_delete_names_the_prompts_still_queued_in_the_session_it_removes`),
verified by neutering the note, which fails on the report line. The eight `/later` session tests still
pass unchanged, which is the check that pre-existing queues keep working.

Try it: `/later anything`, `/fork`, then `tau delete --older-than 0` in a directory with an old session
that has a prompt waiting.

### 92. The delete line counted its messages twice

Installing #98 and reading its output out loud found this:

```text
Deleted b1cb1cba… (2026-12-06 18:43) — (empty session), 0 messages messages, this directory.
```

`"{} {} messages"` with an argument that was already the plural word. The template and the argument each said `messages`, and a session with one message reads `1 message messages`. It has been in `tau delete` since that command was written, and no test quoted the line — which is the whole reason a sentence like that can live: the assertions were about which sessions went and how many bytes were freed, and nobody read what it said.

One character-class of bug worth checking for rather than fixing once: the same doubling would apply to any `{n} {plural} noun` template, so the CLI was searched for that shape. One hit, this one.

The test that went in asserts the count *and* the absence of the doubling — `!said.contains("messages messages")` — because "described once" is the property, and a test that only pinned `2 messages, this directory` would pass again if someone re-added the noun to the argument instead of the template.

Found while verifying a different fix on the installed binary, which is the argument for verifying on the installed binary.

Try it: `tau delete --yes <id>` on a session with one exchange.

### 93. The README's feature list caught up with the code

"What Tau can do" was seven bullets, and they were still the seven written on 4 December. Thirty-seven
pull requests have merged since (#63 to #99), and the README named none of what they added: no
`/later`, no `/find`, no `tau usage`, no `--output`, no steering, no image attachments, no
`/resources`, no subagents. Nothing noticed, because the only things the docs tests assert about the
README are the count of example extensions, that every page under `docs/` is linked from it, and that
its harness example matches the compiled doc comment. Prose is checked by nothing, and prose about
features is the prose that goes stale fastest, because the features keep arriving.

The section is now seven groups — talking to Tau, the tools, the interface, sessions and what they
cost, providers and models, context and what it costs, extensions, and one on what happens when a part
fails — with a bullet list under each. Every line in it was read out of something: `tau --help` and
`crates/tau-cli/src/args.rs` for the flags, `BUILTIN_COMMANDS` for the commands (thirty-four),
`docs/reference/tools.md` for the tools, `tau providers --json` under a fresh `TAU_HOME` for the
providers (thirty rows: the catalog's twenty-nine and the llama.cpp integration), and a listing of
`extensions/` for the examples (twenty-three, which a test does hold the README to).

Three claims had gone stale rather than missing:

- **The toolchain** said Tau was built and tested with Rust 1.97. It says 1.100 now, which is what
  built it here, and keeps the honest half: the manifests declare 1.89, and nothing older than 1.97
  has been tried.
- **The size** said "a small codebase" and gave no figure. `tau-agent`'s sources are under 5,000
  lines and `tau-coding`'s are about 30,000, which is the true sentence, and more useful than the
  adjective on a page whose claim is that the code can be read.
- **The provider count** read "twenty-nine built-in providers, including Bedrock": right as a total,
  wrong as a story. `docs/upstream.md` says the catalog is the Python version's twenty-eight carried
  over as data *plus* Bedrock, and that is worth saying because it is the reason the number is what
  it is.

One wrong claim was introduced by this change and caught before it was committed. It said "one run can
refuse to be summarized at all", which reads entry 80's title backwards: `--no-auto-compact` refuses
*automatic* compaction and nothing else, and `/compact` and the recovery after an overflow still work,
because those are decisions a person or a failure made rather than the scheduler's. A feature
summarized from its name is how this happens; the sentence was rewritten against the entry and the
flag's own text in `docs/reference/cli.md`.

Try it: read the section against `tau --help`, then `cargo test -p tau-coding --test docs`, which is
what keeps the three checkable parts of this page from drifting again.

### 94. The markup that got lost in three edits, and a test to keep it lost

Nine places in three documents had Markdown that renders wrong or reads wrong. Two of them changed
what a reader gets.

**A section that lost its own text.** `## When saving fails` in [the sessions guide](../docs/guides/sessions.md)
had two things to say: that a session file which cannot be written is reported once and caught up
later, and that a file which no longer reads as a session is named by `tau doctor`. The second was
added by entry 82's change, and it was inserted as a subsection *directly under the parent heading*,
with the parent's own paragraphs left sitting inside it and three blank lines where its lead used to
be. So a reader who came for "my session is not saving" landed on "what happens to a file that reads
as nothing", which is a different question with a different answer. The orphaned text now has its own
`### When the file cannot be written`, which also gives it an anchor to link to.

**A link that was not a link.** [the extensions guide](../docs/guides/extensions.md) had its link to
the `search` example wrapped in backticks, so the reader sees the literal text of a path where the
word "search" should be clickable. The link sweep in this file's own tests never noticed, because the
sweep checks that the *target* exists — and it does; only the markup was broken.

The other seven were a heading starting on the line after a paragraph, or a run of blank lines wide
enough to look like a hole where something used to be: correct CommonMark, since an ATX heading may
interrupt a paragraph, and not how any other heading in these files is written.

The class of thing is worth a check rather than a fix, so there is one now:
`the_documents_are_markdown_that_renders_as_written` walks the same file list as the link sweep — the
README, everything under `docs/`, everything under `dev-notes/` — skipping fenced blocks, and asserts
three things. No three blank lines in a row. No heading with a paragraph directly above it. No link
inside a code span, which is found by taking each run of text that sits between two runs of the same
number of backticks and looking for the three characters that make a Markdown link — because a span
delimited by two backticks is invisible to a split on single ones, and a span that shows a reader the
source of a path is exactly the thing worth finding.

It was verified the only way that means anything: the three files were checked out as they were on
`main`, and the test listed all nine places, with their file and line, before the fixes went back.

Try it: `cargo test -p tau-coding --test docs`, then `git log -p docs/guides/sessions.md` and read
entry 82's insertion of that subsection.


### 95. Every variable Tau reads is a variable Tau documents

The references were checked against the code by walking the code, and the walk found that the
documentation had a hole exactly where a reader needs it most: the variables that decide whether a
login or a request can reach the network at all.

**Two variables were named nowhere.** `TAU_OAUTH_CALLBACK_HOST` is read by
[the OAuth module](../docs/guides/providers-and-models.md) at `oauth.rs:268` and is the difference
between a login that finishes and a login that sits waiting inside WSL2, a container, or an SSH
session — the redirect always comes back to `localhost`, which is a different machine in each of
those. `TAU_BROWSER_EXECUTABLE` is how the `browser` example is told which Chrome to start, and the
tool's own failure message names it, so the program was pointing users at a variable no document
described.

**One documented rule was narrower than the code.** `docs/reference/cli.md` said `TAU_OFFLINE` is
"set to `1`". Anything works except an empty value, `0`, `false` or `no` — `TAU_OFFLINE=yes` has
worked since the variable was written, and the reference made it look like a mistake.

**The login mechanics had no page at all**, though they are the part a person most often has to
work around: the port each account login listens on (1455 for Codex, 53692 for Anthropic, none for
Copilot, which takes a device code), that the URL is printed before anything is opened and opening
the browser is best effort, that the paste-back accepts a whole redirect URL, a query string, a code
with a `state` after a `#`, or a bare code, and that the `state` is checked so an old paste is
refused rather than spent. The stored expiry is pulled back five minutes and the last minute of that
counts as expired too, which is why a login quietly renews itself instead of failing mid-run.

**Proxies were proven rather than assumed.** `tau-ai`'s client is built with `system-proxy`, but
logins and catalog refreshes build their own `reqwest` clients, and "the environment is honoured
everywhere" is the kind of sentence that is only worth writing after it has been watched. It was set
to a port where nothing listens and two commands were run: a catalog refresh and a print-mode model
request. Both answered `tunnel error: failed to create underlying connection: tcp connect error:
Connection refused` — proxied, and refused by the client, with no word about proxies anywhere in the
message. That last part became the second bullet of the new section, because a dead proxy set in the
environment looks exactly like an outage, and `tau doctor` cannot tell you which: it reads
configuration and has never sent a request. The AWS credential chain's `AWS_DEFAULT_PROFILE`,
`AWS_CONFIG_FILE` and `AWS_SHARED_CREDENTIALS_FILE`, and `bash` being found by searching `PATH`,
went in beside them.

The check is `every_variable_tau_reads_is_a_variable_the_documents_name`: it walks `crates/*/src` and
`extensions/*/src`, cuts each file at its `#[cfg(test)]` module and skips anything named `tests`,
takes the names out of `env::var`, `env::var_os`, the credential chain's own `env(` helper, its
`home_file(`, and any `const *_ENV: &str`, and requires each to be named by some document — with
word boundaries, because `HOME` is a substring of `TAU_HOME` and only one of the two is read by
`paths.rs`. Twenty-three names come out, and all twenty-three are documented now.

Two things it cannot see are said in its own comment rather than left as a false comfort: the proxy
variables live in a table of names and scopes that is iterated, and the home directory is chosen by
a `cfg!` between `HOME` and `USERPROFILE`. Both are written into the references by hand. It also
distinguishes a read from a write, because `.env("CARGO_TARGET_DIR", target)` on a `Command` — which
is how `tau install` sends a build's artifacts to `~/.tau/extensions/target` — matched the same
opening as the credential chain's `env("AWS_PROFILE")`. The first version of the check flagged
`CARGO_TARGET_DIR` as undocumented, which was the check being wrong, not the documentation.

It was verified by making a variable up: `std::env::var("TAU_NOT_A_REAL_VARIABLE")` was added to
`config.rs`, the test named it and the file that read it, and it went back to green when the line
came out.

Try it: `HTTPS_PROXY=127.0.0.1:1 tau update --models` and read what comes back, then
`cargo test -p tau-coding --test docs`.

### 96. A changed file is not a question for the clock

A documentation-only pull request went red on the Linux runner:

```text
a write over a stale reading ran: "Successfully wrote to /tmp/.tmpqk1wSQ/project/notes.md."
```

`a_file_that_changed_after_it_was_read_is_not_the_file_that_was_read` writes a file, has the model read
it, writes something else over it, and asks for a `write` that must be refused. The refusal did not
happen, so a guard failed to guard — in a test, but a test whose whole subject is the case where a
person's editor saves over the model's picture of a file.

The guard compares two numbers: the file's modification time truncated to milliseconds, and the
timestamp of the reading that covered it. Entry 78's change had already taught it that *equality* means
"moved", because a write landing in the same millisecond as a reading says nothing about which came
first. What had not been faced is the case the runner hit: a filesystem whose modification time is
coarser than a millisecond stamps a later write at an *earlier* time than the reading, and "earlier" is
what the comparison calls unchanged. A file written at 10:00 and read at 10:05 has not moved, so earlier
has to mean unchanged for the guard to be usable at all — but on such a filesystem the test cannot tell
the two cases apart, because the test is asking the clock which came first and the clock was never told.

The test now says. `written_after_reading` sets the modified file's mtime one second forward, which is
decisive at any granularity from nanoseconds to whole seconds:

- With the helper, 13 of 13 tests pass on this machine, and the Linux case can no longer arise.
- With the helper turned to *minus* one second, reproducing the coarse filesystem on macOS, the test
  fails with the runner's exact message. So the helper is what carries it, not the machine being quick
  that day.

The limitation is written where it belongs, in `step()`, rather than left for the next runner to
rediscover: an earlier mtime is taken as unchanged, which costs the guard its bite once per file, only on
a filesystem with coarse timestamps. The tie unit tests from entry 78 still cover the equal case in both
directions — a reading may have been raced, a write was not.

The comment block in `step()` also had the same lesson written twice, in two wordings, left one above the
other by the two fixes that learned it. One version now says it, with the coarse case added.

Try it: `cargo test -p tau-ext-seen-before-write --test seen`, and for the interesting version, change
`from_secs(1)` to a subtraction and watch the guard stop guarding.

### 97. A page for how a provider request actually goes

`docs/internals/` had the agent loop, the extension runtime's testing, the design principles and a
frontend guide, and nothing between the layers and the wire. A question like *why did that request
wait 250 milliseconds and try three times* had no page: the retry policy lives in `retry.rs` and
`providers/driver.rs`, was proved by tests, and was written down nowhere a reader would look. The one
sentence that came closest is in the architecture overview — "What every HTTP adapter shares:
sending, retrying, reading the stream, cancelling" — which is true and useless as an explanation.

[Providers, from the inside](../docs/internals/providers.md) is that page. It was written by reading
the layer, and every figure in it came from the code rather than from memory:

- **The stream contract**, including the reason `--mode json` does not look like what the interface
  draws: every event carries a snapshot of the message so far, the snapshots are cheap in a process
  (reference counted, copy on write) and quadratic on a wire, so they are omitted from JSON.
- **What the builder exists to enforce**: block indexes no adapter touches by hand, text and
  thinking as sequential blocks or as two channels, an id or name that arrives empty never replacing
  one that arrived first — the Python version's issue 815, fixed here in one place — arguments kept
  under `_raw_arguments` when they will not parse rather than run as nothing, and a live snapshot
  re-parsed eagerly to 4 KiB and then every 2 KiB so a long `write` costs linear.
- **The retry table**, which is the part people ask about: three attempts, 250 ms doubling to a cap,
  the statuses worth repeating, a `Retry-After` honoured to 60 s and a longer one refused, a quota
  message never retried because repeating cannot refill it, the nine names that make an in-stream
  error transient, a stream that ends early counted as an incomplete one — and the rule above all of
  them, that nothing is retried once any output has been yielded, so visible text and tool calls are
  never duplicated.
- **Two conversions that leave a trace in a transcript**: the exact sentence a model is given instead
  of an image it cannot see, and the `tc_` prefix that appears on a tool-call id too strange to
  survive another provider's rules.
- **How a protocol gets in**, at three levels: a table in `config.toml`, a `ModelProvider` from an
  extension, or an adapter module — with the note that a parser's `end` defaults to *the body stopped
  before the terminal marker*, so an adapter that forgets its own finish gets the pessimistic answer.

Three things were wrong in the first draft and are right now, each caught by going to the code it
described: the trait was said to have three methods where it has one required and two defaulted;
`driver::run` was written as `driver::stream`; and the Bedrock paragraph claimed the credential chain
resolves SSO until the second read of `aws.rs`, where it says plainly that it does not. A page about
a layer should not be written from the memory of reading that layer.

The page deliberately does not repeat the file inventory in the architecture overview, which already
lists what lives where; it links there and keeps a reading order instead. The overview points back.

Try it: read the retry table against `crates/tau-ai/src/providers/driver.rs`, then
`cargo test -p tau-ai`. Almost every row has a test behind it — `retry.rs` for the arithmetic, an
overloaded Anthropic stream and a throttling Bedrock frame in the adapter tests for in-stream
transients, and `driver_http.rs` for the rule above the rest, that a stream which already produced
output is not repeated. One row does not: the ceiling that turns a `Retry-After` of more than a minute
into a *failure* rather than a long wait is decided in `driver.rs` and asserted nowhere. Its neighbour,
that the wait itself is clamped to 60 seconds, is tested. Writing the page is how that was found.

### 98. A page that starts from the message you actually saw

There were twenty-eight pages under `docs/` and none of them was about what Tau does when something is
wrong. The behaviour is there — a session that cannot be written says so once and catches up later, a
run with auto-compaction off stops rather than losing detail quietly, an extension that fails is a row
in the conversation instead of text scrawled across the screen, `tau doctor` reads the session files
instead of counting them — and all of it was written down in the page that owns that *feature*, which
is not where someone with a broken thing looks. A guide organized by feature cannot answer a question
that begins "I saw this sentence".

[When it does not work](../docs/guides/troubleshooting.md) is organized by symptom. It opens on
`tau doctor`, including what that command cannot tell you — it reads configuration and has never sent
a request, which is worth knowing before you trust its silence about the network — and then: nothing
will answer; a request fails partway; the context is full; the session is not saving; the keys are not
doing what the page says; project files are not being read; a script or a pipe did something
surprising; extensions are not behaving; another operating system; and what to include when reporting
it.

Every quoted string was taken from the code or from running the binary, not from memory. Four of them
came out different from the sentence I had written first:

- the credential hint is one line, not a paraphrase: *No credentials for Anthropic. Run
  `tau login anthropic` (/login anthropic inside Tau) or set ANTHROPIC_API_KEY.*
- a mistyped model answers with *Model … is not configured for provider …. Did you mean …?*, and the
  page says so with the trailing "lists them" that `session/model.rs` appends.
- the reason your `AGENTS.md` is ignored is the exact `/trust` answer, *This project is now not
  trusted. Its files are not loaded.*, not a description of it.
- `--output` does not say "refusing to overwrite"; it says *Tau will not write over it: name another
  file, or say --force to replace that one*, which is worth quoting because it tells you the fix.

Two claims were cut rather than softened, because they were invented: that `/copy` reports a terminal
that refused the OSC 52 sequence (it reports *which answer* it copied, and only that, so the honest
advice is to paste somewhere and check), and that the trust question prints a sentence about
`AGENTS.md` on every start (it does not; you have to ask `/trust` or `tau trust`).

The proxy section was the one worth writing carefully, because the failure looks like something else.
With `HTTPS_PROXY` pointing at a port where nothing listens, `tau update --models` and a print-mode
request both answered `tunnel error: failed to create underlying connection: tcp connect error:
Connection refused` — no word about proxies anywhere in it. The section says the message, says what it
is, and says `tau doctor` cannot distinguish it from an outage.

`/later`, branching and the rest of the session machinery are deliberately *not* explained here: the
page links to [sessions](../docs/guides/sessions.md) and [context and compaction](../docs/guides/context.md)
rather than maintain a second copy of a sentence that already has a home. That is the difference
between a troubleshooting page and a wall of text — a symptom page has to be shorter than the
documentation it points into, or nobody reads it at the moment they need it.

Try it: `tau -p --output README.md "hi"` and read what it refuses, then `tau trust`, then read the two
sections those commands belong to.

### 99. A thinking level typed wrong names the level it meant

`tau --thinking medeum` answered with all seven words:

```text
tau: Unknown thinking mode: medeum. Available modes: off, minimal, low, medium, high, xhigh, max
```

Phase 81 gave a mistyped model name, a mistyped provider and a mistyped slash command the name they
resembled, and stopped there. The thinking level was the one word a person types from memory at a flag
and got the list for. It is seven words, and the answer to "which of the seven" is not the seven again.

Now the word is answered with the word it was near, and the list stays for the word that was near
nothing:

```text
tau: Unknown thinking mode: medeum. Did you mean `medium`?
tau: Unknown thinking mode: ultra. Available modes: off, minimal, low, medium, high, xhigh, max
```

**The bound is `suggest::closest`, not a new one.** The edit-distance rule from phase 81 — within
`len/3 + 1` single-character edits, nearest first, ties broken by the name — is reused as it stands,
with one candidate asked for rather than three. Seven short names do not produce three near misses, and
a list of suggestions for a word that is not near anything would be the wall again. `closest` and not
`nearest` matters here too: containment answers `hi` with `high`, and `hi` is a greeting.

**The other message had a helper that nothing called.** `Thinking mode … is not available for
provider:model` listed what the model has and left the choice to the person. `ThinkingLevel::nearest_in`
existed for exactly that question — it has been in the code since the initial commit and, `git log -S`
confirms, has never been called from anywhere but its own tests. It has a caller now, and the sentence
ends with the level the model does have. Where two are equally near it names the lower, which is the
choice already documented on the function and the cheaper of the two to be wrong about.

`from_str` reports the word as it was typed, spaces and all, and `closest` compares lowercase; the
trimming that lets `" High "` parse is not applied to what is echoed back. That was left alone. The
message is about the letters a person got wrong, and a stray space in their argument is worth seeing.

Three checks: the seven words and the bound at `thinking.rs`, the exact sentence for a level above what
a model has at `provider_runtime.rs`, and one that runs the binary and reads what `--thinking medeum`
prints — because the error has to reach the terminal to be worth writing.

Try it: `tau --thinking medeum -p hi`, then `tau --thinking ultra -p hi`, then
`tau --thinking max --model anthropic/claude-opus-5 -p hi`.

### 100. Windows stops the tree, not only the shell

`docs/upstream.md` said, under what is Unix-only:

> Two things are Unix-only in this version, because the system beneath them is: stopping a command
> stops its whole process group (on Windows it stops the shell, and what the shell started may
> finish by itself) …

One of them is not any more.

`ProcessGroup` is the guard behind every `bash` call and every `bg_start`: the shell forks, a `cargo`
left behind by a killed shell keeps compiling, keeps holding the port, and keeps a pipe open that
nobody reads. On Unix the guard sends `killpg` and the group goes. On Windows there is no group to
signal, and the guard's answer was to do nothing and let `kill_on_drop` take the shell alone.

**`taskkill /PID <pid> /T /F`, not a job object.** A job object is the proper Windows answer — you put
the child in it and the kernel kills everything inside when the last handle closes — and it is FFI,
which this workspace forbids: `unsafe_code = "forbid"` at the workspace root, for a rewrite whose
other claim is that it is readable. `taskkill` is a program that is on every Windows machine, and
`/T` walks the child's tree so the shell's children go with it. The cost is that it is a *snapshot* of
the tree: a command that has already detached itself from the tree by the time the walk runs is not in
it, where a Unix group catches that too. That difference is written in [the tools
reference](../docs/reference/tools.md#bash) rather than smoothed over.

**The first version was red on the Windows runner**, which is the reason the test was made
unconditional in the first place. It failed with the file it was written to prevent:

```text
test tools::bash::tests::a_timeout_kills_the_whole_process_group ... FAILED
the background child was killed with the group
```

The guard spawned `taskkill` and did not wait for it, then killed the shell, and the shell was reaped
while `taskkill` was still being started. By the time it enumerated, the shell was out of the process
table and the thing it forked was nobody's child to find. So the mistake was not that Windows has no
process groups; it was asking about a tree after its root was gone. `ProcessGroup::kill` is `async`
now and waits for `taskkill` to finish before `start_kill`, and the two call sites — the timeout and
the cancel, here and in `background` — await it. Unix needs no such ordering, which is why nothing
about `killpg` changed and why the same code that lost on Windows was always right on the two systems
that were being tested.

**The same race, one line later, in `Drop`.** Fields drop in the order they are declared, and
`Started` declared `child` before `group`: dropping the whole thing — the abandoned call, the future
that was cancelled — ran the shell's `kill_on_drop` first and the guard second. A destructor cannot
wait for a program to finish, so the abandonment path stays best effort on Windows; what it cannot be
is *ordered wrong*, and `group` is declared first now so that the walk at least starts while the
shell it names is still in the table. Unix is immune to the order, which is why it has never shown up
here.

**What is checked, and by whom.** `a_timeout_kills_the_whole_process_group` runs a command whose child
writes a file six seconds in, times it out at 1.5 and looks for the file after seven. It asserted the
absence only under `#[cfg(unix)]`, because on Windows there was nothing to assert; that guard is gone,
so the Windows job is the machine that tests this change, on this pull request and every one after it.
The exit-code assertion stays Unix-only — a killed shell on Windows really does answer with a code.
The Windows-only function was type-checked here by compiling the same body in a scratch crate for
`x86_64-pc-windows-msvc`, which paid for itself before the change was even pushed: `creation_flags` is
a method on `tokio::process::Command` and not the `std` trait's, so the `CommandExt` import that the
`std` version needs was an unused import — a warning here, and on the Windows job, where lints run with
`-D warnings`, an error.

Try it: on Windows, `tau`, then a `bash` call of `sleep 30 & sleep 30`, interrupted with Esc, then
Task Manager filtered on `sleep` — there should be none.

### 101. The command line describes itself to the shell

`tau` has nineteen commands and thirty-odd flags, and the only way anyone learned them was `--help`. A
shell that cannot be told is a shell that makes you type `tau sessions --older-than` from memory
every time. `clap_complete` was already a sibling of the `clap` the parser is built from, so the
command writes a script from the same definitions that parse the line:

```bash
tau completions bash > ~/.local/share/bash-completion/completions/tau
tau completions zsh  > ~/.zfunc/_tau
tau completions fish > ~/.config/fish/completions/tau.fish
```

**Nothing about the run is consulted.** No config file is read, no provider is contacted, no session
is opened, and nothing is written: `tau completions` in a home with no `config.toml` and no login
prints the same bytes as anywhere else. The test that says so removes `TAU_FAKE_PROVIDER` from the
sandbox's environment, runs the command, and then checks that no session file was left behind — a
command that prints a script and quietly creates a session would be a nasty surprise.

**zsh needed a correction, and it is the interesting part.** `clap_complete` lays a script out for a
command line that takes its positional arguments *before* its subcommand — `tool <ARG> <COMMAND>` — so
it put Tau's free-text `PROMPT` in slot 1 and dispatches the command on slot 2. Tau is the other
shape, because `PROMPT` and a subcommand are mutually exclusive: the command *is* the first word. Left
as generated, every zsh completion of a command's own argument is one word late — `tau export <TAB>`
offers command names, `tau completions <TAB>` offers command names instead of the five shells.
`zsh_word_slots` drops the spec for the top-level positional and reads the dispatch from `$line[1]`.
A prompt is free text; a static script has never been able to complete it, and offering nothing at
`tau fix the <TAB>` is better than offering subcommands.

The correction anchors on `'::prompt ` and `case $line[2] in`, and passes the script through
unchanged when either is absent — a generator that changes its wording costs the fix, not the
command. What is checked here is the script that comes out: it begins `#compdef tau`, `/bin/zsh -n`
parses it, `$line[2]` is gone from it, and each shell is matched against the form it uses to *offer*
a command (`'login:` in zsh, `-a "login"` in fish, `::new('login'` in PowerShell) rather than against
the word `login` appearing somewhere. A bare `contains` passes on a script that only mentions the
command in another one's description. Whether zsh completes the right thing at a real `<TAB>` has not
been driven — the same by-hand gap as the rest of the interface.

**Everything else completed as a file, until it was told not to.** `clap_complete`'s answer for a
value it knows nothing about is `compgen -f`, so the first scripts offered `--provider <TAB>` as a
directory listing — noise for a name, and worse than nothing because it looks like an answer.
Twenty-three `value_hint`s later: `--cwd` offers directories (`_files -/` in zsh, `__fish_complete_directories` in
fish), `--output` and an export destination offer files, and `--provider`, `--model`, `--thinking`,
`--tools`, a `--query` and a bare `tau login <PROVIDER>` offer what you typed back to you.

Two arguments were left completing files on purpose. A session id is *also* a path — `tau export
./session.jsonl` works, and the reference says a session is named by its file as readily as by its id —
so `<SESSION>` keeps the listing. `--system-prompt` and `--append-system-prompt` take text or a path,
and the path half is the one a person tab-completes.

The test reads the emitted line for each argument rather than hunting a substring, because the spelling
of "no files" belongs to the generator: zsh leaves the action empty after the colon, bash echoes
`"${cur}"`, and fish's `-f` means no files where its `-F` means files whatever you typed. A generator
that reworded would fail one of those lines and say which.

Try it: `tau completions zsh > ~/.zfunc/_tau`, `rm -f ~/.zcompdump*`, open a shell, and type
`tau exp<TAB>` then `tau export <TAB>`.

### 102. A search answer is ordered by how good it is

`session_search` had one rule about order and it was a coin toss dressed as a rule: sessions came back
in the order the listing gave them — newest first — except that a session where the words were *said*
was moved before one where they had only scrolled past inside tool output. That is one bit. Below the
bit, everything was recency, which is not what a search is asking for. The `recall` extension lists
eight sessions and names the total, so the bit decided the order of eight and the clock decided *which
eight* — and the conversation where you actually said "rate limiter" in 2025 loses to a session from
yesterday that mentions it in a build log.

Now a hit is scored, and the score is three whole numbers you can read on the page:

| | |
|---|---|
| what the words were found in | bookmark 8, name 7, said 6, summary 4, model 2, output 1 |
| said in the order typed | +2 |
| returns to the subject | +1 per further place, up to +2 |

**A bookmark beats a name, which is not obvious.** Both are words a person could have chosen, and the
first cut of this table had them equal. The reason they are not is that Tau names sessions itself:
`session_naming` writes one from the first message, so a large share of the names in a listing are a
guess, and `/label` is never a guess. `recall`'s own README example has a session called *Initial
Greeting* — search for "greeting" and that is what you get, at the top, forever.

**The repetition bonus is capped below the step it could upset.** Ten matches inside a failing build
used to be ten lines of output nobody said, and one sentence a person said is still the better answer.
The weakest said match is worth 6, and the best an output-only session can build is 1 + 2 + the cap,
so the cap had to be 2: that leaves the loudest possible log at 5, one short of a sentence. The invariant the
module already had survives as a test rather than as a special case — `no_number_of_matches_in_output_
outranks_one_sentence_that_was_said` writes forty tool results to prove it.

**Counting goes on after the showing stops.** Three snippets per session is what `SNIPPETS_PER_HIT`
has always quoted, and the loop used to `break` once it had them. It does not break now: the file is
read and parsed whatever happens, so what the remaining entries cost is a comparison each, and what
they buy is the count that feeds the third row. A session that comes back to a subject nine times says
that even though only three places are shown.

**Ties are left alone.** `sort_by_key` is stable, and the caller hands the listing in newest-first, so
nothing about recency moved and a test (`two_sessions_that_score_the_same_stay_in_the_order_they_were_
given`) is there so that adding a recency term later is a decision someone makes on purpose.

**Where the idea came from, and where it stopped.** [ContextCore](https://github.com/christopherkarani/ContextCore)
is a Swift library that scores episodic and semantic memory on Metal and packs a context window per
request. Its relevance-plus-recency scoring is the borrowed part, and it is the part that fits with no
new dependency, no GPU and no model download; its embeddings, its four memory tiers, and its semantic
store are not, because Tau's answer to "which session said this" has always been *read the files and
find out*, and a vector index over them would be a second source of truth to keep in step.

Thirteen tests, and the sort was disabled to check them: with `scored.sort_by_key` removed, four fail —
the three new ones and the old said-before-printed test, which is now a consequence of the table rather
than a rule of its own. `recall`'s test fails the same way without it, so the ordering is checked at the
place a person sees it and not only at the code that computes it.

Try it: run `/recall shared phrase` where one old session says the phrase and two newer ones say the
same words apart from each other, and read which one is first.

### 103. A note written twice is one note

`memory.md` holds at most 200 notes, and when it fills the oldest is dropped — the eviction the tool
has always named out loud. What it did not notice was the duplicate. `remember` compared notes with
`==`, so:

```text
Remembered: Deploy with make release
Remembered: deploy with MAKE release.
```

Two slots for one instruction, and every later note one step closer to the end of the list. The same
mismatch ran the other way at `forget`: a person reading `- User prefers tabs` in the list types
`user prefers tabs`, gets *No remembered line matched*, and has to go and copy the capitalisation off
the file to delete a line they can already see.

Case and punctuation are now not part of the comparison. `key()` is the whole mechanism: letters and
digits, lower-cased, everything else left out. Two notes whose keys match are the same note, `remember`
says so and keeps the wording already saved, and `forget` finds the line by either spelling — after
its exact and start-with rules, which are unchanged and still checked first.

**Words survive the key, and that is the limit of the trick.** `cargo test` and `cargo nextest` are
different keys, so both notes are kept, which is right: they are two claims about one thing and only
one of them can be true. A similarity measure would have folded them, and a folded memory is worse
than a duplicate one — a duplicate costs a slot, a fold costs the fact. This is the same line
[`crate::suggest`] draws for a mistyped name: a bound you can read, chosen so that the near miss that
is *not* the same thing stays unmerged, and a test (`a_note_about_something_else_is_still_a_new_note`)
written to fail if anyone widens it.

**The new wording loses, and says so.** When a note arrives that matches an existing key, the file
keeps the wording it already had and the message names both: *Already remembered as "Deploy with make
release". "deploy with MAKE release." was not saved.* Choosing the saved one is a decision, not a
default — the file is where a person may have edited the wording, and keeping their copy is the
conservative half. The note still moves to the newest end, because being said again is what protects a
note from eviction, whichever spelling it arrived in.

The guide said "there are three limits" above a table of four. It says four now.

Four tests, and `key` was replaced with a stub to check them: with it disabled, all four fail — the
duplicate is stored, the second spelling is reported as new, `forget` misses, and the key's own
invariants go. `cargo test --workspace` green, fmt and clippy `-D warnings` clean.

Try it: `/remember Deploy with make release`, then `/remember deploy with MAKE release.`, then
`list_memories` — one line, and the second answer says which wording it kept.

### 104. The front pages noticed what had been merged

Three pull requests landed (#106, #107, #108) and two more after them (#109, #110), and each one
updated the page that described its own corner. That is how the reference stayed true and the front of
the project drifted:

- `tau completions` was in [the command-line reference](../docs/reference/cli.md#shell-completion) with
  a section of its own, and in neither the README's quickstart nor the list of commands that [the
  upstream notes](../docs/upstream.md) say this version has and the Python version does not. A feature
  that lives only in a reference is a feature nobody finds.
- The README still said `bash` "stops the whole process group", which #107 had just made the Unix half
  of the sentence. It says what it now does on both systems, and names the mechanism on each, because
  "process tree" and "process group" are not the same promise — a detached process escapes a tree walk
  and not a group kill, and the tools reference already says so.
- `--query` answers best match first as of #109. The README's bullet and the quickstart's "come back
  later" both described the command without its ordering, which is the part that decides what you
  actually see when ten sessions match.
- And one asymmetry #109 created that no page admitted: `docs/guides/tui.md` ties `/find` to
  `--query` by their matching rule, which is still true, but the ranking landed on one side of that
  sentence only. `/find` lists matches in the order they happened, and now the page says why that is
  right — a match in your own conversation is also a place in it, and jumping you to the *best*
  match rather than the next one would make the list useless for reading back through.

Nothing here is new behaviour, which is the point: the code said one thing and the prose another. Entry
93 was the same clean-up with a different list.

Checked by reading each changed sentence against the code it describes — `ProcessGroup::kill` for the
`bash` bullet, `session_search::score` for the ordering claims, `Cli::command()` for the completion
shells — and then by grepping for what the merges should have made stale: `newest first` survives in
`session_manager` (a listing, still true) and nowhere in a search path. `cargo test --workspace` green,
including the docs tests that link every page, check the README against the option list, and read the
markdown for what would not render as written.

Try it: `grep -n completions README.md docs/quickstart.md docs/reference/cli.md docs/upstream.md` —
the command appears on the front page, in the tutorial, in the reference and in the list of things this
version has that the Python one does not.

### 105. The cost of a tool, where you would look for it

An extension's price is paid on every request: a tool's name, description and argument schema go to
the model whether or not it is ever called, and a description written at length is a tax on every turn
after it. tau knew this total — `estimate_tool_tokens` has fed `estimate_context_usage` since the
beginning — and never showed it per tool or per extension. `/tools` listed tools and where they came
from; `tau extensions` listed extensions. Neither answered the question that actually gets asked after
the fifth install: *is this too much, and which one is heavy?*

So the number went where the names already were.

- `/tools` now leads with `Tools (22 · ~2.4k tok total)`, each row begins with its own `~412 tok`,
  and a tool's preview repeats the figure and names who added it — `built-in` or the extension.
- `tau extensions` prints, under the list of what is in the binary:

  ```text
  What they cost the model on every request:
    memory          3 tools, ~318 tok   forget, list_memories, remember
    search          2 tools, ~1.2k tok  find_files, search
    hello-tool      1 tool, ~31 tok     hello
    prompt text     ~690 tok            guidelines and sections, every request
  ```

  and `--json` carries the same as `toolCosts` and `promptTokensFromExtensions`, so a script can sort
  by it.

**Registered once, not twice.** The listing needs the extensions registered to know what they add, and
`collect_registrations` — a public function that had no caller — is what a session calls when it opens.
The first version called it separately for the tools and for the prompt text, which means it ran every
extension's `register()` twice to draw one screen. The numbers are derived from a single
`Registrations` now, because registration can set up state of its own and a listing has no business
pretending it is free.

**The prompt text has one figure, not twenty-three, and that is honest.** `Registrations::guidelines`
is a `Vec<String>` with no source attached, so attributing a guideline to the extension that added it
would mean either changing what a guideline is or guessing from its text. Sections do carry a source
and could be broken out; guidelines are the bulk of it and cannot, so the total is printed as one
number with the reason in the doc comment on `prompt_tokens` rather than split by a rule that would be
wrong half the time.

Two tests: `the_cost_of_an_extension_names_its_tools_and_their_weight` registers a stub extension with
one short and one deliberately long description and checks the tools are named separately — a listing
that only summed them would not help anyone decide what to turn off — and
`the_tools_browser_says_what_each_tool_costs` drives the browser and reads the heading. Both were
checked by taking the feature away: with the heading reverted to plain `Tools` the browser test waits
for a `(` that never comes, and with the cost lines removed `tau extensions` no longer has the row.

Try it: `/tools`, then `tau extensions` and compare the two totals — they are the same estimate.

### 106. An allowlist, which is not the same thing as an on-list

`[extensions] off` subtracts, and that was the only list there was. With twenty-three examples in the
tree and nothing compiled into the default binary, the shape people actually want after a few installs
is the other one: *these two, and not the other seven*. So `[extensions] only` exists, and
`--only-extension`, and the distinction between narrowing and loading is kept on purpose.

**It is expressed as exclusions, not as a new concept.** `extension_exclusions` already gathers what
each scope wants left out — the person's file, a trusted project's file, the flag — and returns a list
of `Excluded { name, source }`. The allowlist is applied there: the intersection across scopes is
computed, every available extension outside it is appended as an ordinary exclusion whose source reads
*"not in the `only` list of /home/you/.tau/config.toml"*, and `apply_extensions_off` does not know any
of this happened. That is worth more than it looks. Every surface that already reports a turned-off
extension — `tau extensions` and its `--json`, the session's notices — reports a narrowed one for
free, with the file to go and edit attached.

**Intersection, so a project can narrow and never widen.** If the person's settings keep `memory` and
`search` and a project's file keeps `search` and `tasks`, the run gets `search`. A union would let a
repository put back an extension its owner excluded, which is the asymmetry the untrusted-project rule
already refuses for `off`, skills and prompts. And where `off` and `only` disagree, `off` wins for the
same reason: a name excluded on purpose is not restored by a list that failed to mention it.

**`only = []` is not the same as no list.** An empty list is a decision — use none of them — and
serde's `Option<Vec<String>>` keeps the difference instead of flattening it into a default. Absent
narrows nothing. A test pins both, because a setting that cannot tell "I said none" from "I said
nothing" eventually tells the user the wrong one.

**`on` is still rejected, and that is the point of naming the new one `only`.** The existing test
insists `[extensions] on = [...]` comes back as *unknown setting*, because the shape reads as "load
this" and no settings file can compile a crate into the binary it is read by. Renaming it away would
have been the sloppy move: `only` is a filter over what exists, `on` would be a loader, and the
warning that tells someone who typed `on` what is wrong is worth keeping exactly as it is.

**The mistake is said out loud in both directions.** `only = ["memoryy"]` in a build without it leaves
no extensions running, which is what was asked for literally — and reports the name, the file, and
where to look. The alternative, "a list that matches nothing is ignored", would let a person go on
believing the run was narrowed to one extension while it kept all nine.

Nine tests: four at `extension_exclusions` (intersection, untrusted project ignored, empty list,
unmatched name reported), three at the session (`an_only_list_leaves_out_everything_it_does_not_name`
checks the tools and commands that reach the model, not just the name list), and two in `config.rs`
for reading and for the absent/empty difference. Checked against the failure they guard: with the
`off`-wins ordering reversed the intersection test's third name comes back, and with the unmatched
report dropped the session test goes quiet.

Try it: `tau --only-extension memory "…"` in a build with more than that installed, and then
`tau extensions` — the others are listed as left out, with "not in the only list of …" beside each,
naming the file to go and edit.

### 107. Which of the twenty-three to install

The guide lists twenty-three examples, and a person reading it to decide what to install cannot tell a
headless browser from a `hello` function — both are bullets, and installing either costs the model a
tool description on every request of every session afterwards. `/tools` and `tau extensions` now print
those numbers (#105) and `only` makes the set easy to hold (#106); what was missing was the sentence
that says what a sensible starting set looks like.

So the guide has one: four worth installing first (`search`, `background`, `subagents`, `memory`), each
with why it is worth its tokens; the rest grouped by what you would want back; and the three demos —
`hello-tool`, `prompt-section`, `sidebar-status` — named as *read, do not install*, because installing
`hello-tool` buys a function the model is charged for every turn and never calls.

**The trim that was asked for turned out not to be a deletion.** The obvious move was to fold those
three crates into one `shapes` example and lose two crates. What stopped it is that they are load-bearing
in the documentation itself, not just mentioned by it: `the_extension_guide_shows_the_hello_tool_example`
reads `extensions/hello-tool/src/lib.rs` and asserts the guide contains it line for line, the end-to-end
install test in `tau-cli/tests/install.rs` uses that crate as its fixture, a docs test asserts every
example path in the guide resolves, and `docs/upstream.md`'s parity claim — *"six of the twenty-three
examples here are the Python version's own six, rewritten"* — is about these three among them. Two of the
three add no tools at all: `prompt-section` is prompt text and `sidebar-status` is a widget. So deleting
them would break four tests, rewrite a parity claim, and cost the guide its smallest working example — to
remove one toy tool that the guide now tells you not to install. The visible cost and the allowlist were
the fix; the deletion was the appearance of one.

If you want the crates gone anyway, the honest path is: move the three under `extensions/examples/`, keep
their tests pointed at them, change `upstream.md` to say the Python six live there, and rewrite the guide
to show `shapes` whole instead. That is a day, not a commit, and it makes the parity claim harder to
read rather than easier.

One sentence in the README's extension bullet now points here, so the first page a person reads says the
list is a menu and not a shopping cart.

Checked: the docs tests that resolve every link and assert the README mentions each page (`cargo test -p
tau-coding --test docs`, `-p tau-cli --test docs`), and the anchor resolves to the new heading. No code
changed, so the workspace suite is expected to be untouched — run anyway, 80 suites green.

Try it: `grep -n "leave these three alone" docs/guides/extensions.md`, then `tau extensions` and compare
what it says your four cost.

### 108. A harness is a directory of components

The word had two meanings here and only one of them had a name. `tau_agent::AgentHarness` is the
loop runner; what a person edits when they want the agent to work differently — the prompt, the
standing rules, the notes, the skills, the helper scripts, the delegated agents, the middleware —
was seven features and no noun. It has one now: a **harness** is one directory with up to eight
kinds of component in it, and `--harness DIR` says *run with this set*.

The rule that kept it small is that mounting is not a second runtime. Every component maps onto
machinery that already existed: `system-prompt.md` becomes the session's custom prompt, the three
standing files become prompt sections, `skills/` becomes the last directory on the existing search
path, `scripts/` become a list in the prompt, `plugin/*.md` and `subagents/*.md` are read and
reported. `crates/tau-coding/src/harness/mount.rs` is 158 lines because almost all of the work was already
done elsewhere and needed a source, not an implementation.

What a component *costs* is the part worth naming, because it is the only figure available before a
run: the four root files are in context on every request, a skill costs a line until it is opened, a
subagent costs its answer, a script costs the run. `tau harness components` prints the always-on
total, and `tau harness diff A B` prints the change in it, which is the number a proposal has to
survive on. `Activation` has five states because those are the five different answers, and
`Cost` has one field per state.

**Six things the writing of it turned up.**

1. `tau harness A B` could never have compared two harnesses. The positionals are
   `[ACTION] [DIRECTORY] [OTHER]`, filled left to right, so `other` is unreachable unless `action`
   is one of the four words — and the code's own comment claimed "naming a second directory … names
   the action too". The comment described the intent and the parser disagreed. Now a first word that
   names a directory is read as the directory it names, which also buys `tau harness ./some-harness`.
2. `tau harness validate` said a random folder *is a harness*, because `Harness::open` accepts any
   directory and the empty component list passed every rule. The fix belongs in `Harness::validate`
   rather than in the command, so that a session mounting the same directory reports the same thing:
   zero components is an error, with the two readings told apart by `is_harness_like` — nothing here
   was meant to be a harness, versus the directories are there and the components are not. That
   helper had been written for exactly this complaint, was exported, was tested, and was called by
   nothing but its own test; it now decides both the error's wording and which directory an
   argument-less `tau harness` reads.
3. The flag's help said the default directory was `harness` in the current directory; the code used
   the current directory. The default now resolves `./harness` first, then the current directory if
   it is harness-shaped — the order matters, because a project with its own top-level `scripts/` is
   harness-shaped, and a directory actually called `harness` should beat a shape.
4. Handover ate a whole afternoon of tokens. `tau harness validate` on a dev build execs
   `~/.tau/bin/tau` when installed extensions were built for the same version — and the installed
   0.5.0 has never heard of `harness`, so the words became a prompt and a real model was asked to
   explain the harness, twice, before the second answer's tone gave it away. Version equality is not
   command equality. Tests already set `TAU_NO_HANDOVER`; the row in the environment table says why
   now, because the failure is silent and expensive rather than loud.
5. A plugin was named `keep-secrets.md`, so `tau harness components` showed a component that matched
   nothing anyone would type. Scripts keep their extension because they are invoked with it; a
   plugin's `.md` is not part of its name.
6. One missing script named in two always-on files produced two identical errors, because the four
   files are searched as one concatenated body. Notes are deduped by path and message.

Also: `Mount::describe` had no caller outside its test. `/resources` now starts with the mounted
harness and its cost, since that line decides the meaning of everything below it — and says nothing
when no harness is mounted, because `/resources` is not a list of absences.

**Not built:** the improvement pipeline. The module doc promised `task`, `run` and `improve`, so the
links were dead and `cargo doc` said so; the paragraph now says what exists and that the loop does
not. `copy_to`, `write_component` and `diff` are the preconditions and they are tested; a command
that runs a task under two harnesses and keeps the winner is not here, and pretending otherwise in a
doc comment is how the next person ends up writing a test for code that was never written.

Checked: `cargo test --workspace` (82 suites, 1156 tests), `cargo clippy --workspace --all-targets
--locked -- -D warnings`, and `cargo doc`, which now reports the same five warnings main does — the
three unresolved links are gone, and so is a fourth this branch had introduced by making `closest`
public while its doc comment linked the private `nearest`. `tau-cli/tests/harness.rs` is new: eight tests over listing, the default directory,
validate's two refusals, a dangling script, the diff's byte count, init and its guard, and the typo
suggestion.

Try it: `mkdir -p /tmp/demo && cd /tmp/demo && tau harness init && tau harness validate && tau
harness components`, then point a run at it: `tau --harness /tmp/demo/harness -p "what is mounted?"`
and look at the first line of `/resources`.

### 109. A task, a run, and a record of what happened

A harness you cannot run is a folder of prose, and the improvement Harness^2 describes is built on
running one: *Propose* edits, *Probe* them by executing the task again, *Compose* a successor from
what the two runs did differently. There is no grader in that loop, so the contrast between two runs
is the whole basis for saying an edit helped. That contrast is only evidence if the two runs were
otherwise alike — which is a claim about code, not an intention — so this phase built the part that
has to be honest first: a task, a workspace, a run, and a record.

**`harness/task.rs`** is a request and its material: `task.md` verbatim, `source/` beside it. A task
with an empty request is refused, because a pipeline that runs an agent against nothing will go on to
call the result evidence. Nothing in a task is substituted or templated: a task that changes between
two runs compares two different things.

**`harness/run.rs`** stages the material into a fresh workspace, opens an ordinary `CodingSession`
with the harness mounted, sends the request once, and writes two things: `session.jsonl` — the whole
trajectory, an append-only session file that `/resume` and `tau -r` read like any other — and
`execution.json`, the record. The session is not a special kind of session. `execute` takes the
`SessionOptions` the *caller* built, which is why `tau harness run` and a print-mode run of the same
task go out under the same provider, the same catalog and the same `TAU_FAKE_PROVIDER` script: the
factoring is in `apply_scripted_provider`, shared rather than copied.

Four decisions in the record are worth their lines:

- **Outcome is read off the transcript, not inferred from the answer.** `completed`, `out of turns`,
  `out of time`, `failed`, `cancelled`. A run cut off mid-work and a run that stopped when it was
  done say different things about a harness, and `!record.outcome.finished()` is why the command
  exits 1: a script that chains on `&&` should be chaining on "this harness saw the job through".
- **A deliverable is a content difference, not a size difference.** The first version keyed the
  inventory on byte counts, and `ledger.csv` going from `b,2` to `b,9` — same length — reported
  "produced nothing". Files are now fingerprinted with SHA-256. The same bug would have made the
  pipeline conclude that a candidate harness which fixed the file had changed nothing.
- **"Produced nothing" is said out loud**, because the costliest failure on this work is a run that
  writes no file and answers fluently anyway. `produced()` is one call and `format` prints `nothing`.
- **The conditions travel with the record** — model, provider, turn budget, time limit, tool
  restriction, whether skills and project instructions loaded, the extensions in the build — and
  `matched(a, b)` returns the list of what else differed. A boolean would say "not comparable" and
  leave you to find which of eight things drifted; the list is the actionable half.

`Outcome::Cancelled` came out of the timeout path: a run that was interrupted ends with an aborted
message, and calling that "failed" would blame the harness for the clock.

**`tau harness run TASK [HARNESS]`** is the surface, and the second directory defaults to `harness`
*inside the task* because a task that travels with its own harness is the common case. Positionals
are `[ACTION] [DIRECTORY] [OTHER]`, filled left to right, so a word that names a directory is read as
a directory — `tau harness A B` compares two — and that also means a typo like `componentz` is
answered with the word it resembled rather than a list, through `tau_coding::closest`, which is public
now because the command line needed the same answer the interface already gave.

Five unit tests over the task and thirteen over a run, all on a scripted model, plus six
end-to-end `tau-cli` tests that run the command as a process with `TAU_FAKE_PROVIDER` — including the
turn-limit and timeout paths, which is where a record that lies about how a run ended would otherwise
hide. One of them, `a_run_that_changes_the_material_is_recorded_as_changing_it`, is the SHA-256 case
above: it edits a file to another eight-byte string and asserts the run is credited with it.

Checked: `cargo test --workspace` (82 suites, 1180 tests), `cargo clippy --workspace --all-targets
--locked -- -D warnings`, `cargo fmt --all --check`, `cargo doc` at the same five `tau-coding`
warnings as main.

Try it: make a directory with `task.md` saying "Add the totals to totals.md, using ledger.csv" and
`source/ledger.csv` with two rows, then `tau harness run task` and read
`task/runs/<harness>/execution.json`. Run it again with `--label second` under an edited harness and
compare the two records — that pair is the thing the next phase has to read.

### 110. A contrastive step: propose, probe, compose

Phase 3 of the Harness^2 implementation, and the part the paper is actually about. A harness is a
hypothesis about what a task needs; this is the machinery that tries to improve one against the
evidence of a run, with no rubric and no answer key anywhere in sight.

**`harness/improve/`** holds the step. `contrastive_step(task, harness, run_dir, base, config)` runs
the task once under the current harness to get a reference; opens one session per axis — *invariant*
(how the agent plans, uses tools, decides it is finished) and *domain* (what a practitioner knows,
what shape the deliverable has to be) — each editing a copy of the base; probes every candidate that
changed a file on the same task from the same staged material; then hands a third session both
proposals, both sets of notes, every diff and all three records, and asks for a successor, which runs
the task once itself. A harness change that was never run against anything is a guess.

**The step never edits the harness it was given.** The base is copied into `context/base_harness/`
before anything is proposed, so the thing the successor is scored against outlives a misbehaving
session. `tau harness adopt STEP_DIR` is the only place this machinery writes to a harness it was not
handed, and it validates the successor first.

**`stage.rs`** is one editor session: a `CodingSession` with four tools (`read`, `write`, `edit`,
`bash`), its cwd inside the run, memory/skills/`@`-walk off, and its transcript in `stages/` whether
it finished, errored or ran out of turns. The improvement is done by Tau's own agent, so the harness
being improved is a directory of files in front of it and is *not* mounted on the sessions that
change it: the thing being changed never gets to steer the change.

**The bookkeeping is not trusted to the model.** Each editor must end with a `<notes>` block, one line
per change, `action -> location: content -> why`. The step's own diff of the working copy is checked
against that claim, and a session that says it changed something and changed no file is recorded as
having done exactly that. The composer is told that two editors agreeing is support, not independent
proof — they read the same trajectory and will agree on a bad idea — and is shown the edits the step
already rejected, so a candidate whose harness shrank and whose run then produced nothing is a
counterexample, never an example.

`tau harness improve TASK [HARNESS]` runs one step; `tau harness adopt` moves its successor over the
live harness, keeping what it replaced. 17 tests on a scripted model in `improve/tests.rs`, three
end-to-end in `crates/tau-cli/tests/harness.rs` — one of which drives fourteen turns across five
sessions, checks the whole step directory, then adopts what came out.

Checked: `cargo test --workspace`, `cargo clippy --workspace --all-targets --locked -- -D warnings`,
`cargo fmt --all --check`.

Try it: `tau harness improve task harness --out steps`, then read `steps/step-*/step.md`. It runs the
task four times and three editor sessions, so script the model first with `TAU_FAKE_PROVIDER`.

One note on the journal itself: this entry was first written as a standalone `dev-notes/111-*.md`,
which is not how this journal is kept. It lives here now, numbered for the order it merged.


### 111. Candidates side by side, and the step repeats

Phase 4 of the Harness^2 implementation: recursion. Several proposals per axis, run at the
same time, and steps back to back where each round starts from the successor of the round before.

Done: `tau harness improve --parallel K` samples K proposals per axis and probes every one
that changed a file; `--rounds N` runs N steps in sequence, carrying a successor forward only when the
round earned it. `tau harness adopt` now takes a series directory and adopts the best round in it.
20 tests in `improve/tests.rs` — five about the series — and 20 end-to-end CLI tests.

**What landed.**

- `improve/series.rs`: `improve_series`, `SeriesConfig`, `RoundRecord`, `SeriesRecord`, and
  `series.md` — the paper's Figure 4 as a table: round, outcome, files changed, always-on bytes before
  and after, whether it was carried, what the round's run delivered.
- Carrying is a rule, not a judgement call: the successor changed the harness, its own run finished,
  it produced what its base's run produced, and `validate` is silent. A round that ended `worse`
  leaves its successor on disk — unread by the next round, not deleted. A round that could not run
  (a leftover directory from an interrupted series) is recorded as `failed` and the series stops,
  rather than continuing from a state nothing has read.
- Proposals on one axis run together through `join_all`, each editing a copy of the base of its own;
  the axes stay in order, because a step whose axes interleave cannot say which proposal came from
  which reading of the reference run.
- `ImproveConfig.proposals_per_dimension`, and `editor_options`, so `--editor-model` changes only the
  proposing and composing sessions. Task runs keep the model they were handed: the paper's default
  shape is a stronger model improving the harness of a cheaper one, and until this flag the step could
  not express that.
- `FakeProvider::cycling` in tau-ai: a script that never runs out, because with sessions up at once
  the order requests arrive in is not knowable, and a script that says "the first session gets this
  turn" cannot be honoured.

**Dead ends.** The first version appended candidates to the record as their probes finished, so two
runs of the same script produced records in different orders. Nothing caught it until a test ran
sessions concurrently — the sequential scripts had hidden the ordering behind their own determinism.
Candidates now take slots in the order they were asked for and a finished probe is written back into
its slot. The other one was `run_stage(run_dir, …)`, which used one directory both as the evidence
root and as the session's working directory: harmless with three sessions, wrong with six.

**What surprised me.** Writing the parallel test changed what the record was for. Every assertion I
started out wanting — "the third candidate did X" — had to become "the candidate labelled
`invariant-3` did X". That is a better claim, and it exposed a worse record: order had been carrying
information the labels should have carried.

**Honest limits.** This recurses over **one task**. Every round is selected against the same request,
so a series converges on that task, and four rounds of it is a fast way to overfit. The paper's
§Limitations says exactly this about the verifier; nothing here detects it. What the series record
gives you is the shape of the failure — always-on bytes climbing while the deliverables stop changing
— and `adopt` stays a separate command so that a person, not the loop, decides. There is no held-out
task, no cross-task selection, no budget shared across rounds.

**Docs.** `docs/guides/harness-components.md` gains "Recursion: more proposals, then more steps";
`docs/reference/cli.md` names `--rounds`, `--parallel`, `--keep-going`; the earlier draft's claim that
parallel candidates and the recursion were "later phases" is gone, along with the composer brief's
claim that both proposals had already edited the same copy — they have not, since each got its own.

Checked: `cargo test --workspace` (1207 tests), `cargo clippy --workspace --all-targets --locked --
-D warnings`, `cargo fmt --all --check`.

Try it: `tau harness improve task harness --rounds 3 --parallel 2 --out steps`, then read
`steps/series-*/series.md`. The always-on column is the one to watch: a series that adds a kilobyte
and delivers the same file twice is a series that has stopped learning anything.

### 112. The other loop: a library of what the steps learned

Phase 5, and the half of Harness^2 that is not about the task. A step improves a harness; this
improves the thing that improves harnesses, so a task worked on later starts from what the earlier one
found out — including what it found did not work.

**`harness/library/`** is a directory: `entries/<slug>.md` with front matter, `INDEX.md` generated
from them, `retired/` for the ones that stopped holding. An entry is one of three kinds — `invariant`
(how agents go wrong whatever the domain), `domain` (what a practitioner knows that will not be
guessed), `trap` (an edit that looked right and was rejected). Traps are the reason this is a store of
its own rather than more skills: nothing else in the tree remembers a discarded mistake, so a step
four tasks later proposes it again with a straight face.

**The counters are the part worth trusting, and the model never writes them.** `applied` and
`delivered` move only through `Library::reinforce`, from a step record. An editor cites what it stood
on as `applied -> <slug>`; if the successor's own run finished and delivered, the cited entries count
one more hold. A draft whose front matter says `applied: 400` is filed at zero, which is worth saying
plainly because the draft is written by a model that has just been told how good its idea was. An
entry's prose is an author's claim; its counters are what happened. When they disagree, believe the
counters.

**`library/extract.rs`** is the outer loop's session: pointed at a finished step rather than at a
task, reading `step.json`, the notes, the diffs and the rejected candidates, and writing one file per
thing worth keeping. Its brief spends most of its length on what *not* to write — the task's private
facts, a summary of the step, a law generalised from one run — because those are the four shapes a
confident session reaches for first, and each one silently turns a library into noise.

**Retrieval is crude on purpose, and the crudeness is the design.** `when` is matched whole-word
against the task's content words: an entry whose lesson merely contains a word this task happens to
use is not about this task. What surprised me writing it was how wrong the obvious version was —
substring matching surfaced "reopen the file" for a task that mentions `totals.md`, and ranking by
reliance alone quietly turned the library into a fixed preamble nobody asked for. So matching ranks
above reliance, reliance breaks ties, and nothing is *excluded* for failing to match: a library that
says nothing to a step is a library that never gets consulted again.

**Wiring.** `ImproveConfig { library, library_entries, extract }`; the digest is written into the run
as `context/library.md` before anything proposes, so the step record contains what the step was told
going in, and `unknown_citations` records the names it invented. A bad citation is a finding, not a
failure: the step ran, and the invention is a fact about it. `tau harness improve --library DIR
--learn`, and `tau harness library [DIR] [SLUG]` to read one — exit 1 when a file in it will not
parse, because a library that quietly gets shorter is worse than one that complains.

Checked: `cargo test --workspace` (1228 tests), `cargo clippy --workspace --all-targets --locked -- -D
warnings`, `cargo fmt --all --check`.

Try it: run `tau harness improve task harness --library lib --learn` on one task, then the same on a
different task with the same `--library`, and read the second run's `context/library.md`. That file is
the whole idea — the second task's editors are standing on the first one's evidence.

### 113. The session says what it is standing on

Phase 6, and the last piece of the paper's machinery that was missing: `/harness`, answered inside a
session rather than from the shell.

Everything the improvement loop needs from a harness — its components, what each costs, when the cost
is paid, what is wrong with it — was already computed at open and then thrown away into a one-line
summary under `/resources`. That asymmetry is why this phase is small: `Harness` already had
`cost()`, `of_kind()`, `validate()` and `diff()`, and the session already held a `Mount`. What was
missing was the page.

```text
/harness                 the mounted harness
/harness path/to/harness one that is not mounted
/harness diff DIR        the mount against another directory
```

**An unmounted harness is read, not treated as an error.** `/harness nowhere` answers with the report
for a directory that has nothing in it, because the interesting case is "why is this harness doing
nothing", which is a question about a directory rather than about the session. `/harness` with nothing
mounted *is* an error, and says what to do instead. That split took an iteration to get right — the
first version returned `Err` for both, which turns a diagnostic command into a failure the interface
has to render as one.

**`shown` became public.** Every record the harness machinery writes stores its paths through that one
function so a record copied between platforms still names the same file. The session layer needed to
print the same spelling, and duplicating it there would have been the second version of a rule about
paths — exactly the thing the rest of this phase avoids by reusing `Harness` rather than re-deriving it
from the mount.

**The parity test is the design review nobody scheduled.** Adding a command trips
`the_slash_and_rpc_commands_are_the_python_versions_and_the_page_names_the_rest`, which requires every
name only this version has to be named in `docs/upstream.md`. That is the test doing its job: a new
command is a claim about the product, and the claim has to be written down somewhere a person reads.

Checked: `cargo test --workspace` (1231 tests), `cargo clippy --workspace --all-targets --locked -- -D
warnings`, `cargo fmt --all --check`.

Try it: `tau --harness path/to/harness`, then `/harness`. A skill that nothing will ever open is
reported twice — once when the session opens, once by the command — and that duplication is deliberate:
the first is the event, the second is the answer to "what is wrong with this harness".

## Where the five phases leave the paper

The implementation is: a harness is a directory (`harness/components.rs`), a task is a directory with a
record beside it (`harness/run.rs`), one improvement step proposes and probes and composes
(`harness/improve/`), steps repeat and sample (`harness/improve/series.rs`), and what they learned goes
where the next task can read it (`harness/library/`). Every part of the paper's algorithm is present and
tested against scripted models.

What is *not* here is the paper's evidence. Its numbers come from iterated steps over task families
with a verifier per task; nothing in this tree has run a step against a real model, so nothing here can
say whether the effect survives contact with one. `series.md` is the instrument for that question —
round, outcome, always-on bytes, what was delivered — and it has only ever been filled in by scripted
providers. Read it as a harness for measuring, not as a result.

### 114. Nine functions that were written before they were needed

A cleanup pass over the five harness phases, asking one question of every public item: who calls this?

**Nine had no caller.** `Harness::write_component` and `Harness::remove_component`, `Harness::tool_guidance`,
`StageOutcome::said_anything`, `improve::successor_components` and `improve::kept_base`,
`library::kind_of`, `Kind::dimension`, and `Entry::trap`. All nine were written while the design was
still being thought about — plausible API surface, documented, named as if load-bearing — and the code
that arrived later went a different way.

They are gone, and two doc sentences with them:

- `harness/mod.rs` still said *"the step that proposes one is not here yet"* four phases after the step
  landed. A module's own header is the last place a stale claim should sit, because it is what a new
  reader trusts.
- `Harness::write_component` was named in that same paragraph. The editors write files with the `write`
  tool into a copy of the harness; nothing in the tree has ever written one through `Harness`.

**Why they were all wrong in the same way.** `successor_components(diff)` was `diff.touched()`;
`kept_base(diff)` was `diff.is_empty()`. Both are one-line aliases of a method that already existed, and
neither was wrong — they just added a name for a thing that had one. `write_component` and
`remove_component` are the speculative-API shape of the same mistake: written for the caller that was
planned but never came, and kept because deleting working code feels like a risk. It is the reverse. An
uncalled function is a promise nobody checks: it is not exercised by any test, its error paths are
unverifiable, and the next reader has to work out from scratch whether it is used.

`Entry::trap` was the one with a real argument to keep — a constructor for the kind of entry the library
exists to hold. But traps arrive through the extraction session as markdown files, not through Rust
constructors, so the only caller of `Entry::trap` would have been its own test. `Kind::Trap` the variant
stays; it is parsed, rendered and asserted.

**`tool_guidance()` is the interesting one.** It is the fourth member of a family — `system_prompt()`,
`guardrails()`, `memory()`, `tool_guidance()` — and three of them are used while the fourth is not,
because `mount.rs` reads all three standing sections in one loop over `singleton(kind)`. Deleting it
leaves an asymmetric family, which is the kind of thing a reviewer reasonably asks about. The asymmetry
is the answer: nobody needs to read tool guidance on its own, and a symmetric API that describes a
symmetric need that does not exist is the thing worth being suspicious of.

Checked: `cargo test --workspace` (1231 tests — unchanged, because dead code has no tests to lose),
`cargo clippy --workspace --all-targets --locked -- -D warnings`, `cargo fmt --all --check`. `cargo doc
-p tau-coding` went from 5 warnings to 4: one of the five was `[`series`]` on a private module, added by
§110 and missed by the gate, which does not run `cargo doc`.

**No extension was removed.** The other half of this task asked what should not be in the tree, and the
answer turned out to be nothing: all 23 extensions under `extensions/` predate the harness work, each
landed by its own journal-numbered commit, and every one is named in `docs/guides/extensions.md` or
`docs/upstream.md`. `hello-tool`, `prompt-section` and `sidebar-status` are load-bearing fixtures —
`hello-tool`'s source is asserted line for line by `tau-coding/tests/docs.rs` and it is what
`tau-cli/tests/install.rs` installs — so removing them would break the tests that check the docs, which
is the opposite of a cleanup.

### 115. One search the core already had, and three demos that moved house

Two cleanups in one pass, asked for as one: drop what duplicates a feature, and stop presenting the
teaching examples as features.

**`recall` is gone.** Its whole crate was a `/recall` command over `tau_coding::search::search` — the
same ranking `tau sessions --query` already runs, from the same core function, with the same tie-breaks.
Eight tests, one file, and a claim in `docs/guides/sessions.md` that it was where you went when you
remembered the words rather than the id. That claim is now false in a useful way: the answer is the CLI
you already have. Removing it took edits in eight places (README, `quickstart.md`, `sessions.md`,
`extensions.md`, `upstream.md`, two `subagents` doc comments, and a comment in `subcommands.rs` that
explained session-id truncation by pointing at recall's picker), which is the actual cost of a small
extension and is why deletions here are not one-liners.

**The three demos moved to `extensions/examples/`** rather than being deleted: `hello-tool`,
`prompt-section`, `sidebar-status`. §107 already asked whether to delete them and concluded the deletion
was the appearance of a fix rather than the fix — they are the extension guide's smallest worked example,
one docs test quotes `hello-tool` line for line, the install end-to-end test uses that crate as its
fixture, and `docs/upstream.md` counts them among "six of the examples here are the Python version's own
six, rewritten". Moving them costs none of that and says out loud what §107 had to say in prose: three of
the examples are toys. Two of them add no tools at all.

**The workspace glob had to die.** `members = [..., "extensions/*"]` matched the new `extensions/examples`
directory as if it were a package, which cargo rejects. The members list is explicit now — nineteen
feature crates, three demos — which is also more honest: a glob silently accepted anything dropped into
`extensions/`, including a directory that was not a crate at all. The three moved crates needed
`path = "../../../crates/tau-coding"`, one level deeper than before.

**Two docs tests grew a second number.** `the_three_counts_of_the_examples_all_match_the_directory` read
`extensions/` one level deep and printed that count in three pages; `every_example_extension_exports_the_entry_point_install_needs`
walked the same way, so the move would have quietly dropped the demos from the check that once caught a
real bug (`git-context` shipping with no `pub fn extension()`). Both walk the tree through one
`example_crates()` helper now, and the count test distinguishes the two numbers the pages distinguish:
nineteen extensions you might install, twenty-two examples to read. A count test that cannot tell those
apart is how a directory of demos starts being advertised as a feature list.

Checked: `cargo test --workspace` (1223 tests — 1231 minus recall's eight, exactly), `cargo clippy
--workspace --all-targets --locked -- -D warnings`, `cargo fmt --all --check`, and
`cargo test -p tau-ext-hello-tool -p tau-ext-prompt-section -p tau-ext-sidebar-status` all green after
the move.

Try it: `ls extensions/examples/`. If you want those crates gone entirely rather than filed away, say
so — it is doable, but it means re-pointing the guide's whole-file example at another crate, choosing a
new install-test fixture, and rewriting the parity claim about the Python version's six.

### 116. Three demos, one worked example

§115 moved `hello-tool`, `prompt-section` and `sidebar-status` under `extensions/examples/`. This folds
them into one crate, `extensions/examples/shapes`, which registers a tool, adds prompt text and publishes
a status line — the three shapes, one file, one installable thing that nobody should install.

**Why fold rather than delete.** §107 and §115 both stopped short of deleting them, and both were right
about the reason: they are load-bearing in the documentation, not just mentioned by it.
`the_guides_quote_code_that_compiles_and_runs` reads the crate and asserts the guide contains it line for
line; `every_example_extension_exports_the_entry_point_install_needs` walks every example and checks it
can be installed (the test that caught `git-context` shipping without `pub fn extension()`); the install
end-to-end test needs a real crate to install; and `docs/upstream.md` counts them among the Python
version's own six examples. Deleting them would break three of those and rewrite a parity claim, to
remove one toy tool.

Folding keeps all of it. The three shapes are still compiled and still run — the crate's own three tests
are the old three crates' three tests, one per shape — and the guide quotes one file instead of three.
Nineteen extensions you might install, one example you read, twenty crates where the pages used to count
twenty-two.

**What the fold made visible.** Two real problems surfaced, both of which the three-crate arrangement
had been hiding:

- **A prompt string must not contain a fenced code block.** `PROCEDURE` carried a ` ```bash ` block, and
  the guide quotes the crate inside a Rust fence — so the guide had to open a four-backtick fence, which
  broke `the_documents_are_markdown_that_renders_as_written`: its checker toggles on any line starting
  with ``` and so inverts at the nested fence, making `#[cfg(test)]` look like a heading four hundred
  lines later. The real fix is the one-line version now in the crate: text that goes into a system prompt
  has no business carrying a code fence, and the nested fence was only ever going to bite a reader of the
  guide.
- **The quoted block had to be generated, not hand-copied.** The line-for-line test passes only if the
  guide carries the crate verbatim, so the guide's example section is now written by splicing the file's
  own text — the same reason the reference tables are generated from the code rather than typed near it.

**The parity claim got arithmetic.** It used to say "six of the twenty-two examples here are the Python
version's own six, rewritten" and then list thirteen others, which never added up — `memory`,
`subagents`, `browser` and `recall` were unaccounted for. Now: the Python six live in four crates
(`shapes` carries three single-shape demos; `ask-user-question`, `structured-output` and
`permission-gate` carry the other three), and the remaining sixteen are named. 4 + 16 = 20 = the number
of crates, checked by the count test.

Checked: `cargo test --workspace` (1223 tests, 76 suites — the suite count drops by four because three
demo crates' lib and doc targets became one crate's two; the test count is unchanged, because three
tests became three tests), `cargo clippy --workspace --all-targets --locked -- -D warnings`,
`cargo fmt --all --check`, `cargo test -p tau-coding --test docs` (16), and
`cargo test -p tau-ext-shapes` (3, one per shape).

Try it: `tau install extensions/examples/shapes`, then ask for a greeting and watch `hello` sitting in
the prompt of every session you never use. That is the cost the guide is teaching, and now it costs one
crate to demonstrate rather than three.

### 117. An answer that arrives as a tool result

`structured_output` had a bug worth writing down, because every layer of the system was individually
reasonable and the result was that the answer vanished.

**What a person saw:** print mode wrote nothing — not to stdout, not to stderr — and exited **0**. The
terminal interface showed the answer folded into a six-line tool row with "Ctrl+O shows all". JSON mode
was fine. The paper's own loop, `tau harness improve`, was unaffected; this was about how a run ends.

**The cause was a contract nobody finished.** `AgentToolResult::terminating()` means *"this result is
the answer, stop the run"*. `agent_loop.rs:362` honours it. Nothing downstream ever looked at the flag.
Print mode's answer was `last_text`, set only from assistant messages (`render.rs:125`) — and a
terminating tool call produces no closing assistant message, so `finish()` had nothing to write and said
nothing successfully. The TUI had the same shape: `Item::Tool` folds at `COLLAPSED_OUTPUT_LINES = 6` on
the theory that a tool's output is a step towards an answer and rarely worth reading. For a submitted
answer the theory is simply wrong, and it is the *only* thing the person asked for.

**Three fixes.**

- **A — recognise the submission.** `track()` captures the text of a terminating, non-error result;
  `finish()` writes it when there is no assistant text. It had to go in `track()` and not `transcript()`:
  text mode never calls the latter, which is exactly why the first version of this fix passed its own
  unit test and not the real binary.
- **B — draw it as the answer.** A submitted result keeps its `✓ structured_output` call line, then
  renders at full width as markdown instead of as a folded tool row. The call line stays because it is
  true that a tool produced this and not the model typing it.
- **C — let a renderer see the payload.** `ToolResultView` gained `details` (the structured data,
  `Value::Null` for most tools) and `submitted`. `details` existed on the result and in `--mode json` and
  in the session file, and no frontend could reach it: the transcript's `ResultFn` was
  `Fn(&str, &str, bool, bool)` — name, text, is_error, expanded. So `with_details` was documented as
  "for frontends" and no frontend was ever given it.

**Two mistakes the fix surfaced, both mine, both caught by checking behaviour instead of tests.**

First, `transcript()` had an early return so the answer would not print twice. There is no twice to
avoid — text mode doesn't run `transcript()` — and the early return deleted the only copy of the answer
in `--mode transcript`. The comment I wrote to justify it was confident and wrong; the test asserted the
wrong thing and passed.

Second, adding two fields to `ToolResultView` broke three extension call sites that construct it as a
literal. That is the real cost of C and it is the right shape for the fix anyway: a struct an extension
author constructs is a promise, and adding to it is a breaking change that should be made once, in the
open, with the guide's contract section rewritten in the same commit.

**Why `text` still carries the flattened rendering.** `details` is the shape; `text` is what the model
reads. The renderer now gets both, so a `ToolRenderer` can draw a headline and a bullet list from the
data while the conversation keeps the text it was already given. That split is the whole reason
`details` exists, and until now nothing could use it.

Checked: `cargo test --workspace` (1226 tests), `cargo clippy --workspace --all-targets --locked -- -D
warnings`, `cargo fmt --all --check`, and on a real binary built from this tree with the extension
installed: `tau -p` prints the answer on stdout, `-o FILE` writes it to the file, `--mode transcript`
shows it under the call, `--mode json` is unchanged, and an ordinary assistant answer still prints
exactly as before.

Try it: `TAU_FAKE_PROVIDER='[{"toolCalls":[{"name":"structured_output","arguments":{…}}]}]' tau -p "go"`.
Before this it was silent with exit 0.

### 118. A rebuild names the extension it cannot find

A follow-up to §115, which is the kind of thing a cleanup only reveals afterwards.

`recall` was deleted and three demos moved, which is fine for the repository. It is not fine for a
`~/.tau/extensions/installed.json` on a machine that had them: the registry still names
`extensions/recall`, and the directory is gone. `build()` reads every entry through `inspect()` with a
`?`, so a rebuild died with `No such file or directory (os error 2)` from deep in `cargo metadata` — no
name, no cause, no way out. And because that error happens before anything is built, *every* later
rebuild fails the same way, including the one that would have carried the fix. A single `?` turned a
deleted example into a permanently broken install.

The check now runs before anything reads a manifest, and says which extension, which path, and the one
command that clears it:

```text
tau: tau-ext-recall was installed from …/extensions/recall, which no longer exists.
     Run `tau uninstall tau-ext-recall` to drop it, or install the replacement and it will take its place.
```

**Skipping it was the tempting answer, and wrong.** Continuing with the stale entry quietly would rebuild
a `tau` missing whatever it was, and an installed extension is something the person *asked* the agent to
have — `keep-secrets` disappearing because some other crate’s directory moved is a worse surprise than a
rebuild that fails loudly. So it refuses, legibly, and leaves the registry untouched for them to read
rather than tidying it behind their back.

**What the test caught that I had wrong.** The first fixture put the stale ghost second in a registry whose
first entry pointed at `/x/search`, a fake path every test in the file already uses. The check dutifully
named `search`, and the assertion failed. That failure was worth more than the passing test would have
been: an error that names the *wrong* extension is worse than one that names none, because the reader
uninstalls the wrong thing. The fixture now makes the first entry a directory that exists, so the test
proves the scan reaches the right one.

**How far this actually reaches.** A session never rebuilds, so nobody's new session was at risk:
`hand_over_to_installed_build` compares the registry's `builtFor` against the running version, prints a
warning, and continues without extensions. `tau install <dir>` already failed clearly on a missing source
path. Only `tau install` with no argument — rebuild-all — and `tau uninstall`, both of which you asked
for, could reach the opaque error.

Checked: `cargo test -p tau-cli --lib install` (15 passed), `cargo fmt --all --check`, and end-to-end on a
real binary against a hand-written registry holding one deleted path: rebuild-all prints the message
above, and the `tau uninstall tau-ext-recall` it suggests clears the block and rebuilds.

Try it: `tau install` on a machine that ever had an example that has since left the tree. Before this it
was `os error 2` and a shrug.

### 119. A shell's own words are not the tool's output

`a_timeout_kills_the_whole_process_group` failed on a loaded macOS runner and passed everywhere else:

```text
left:  "start\n/bin/bash: line 1:  4172 Killed: 9               sleep 6\n
        /bin/bash: line 1:  4171 Killed: 9               sleep 30\n\nCommand timed out after 1.5 seconds"
right: "start\n\nCommand timed out after 1.5 seconds"
```

The test asserted the whole message with `assert_eq!`. It had been adjusted once already for a loaded
runner — the comment records the old 1.5 s margin being eaten — but the margin was never the problem.
The tool kills the process *group*, which kills the background `sleep` as well as the shell, and if
bash is scheduled before it dies it reaps the children it noticed die and prints a job notification for
each. Those bytes go to stderr, the tool merges stderr and stdout into one text — correctly, that is what
a person wants to see — and the notification lands in the middle of the message. Whether bash gets that
much scheduling is a race, so the assertion was pinning a coin toss. Linux passes because bash 5 reports
killed background jobs differently, and an idle machine passes because the shell dies before it notices.

**The fix is to assert the frame, not the sentence in the middle.** The tool promises the output it
captured and then the sentence saying why it stopped. What the shell says between those is the shell's
business: `starts_with("start")`, `ends_with("Command timed out after 1.5 seconds")`, `timedOut` true,
and the real promise — the background child never wrote its file — still checked by waiting out its
six seconds.

**Then a test that does not wait for the race.** The same message can be provoked instead of awaited, and
the first provocation was itself wrong in a way worth recording. It used job control — `(sleep 6) &
sleep 1; kill -9 %1; …` — because bash prints the notification for a job it reaps while still alive. On
macOS's bash 3.2 that prints `Killed: 9` every time. On Linux's bash 5 it prints **nothing**, and the new
test failed on ubuntu while macOS went green: a test built on the shell-version difference flakes in the
opposite direction to the one it was written to catch. (It also needed a foreground command after the
kill, since bash defers asynchronous notifications until it next reaps — `sleep 30` straight after the
`kill` and the line never appears, so the test passes for the wrong reason entirely.)

The line is written to stderr by the command itself now. That needs no shell cooperation, is the same on
every platform, and still exercises the only part that is tau's: the tool merges the two streams into one
text, so a line the tool did not write passes through it. Verified both ways — against the old exact
assertion it fails locally with CI's message reproduced character for character; against the new one it
passes in 1.5 seconds on a quiet machine.

**What this generalises to.** Any assertion that pins a whole tool result pins the operating system's
chatter as well as the tool's words: job-control lines, `cmd.exe` notices, locale, terminal width. The
frame is stable and the middle is not, so the frame is what gets asserted — while the part that must not
change, that the child did not survive, is checked by its effect and not by its wording.

Checked: `cargo test --workspace` (1228 tests), `cargo clippy --workspace --all-targets --locked -- -D
warnings`, `cargo fmt --all --check`, the new test observed failing against the assertion it replaces, and
CI: macOS went from failing to passing, which is what identified the race; ubuntu then failed the *new*
test, which is what found the second bug.

Try it: `cargo test -p tau-coding --lib a_line_about_a_killed` — 1.5 seconds, deterministic, for what used
to need a loaded runner.

### 120. The library kept the harness, not just the note about it

Re-reading Harness^2 against the implementation, one sentence in Appendix D.2 said the thing plainly and
we had built around it: *"an entry is the full adopted tree of a task plus an EXPERIENCE.md … executable
components are retained rather than summarised as prose."* Our library had the prose and not the tree. The
paper's ablation makes this its single largest component — removing the library costs 3.1 and 1.8 points,
more than removing scoped editors or composition — and Appendix E.2 measures reuse *of files*: up to 78%
of adopted component files in one area were copied or adapted from an earlier entry. You cannot get that
number, or that behaviour, out of a paragraph saying a checklist once helped.

So `entries/<slug>/` is a directory now: `EXPERIENCE.md` plus `harness/`, the successor as it stands. The
step files it, not the session — a harness the loop chose is a fact about the run, and keeping it must not
depend on a model bothering to describe it. And the next step is handed the files: consulted entries' trees
are copied into the run at `context/library/<slug>/harness/`, the digest names that path, and the brief
says *copy the component* rather than rewrite its idea from memory. Staged trees are recorded in the step
record (`staged_library`) because "what the step was told going in" includes the files it was handed.

**A `?` that had been hiding a silent failure.** `reinforce` wrote its counter bump to
`entries/<slug>.md` while the new `list()` read `entries/<slug>/EXPERIENCE.md` and preferred it. The
function returned `"reopen-the-file: 4 applied, 4 delivered"` — a *success string* computed from the number
it meant to write — while the entry on disk still said 3. Every caller would have believed it. That is the
shape of the bug a dual-format reader invites, and the fix is not a second `if` but one writer: every entry
write goes through `write_entry`, which writes the directory form and removes the legacy file, so a slug has
one home and one set of counters. `a_library_written_before_entries_shipped_trees_is_still_read` pins both
halves — old libraries are read (a store that drops them on upgrade forgets what was learned) and migrated
on first write, so the two counters can never diverge again.

**The order of the tail mattered more than the code in it.** The adoption was written first, before the
extraction session ran, so `00-adopted.md` — the reflector's annotation of this task's tree — did not exist
yet and every adoption was filed unlabelled. Nothing failed; the entry just had a sentence of our own
making where the experience should have been. Now: reflect, adopt with what it wrote, then file the prose
lessons, and `ingest` skips the annotation draft rather than filing it a second time under a second slug.

**`when` is the cue, so the cue should be the generalisable line.** The first version filed the *task's
request* as the adoption's `when`, which retrieves by accident: it fires on that task's wording and little
else. Prompt 6 is explicit that the cue is "the SHAPE OF SITUATION … Not this task's facts — the pattern".
`adopt` now takes the `cue:` from the experience when the reflector wrote one and falls back to the request
only otherwise. Small, and the difference between a library that helps the next task and one that only
remembers the last.

**Retirement moves the unit.** An entry is a directory, so `retire` returns the directory and takes the tree
with it — a lesson that stopped holding is exactly what a later reader wants to see whole, to work out
whether it was the harness or the task. Losing the tree is reported and does not fail the retirement; the
entry is already filed, and half a move beats a rolled-back one.

Nine tests: six in `library/tests.rs` (tree kept and indexed, trees staged where the digest points,
re-adoption replaces the tree and keeps the counters, an empty tree refused, the legacy shape read and
migrated, `retired/` holding the unit) and three in `improve/tests.rs` / `tau-cli/tests/harness.rs` for the
step filing its successor and a second step receiving it as files, end to end through the real binary. The
step-level test was checked against the feature: with `adopt` and `stage_trees` disconnected it fails at the
adoption assertion, and it also catches the brief wording, since a session told a tree exists but not that
it may copy one will not.

Also: `--no-adopt`, because a rehearsal series or a private task should not leave its tree behind; the
index marks the entries that ship files; `tau harness library DIR SLUG` lists what an adoption contains; and
the guide and CLI reference say both.

Checked: `cargo test --workspace` (1234 tests), `cargo clippy --workspace --all-targets --locked -- -D
warnings`, `cargo fmt --all --check`.

Try it: `tau harness improve task harness --library lib` twice — once, then `ls lib/entries/*/harness`, then
again with a different task and read `steps/step-*/context/library.md`. The second run's digest names files
it was given. Before this, it named none.

### 121. Choosing an answer without knowing which harness made it

The second gap from the re-read, and the largest missing *stage*: §2.2.2's "Final Selection" and Appendix H's
Prompt 5, *"Terminal aggregator: blind selection over n executed states"*. We had propose, probe, compose,
recurse and a library. We had no selector at all — `adopt` took whatever the carry-forward rule last
carried, which is a rule about facts (did it finish, did it deliver, does it validate) and is blind to shape.
The rule cannot see a totals table with two extra columns and a header the request never asked for. A model
reading the two artifacts can.

`improve/select.rs` and `--select`. The pool is the executed states that exist: the reference run under the
harness the series started with, and one successor per carried round. Each is rendered to
`select/context/candidates/<id>.md`, chosen by a session whose whole authority is the `read` tool, and its
answer maps an id back to the harness behind it — which becomes `best_harness`, so `adopt` follows the
choice without knowing a selection happened.

**The anonymity is the mechanism, not a courtesy.** A judge who can tell which answer came from the
unmodified harness will find reasons to prefer the newer one, and the whole comparison is about whether the
adaptation paid for itself. So ids are a hash of the seed and the origin, the mapping is recorded only after
the choice, and the prompt says out loud that picking the unmodified one is a valid and expected outcome.

**The seed had to be the caller's, and the test is what said so.** A scripted provider cannot name an id it
has not seen, so a test for this stage was impossible until `seed` was passed in — which turned out to be
the property the stage needed anyway: a selection that cannot be replayed cannot be argued with afterwards.
`select_seed` fixes it; `None` still means "this series' start time", stable for a finished run.

**`find_choice` read the wrong end of the answer.** It scanned lines in reverse and returned the first
`choice:` it met, so a session that wrote `choice: A`, then "on reflection, choice: B", got **A** — the
answer it had rejected. The format says the choice comes last precisely because sessions revise; the parser
was discarding the revision. Now it scans forward and keeps the last, and the test pins the reversal with a
deliberate change of mind. The same test also pins the forgiving half: fenced, bare on a line, or mid-
sentence, because a session that ignored the template should still be understood when what it meant is
unambiguous.

**Refusing beats defaulting.** An id that was never shown means the selector described an artifact none of
the runs produced. The first version would have had somewhere to fall through to candidate one; the test
made that explicit, so a bogus id yields `fallback: Some("it named answer-9999 and that was not one of the
candidates shown")` and the series keeps the rule's answer. `series.md` says the selection did not resolve.
A wrong-but-plausible pick is the failure a person cannot see, which is the category worth being loud about.

**One tool, enforced in the registry.** `run_stage` grew `run_stage_with_tools`; the selector gets `["read"]`.
Given `write` it would fix the artifact it was comparing and the series would credit that to a harness that
never made it — an untracked third round nobody budgeted for. The test asks for `write`, and the transcript
says `Tool write not found. Available tools: read`. Worth noting *how* that test got written: the first
assertion guessed at the wording and failed, so it was rewritten against the actual transcript rather than
the guess. A restriction stated in a prompt is a wish; in the tool registry it is a fact.

**Two things the audit caught in passing.** `worth_selecting` is a pure function rather than an error inside
the async call, because the caller must know *before* it makes a directory and spends a session — the paper
bypasses selection below two candidates and one session agreeing with itself is a cost with no evidence
behind it. And the guide's "What is not here yet" still said *"there is no `/harness` command inside a
session"* three phases after #113 shipped one: the section nobody re-reads, in the document everyone reads.
Gone.

Tests: eight in `select.rs` (ids leak nothing and are reproducible, the shuffle is a permutation, the choice
parses in four shapes and refuses in three, nothing-produced says so in those words, truncation blames the
renderer, one candidate is not a comparison) and three in `improve/tests.rs` for the id-to-state mapping,
the refused write, and a series recording a selection or its fallback.

Checked: `cargo test --workspace` (1245 tests), `cargo clippy --workspace --all-targets --locked -- -D
warnings`, `cargo fmt --all --check`, docs tests including the option-count test that forced `--select` into
`docs/reference/cli.md`.

Try it: `tau harness improve task harness --rounds 3 --select`, then read
`steps/series-*/select/context/candidates/`. Two or three files named `answer-xxxxx` and no hint which was
the base — that is the point of the exercise.

### 122. k compositions, each defending its own answer

The third gap from the re-read, and the one hiding in plain sight: `--parallel K` widened *proposals* and
nothing else. The paper's parallel recursion (Eq. 2) widens three things at once — *"the pipeline collects k
reference executions of the current harness, then independently proposes and probes k invariant and k
domain-specific candidates"*, and then *"each of k independent composition sessions receives the full pool"*
and emits `H'_j`, each executed. We collected one reference and composed once. So `k` was the width of the
propose stage only, which is the half that was already easy.

Now `contrastive_step` runs at width `k` in all three places: k base rollouts in `context/reference-j`, 2k
candidates as before, and k composer sessions in parallel, each handed the whole pool and each writing
`context/composers/compose-j/harness`, each executed into `compose-j/run`. One of them is the step's
successor; the others are kept on the record as `composed`, each with its own decisions, diff, problems and
execution.

**Why not just one composer over more candidates.** Because the aggregators are deliberately not shown each
other — *"Do not aim for the consensus answer — commit to the harness you can defend."* A single composer
collapses that back into one guess with extra steps spent, which is exactly what the budget bought nothing
for. And with k successors in the record, `--select` has something to compare: a series' blind pool is built
from `composed`, not from the one the rule picked, so the comparison can overrule the rule rather than
being handed its conclusion.

**One successor, because everything downstream reads one.** The series, `adopt`, the library and
`step.json` all expect `successor` and `context/harness`. So the chosen composition is *copied into*
`context/harness` rather than the record pointing sideways, and the choice is a rule with the reason written
down: it validates, its run finished and delivered, and among those it is cheapest to keep in context.
`chosen_because` says which, including the honest version — "no composition both finished and delivered" —
when nothing was usable. A reader comparing two steps needs to know whether the pick was made on evidence or
because nothing else ran.

**Two things the tests caught.**

- **The width-1 layout moved, and the test for it caught it.** The first version probed every successor under
  `context/composers/`, so `successor/` at the step root disappeared — which the series, `adopt` and the
  library read by name. Widening must not move the path that already meant something, so the probe location
  is a parameter: width 1 runs at `successor/` exactly as before, and the new
  `a_narrow_step_is_unchanged_by_the_widening` test exists to keep it there. It is the boringest test in the
  file and the one protecting the most callers.
- **A test that deletes its own fixture.** `let Step { record, run, .. } = step(...).await;` looks like an
  ordinary destructure and silently drops `_root`, which is the `TempDir` holding every path in the struct —
  so the tree was gone before the first assertion ran, and the failure read "no such file" about a file the
  step had definitely written. Bound as one value (`let stepped = …`) the fixture lives as long as the test.
  Worth naming because the symptom pointed at the code under test, not at the test.

**The async tax, paid twice.** Futures built in a closure cannot borrow a temporary the closure made
(`&format!(…)` inside `map`), and `async move` will happily try to *move* the step's own `RunDir` into the
first composition of several. Both fixed the same way: own the labels and paths up front, take the shared
context as references outside the future, then `async move` copies of the references. The directories are
created before any session starts, so "could not create" fails before four sessions have spent their turns.

Checked: `cargo test --workspace` (1247 tests), `cargo clippy --workspace --all-targets --locked -- -D
warnings`, `cargo fmt --all --check`. The wide test asserts the pool each composer saw by reading its
transcript — both `context/reference-1` and `context/reference-2` named, all four candidates named, and the
"read them as a set" instruction present — because "each receives the full pool" is otherwise a claim about a
string we build and never check reaches anyone.

Try it: `tau harness improve task harness --parallel 3 --out steps`, then `ls steps/step-*/context/composers`
and read `step.md`: three compositions, one marked `← chosen`, and the reason under it.

### 123. A tree that will not mount is repaired once, then refused

D.2's guard was the next thing we had read past: *"A session that returns an invalid tree (a skill with no
trigger sentence, a script that does not compile, a helper a skill invokes but does not ship) is retried once
with the validator's message; if it fails again the stage inherits the tree it started from, and the fallback
is recorded."* We ran the validator on every proposal and composition — #120's follow-up work made that
happen inside the step rather than trusting a sandboxed session to find `tau` on its `PATH` — and then did
nothing with the answer but write it into the record.

Now `tree_after_repair` sits between a stage finishing and its tree being used: validate, and on an error run
one more session handed the validator's own message; if that fails too, copy the starting tree back and say
so. Both the proposal loop and every composition go through it.

**The old behaviour was worse than it looked.** A successor that did not validate was *kept and reported*.
But the next round's base is the previous round's successor, so one unmountable tree became the floor every
later round built on, and the report was a line in a file nobody reads until after the series has spent its
budget. Reverting to the base makes the round `unchanged`, which is both truer — the harness really did not
change — and self-limiting.

**What a probe of a broken tree actually measures.** Nothing. It measures the failure to mount. Candidates
used to be probed with their problems attached, on the reasoning that "here is what it did" beats "it would
not have worked"; that is right for a harness that *mounts with a warning* and wrong for one that cannot
mount at all. A reverted proposal is now recorded as declined, never run, with the reason in its notes — the
expensive half of the step is not spent on a tree that cannot hold it.

**Three tests moved, and one of them moved because it was asserting the bug.**
`a_successor_that_does_not_validate_is_kept_and_said` said the broken tree is kept. It was written as a
guard against a *quieter* earlier bug — a step that silently reverted, so the record claimed a change the
harness never had — and the fix then was "keep it and say so". The paper's rule keeps the "and say so" and
drops the "keep it", so the test is now
`a_successor_that_still_does_not_validate_falls_back_to_the_base_and_says_so`, asserting the revert, the note,
the repair transcript containing the validator's words, and `Unchanged`. Two tests that read as near-duplicates
("kept and said" / "not carried") are one rule seen twice, and the rule changing showed up as both failing.

**The message is passed verbatim, and that is the point.** A repair brief that paraphrases turns a precise
diagnosis into a guess: `nothing will ever open it` names the skill and the reason, and the retry test asserts
that exact string is in the session's transcript, along with an instruction to delete the component if it
cannot be fixed — a harness without a broken component is smaller, and one with a broken component does not
mount at all.

Also new: the repair's own notes are written to `stages/repair-<label>.notes.md`. Two sessions produced that
tree and a reader comparing them needs both accounts, which is the same reason every other stage keeps its
transcript.

Checked: `cargo test --workspace` (1248 tests), `cargo clippy --workspace --all-targets --locked -- -D
warnings`, `cargo fmt --all --check`. The repaired-candidate test also asserts *one* retry happened and no
second, by checking no `repair-<label>` transcript beyond the first exists.

Try it: script a session that writes `plugin/broken.md` with no `extension:` line, run `tau harness improve`,
then read `stages/repair-invariant-1.jsonl` — it is holding the validator's sentence, and the harness that
comes out either names an extension or has no plugin at all.

### 124. No session is handed a directory containing its own answer

One sentence in D.2, and nothing in the tree implemented it: *"A guard refuses to hand over any working
directory that contains a grader verdict, rubric, or score."* So `harness/guard.rs` is that guard, applied
where a task is opened and where a harness is staged.

Two reasons it matters, and the second is the one that survives contact with a benchmark. The loop's only
evidence is the contrast between runs; an answer key does not sharpen that contrast, it replaces it, and the
harness that comes out is a transcription. And a held-out grading artefact reachable by a task-local process
on the way to writing a harness makes the final number mean something other than what it says.

**Matching is by name, and the list is short on purpose.** A guard that fires on `scores.csv` in a finance
task, or `solution.md` in a task whose deliverable *is* a solution, teaches the operator one lesson: set the
escape hatch. After that it guards nothing, which is worse than never having written it. So the markers are
the names that do not occur in somebody's input data — `answer_key`, `answer-key`, `gold_answer`,
`reference_solution`, `expected_output`, `rubric`, `grader`, `verdict` — and there is a test named
`the_ordinary_words_of_real_input_data_do_not_trip_it` holding the line, with `scores.csv`,
`grading-period.md` and `my-solution-draft.md` as its fixtures.

**Refuse at the door, not at the desk.** The check is in `Task::open` and in `RunDir::create`, before a
workspace is staged and before a model is asked anything. Checking at staging time would mean the key had
already been copied into six run directories, and checking at *prompt* time would mean six sessions had read
it. The CLI test asserts `runs/` does not exist after the refusal.

**The escape hatch reads `0` as no.** `TAU_ALLOW_GRADING_MATERIAL=0` means no. People write `0` to turn
things off; a variable that treated `0` as truthy would switch the guard off by accident in exactly the
situation where someone was being careful about something else.

**A test that would have been flaky by construction.** The first version asserted the override by calling
`std::env::set_var` around the check. That is a process-global mutation in a binary that runs its tests in
parallel — so `a_clean_task_is_allowed` would randomly see the variable another test had just set and fail
under load, on the same class of test this repository has already been burned by twice. The decision is now a
pure function, `reads_override(Option<&OsStr>)`, with `allowed_by_env()` a two-line wrapper: the rule is
tested against values instead of against the environment, and no test touches process state. Worth writing
down because the *bug was in the test*, not the code, and it passed locally every time.

**Bounds, because a guard is not a way to stat a filesystem.** Depth 3, 2,000 entries, and `.git`,
`node_modules` and `target` skipped by name before descending. Pointing `tau harness run` at a repository
root should be a fast refusal about `task.md`, not a minute of walking vendored dependencies looking for
someone else's `rubric.md`.

Six tests in `guard.rs` (the files are named not just refused, a clean directory passes, real input words do
not trip it, the bounds hold, `0` is not yes, the escape hatch works), one in `task.rs` for the refusal at
open and the recovery when the file goes away, one in `improve/tests.rs` for a *harness* carrying a mark
scheme, and one through the real binary: exit 1, the file named, the variable named, nothing staged — then
the same task runs fine once the key is removed, so the refusal points at one cause.

Checked: `cargo test --workspace` (1256 tests), `cargo clippy --workspace --all-targets --locked -- -D
warnings`, `cargo fmt --all --check`.

Try it: `mkdir -p t/source && echo "Add the totals." > t/task.md && echo total,3 > t/source/answer_key.csv
&& tau harness run t` — it refuses, names the file, and tells you the variable.

### 125. What each edit did, and the verdict that admits it proved nothing

Prompt 6 asks the reflector for **two** artifacts and we had been taking one:

> *"Diff every candidate harness against `context/base_harness/`. For each component any candidate changed,
> write one row: the component, what the edit actually changed, the observed difference in execution it
> produced, and a verdict."* — verdicts `helped`, `hurt`, `no observed effect`, `confounded`, and: *"Use
> `confounded` — and prefer it — whenever a candidate changed several components at once and no execution
> isolates one of them, or when a single rollout is all that stands behind the difference. A confounded row
> is a useful record; an invented attribution poisons the library for every later task."*

So `Verdict`/`EditRow`, `parse_edits`, and `Library::record_edits` filing `EDITS.md` **beside the adopted
tree** — not as a lesson entry. The rows are read off *this* step's trajectories; filed as a lesson they would
be retrieved for an unrelated task and quoted as a claim.

**The adopted candidate is not the only evidence**, and that is the section the brief now spends most of its
space on. Selection compared *deliverables* with the harnesses hidden, so the verdict says which artifact read
best, not which edit worked. An edit that appeared only in a rejected candidate may be the one that changed
behaviour for the better; an edit inside the winner may have contributed nothing. A library that only records
the winner's contents teaches survivors' bias with citations.

**An unknown verdict becomes `confounded`, never `helped`.** `Verdict::parse("definitely helped a lot")` is not
evidence of help. The failure this guards is a row that reads as established when nothing isolated it, so the
pessimistic default is the correct one, and `parse` normalises punctuation and case rather than rejecting the
row — a dropped row is a lost observation.

**Rows with no component are refused, one complaint per orphan field.** The component is how a row gets acted
on later; a table with a blank first column is worse than a shorter table. The test expects *two* problems for
two orphan lines, which is what makes the next reader able to fix the file rather than guess which line was
rejected.

**The tally is ordered by verdict, not alphabetically.** `1 confounded, 1 helped` puts the weakest claim first
and reads like a summary of what was established; `1 helped, 1 confounded` is what a reader wants to see, in
the order the kinds were declared. Found by a test that asserted the order I had meant.

**A wiring bug the end-to-end test caught and the unit tests could not.** The adoption's `when` line — the
retrieval key — was being taken from the reflector's *draft file*, because `adopt` read `00-adopted.md` and
nothing ever looked at the `<experience>` block in its answer. Both are plausible sources and only one is the
paper's cue, so the tree was being filed under the task's own wording. Now `extract()` lifts the parsed
`<experience>` into `00-experience.md` and `experience_text()` prefers it, falling back to the draft and then
to nothing — which files the tree with an honest "no experience was written" rather than a made-up line. Unit
tests on `adopt` could not see this, because they passed the experience directly.

`NO_ENTRY` is a real answer, and the code treats it as one: no experience block, no lesson, the rows still
filed. An empty annotation beats a confident unsupported one.

Eight tests: five in `library/tests.rs` (rows parse and an unknown verdict defaults down, orphan fields
reported, the block and `NO_ENTRY`, the table filed beside the tree with its tally, the cue beating the task's
wording) and one through the real binary — a reflector whose answer carries `<edits>` and `<experience>` and
whose run directory ends with `entries/task/{EXPERIENCE.md,EDITS.md,harness/}`: tree, annotation, attribution.
The other two are in `parse_experience`'s edges.

Checked: `cargo test --workspace` (1262 tests), `cargo clippy --workspace --all-targets --locked -- -D
warnings`, `cargo fmt --all --check`.

Try it: run a step with `--library lib --learn`, then `cat lib/entries/<task>/EDITS.md`. Most rows should say
`confounded` after one step — a single rollout per candidate is exactly the case the paper says to mark.

### 126. A round composer is asked a different question

Prompt 4 is not Prompt 3 with a round number stamped on it. It differs in three ways, each with a real
consequence, and we had been handing every round the single-step brief: *"You are composing checkpoint t of
k"*, *"MERGE across rounds — including a candidate REJECTED earlier, if a later rollout now argues for it"*,
*"REPRODUCE an earlier checkpoint verbatim, if that state was simply the best one"*, *"the previous
checkpoint's own rollout is this round's on-policy evidence"*, and — the one that changes what a note means —
*"Here `KEEP_BASE` means keep the CURRENT checkpoint unchanged; it does not restore the original harness."*

So `SeriesPosition { round, total, prior }` on `ImproveConfig`, `prompts/sequential.md`, and history handed
over as files.

**"Reproduce an earlier checkpoint" is not an option you can offer in prose.** It needs the checkpoint on
disk, so each round copies the carried predecessors into `context/history/round-<n>/harness/` and writes
`context/history.md` as the index — outcome, whether it was carried, what it changed and delivered, and the
path to its full step directory. Earlier *transcripts* are named by path rather than copied: a series that
copied every trajectory into every round grows quadratically, and a session that wants one can read it where
it lies.

**A round is not told "round 1 of 1".** `--rounds 1` is the basic contrastive step, and its composer should
not be handed a round number, a history it has no use for, or a redefinition of `KEEP_BASE`. `SeriesPosition`
is `None` for a lone step and the compose brief is byte-identical to what it was — which is what
`a_single_step_is_still_asked_the_single_step_question` pins, because the tempting bug here is a framing change
that quietly lands on every existing use.

**A test failure worth keeping.** Two assertions failed on the *prompt file's line wrapping*: the transcript is
JSON, so a sentence that wraps in `sequential.md` arrives as `...does *not* restore\nthe harness...` and a
two-line `contains` never matches. Both assertions now name a phrase that fits on one line. This will bite
every transcript-content assertion in this tree: if the string you are matching is prose from a prompt file,
match a clause, not a sentence.

Also new: `the_sequential_brief_says_what_a_round_can_do_that_a_single_step_cannot`, which reads the prompt file
itself for the three options and the redefined `KEEP_BASE`. Prompt files are load-bearing text; without a test
they drift back into a restatement of the prompt they were meant to differ from, which is precisely what
happened to the reflector's brief in #125 — a file `00-adopted.md` that code read for two PRs and no prompt
ever mentioned.

Checked: `cargo test --workspace` (1259 tests), `cargo clippy --workspace --all-targets --locked -- -D
warnings`, `cargo fmt --all --check`.

Try it: `tau harness improve task harness --rounds 3 --out steps`, then
`grep -o "checkpoint . of .\|REPRODUCE[^.]*\|on-policy" steps/step-2/stages/compose.jsonl | sort -u`, and
`ls steps/step-3/context/history` — round 1's and round 2's checkpoints, as files.

### 127. A harness is the same eight components whatever the files are called

Table 5 names them: `systemprompt.md`, `guardrails.md`, `LongTermMEMORY.md`,
`tool_descriptions/tool_guidance.md`, `skills/<n>/SKILL.md`, `sub_agents/<n>/AGENT.md`, `scripts/<name>.py`,
`plugin/<name>.ts`. Five of those eight are spelt differently here. The semantics matched from the start —
eight kinds, the same activation, the same cost model — but a tree written for OpenCode, or lifted out of the
paper's own released artifacts, mounted as *nothing*: `Harness::open` accepts any directory, so it would not
even fail loudly. It would validate as empty and run as a plain session.

So `file_names()` and `directory_names()` list every accepted spelling, Tau's own **first**. Acceptance, not
adoption: `init` writes the names in the guide, the display uses them, and a tree is never renamed under its
owner.

**Two findings from writing the tests, both of which the "obvious" change would have missed.**

- **A second sweep was still using the canonical list.** After the alias lookup went in, the upstream tree
  mounted all eight components *and* emitted four warnings about `systemprompt.md`, `LongTermMEMORY.md`,
  `tool_descriptions` and `sub_agents` being "not one of the eight components a harness has". There was a
  second pass over top-level entries, with its own hand-kept list. A warning nobody can act on, attached to
  a tree that is fine, teaches people to ignore the warnings they *should* read. The sweep now derives its
  accepted set from the same two functions, so the two cannot drift apart again.
- **A test existed for the opposite policy.** `a_plugin_and_a_subagent_that_say_nothing_are_caught` asserted
  that `plugin/code.ts` is refused with *"code is not read from a directory at run time"*. That was a
  decision — nobody should believe they mounted middleware — and it is now deliberately changed: C8 *is*
  TypeScript in the paper's own table, and erroring on it meant `tau harness validate` exited 1 on a
  legitimate tree. A code plugin is recorded as a component and reported as a warning naming it: *"Tau loads
  extensions at build time, so this file changes nothing when the harness mounts."* The misunderstanding the
  error prevented is still prevented, by a sentence that also tells you what to do instead (write a Tau
  extension) rather than implying the file is malformed.

**Both spellings of one component is a real state**, usually from copying a tree between tools, and it needed
a rule: Tau's name wins, the other is ignored, and a warning says which. Reading both would double the
always-on bytes and show the model the same rule twice, which changes the cost figures the whole diff-and-carry
machinery is built on; choosing silently would hide that two files claim one slot.

The `top` lookup is keyed by *lowercased* name, which is why `LongTermMEMORY.md` needs lowercasing at lookup
and not at declaration — the alias is declared as upstream spells it so a person comparing two trees by eye
sees the same string, and the case-insensitivity is a property of the scan. That one took a failing test to
notice: the component simply did not appear.

**A placeholder that names the lever, not a `.gitkeep`.** D.1 describes the paper's stock harness: *"every
on-demand directory contains a placeholder that names the lever; the placeholder is what lets the editor
discover a component exists."* Ours wrote an empty `.gitkeep`, which is invisible to exactly the session it
exists for — a `bash ls` of the harness shows nothing, so the editor concludes the lever is not there and
never reaches for the cheapest components a harness has (`skills/` and `scripts/` are the two that cost almost
nothing always-on). `init` now writes a `README.md` in each of the four directories naming the shape and the
cost, and the scanner skips that file: a `README.md` under `scripts/` must not become a script with a line in
every prompt, and one under `plugin/` must not raise "names no extension". The old test asserting `.gitkeep`
exists was rewritten to read the placeholder's content instead, because *surviving a commit* was never the
point — being discovered is.

Nine tests plus one: the upstream tree yields all eight kinds in order with no errors, the nested tool text and the
odd-cased memory file are recorded as written, always-on cost counts them, both spellings collapse to one
component with a warning, the four placeholders are written and read and are not components, a code plugin is a warning not an error while a Markdown plugin that names nothing
stays an error, `init` still writes Tau's names, and a mount-level test proves the alias is a mount rather
than a listing trick — same system prompt, same number of sections, same always-on cost as the canonical tree.

Checked: `cargo test --workspace` (1268 tests), `cargo clippy --workspace --all-targets --locked -- -D
warnings`, `cargo fmt --all --check`.

Try it: `tau harness validate` on any OpenCode-shaped component tree. Before this it said "no components";
now it lists eight and tells you that the `.ts` is inert here.

### 128. A number that cannot be a wait, or an index, is neither

Three places took a number that did not come from Tau's own code and put it through arithmetic
that panics. Two of them are guarded against exactly this somewhere else in the same file, which is
how they were found: `provider_runtime.rs` carries the sentence "`Duration::from_secs_f64` panics on
a negative, non-finite or too-large value (Rust std); a provider whose settings happen to hold one
must not take Tau down with it" above the guard, and `bedrock_provider`, sixty lines further down,
built the same setting with the panicking call. `oauth.rs` has `bounded_secs` for the same reason.

- **`timeout` on the `bash` tool.** `{"command": "true", "timeout": 1e300}` was
  `cannot convert float seconds to Duration: value is either too big or NaN`, and `1.8e19` was
  `overflow when adding duration to instant` — both *after* the shell had been started, so the panic
  arrives with a command running behind a tool call that will never answer. `ProcessGroup`'s `Drop`
  reaps it, so this is a bad result rather than a leak. `run_command` is public — the user's own
  `!command` and extensions call it with no schema in front of their number — so the conversion
  cannot panic at all, and the schema also says `maximum: 86400` now, because the model is told what
  to write instead of being silently clamped. A day, which is the ceiling `oauth::bounded_secs`
  already puts on a wait a *server* asks for.
- **`offset` and `limit` on `read`.** `(start + limit as usize).min(total)` overflowed at
  `{"offset": 2, "limit": 18446744073709551615}`: a panic in a debug build, and in a release one a
  wrapped `end` below `start`, which is a slice-index panic. There is no sensible refusal here — a
  limit past the last line *means* the rest of the file — so it clamps. The same two numbers are
  `u64` and the line list is indexed by `usize`; `as` between them truncates on a 32-bit target, so
  an offset of 2^32 + 1 read the first line there instead of being the beyond-the-end error it is
  here. `usize::try_from` with a floor of `usize::MAX` makes the answer the same on both.
- **`timeout_seconds` for a Bedrock provider.** One line in `config.toml`, and every other provider
  read it as the default while Bedrock panicked. Both now call one `read_timeout`, so the two cannot
  drift again; that is the part worth the change on its own.

The parity fixture is why the tool's own words did not change: `the_four_tools_read_to_the_model_as
_the_python_versions_do` compares the schema with the Python version's after stripping the bounds
this version adds, so a bound joins the list of six and the description stays word for word what it
was. A `maximum` in the schema is the machine-readable statement of the bound, which is where a bound
belongs; the reference page says it in prose and `docs.rs` pins the prose to the constant.

Five tests: two in `bash.rs` (the tool refuses and names 86400, and `timeout_after` on a negative, a
non-finite, zero, an ordinary value and one over the top), one in `read.rs` (a window of more lines
than there are, and three offsets past the end including 2^32 + 1), one in `provider_runtime.rs`
(a Bedrock provider built with five unusable timeouts, and one ordinary value kept exactly), and the
bound added to the parity fixture's list.

Checked: `cargo test --workspace` (1274 tests), `cargo clippy --workspace --all-targets --locked -- -D
warnings`, `cargo fmt --all --check`.

Reproducing them needs a number a person would not type, so they are pinned by tests rather than by
a command line: `cargo test -p tau-coding --lib -- tools::bash::tests::a_timeout tools::read::tests::a_window`
is two of the three, and the third is `provider_runtime::tests::a_bedrock_timeout_too_large_for_a_duration_is_the_default_too`
(`git stash` the change to `provider_runtime.rs` and that one panics). What a user sees instead: a
`bash` call with `"timeout": 1e300` answers `timeout: must be at most 86400`, and
`read` of `{"offset": 2, "limit": 18446744073709551615}` reads to the end of the file.
