# Files on disk

Everything Tau keeps is a file you can read. One file is yours to write; the rest Tau
manages.

## The Tau home: `~/.tau`

`TAU_HOME` moves it somewhere else.

| Path | Written by | What it is |
|---|---|---|
| `config.toml` | You | Your [settings](configuration.md). Tau reads it and never changes it. |
| `AGENTS.md` | You | Your instructions for every project. |
| `SYSTEM.md`, `APPEND_SYSTEM.md` | You | A replacement for, or an addition to, the system prompt. |
| `skills/`, `prompts/`, `themes/` | You | Your [skills, prompt templates](../guides/skills-and-prompts.md) and [themes](../guides/themes.md). |
| `state.json` | Tau | What Tau remembers between runs: the model used last, favorite models, the thinking level chosen for each model, the theme. |
| `local-models.json` | Tau | Last [llama.cpp inventory](../guides/local-models.md) and observed statuses, bound to one endpoint. No API key. |
| `providers.json` | Tau | Providers added with `tau login NAME --url URL`, such as a local OpenAI-compatible server: connection facts, model ids, the thinking levels the server reported and the words it takes for them, and the context each model was loaded with. The key lives in `credentials.json`. |
| `memory.md` | the [memory extension](../guides/memory.md) | Notes the agent keeps between sessions. One line each, plain text, folded into the system prompt. Only present when the extension is installed. |
| `background/` | the [background extension](../guides/extensions.md) | The whole output of every command it started, one file per command (`bg1.log`), written while it runs. Only present when the extension is installed. |
| `checkpoints/` | the [checkpoints extension](../guides/extensions.md) | One folder per session id, holding `index.jsonl` and a copy of every file `write` or `edit` changed, so `/undo` can put it back. The newest fifty only. Only present when the extension is installed. |
| `public-models.json` | Tau | Last complete [public catalog refresh](../guides/providers-and-models.md#refreshing-model-lists). Model facts and HTTP cache tags only. No credentials, account inventories or provider endpoints. It can be removed to go back to the shipped list. |
| `credentials.json` | Tau | Saved API keys and account logins. Readable by you only. It is not encrypted. |
| `trust.json` | Tau | [Trust decisions](../guides/project-trust.md) by directory. |
| `sessions/` | Tau | The [sessions](../guides/sessions.md), one directory per project. |
| `logs/provider-errors.jsonl` | Tau | One line per failed model request: the error and the provider's details, never the conversation. |
| `extensions/`, `bin/tau` | `tau install` | Installed [extensions](../guides/extensions.md): the list (`installed.json`), the clones of those that came from Git (`src/`), the generated crate (`host/`), the build (`target/`), and the `tau` that has them. |

Tau writes its files by replacing them whole, so a reader never sees half a file, and takes
a lock while it changes one, so several Tau processes can run at once. The lock files are
next to what they guard:

| Lock file | Guards |
|---|---|
| `.state.json.lock` | `state.json` |
| `.credentials.json.lock` | `credentials.json` |
| `.local-models.json.lock` | `local-models.json` |
| `.providers.json.lock` | `providers.json` |
| `.public-models.json.lock` | `public-models.json` |
| `trust.json.lock` | `trust.json` |
| `.oauth-<login>.lock` | The renewal of one account login, so that several Tau processes renew it in turn. If this file cannot be opened (it belongs to another user, say), Tau renews without it rather than fail the request, and two processes may then renew at once. |
| `sessions/.chosen-ids.lock` | The taking of a session id you chose with `--session-id`, so that two processes cannot both take it. |
| `.<session id>.jsonl.lock`, beside the session's file | One session's file, so that two Tau processes that use the same session write in turn. It appears the first time Tau reads or writes the session. |

The lock files are empty and stay where they are. They can be deleted while no Tau is
running.

Deleting `state.json` loses nothing but those conveniences. Deleting a session's file deletes
the session.

A file that cannot be read is not the same as a file that is empty, and the writers say which they
found. `state.json`, `credentials.json` and `extensions/installed.json` are **not** written over
when they are damaged: the command stops, names the file and what is wrong with it, and changes
nothing — for `installed.json` that means `tau install` will not forget the extensions already
recorded. `memory.md` is read as no notes when it cannot be understood and is never written over in
that state. Caches (`public-models.json`, `local-models.json`) are the exception on purpose: they
are rebuilt from the network, so a damaged one is simply replaced.

Outside the home there is one kind of file: when a command of the `bash` tool prints more
than a tool result keeps, the whole output goes to `tau-bash-<id>.log` in the system's
temporary directory, readable by you only, and the result names it. Tau does not delete
these files, and [`tau doctor`](cli.md) says how many are there and what they weigh, because
nothing else does and the directory is not one people list.

### A home shared with the Python version

This Tau and the Python version of Tau can use the same `~/.tau`. Each leaves alone what
only the other uses. Two files are written by both, `credentials.json` and `trust.json`, and
the table says what that means.

| File | What happens |
|---|---|
| `credentials.json` | The same format, so a login made with one works in the other. An entry this version does not understand is kept: its data goes back into the file unchanged, though the file as a whole is written anew at every save (names in order, indented). The Python version takes no lock on this file. If both versions save it at the same moment, for example when each renews the same login, the one that writes last wins and the other's change is lost; if a login stops working after that, log in again. |
| `trust.json` | The same format and the same lock file (`trust.json.lock`), so a decision made with one holds in the other, and neither writes while the other does. A file with anything in it that this version does not understand is not used and not rewritten: Tau then [trusts nothing](../guides/project-trust.md) and tells you. On macOS both versions record a directory under the spelling it has on disk, whatever letter case it was typed in; on Linux both record the path with its links resolved. On Windows the two spell a path differently (the Python version writes it in lower case), so there a decision made with one is not found by the other. |
| `sessions/` | Both versions keep a project's sessions in the same directory. This version lists and opens the Python version's sessions, with the names it gave them, and counts those it archived as archived. It never writes to those files and never moves them (it does put its own files beside them: its sessions, `.cache.json`, and a lock file for each session it has read): such a session continues in a copy, and Tau says so; `tau archive`, `tau unarchive` and `tau delete` refuse one and tell you to use the Python version: deleting would leave that version's `index.jsonl` listing a file that is not there. The Python version does not see sessions made here. Its `index.jsonl` and `archive.jsonl` files are read and never written; an id on one of them cannot be chosen for a new session here. Its `default.jsonl`, the session it calls a project's default, is listed under the id that version gives it (`default-` and the directory's name). One thing to know: the Python version names a project's directory after the path as you typed it, this version after the path as it is on disk. On a file system that ignores letter case, sessions the Python version made from a path typed in another case are in a directory of their own, which `tau sessions --all` lists and `tau sessions` does not. |
| `skills/`, `prompts/`, `SYSTEM.md`, `APPEND_SYSTEM.md` | Read by both, from the same places, the same way. |
| `AGENTS.md` | Read by both from the same places, with two differences. This version also takes `CLAUDE.md` in a directory that has no `AGENTS.md`. And the two find the top of a project differently, so the instruction files above the working directory can differ: the Python version starts at the nearest directory that has `.git`, `pyproject.toml`, `uv.lock`, `setup.py` or `package.json`; this version starts at the top of the Git repository, and outside a repository at the nearest directory that has `Cargo.toml`, `package.json`, `pyproject.toml`, `go.mod`, `setup.py`, `uv.lock` or `.hg`. |
| `providers.json`, `catalog.toml`, `settings.json`, `tui.json` | The Python version's settings. This version does not read them; its settings are in `config.toml`. `tau doctor` tells you when they are there. |
| `themes/*.json` | The Python version's themes. This version's are `themes/*.toml`. |
| `extensions/` | The Python version keeps Python extensions here; this version keeps its list of installed extension crates and their build here. Each ignores the other's. |
| `state/` | What the Python version's extensions remember (`state/extensions/`). This version does not read or write it; what it remembers is in `state.json`. |
| `logs/` | The Python version writes `logs/agent-calls.jsonl`, this version `logs/provider-errors.jsonl`. Each leaves the other's alone. |

## Shared with other agents: `~/.agents`

`~/.agents/AGENTS.md`, `~/.agents/skills/` and `~/.agents/prompts/` are read like their
counterparts in `~/.tau`. Tau writes nothing there.

## In a project

| Path | What it is |
|---|---|
| `AGENTS.md` (or `CLAUDE.md`) | [Instructions](../guides/project-instructions.md) for this project, in the root and in any directory below it. |
| `.tau/AGENTS.md`, `.agents/AGENTS.md` | More instructions. |
| `.tau/config.toml` | The project's own settings, read for `[extensions] off` only, and only once the project is trusted. Anything else in it is reported as not read. See [configuration](configuration.md#leaving-an-extension-out). |
| `.tau/skills/`, `.agents/skills/` | The project's skills. |
| `.tau/prompts/`, `.agents/prompts/` | The project's prompt templates. |
| `.tau/SYSTEM.md`, `.tau/APPEND_SYSTEM.md` | The project's system prompt files. |
| `.tau/themes/` | The project's themes. |

All of these are read only when you [trust the project](../guides/project-trust.md). Tau
writes nothing into a project by itself; what the agent writes with its tools is another
matter.

## Session files

```text
~/.tau/sessions/<project>-<hash>/<session id>.jsonl
```

The directory name is made from the project's path, with a short hash so that two paths never
share one. `.cache.json` in it only speeds up listing and can be deleted. `archive/` holds
archived sessions.

A session file is JSON Lines. The first line describes the session:

```json
{"type":"session","version":2,"id":"0b6d4c1e-...","createdAt":1796062221293,"cwd":"/home/me/code/myproject"}
```

Every other line is an entry:

```json
{"id":"b846bf9e7aa443c3","parentId":"a03e2b3ac68f454f","timestamp":1796062221296,"type":"message","message":{"role":"user","content":"write a greeting","timestamp":1796062221296}}
```

| Field | Meaning |
|---|---|
| `id` | The entry's id. |
| `parentId` | The entry this one follows; `null` for the first. Entries form a tree. |
| `timestamp` | Milliseconds since 1970. |
| `type` | What the entry records. The other fields depend on it. |

| `type` | Fields | Records |
|---|---|---|
| `message` | `message` | A [message](events.md#messages) of the conversation. |
| `custom_message` | `customType`, `content`, `display`, `details` | A message from an extension. |
| `model_change` | `provider`, `model` | The model in use from here on. |
| `thinking_level_change` | `thinkingLevel` | The thinking level from here on. |
| `compaction` | `summary`, `firstKeptEntryId`, `tokensBefore`, `usage`, `provider`, `model`, `responseProvider` | From here on, the summary stands in for everything before `firstKeptEntryId`. The last four say which request wrote the summary. |
| `branch_summary` | `summary`, `fromId`, `usage`, `provider`, `model`, `responseProvider` | The summary of a branch that was left at `fromId`. |
| `label` | `targetId`, `label` | A bookmark on another entry; a `null` label removes it. |
| `session_info` | `name` | The session's name. The latest one counts. In a copy of a session of the Python version, the first one also has `cwd` and `createdAt`: where and when that session was started. |
| `custom` | `customType`, `data` | Data of an extension. Never shown to the model. |

A field that has no value is left out of the line. Four are written as `null` instead:
`parentId`, `label`, `thinkingLevel` and `data`.

Rules that make the format robust:

- **Entries are only added.** Going back, compacting, renaming and bookmarking are new
  entries. No line is ever changed or removed.
- **The conversation is a path.** The active conversation is the path from the first entry to
  the last entry written. Other branches are still in the file.
- **Each write is one append.** A crash can at worst leave one unfinished last line. Tau skips
  a line it cannot read, says so, and loads the rest; the next write starts on a new line.

Tau also reads session files in the format of the Python version of Tau. Such a file has no
header line: its first entry is a `session_info` entry that says where and when the session
was started. Its fields are in snake_case and its times in seconds. Two more things are read
from old files only and never written: `replacesEntryIds` on a `compaction` entry, and
entries of type `leaf`, which are ignored. Tau does not add to a file of the Python version.
When you continue such a session, Tau copies it into a file of its own, with `parentSession`
naming the original, and continues there.
