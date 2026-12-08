# When it does not work

Start here:

```bash
tau doctor
```

It prints the version, the home it is using, whether `config.toml` parsed and what was wrong with
it, which providers are ready and which are waiting for a key, how many sessions this directory and
all directories hold, whether anything in this project needs trust, and which extensions are in the
binary. It ends with a count of things that need attention. What it cannot tell you is whether the
network works: `tau doctor` reads configuration and never sends a request. Everything below assumes
you have read that output.

## Nothing will answer

The first message people meet is usually this one:

```text
No credentials for Anthropic. Run `tau login anthropic` (/login anthropic inside Tau) or set ANTHROPIC_API_KEY.
```

The provider was chosen and nothing is saved for it. `tau providers` lists every provider, the
variable it reads and whether it is ready. Note the order: a login or key saved in
`~/.tau/credentials.json` is used before an environment variable, so exporting a second key does not
override a saved one — `tau logout <provider>` clears the saved one.

A mistyped model is answered with the name it resembles:

```text
Model claudio-sonnet-4-5 is not configured for provider anthropic. Did you mean claude-sonnet-4-5? `tau models --provider anthropic` lists them.
```

A model that exists on another provider is reached with `-m provider/model`, and the same courtesy
applies to a provider name: *Unknown provider: antropic. Did you mean anthropic? `tau providers` lists
them.* A slash command typed slightly wrong is refused with what it meant rather than sent to the
model — `/resorces` answers "There is no /resorces command. Did you mean /resources?" — and a command
that takes nothing says so when it is handed something, instead of doing half of it and losing the rest.

A thinking level goes the same way. `--thinking medeum`, `/thinking medeum` and `default_thinking` in
`config.toml` all answer:

```text
Unknown thinking mode: medeum. Did you mean `medium`?
```

A word that resembles none of the seven gets the list instead, because there is nothing to guess, and
a level that exists but is not one this model has names the nearest one it does — the list alone leaves
the choice to you:

```text
Unknown thinking mode: ultra. Available modes: off, minimal, low, medium, high, xhigh, max
Thinking mode max is not available for anthropic:claude-opus-5. Available modes: off, low, medium, high, xhigh. The nearest it has is `xhigh`.
```

If the name is right and the list is short, Tau is probably offline: `--offline`, `TAU_OFFLINE` and
`offline = true` all stop model discovery and the public catalog refresh, which leaves the shipped list
and whatever was cached before as the whole of what you can pick. `tau update --models` refreshes it
explicitly, and `tau models --all` shows every provider's list whether or not it is ready.

**A connection that fails with `tunnel error` or `Connection refused`, and no word about proxies.**
That is a proxy. A proxy variable pointing at a port where nothing listens produces exactly this
message, because it was the HTTP client that could not reach the proxy. Unset `HTTPS_PROXY`,
`HTTP_PROXY` and `ALL_PROXY` or start it; keep `localhost` and `127.0.0.1` in `NO_PROXY` if you also
run a local server. On macOS and Windows the system's own proxy settings are used where the
environment says nothing. The detail is in
[providers and models](providers-and-models.md).

**A Bedrock profile that Tau will not resolve.** Tau reads environment keys, static keys in the
shared credentials files and a profile's `credential_process`. It does not do SSO, role assumption or
instance metadata, and the error says so and suggests exporting credentials or using a
`credential_process`. That is a decision, not a bug: see
[Amazon Bedrock](providers-and-models.md#amazon-bedrock).

**`This project is now not trusted. Its files are not loaded.`** — the answer `/trust` gives, and the
reason your `AGENTS.md` is being ignored. It is either the trust question having been answered *Not
now* or `default_project_trust = "never"`. `tau trust` from outside a session says the same thing, and
names what in the project would need trust. See
[Project files are not being read](#project-files-are-not-being-read).

## A request fails partway through

Tau repeats a request that failed *before any of the answer arrived*: up to three attempts, the wait
starting at 250 ms and doubling, and a `Retry-After` from the provider followed instead, up to a
minute — a longer wait fails rather than making you stare at a frozen interface. Each repeat announces
itself, which is the difference between a pause and a hang:

```text
Retrying provider request 2/3 after HTTP 503 in 0.25s.
```

Once any text or tool call has reached you, nothing is retried, so a half-drawn answer is never
followed by a second copy of itself. A rate limit that says your quota or balance is gone is not
retried either, because repeating cannot refill it. `/model` to another model, or `tau providers` to
see what else is ready, is the fix for an overloaded service.

What is kept for later is `~/.tau/logs/provider-errors.jsonl`: one line per failed request with the
provider's own status and detail, never the conversation, capped at 2 MB. If you are going to report
a failure, the line for it is the useful attachment.

## The context is full

`/session` says how full it is and where the number came from:

```text
Context: about 46.2k of 200.0k tokens (23%), window from the catalog
  measured by the provider: 45.1k, estimated since: 1.1k
Automatic compaction: above 183.6k tokens
```

Only `measured by the provider` is a token count from the provider; the rest is an estimate — four
bytes per token, a fixed amount per image. A window is the provider's own number if it reports one,
otherwise the catalog's, otherwise an assumed 128k, and the line names which. If the meter looks
wrong, it is usually the window source rather than the arithmetic.

What happens at the threshold depends on a setting you may not have chosen:

- Normally Tau summarizes older conversation, on its own, including in the middle of a long run of
  tool calls. You see a compaction start and end in the transcript.
- With `--no-auto-compact`, or `auto_compact = false`, nothing is summarized by itself and
  `/session` says `Automatic compaction: off`. A run that fills up then *stops*, rather than quietly
  losing detail. `/compact` still works when you decide what to keep.
- If the provider rejects a request as too large, Tau compacts and sends it once more. If even the
  recent part is bigger than the threshold — one enormous tool result — only the summary is kept.

Two messages that look like errors and are answers:

- **`Tau is still working. Press Escape to interrupt before compacting.`** — `/compact` will not run
  while a run is in flight, because the conversation is still changing underneath it.
- **`There is not enough context to compact while keeping the recent messages.`** — the window is too
  small for the summary and the kept tail to fit together. Ask for less to be kept by shortening the
  recent turn, or switch to a model with a larger window.

If the summary request itself fails, nothing changes: the conversation stays as it was, the interface
says why, and Tau does not try again in the same run. Details, including how a summary is shaped and
why a second compaction updates the first rather than summarizing it again, are in
[context and compaction](context.md).

## The session is not saving, or will not open

**A disk full, a lost network mount, a file moved out from under the session.** Tau tells you once and
keeps working. What it could not write is appended in order with the next entry that can be written,
and tried once more when the session closes; if that fails too, those entries are lost and Tau says how
many. If the file was moved or deleted — by `tau archive` in another terminal, say — bring it back with
`tau unarchive` *while the session is still open* and it writes what it owes. Tau will not start a
second file holding only the end of a conversation.

**A session that is in no list, though the file is on disk.** A listing answers "which files here read
as sessions". A file that reads as nothing — a write that died before an entry landed, one emptied by
hand — is in no picker and no command's reach. `tau doctor` reads the files instead of counting them:
it names up to three of the worst and counts the lines it skipped. Skipped lines are not always damage;
a session of the Python version holds entries this version does not read, and one bad line in the
middle costs that line and not the session.

**Two Tau processes on one session.** They take turns: the file has a lock beside it,
`.<session id>.jsonl.lock`, and the second waits its turn rather than interleaving writes. The same
is true of the credentials file and of an account login being renewed. The lock files are empty, stay
where they are, and can be deleted while no Tau is running.

**`tau rename` (or `archive`, `unarchive`, `delete`) refuses a session.** If it was written by the
Python version, that is deliberate: this version appends entries the other cannot read, and renaming
would leave a session indexed under a path that no longer exists. Use the Python version for those.

**`tau delete --older-than 30` lists sessions and deletes nothing.** Without `--yes`, and with a
terminal attached, it asks; without a terminal, it prints the group and stops. A script that means it
says `--yes`. Sessions of the Python version in the group are refused by name and the rest still go.

Everything else about history — branching, `/retry`, `/fork`, the queue behind `/later`, what an
export contains — is in [sessions](sessions.md).

## Keys and the terminal are not doing what the page says

- **Shift+Enter starts a new line only in a terminal that supports the kitty keyboard protocol.**
  Without it the terminal sends the same bytes for Enter and Shift+Enter, so Tau cannot tell them
  apart. **Ctrl+J always makes a new line**, everywhere.
- **Ctrl+C has three jobs**: clear the prompt, then interrupt a run, then quit on the second press
  within two seconds — and only if no other key or paste came between. Esc interrupts; it does not
  quit. **Ctrl+D** quits on an empty prompt. While a list or a question is open, both keys go to it.
- **Selecting transcript text is the terminal's job.** Tau takes the mouse for the wheel, so hold
  your terminal's modifier (Shift in many terminals, Option in others) while dragging.
- **`/copy` needs a terminal that lets programs set the clipboard** (the OSC 52 sequence). A terminal
  that ignores it, or has it disabled for security, keeps whatever was on the clipboard before: Tau
  reports *which* answer it copied, not whether the terminal accepted it, so paste somewhere to check.
  `/copy 2` takes the answer before the last one.
- **The sidebar needs a terminal at least 96 columns wide.** `/theme ansi` is the answer to a palette
  that made the text unreadable; `NO_COLOR` affects print mode, not the interface.
- **A question that appears while you are typing takes no keys for a moment** and shows
  `one moment…`. What you were typing goes into the prompt rather than answering it.

The full list, and how to rebind any of it, is in [keys](../reference/keybindings.md);
[the interface](tui.md) covers the rest.

## Project files are not being read

`AGENTS.md`, skills, prompt templates and a project's own `config.toml` load only from a project you
have trusted, and the question defaults to *Not now*. Check in this order:

1. `tau trust` says what is decided for this directory; `/trust yes` decides it inside a session;
   `tau -a` or `--approve` approves for one run. `default_project_trust` in `config.toml` changes the
   default for projects nothing is decided for.
2. `--no-context-files` and `--no-skills` turn those two off for a run, whatever the trust decision.
3. `/context` lists the instruction files that *are* loaded and what each costs; `/resources` lists
   the skills and templates that loaded, what each costs and when, and **what was wrong with any that
   did not** — a front matter line that could not be read is named there.
4. A project's `.tau/config.toml` is read for one thing only: `[extensions] off`. Any other setting in
   it is reported as not read, rather than ignored quietly.
5. Instruction files are looked for from the project root — the nearest directory above you holding
   `.git` — down to where you started Tau. A file above the repository root is not read, and a
   directory's `CLAUDE.md` is only consulted where there is no `AGENTS.md`.

`/reload` reads all of it again after you change a file, without restarting.
[Project instructions](project-instructions.md) and [project trust](project-trust.md) have the detail.

## A script or a pipe did something surprising

| What you saw | What it means |
|---|---|
| Exit status 1 | A model request failed, a command failed, or Tau could not start. The reason is on standard error. |
| Exit status 2 | The command line was not understood. `tau --help` prints the whole surface. |
| Exit status 124 | `--timeout` ran out. What the agent had done is saved; 124 is the code `timeout(1)` uses. |
| Exit status 130, 143 or 129 | Interrupted, asked to end, or the terminal went away. The terminal is given back and the session closed first. |
| Exit status 141 | You piped a listing into something that stopped reading, as in `tau models --all \| head -3`. Tau ends quietly. A print-mode run is not ended by this. |
| No colors, where there were colors before | Print mode writes colors only when standard error is a terminal and `--output` is not in play. `NO_COLOR` turns them off; nothing turns them on in a pipe. |
| `tau: out.md already exists. Tau will not write over it: name another file, or say --force to replace that one.` | `--output` protects a file it did not write. `--force` says otherwise. |
| Nothing happens with a prompt and no terminal | Without a terminal to open, a prompt is answered in print mode, so that `tau "question" \| less` works as it is written. Add `-p` to be explicit, or `--mode transcript` to watch it. |
| `--mode json` never shows the whole answer until the end | Deltas are streamed to keep the output linear; the final event carries the complete message. |

The command line itself, including `--session-id` for a script that needs to know the id it created,
is in the [command line reference](../reference/cli.md).

## Extensions are not behaving

**You ran `tau install` and your `tau` did not change.** It did, and quietly: an installed extension
builds a whole new binary at `~/.tau/bin/tau`, and the stock `tau` starts that one when it exists. So
`tau extensions` answers the question twice — what is in *this* running binary, and what is installed
built for which version. `TAU_NO_HANDOVER=1` keeps the stock binary in charge, which is what you want
when the installed one is the thing that is broken.

**An extension you turned off is still running.** `off` in `[extensions]` removes it from a run; it
does not uninstall it. Three places say it and all three apply: your own `config.toml`, a trusted
project's, and `--without-extension` for one run. **A name that matches no extension of the build is
a warning at startup**, from the file it came in, because a typo that removed nothing would otherwise
be invisible:

```text
warning: extensions: keep-sekrets turned off by /home/you/.tau/config.toml names no
         extension of this build; `tau extensions` lists what it has
```

**An extension misbehaved.** A failure in a part the rest can do without is an error row in the
conversation, not text printed across the screen. The first three are shown; the rest are printed when
you leave, after the terminal is back. A hook that hangs is not waited on forever — `agent_settled`
has three seconds. A widget that panics draws nothing and the others still draw. Find the culprit with
`--no-extensions`, or one at a time with `--without-extension`.

**You tried to load an extension at runtime.** There is no loader: extensions are Rust crates
compiled in, which is why `tau install` builds a binary instead of dropping a file somewhere.
[Extensions](extensions.md) is the guide, and `extensions/` has a worked example of every shape an
extension can take, from a two-minute tool to a headless browser.

## It differs on another system

The workspace is built and tested on Linux, macOS and Windows by CI. The differences that survive
that are honest ones and are listed under
[platforms in the upstream notes](../upstream.md#not-here): stopping a shell command stops everything
it started on Unix (its process group) and on Windows (its process tree, walked one process at a
time); the interface has been driven by hand on macOS
only; `bash` is found on `PATH`, and where it is absent `cmd.exe` or `/bin/sh` answers.

## Reporting what you found

Include, in this order — it is the order that lets someone answer without a second round of
questions:

1. `tau -v` and `tau doctor`, whole.
2. The command you ran, verbatim, and what you expected instead. Not the model's name alone: the
   provider and the id, since behaviour differs by both.
3. The last few lines of `~/.tau/logs/provider-errors.jsonl`, if a request failed. It holds no
   conversation, which is what makes it safe to paste.
4. Whether it reproduces with `--no-extensions`, and whether it reproduces in another directory.
5. A session file, or better its export: `tau export <id> session.html`. An export is shareable, but
   it contains your conversation, and Tau says so when the export is the kind that needs reading before
   it leaves your machine: a JSONL export holds entries the model was shown and the interface never
   displayed, and an HTML one whose session has a summary or a discarded branch in it carries the text
   those summaries quoted. `--include-system` and `--include-jsonl` change *which* warning you get
   rather than how firm it is: with either, the export says an attachment may contain private content.

If a failure needs no model at all, say so: `TAU_FAKE_PROVIDER` runs the real `tau` binary against a
scripted JSON of answers, which is how most of the tests here work, and a bug that reproduces that way
can be fixed without a key or a network. See [testing](../internals/testing.md).
