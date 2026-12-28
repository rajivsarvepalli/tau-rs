# How this differs from the Python version

This is a rewrite of [Tau](https://github.com/huggingface/tau) in Rust. The reference was
release 0.4.12 of the Python version (commit `775ed05`). This page lists the differences that
are known: what is the same, what was wrong there and is right here, what is new, what was
changed on purpose, and what is missing.

"The Python version" below always means that release. What this page says about it was read
in its source code. Its issue tracker alone is not enough: an issue that is still open can
describe code that has changed since.

## The same

- The design: a provider layer, a portable agent brain, a coding application around it, and
  frontends that only read events. The [design principles](internals/design-principles.md)
  are the Python version's seven.
- The four tools (`read`, `write`, `edit`, `bash`): their arguments, their limits, and the
  descriptions the model is given. The argument schemas here also state five bounds (an
  offset of at least 0, a limit of at least 1, at least one edit, a command that is not
  empty, a timeout above 0), which are checked before the tool runs.
- The system prompt, except for the paragraph that points to Tau's own documentation: it
  names this version's pages, and is left out when the documentation is not on the machine.
  The instructions of the requests for a compaction summary, a branch summary and a session
  name, and the way a summary reads to the model, character for character. How the
  conversation is written above those instructions is under "Changed on purpose".
- The animated tab title: a mark moves in front of `tau · <name>` while a run is going, and
  stops when it is not.
- The provider catalog: the Python version's 28 providers with all their models and
  settings, unchanged as data. Amazon Bedrock is added.
- The agent loop: steering and follow-up queues, cancelling, a tool that ends the run, and
  repair of a conversation whose tool calls lost their results.
- Sessions as append-only trees: resuming, going back and branching, branch summaries,
  bookmarks, naming, compaction, export.
- Skills, prompt templates and system prompt files, and the places they are looked for.
  Project trust: the five answers, and where decisions are saved.
- Account logins for OpenAI Codex, Anthropic and GitHub Copilot; API keys; thinking levels,
  and the level a new session starts at; prompt caching; the rules for moving a conversation
  between providers.
- Print mode (`text`, `json`, `transcript`), with piped input put before the prompt. RPC
  mode with every command name of the Python version. The same built-in slash command names,
  including `/local` for an independently run llama.cpp server.
- What `tau install` takes: a directory, the address of a Git repository, or the short form
  for GitHub (`git:github.com/owner/repo`, or without the `git:`), with `@` and a tag, a
  branch or a commit to pin it. Here the short form with `git:` works for other hosts too.
- A log of failed model requests that never holds the conversation
  (`logs/agent-calls.jsonl` there, `logs/provider-errors.jsonl` here).
- A scripted model for tests (`FakeProvider`).
- An extension can open a session of its own, with the parent's decision about the project
  and a list of the tools it may have.

A test holds five of these to a fixture made from the Python version's source
(`crates/tau-coding/tests/fixtures/`): the prompts, the four tools as the model sees them,
the names of the slash commands and of the RPC commands, and the catalog. The system prompt
is compared whole: the tool list, every guideline, project instructions, the list of skills,
the date and the working directory. The names are compared both ways, so a command that only
this version has is one this page names.

## Problems of the Python version that are not here

Each row names an issue or pull request that was open against the Python version, says what
the code of release 0.4.12 does, and what this version does. Each has a test here.

### Providers

| | In the Python version | Here |
|---|---|---|
| #814, #818 | In five of the six adapters (all but Gemini's), a response stream that ended early was taken for a finished answer. | A stream that ends before the provider says it is done is an error in every adapter, and is tried again if nothing had arrived yet. |
| #815 | A tool call lost its id and name when later fragments sent empty strings. | They are kept. |
| #712 | An empty final value replaced the arguments that had been streamed (Responses API). | The streamed arguments are kept. |
| #762 | An empty server-sent event frame broke parsing in two adapters (Chat Completions and Gemini). | Empty frames are ignored, in one place for all adapters. |
| #784 | Gemini got the results of parallel tool calls as separate turns. | They go in one turn. |
| #812 | Gemini's token usage was not read. | It is. |
| #816 | Anthropic thinking: one signature for all blocks, and redacted thinking was dropped. | Each block keeps its signature; redacted thinking is sent back. |
| #804 | The OpenCode Go provider was sent no session header. The issue reports that its server refuses requests without one. | The header is sent. |
| | A request that was tried again inside a provider gave no sign of it: the adapters made a retry event and the layer above dropped it. A server's `Retry-After` was not read. | Each retry is an event that frontends show, and a `Retry-After` of up to a minute is the wait before the next attempt. |
| | The Gemini API key was put in the URL. | It is sent in a header. |

### The agent

| | In the Python version | Here |
|---|---|---|
| #382 | A tool's progress was held back until the tool returned. | Progress arrives while the tool runs. |
| #783, #755 | Tool arguments were not checked; a wrong call failed inside the tool. | Arguments are checked against the tool's schema first, and the model is told exactly what to fix. |
| #805 | The context was checked against the threshold only before and after a run. Inside a long run it was compacted only once the provider had refused a request as too large, which a server that cuts a long prompt silently never does. | The context is checked before every model request. |
| #790 | A crash in the middle of a write could glue two session entries together, and one line that could not be read made the whole session unreadable. | An unfinished last line is skipped when reading and closed before the next write. |
| #747 | Summary messages got the time they were replayed, not the time they were made. | They carry their entry's time. |
| | Tools were marked as able to run in parallel, and the calls of one answer still ran one after another. | They run at the same time; a tool can ask to run alone. |

### The coding application

| | In the Python version | Here |
|---|---|---|
| #506, #781 | Compaction at the threshold happened without a sign. (Compaction after an overflow had events.) | Every compaction has events, and the interface shows it. |
| #797 | A context window the provider reported was not used when the session had to ask for the provider's model list itself, as in a program that embeds Tau and builds the provider: for a provider named `openai-codex` not before the first prompt, for one under another name never. The catalog's window, or 128,000 tokens, stood in for it. | An embedding provider can report its limits when the session opens or changes model; the answer applies only to that model. For the built-in Codex provider the limits come from the account inventory fetched in the model picker. |
| #796 | The models of a built-in provider were those of the shipped catalog or of a catalog file in the Tau home. A program that embeds Tau could add one in memory only by copying the provider's settings object with a longer list, and with it, field by field, what the catalog would say about the model: its window, its thinking levels, its request settings. The issue asks for a way that is meant for it. | The catalog is a value the program hands to the session. A model or a provider is added to it in memory, with the same table as in `config.toml`. |
| #634 | `!` commands were saved as ordinary user messages, and `!!` commands were not saved at all. | Both are saved as what they are; `!!` stays out of the model's context. |
| #803 | The guide named a `/think` command, and there was none: its code was there, connected to nothing. | `/thinking` works; `/think` is its short form. |
| #694 | Logging out left the removed provider's model as the one to start with. | It is forgotten. |
| #774 | `edit` turned CRLF files into LF files (on macOS and Linux). The code to put the line endings back is there, but the file is read in a way that has already replaced them. | An edit changes only what it replaces. Every other line keeps its ending, also in a file that mixes endings, and new text takes the ending of the line it goes into. |
| #806 | `edit` miscounted overlapping matches when checking that the old text is unique. | It counts them. |
| #813 | `read` counted a final newline as one more line. | It does not. |
| #346 | File tools blocked the event loop. | File work runs off the threads that run the session. |
| #1 (this repo) | A `bash` command that prompted for a password or opened a pager took over the terminal: it wrote straight to the screen the interface was drawing on, and could wait forever for a keystroke the interface owned. | The command is given no controlling terminal to grab. Its environment defaults to non-interactive (`TERM=dumb`, `PAGER=cat`, `GIT_TERMINAL_PROMPT=0`, and so on, none overwriting a value you set), and it has an input argument, so the model can answer a prompt a program reads from standard input instead of leaving it blocked. A program that insists on a real terminal is named to you to run yourself. |
| #460, #468 | Four built-in command names were kept from prompt templates; a template could take any other. | Every built-in name and short form is kept, and Tau says which template it skipped. |
| | The sizes used for compaction were fixed (16,384 tokens of reserve, 20,000 tokens kept), which does not fit a model with a small context window. | They scale with the window. |

### The interface

| | In the Python version | Here |
|---|---|---|
| #436, #473 | `@` completion left out a fixed list of directories and did not read `.gitignore`. | It follows `.gitignore`. |
| #463 | `@` completion walked the project's directories again at every key. | The project is indexed in the background; typing never waits. |
| #496 | The conversation's scrollbar had no width. | It has one. |
| #426 | An answer was once seen twice in a long conversation. The issue traces it to the way rows are removed and added again when the conversation is redrawn. | There are no rows to remove: the screen is drawn from the conversation each time, and a streaming answer is one item that is updated in place. |

Four issues that were open are not in these tables. Release 0.4.12 no longer has the first
two problems, and the other two could not be shown from its code:

- #317 (the provider and agent packages imported each other): only the provider package
  imports the agent package now. See "Layers" below for how this version arranges them.
- #341 (session storage as a public interface): the interface is public there too. What
  this version adds is under "New here".
- #301 (a cancelled run losing the results of its tool calls) and #464 (`@` not completing
  a directory).

## New here

- **`tau delete`**, which this version has and the Python version does not: archiving is the only
  removal it offers, and "delete its file by hand" is not a command. [Sessions](guides/sessions.md#archiving-and-deleting)
  has what the new command refuses to do.
- **Amazon Bedrock** as a provider: the Converse API, request signing, and credentials from
  the environment, a profile's keys, or a profile's `credential_process`. Profiles that need
  SSO or role assumption are not resolved; the error says what to do instead.
- **Commands**: `tau doctor`, `tau models`, `tau login`, `tau logout`, `tau trust`,
  `tau archive`, `tau unarchive`, `tau extensions`, `tau uninstall`, `tau completions` (a script for
  bash, elvish, fish, powershell or zsh, written from the parser's own definitions), and `--json` on
  the lists.
- **Flags**: `-c` to continue the last session, `--no-session`, `--tools`, `--no-tools`,
  `--no-skills`, `--no-context-files`, `--max-turns`, `--without-extension` and `--only-extension`. `--offline` is new as a flag only: the
  Python version has the switch as the variable `TAU_OFFLINE`, which works here too.
- **Extensions that guard the machine**: `permission-gate` holds back shell commands that are hard
  to undo, and `keep-secrets` holds a model's read of `.env`, a private key, or a saved login
  altogether. Neither is in the Python version, and neither is on by default here.

- **Gates on files, not only on commands**: `hands-off` keeps the agent out of paths the project
  pins in `.tau/pins` or with `/pin`. The Python version has no equivalent, and it is not on by
  default here either.

- **Slash commands**: `/fork`, `/label`, `/trust`, `/copy`, `/edit`, `/retry`, `/context`, `/resources`, `/find`, `/later`
  (also `/queue`), `/help` (also `/?`), and `/status` as another name for `/session`.
- **Export to Markdown**, next to HTML and JSONL.
- **RPC**: running any slash command (`run_command`), stopping a shell command
  (`abort_bash`, a name the Python version has and answers with "not supported"), images in
  prompts, questions from extensions (`extension_ui_response`), bookmarks (`set_label`),
  `reload`, `export` under that name, and a summary of the branch that is left when going
  back (`branch`).
- **JSON output that grows in step with the answer.** A streaming update carries the new
  piece, not the whole message so far. The first line names the session.
- **A question that offers choices takes an answer typed in place of one of them.** An extension
  asks with `UiBridge::select_or_type`, which answers `Selected(index)` or `Typed(text)`;
  `ask_user_question` asks that way, and reports someone's own words as what they said rather than
  as the option it resembled. The default falls back to `select`, so a frontend with no way to type
  still answers a question asked this way.

- **`edit` that forgives line ends.** When the old text is not found exactly, `edit` looks
  again with spaces and tabs at the ends of lines ignored, and says when it matched that way.
- **Extensions** can change the messages of one model request (`transform_context`).
- **Sessions that survive trouble.** A session that cannot be saved (a full disk, a lost
  mount) keeps going, says so once, and writes what it owes, in order, when writing works
  again. A request that still does not fit after compaction falls back to the summary alone,
  and the summary requests are themselves kept within the window.
- **Session storage of your own, with its rules written down** and a check
  (`check_storage`) that tests an implementation against them. See
  [architecture](internals/architecture.md#a-session-storage-of-your-own).
- **The real program on a script.** `TAU_FAKE_PROVIDER` runs `tau` itself on scripted
  answers, and the `testing` feature gives an extension's tests a whole session whose model
  is a script. See [testing](internals/testing.md).
- **Documentation that is checked.** Tests compare the references with the code: commands,
  flags, settings, keys, events, the names of RPC commands, the entries of a session file
  and the files in the Tau home. The code the guides show is compiled and run.

## Changed on purpose

| | The Python version | Here | Why |
|---|---|---|---|
| Packaging | A Python package, installed with `uv` or `pip`. | One binary, built with `cargo`. | It is a rewrite in Rust. |
| Layers | Three packages. The provider package takes the message types from the agent package. The interface is part of the application. | Five crates, each using only the ones below it: command line, interface, coding application, agent, providers. The message types are in the provider crate. | So that the direction the design names (application, agent, providers) and "the interface is one frontend among others" are checked by the compiler. |
| Extensions | Python files, loaded when Tau starts: from `~/.tau/extensions`, with `-e`, and, with `--project-extensions`, from a trusted project. | Rust crates, compiled in. `tau install` builds a `tau` that has them. | Asked for. It also means that opening a project never runs code from it. |
| Settings | `providers.json`, `catalog.toml`, `settings.json`, `tui.json`; Tau rewrites some of them. | One `config.toml` that you write and Tau never changes. What Tau remembers is in `state.json`. | A file has one owner. Your comments and order survive. |
| The model a session starts with | The model chosen last becomes the provider's default. | Your configured default wins; without one, the model used last. | What you wrote down outranks what you did last. |
| The thinking level after a model switch | The level you had stays if the new model has it; otherwise the level you chose for that model. | The level you chose for that model comes first; then the level you had. | A level chosen for a model is a choice about that model. |
| Local router actions | `/local` can offer to unload other active models before a load. Its doctor can send inference probes. | `/local` or `tau local` sends one confirmed action to one server, then checks the reported state. Cache reads and startup do not probe. | Choosing a model should not change other server models or spend inference. |
| Model catalog refresh | Public lists can be refreshed at runtime; the Codex account's list can be discovered and cached on disk. | `tau update --models` and the model picker refresh public facts; startup, print and RPC use only what is on disk. Codex inventory is fetched in the picker with a valid token and is kept in memory. | Opening Tau and reading a list should not cause a request or renew an account login. A feed cannot change transport or remove a shipped model. |
| HTML attachments | The full JSONL is embedded; a live export includes the current system prompt. | `--include-jsonl` and `--include-system` are opt-ins. The visible branches are in the tree either way. | A shareable file should not silently carry hidden extension data or project instructions. |
| Reading a harness | Nothing: a harness directory is this version's idea. | `/harness` in a session (`/harness DIR`, `/harness diff DIR`), `tau harness components\|validate\|diff\|run\|improve\|adopt\|library` outside one. | A harness is the thing a session is built from, so the session should be able to say what it is holding. See [harness components](guides/harness-components.md). |
| Favorite models | "Scoped models". | "Favorites": `/favorites`. `/scoped-models` still works. | The plainer word. |
| Session files | No header line: the first entry says where and when the session started. snake_case; seconds; an `index.jsonl` per project; archiving is a list. | A header line; camelCase, as in the events and in the files only this version writes (`credentials.json` and `trust.json` keep the Python version's format, because both versions use them); milliseconds; no index; archiving moves the file to `archive/`. | One spelling for this version's own JSON, and no second record that can disagree with the files. The Python version's files are still read. |
| The conversation in a summary request | For a compaction: every message in full, as `<message index=… role=…>` blocks, however long. For a branch summary: `[User]: …` lines, each message cut at 4,000 characters (a tool result at 2,000), and whatever comes after the first 60,000 characters left out. | One form for both, the `[User]: …` lines. A long message is cut, and of a conversation too long for the model's window the middle is left out: the start, which has the original request, and the latest work stay. | A summary request has to fit the window it is there to relieve. |
| RPC answers | Pi-compatible, by its own description. | The same command names, this version's shapes (`get_tree` returns rows, not a nested tree). `export_html` is accepted for `export`. | The answers follow the session's own types. A client written for the Python version needs changes. |
| RPC `fork` | Goes back to an earlier entry of the same session. | Copies the conversation into a new session, as `/fork` does. Going back in place is `branch`. | One word, one meaning. |
| What a tool gate can do | Block a call, or rewrite its arguments. | Block a call. | A rewritten call runs something the session file does not show. |
| Themes | JSON: a full palette and a style per role. | TOML: a base theme and the colors you change. Built in: `ansi`, `dark`, `light`, `high-contrast`. | A theme that changes one color is one line. |
| Keys | Previous favorite model: Shift+Ctrl+P. | Alt+P. Ctrl+J is always a new line. | Most terminals cannot tell Shift+Ctrl+P from Ctrl+P. |
| Notification when a run ends | On by default, when the terminal is not in front. | Off by default; when on, after runs longer than ten seconds. | It needs no knowledge of which terminal it is in. |
| A model you pick | Shown at once, saved with your next message. | In effect and saved at once. | One state, not two. |
| Flags and the prompt | Flags must come before the prompt; the rest is prompt text. | Flags can be anywhere. A prompt that starts with `-` goes after `--`. | The usual rules of command lines. |
| Without a terminal | Refuses to start unless `-p` or `--mode` is given. | Answers the prompt in print mode. | So that `tau "question" \| less` works as it is written. |
| Project instructions | `AGENTS.md`. The project starts at the nearest directory with `.git`, `pyproject.toml`, `uv.lock`, `setup.py` or `package.json`. | `AGENTS.md`, or `CLAUDE.md` where there is none. The project starts at the top of the Git repository; outside one, at the nearest directory with a project file. | A repository's instructions hold for all of it, also below a package inside it, and a project that has a `CLAUDE.md` works as it is. |
| The trust question | Opens on "Trust this folder". Esc leaves Tau. | Opens on "Not now", takes no key until the keyboard has been still for a moment, and typing does not filter it. Esc is "Not now": Tau starts without the project's instructions. | An Enter that was on its way to the prompt must not trust a folder. The question is asked inside the interface, where closing it is not leaving. |
| The example gate | `permission-gate` matches six patterns against the whole command line. | It cuts the line into commands the way a shell does and looks at what each one runs. Text in quotes is read as a command line too, except where it is given to a program that only prints or searches it (`echo`, `grep`, a commit message). | A guarded word that nothing runs holds no command back (`git commit -m 'no more rm -rf'`), and more ways of writing a guarded command are caught. |
| Commands inside the session | Return a result with some thirty optional fields. | Return one of three things: text, an action for the frontend, or "not a command". | A frontend handles three cases instead of guessing which fields are set. |

### Hugging Face routing

Tau learns a route only from a completed automatic Chat Completions response at the built-in
HTTPS router. It does not follow redirects or learn from repeated route headers. A fixed route
or caller-supplied wire model takes precedence and never changes on retry.

A transient HTTP failure on a learned route can retry without the route suffix once, before
any output. That retry uses the same budget, `Retry-After` and provider retry event as any
other retry. A server wait over 60 seconds stops the retry. If budget remains after the switch,
ordinary retries stay unsuffixed. Transport and stream errors do not change the route, and
recognized permanent errors do not retry. Python instead reroutes through a session
continuation after provider retries, with separate events and a failover log.

Rust restores the route from assistant entries on its own active session branch, not from
Python's index or raw response-provider metadata. A fork starts without a learned route; a
model switch clears it. Naming and summary requests can use or learn a route in memory, but
do not save it on their own. See [configuration](reference/configuration.md#providers) for
fixed route settings.

## Not here

**Models and providers**

- **Python-specific llama.cpp flow details**: the Python version's inference/tool probes are not
  repeated here. Tau's own `tau local setup` provides interactive endpoint setup and readable
  download progress. [Local models](guides/local-models.md) explains the configuration, explicit
  refresh, model actions, and public GGUF search that work here.
- **`tau setup` and `/login custom`**. A provider of your own is a `[[providers]]` table in
  `config.toml`.
- **Updating the binary**, the check for a newer release, and release notes after an upgrade.
  This build has no Rust release feed. `tau update --models` refreshes the model lists.

**The interface**

- The Python version's setting for running inside Herdr, which by its guide turns its
  interface library to mouse positions in cells and to the system's resize signal. It is
  not needed here: this interface never asks the terminal for mouse positions in pixels or
  for resize reports in its input.
- Mouse selection of transcript text is handled by the terminal (hold its modifier).
  Sidebar resource links respond to a click.

**Extensions**

- Loading the Python version's extensions. An extension has to be written again in Rust;
  [the guide](guides/extensions.md) shows how. The Python version's own six examples are all here, in
  four crates: three of them were single-shape demos and are now one file,
  [`extensions/examples/shapes`](guides/extensions.md), and the other three are `ask-user-question`,
  `structured-output` and `permission-gate`. The remaining sixteen of the twenty examples are things this
  version's examples do that it has no equivalent for: `search`, `checkpoints`, `background`,
  `plan-mode`, `tasks`, `budget`, `changes`, `git-context`, `seen-before-write`, `keep-secrets`,
  `format-on-write`, `hands-off`, `handoff`, `memory`, `subagents` and `browser`.


- Replacing the main view. An extension can draw one line above the input (`register_widget`),
  take a key that no binding claimed (`on_key`), publish notices and messages, and ask the user a
  question; it cannot become the interface, and it cannot take the keys that interrupt or quit.
- `-e`, `--extension` and `--project-extensions` as ways to *load* code. Extensions are compiled
  in, and none comes from a project. What the flags are used for is here: `--without-extension`,
  `[extensions] off` in your own settings, and the same table in a trusted project's
  `.tau/config.toml` leave named ones out of a run. What cannot be done is adding one that was not
  built in, because there is no run-time loader to add it to.
- Registering a local backend, and switching the Hugging Face route from an extension.

**Platforms**

- The test suite runs on Linux, macOS and Windows in CI (`.github/workflows/ci.yml`), and that
  has already found three Windows-only bugs: a lock file opened for appending alone cannot be
  locked there, so no session could be written; a canonicalized path carries a `\\?\` prefix that
  `git` will not accept, so no extension could be installed from a repository; and a clone folder
  named for its whole source can pass the 260-character limit on the path. The program itself has
  been driven by hand on macOS only; nobody has yet run the interface on the other two.
- A panic in a destructor while another panic is unwinding ends the process by aborting on Windows,
  before any panic hook runs. The terminal is not given back in that one case, where on Unix the hook
  restores it first. It is a narrow hole — the panic has to come from a `Drop` while another panic is
  already unwinding — and nothing Tau does on purpose reaches it, but it is a difference and not an
  untested claim.
- One thing is Unix-only in this version, because the system beneath it is: running the interface in a
  pseudo-terminal is tested only there. Stopping a command stops everything it started on both
  systems — the process group on Unix, a walk of the shell's process tree on Windows — and the check
  for it, `a_timeout_kills_the_whole_process_group`, runs on all three in CI.

## Using both, or moving over

Both versions can use the same `~/.tau`. [Files on disk](reference/files.md) has the details;
in short:

- **Logins and keys carry over.** `credentials.json` has the same format in both. The Python
  version takes no lock on that file, so if both save it at the same moment, one change is
  lost; log in again if a login stops working.
- **Trust decisions carry over.** `trust.json` has the same format and the same lock in both.
- **Skills, prompt templates and system prompt files carry over.** They are read from the
  same places, the same way. Instruction files (`AGENTS.md`) are read from the same places
  with the two differences in the table above.
- **Sessions can be read, and are never changed.** This version lists the Python version's
  sessions, with their names, and opens them. When you continue one, it continues in a copy,
  so the original stays as the Python version wrote it. Archiving one is left to the Python
  version. Sessions made here are not visible there.
- **Settings do not carry over.** `providers.json`, `catalog.toml`, `settings.json` and
  `tui.json` are not read. What you still want goes into `config.toml`; `tau doctor` tells
  you when those files are there. The [configuration reference](reference/configuration.md)
  has every setting.
- **Themes and extensions have to be redone.** Themes are TOML here; extensions are Rust.

## How far this has been tested

- **Every provider adapter over HTTP**, against a local server that answers the way the
  vendor does, failures included: OpenAI Chat Completions and Responses, Anthropic, Gemini,
  Mistral, Codex and Bedrock. That proves the adapters against the vendors' formats as they
  were understood when the adapters were written.
- **Everything above the providers on a scripted model**: the loop, the tools on real
  files, sessions on disk, compaction, the commands, RPC, the interface on an in-memory
  terminal, the example extensions.
- **The `tau` program itself**, run by tests on a scripted model: print mode in its three
  formats, piped input, sessions on disk, export, the flags that are refused, RPC mode, the
  handover to an installed build, and, on Unix, the interface on a pseudo-terminal.
  `tau install` is run from end to end by a test that is not part of the default run,
  because it builds Tau in release mode.
- **Against real services**: [the build journal](../dev-notes/README.md#against-real-services)
  says exactly what was run and what was not. In short: one live run through Amazon Bedrock,
  on 1 December 2026, read a file, summed it, wrote the sum, and answered correctly, in three
  model requests. It was made with the build of commit `830a7fd`; the run-loop fixes after it
  were checked against a local stand-in for Bedrock, not against the service. Account logins
  (Codex, Anthropic, Copilot), catalog refresh, llama.cpp management and Hugging Face route
  affinity have been tested only with local fixtures.

What was written from the Python source and has tests here, but was not compared with that
source a second time when this page was written: the rules for moving a conversation between
providers, prompt caching beyond its two retention times, the account logins beyond their
names and files, the fields of `tau sessions --json`, and whether the RPC answers of the
Python version match Pi's field for field.
