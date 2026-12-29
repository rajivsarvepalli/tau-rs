# Command line

```text
tau [OPTIONS] [PROMPT]...
tau <COMMAND>
```

With no command, `tau` opens the interactive interface. With `-p`, with `--mode`, or when its
input or output is not a terminal, it runs the prompt and exits
([print mode](../guides/print-mode.md)).

## Options

### What to run

| Option | Meaning |
|---|---|
| `[PROMPT]...` | The prompt. In the interface it is sent as the first message. In print mode, what is piped in is put before it. A prompt that begins with `/` or `!` is a command; what is piped in never is. |
| `-p`, `--print` | Answer the prompt and exit. |
| `--mode <MODE>` | Run without the interface: `text` (only the final answer), `json` (every event as a JSON line), `transcript` (the answer as it streams, tool calls on standard error), `rpc` ([commands on standard input](rpc.md)). |
| `--cwd <DIR>` | The working directory for the session and its tools. Default: the current directory. |
| `--max-turns <N>` | Stop the agent after this many model requests in one run. At least 1. |
| `--timeout <SECONDS>` | Stop the run after this many whole seconds: what the agent had done is saved, the line says the limit was reached, and the status is 124 — the one `timeout(1)` gives a command that outlived its limit, so a script can tell "too slow" from "Ctrl+C" (130). Print mode only: the interface has no deadline, and RPC mode keeps a session its client is still using. |
| `--export <SESSION>` | Export a session and exit, as `tau export` does. A path after it is where to write. |
| `-o`, `--output <PATH>` | Write the answer to this file instead of to standard output. Print mode only. The file is created; one that already exists is left alone and the run does not happen, so a rerun cannot quietly replace notes — `--force` says it may. A directory that is not there is answered before the model is asked anything. |
| `--force` | Let `--output` replace a file that already exists. |
| `--auto-compact-threshold <TOKENS>` | Summarize older conversation once the context is above this many tokens, for this run. See [context](../guides/context.md). |
| `--no-auto-compact` | Do not summarize older conversation during this run, however full the context gets; `/session` says `Automatic compaction: off`. A run that fills up then stops rather than quietly losing detail, and `/compact` still works when you decide what to keep. Cannot be combined with `--auto-compact-threshold`, which says something else about the same pressure. |

### Which session

| Option | Meaning |
|---|---|
| `-c`, `--continue` | Continue the most recent session of this directory. |
| `-r`, `--resume <SESSION>` | Resume a session by id, unique id prefix, or the name it was given, or path to its file. Something with a `/` in it, or that ends in `.jsonl`, is a path; anything else is tried as an id first and then as a name, so a session called `Payments retry` opens without looking up its id. `--session` is the same. |
| `--no-session` | Do not save this session. |
| `--session-id <ID>` | The id for the new session, for a script that needs to know it: letters, digits, `-`, `_` and `.`. The session's file is created at once, and it is an error if a session with this id exists, in any project. Not with `--no-session`: nothing holds the id of a session that is not saved. |
| `--new-session` | Start a new session. That is what happens anyway; the option is for scripts that say so. |

### Which model

| Option | Meaning |
|---|---|
| `--provider <NAME>` | The provider to use. |
| `-m`, `--model <MODEL>` | The model: a model id, or `provider/model`. |
| `-t`, `--thinking <LEVEL>` | The thinking level for this run: `off`, `minimal`, `low`, `medium`, `high`, `xhigh` or `max`. It must be one the model has. |
| `--offline` | Use the network for model requests only: providers are not asked about their models. `TAU_OFFLINE=1` does the same. |

### What the agent gets

| Option | Meaning |
|---|---|
| `--system-prompt <TEXT_OR_PATH>` | Replace the system prompt with this text, or with the contents of this file. A value that reads as a path (`./notes.md`, `~/p.txt`) and is not a file is used as the text, and says so on standard error: reading a file is opportunistic, so a typo is not an error. |
| `--append-system-prompt <TEXT_OR_PATH>` | Add text, or the contents of a file, to the system prompt. Can be given more than once. The same note about a missing file applies, naming this flag. |
| `--harness <DIR>` | Mount this [harness](../guides/harness-components.md) for the run: its `system-prompt.md` becomes the prompt, its guardrails, memory and tool guidance go in as standing sections ahead of anything appended, its `skills/` outrank yours, its `scripts/` are offered to the agent to run, and its `plugin/` files declare the extensions the run is expected to have. A directory that is not there stops the run; one that is merely incomplete runs, and says in `/resources` what it could not mount. `tau harness validate` checks a directory before you point a run at it. |
| `--tools <NAMES>` | Allow only these tools, comma separated: `--tools read,bash`. A name that is no tool is an error. |
| `--no-tools` | Give the agent no tools. |
| `--no-skills` | Do not load skills. |
| `--no-context-files` | Do not read `AGENTS.md` instruction files. |
| `--no-extensions` | Run without extensions. |
| `--without-extension NAME` | Leave one named extension out of this run, by the name `tau extensions` shows. Repeatable. A name that matches nothing in this build is a warning. See [configuration](configuration.md#leaving-an-extension-out). |
| `--only-extension NAME` | Use this extension and no others, by the name `tau extensions` shows. Repeatable. It narrows what this build has and can never add to it; a name that matches nothing is a warning, and the run uses none of them. See [configuration](configuration.md#leaving-an-extension-out). |
| `-a`, `--approve` | Trust this project's own instructions, skills and prompts for this run. |
| `--no-approve` | Do not load them for this run. `-na` is the same. |

`-h`, `--help` prints the help. `-v`, `-V` and `--version` print the version.

## Commands

| Command | Does |
|---|---|
| `tau sessions [--all] [--archived] [--query <words>] [--older-than <DAYS>] [--json]` | List the sessions of this directory, newest first: id, last change, messages, model, name. `--all` for every project, `--archived` for the archived ones. `--query` narrows the list to sessions where every word appears in one thing said, and prints the line it was found in under each row, best match first: a bookmark, then a name, then what was said, then what only scrolled past; the phrase as typed before its words scattered through one message; and a session that returns to the subject before one that touches it once, worth two at most. A tie stays newest-first, and [sessions](../guides/sessions.md) gives the rule. `--older-than <DAYS>` keeps the sessions whose file last changed more than that many whole days ago; at least 1. |
| `tau usage [--all] [--archived] [--days <N>] [--by model\|day\|project] [--json]` | Add up what the saved sessions spent: answers, tokens and estimated cost, one row per model (the default), per local day, or per project, with a total. The figures are what each provider reported in the session files, priced with the catalog this `tau` has; a model with no price shows `unknown`, and the total then shows no figure rather than one that left those answers out. A fork is not billed twice: `/fork` copies its parent's entries with their ids, and each id counts once. Work with no file of its own is counted from custom entries the session that asked for it kept — a child run recorded by an extension — and the report says how many answers came that way. Reads every session file in the scope, so it is slower than listing them. See [sessions](../guides/sessions.md#what-it-cost). |
| `tau archive <SESSION>` | Hide a session of this directory from the lists without deleting it. The session is an id, the beginning of one, or the name it was given; a name that fits two of them is refused with both ids, and nothing moves. |
| `tau unarchive <SESSION>` | Bring an archived session back, named the same way. Nothing is replaced: if a file of that name is in the way, it stays and the command fails. |
| `tau delete <SESSION> [--yes] [--archived]`, or `tau delete --older-than <DAYS> [--yes] [--archived]` | Delete a session's file for good, and say how much it freed. Prompts still queued with `/later` are named where they are counted, before the asking and in the report, because they were never asked. The session is an id, a unique id prefix, the name it was given, or a file. Without `--yes` the command asks, and with no terminal to ask in it refuses. With `--older-than <DAYS>` it takes a group instead: every session of this directory whose file last changed more than that many whole days ago. A group is listed and left alone unless `--yes` is given, because a prompt in front of forty files gets a yes that means nothing; each one then goes the way a single one goes, and the line closes with how much was freed. A session written by the Python version is never deleted by either form: that version keeps an index of the folder and would go on listing a file that is not there, so the single delete refuses it and the group names it as left alone without failing. See [sessions](../guides/sessions.md#a-group-at-a-time). |
| `tau rename <SESSION> <NAME…>` | Name a session from outside it, saved or archived. The name is written as another line in the session's own file, so nothing already there is rewritten; a session of the Python version is left alone, because it cannot read what this appends. Words after the session are the name, so it needs no quoting. |
| `tau export <SESSION> [DESTINATION] [--format html\|md\|jsonl] [-o, --output PATH] [--include-jsonl]` | Export a session. The session is an id, a unique id prefix, or a file. The destination is the second argument or `--output`. Without `--format`, the extension of the destination decides, and HTML is the default. `--include-jsonl` adds a download of all entries to the HTML. |
| `tau models [--provider NAME] [--all] [--probe] [--json]` | List models: of the providers that are ready, of one provider, or of all. `--probe --provider NAME` asks that server what its models can do (thinking levels, context) and prints the lines that answer would fill in; it changes nothing. |
| `tau update [--models] [--offline]` | Refresh public model facts from models.dev and NVIDIA with `--models`. Prints changes to the cache. `--offline`, `TAU_OFFLINE=1`, or `offline = true` refuses the refresh. Without `--models`, explains that this build has no release updater and exits without using the network. |
| `tau local [ACTION] [TARGET] [--yes] [--offline]` | Discover and manage models at your configured [llama.cpp server](../guides/local-models.md). Defaults to cached `status`. Also accepts `refresh`, `search`, `load`, `unload`, `download`, and `cancel-download`. `setup` is an interactive, terminal-only guided connection/model-list check with an optional confirmed download; it does not install or start the server or rewrite `config.toml`. `--yes` confirms a mutation in a script and skips setup's final confirmation. |
| `tau providers [--json]` | List providers and whether they are ready to use. |
| `tau login [PROVIDER] [--api-key] [--url URL] [--model ID] [--thinking LEVELS] [--thinking-format FORMAT]` | Connect a provider with an account login or an API key. Without a provider, Tau lists them and offers to add a local server. `--api-key` saves a key even when the provider also has an account login. `--url URL` adds a new OpenAI-compatible provider served at that URL under the name PROVIDER; Tau asks the server what it serves, so `--model` is only needed for a server that does not answer. Repeat `--model` for more than one. `--thinking` lists the thinking levels the server offers (for example `low medium high`) and stands in for what the server says, and `--thinking-format` names how to send the choice (`openai`, `qwen`, `qwen-chat-template`, `deepseek`, `openrouter`, `zai`, `together`). |
| `tau logout <PROVIDER>` | Remove the saved credentials of a provider. |
| `tau trust [yes\|no\|forget] [--cwd DIR]` | Show or change whether a project's own files are loaded. |
| `tau doctor` | Check the installation: paths, configuration, credentials, sessions, extensions, and files that are there but cannot be used — which the writers refuse to overwrite, and which are named here so you hear it before an install or a login stops. The sessions are read and not only counted, so a file that holds nothing — a write that died halfway, one emptied by hand — is named even though no listing shows it; lines that are not entries this Tau reads are counted as well, and are not by themselves something to fix. Exits with 1 when something needs attention. |
| `tau install [SOURCE] [--force]` | Build a `tau` that includes an [extension](../guides/extensions.md): a directory, or a Git repository given by its address, as `git:host/owner/repo`, or as `github.com/owner/repo`, with `@tag`, `@branch` or `@commit` at the end to pin it. Without a source, rebuild. `--force` replaces an extension installed under the same name from somewhere else. |
| `tau uninstall <NAME>` | Remove an installed extension and rebuild. |
| `tau extensions [--json]` | List the installed extensions and the ones in the running `tau`, and what each one costs the model: every tool it registers with its estimated size, and the prompt text extensions add that no tool carries. A tool is sent on every request of every session that has the extension, whether or not the model ever calls it, so this is the number to look at before installing a sixth one. |
| `tau harness [ACTION] [DIRECTORY] [OTHER] [--out DIR] [--label NAME] [--model ID] [--max-turns N] [--timeout SECONDS] [--editor-model ID] [--editor-turns N] [--editor-timeout SECONDS] [--rounds N] [--parallel K] [--keep-going] [--library DIR] [--library-entries N] [--learn] [--no-adopt] [--select] [--json]` | Read a [harness](../guides/harness-components.md): `components` (the default) lists every component, how it reaches the model and what the always-on files cost; `validate` reports what cannot work — a script named but not there, a skill nothing will open, a plugin that names no extension, a directory with no components — and exits 1 on any of those; `diff` lists the files that differ and the change in always-on bytes; `run` runs a task directory under a harness and leaves the record; `improve` runs one contrastive step (a reference run, proposals per axis, a probe each, a composition, a successor) — `--parallel K` widens all three: K reference runs, K proposals per axis, and K independent compositions each handed the whole pool and writes `step.json` and `step.md`, keeping the successor in the library as this task's adopted harness when `--library` names one; `--no-adopt` keeps the step from filing that tree, and `--select` adds a blind final comparison over the executed states (their artifacts only, ids hashed, one read tool) whose winner becomes the harness `adopt` takes; `library [DIR] [SLUG]` lists an improvement library — marking the entries that ship a harness tree — or prints one entry and the files its tree holds (with no directory, the one
       `improve --library` would use); `init` writes a skeleton. With no directory, the `harness` directory here is read, or the current directory when that is itself a harness. A first word that names a directory is read as a directory, so `tau harness A B` compares two. For `run` and `improve` the first directory is the task and the second the harness, which defaults to `harness` inside the task: `--out` is where the workspaces go (default `runs` in the task directory, `steps` for `improve`), `--label` names this run's workspace (default: the harness's name), `--model`, `--max-turns` and `--timeout` bound a task run as the same flags bound a session, and `--editor-model`, `--editor-turns` (24) and `--editor-timeout` (900) bound the proposing and composing sessions. Exit status is 1 unless the last run finished on its own. `components`, `validate`, `diff` and `init` use no model, no session and no network; `run` and `improve` use the model your settings name, and `TAU_FAKE_PROVIDER` scripts it. See [harness components](../guides/harness-components.md). |
| `tau completions <SHELL>` | Print the completion script for `bash`, `elvish`, `fish`, `powershell` or `zsh` on standard output, to be put where that shell reads it. See [shell completion](#shell-completion). |

## Shell completion

`tau completions <SHELL>` writes a completion script to standard output and does nothing else: no
configuration is read, no provider is contacted, no session is opened. The script is generated from
the same definitions that parse this command line, which is the only reason to have the command
rather than a script in a dotfile. A copied script keeps saying what some older Tau took until the
day it is wrong, and nothing tells you.

The script is not something you run. The shell loads it by name when it starts, so it has to be a
file in a place that shell looks at, under the name that shell wants:

```bash
mkdir -p ~/.local/share/bash-completion/completions
tau completions bash > ~/.local/share/bash-completion/completions/tau
```

```zsh
mkdir -p ~/.zfunc
tau completions zsh > ~/.zfunc/_tau
# `.zshrc` has to have the directory on `fpath` before `compinit` runs:
#   fpath=(~/.zfunc $fpath)
#   autoload -Uz compinit && compinit
```

```fish
tau completions fish > ~/.config/fish/completions/tau.fish
```

```powershell
# PowerShell: a file, because it begins with `using namespace`, which is only legal at the top of
# one. Load that file from $PROFILE:
tau completions powershell > $HOME\Documents\PowerShell\tau-completions.ps1
#   . $HOME\Documents\PowerShell\tau-completions.ps1
```

Two things to know about the zsh one. The file must be named `_tau`, because that is how zsh matches
a completion to the command it completes; and `source`ing it from `.zshrc` does nothing useful, since
the script ends by *calling* its function, which is only meaningful inside a completion. A `compinit`
run with `-C` — which is what Oh My Zsh does — keeps the index it already wrote and does not look for
a file that appeared since, so after installing one, drop the index once (`rm -f ~/.zcompdump*`) and
open a new shell.

What Tab offers afterwards is the command line this `tau` has: every command, every option, the
values of the options that have a fixed set (`--mode`, `--by`), and — where an option takes a value
the generator cannot know — a file name. That last one is only useful when the value is a path, so the
arguments say which they are: `--cwd` offers directories, `--output` and an export destination offer
files, and `--provider`, `--model` and a thinking level offer nothing rather than a folder full of
words that cannot be what you meant. A session argument is the exception worth knowing about:
`tau export <TAB>` offers files, because a session is named by the path of its file as readily as by
its id. Regenerate the file after an update, because a
release that adds an option does not add it to a script written before it. Extensions change nothing
here: they add tools and slash commands, not arguments.

## Exit status

| Status | Meaning |
|---|---|
| 0 | Success. |
| 1 | The model request failed, a command failed, or Tau could not start. The reason is on standard error. |
| 2 | The command line was not understood. |
| 129, 143 | The interface was left because the terminal was closed (129) or the process was asked to end (143). The terminal is given back and the session is closed first. |
| 130 | Interrupted. In print mode, with Ctrl+C: the first one stops what Tau is doing and lets it end; one after that exits at once. In the interface, by an interrupt signal from another program (Ctrl+C is a key there): Tau leaves as for 143. |
| 141 | A listing was piped into a program that stopped reading, as in `tau models --all \| head -3`. Tau ends quietly. A print-mode run is not ended by this, nor by a standard error that nobody reads: it goes on and is saved. |

## Environment

| Variable | Meaning |
|---|---|
| `TAU_HOME` | Tau's home directory, instead of `~/.tau`. It must be an absolute path; an empty value is the same as not setting it. |
| `NO_COLOR` | When set, print mode writes no colors. Colors are only written when standard error is a terminal and `--output` is not in play, either way. The interface is not affected: its colors come from the theme. |
| `HOME`, `USERPROFILE` | Where `~/.tau` and `~/.agents` are looked for when `TAU_HOME` is not set: `HOME` on Unix, `USERPROFILE` on Windows. An empty `HOME` on Unix means `/`, as it does for the shell. |
| `TAU_OFFLINE` | Set it to anything except an empty value, `0`, `false` or `no`, for what `--offline` does. |
| `LLAMA_BASE_URL`, `LLAMA_API_KEY` | The local llama.cpp server and its optional key. See [local models](../guides/local-models.md#connect-and-choose-a-model). |
| `TAU_OAUTH_CALLBACK_HOST` | The address an account login binds its callback to, instead of `127.0.0.1`. For the machine where the browser is not local: WSL2, a container, a remote host. See [when the browser is not on this machine](../guides/providers-and-models.md#when-the-browser-is-not-on-this-machine). |
| `TAU_BROWSER_EXECUTABLE` | The Chrome or Chromium to start for the [browser example extension](../guides/extensions.md), when no browser is found on `PATH`. |
| `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, `NO_PROXY` | The proxies model requests, logins and catalog refreshes go through, and the hosts that skip them. Each is also read in lowercase, and the system's own proxy settings are used on macOS and Windows. See [through a proxy](../guides/providers-and-models.md#through-a-proxy). |
| `PATH` | Searched for `bash` by the `bash` tool. Where there is no `bash`, the system shell answers: `cmd.exe` on Windows, `/bin/sh` elsewhere. |
| `TAU_SOURCE` | The Tau source tree `tau install` builds against, when it is not where your `tau` was built. |
| `TAU_NO_HANDOVER` | When set, `tau` does not start the build that `tau install` made. Set it while working on Tau itself: a build in `target/` and the installed one can carry the same version and different commands, and a command the installed build has never heard of is not an error there — it is a prompt, and it is sent to the model. |
| `TAU_ALLOW_GRADING_MATERIAL` | Set to `1` to let a task or harness directory contain a file that reads like the answer to its own grading — `answer_key.json`, `rubric.md`, a `verdict` — and open it anyway. Unset means no session is handed such a directory: the improvement loop compares runs against each other, and a mark scheme in the same folder turns that into copying. `0` means no. |
| `TAU_FAKE_PROVIDER` | The path of a JSON script of model answers. Tau then runs without a real model; see [testing](../internals/testing.md). |
| `TAU_PYTHON_SOURCE` | A checkout of the Python version, for regenerating the reference fixture the difference tests run against; see [testing](../internals/testing.md). |
| `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, ... | API keys. `tau providers` shows the variable each provider reads. |
| `AWS_PROFILE`, `AWS_REGION`, `AWS_ACCESS_KEY_ID`, ... | AWS credentials and region for [Amazon Bedrock](../guides/providers-and-models.md#amazon-bedrock). |
