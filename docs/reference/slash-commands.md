# Slash commands

A line that starts with `/` is a command. Commands work in the interface, in print mode
(`tau -p "/session"`) and over [RPC](rpc.md) (`run_command`). Commands that open a list to
choose from need the interface.

A command typed slightly wrong is answered with the one it resembled: `/resorces` says
"Did you mean /resources?" instead of sending the line to the model, and an extension's
commands are in the list of what it might have meant. A slash that opens a path is a sentence
about a file, and goes to the model as it always has.

A command that takes nothing says so when it is handed something: `/new take me back to the tests`
is refused, rather than starting a new session and dropping the rest of the sentence somewhere. Its
usage in `/help` is the rule — a command that reads what you typed shows a placeholder after its name.

`/help` prints this list.

## Sessions

| Command | Does |
|---|---|
| `/new` | Start a new session, with the same model. |
| `/resume [id or name]` | Resume a session by id, unique id prefix, or the name it was given, or browse, archive and restore sessions across projects. |
| `/tree` | Go back to an earlier point of this session. Nothing is deleted; the next message starts a new branch. |
| `/retry [what to do differently]` | Ask the last thing you said again, from just before it. Any text you add is put after the original as its own paragraph, so `/retry focus on the locks` re-asks the same question with that said. The answer you rejected stays in the tree; `/tree` shows it. |
| `/fork` | Copy this conversation into a new session and continue there. Prompts queued with `/later` stay in the session that asked for them: the fork says how many are waiting there and runs none of them. |
| `/later [prompt\|run [n]\|clear]` | Hand a prompt in now and have it run when this session is quiet: after the run that is going settles, oldest first, one prompt per settle and each as its own run. Without text it lists what waits, `run [n]` starts one now, and `clear` drops them. The queue is written to the session file, so a prompt handed in before Tau closes is still there when you come back — the session says how many wait and runs nothing until a settle or a `/later run`. An interrupt is a stop rather than a pause: what is queued keeps waiting. `/fork` copies the entries but not the obligation: the prompts run in the session that asked for them, and the fork says how many are waiting there. Also `/queue`. |
| `/label [text]` | Bookmark this point of the conversation; without text, remove the bookmark. |
| `/name <new name>` | Rename the current session. |
| `/export [--format html\|jsonl\|md] [--include-jsonl] [--include-system] [destination]` | Export the current session. |
| `/session` | Show the model, the context, token and cost totals, and the session's file. Also `/status`. |
| `/quit` | Exit Tau. Also `/exit`. |

## Context

| Command | Does |
|---|---|
| `/compact [instructions]` | Summarize older conversation to free room. The instructions tell the summarizer what to pay attention to. |
| `/system` | Show the active system prompt and where each part comes from. |
| `/context [browse]` | Show the project instruction files in use, broadest first, with about how much each one takes and the total. With `browse`, open their contents in the interface. |
| `/resources` | List the skills and prompt templates that loaded, each with about what it costs and when, the instruction total, and what was wrong with any that did not load. When the run was given a harness, it is named first with what its always-on files cost. |
| `/harness [DIR \| diff DIR]` | Show the harness this session was built from — every component, what it costs, when the cost is paid, and what is wrong with it. Name a directory to read one that is not mounted; `diff DIR` compares the mounted one with it. See [harness components](../guides/harness-components.md). |
| `/reload` | Read skills, prompt templates, instruction files and extensions again. |
| `/trust [yes\|no\|forget]` | Show or change whether this project's own files are loaded. |

## Models

| Command | Does |
|---|---|
| `/model [provider/model]` | Switch model, directly or from a list. |
| `/local [action]` | Show [local models](../guides/local-models.md), or run `status`, `refresh`, `search QUERY`, `use MODEL`, `load MODEL`, `unload MODEL`, `download OWNER/REPO[:QUANT]`, or `cancel-download MODEL`. Router changes require confirmation. |
| `/favorites` | Choose the models that Ctrl+P steps through. Also `/scoped-models`. |
| `/thinking [level]` | Show or set the thinking level. Also `/think`. |
| `/login [provider]` | Connect a provider with an account login or an API key. |
| `/logout [provider]` | Remove the saved credentials of a provider. |

## Tools, skills and prompts

| Command | Does |
|---|---|
| `/tools` | Browse the tools the agent can use, where each comes from, and what each costs the model on every request. |
| `/skills` | Browse the skills and put one into the prompt. |
| `/skill:<name> [request]` | Send a skill's text, with your request, as a message. |
| `/prompts` | Browse the prompt templates. |
| `/<template> [arguments]` | Send a [prompt template](../guides/skills-and-prompts.md). |

## The interface

| Command | Does |
|---|---|
| `/help` | List the commands. Also `/?`. |
| `/find <words>` | Search this conversation and go to the thing that said it. Every word has to be in one thing said; thinking and tool output are searched as well as answers, and each row says which it found. |
| `/hotkeys` | Show the keys. |
| `/theme [name]` | Switch theme, directly or from a list. |
| `/sidebar` | Show or hide the sidebar. |
| `/copy [n]` | Copy an answer to the clipboard, in terminals that let programs set it. Without a number the last answer; `/copy 2` the one before it, counting back through this conversation. The note that comes back says which one went, because the clipboard cannot show it. A number nobody has — or anything that is not a number — is refused: the wrong text on a clipboard is found out later, somewhere else. |
| `/edit <template> [arguments]` | Expand a [prompt template](../guides/skills-and-prompts.md) and put it in the input to change before you send it. Print mode prints it instead. |

## Shell commands

Not slash commands, but typed in the same place:

| Input | Does |
|---|---|
| `!command` | Run a shell command. The command and its output become part of the conversation, so the model sees them on its next turn. |
| `!!command` | Run a shell command and keep it out of the model's context. It is still saved in the session. |

## From extensions

Extensions can add commands. `/help` lists them under "From extensions", and they complete
like the built-in ones. A command of an extension cannot take the name of a built-in command.
The [search](../guides/extensions.md) example, once installed, adds `/search <pattern> [path]`,
which looks for plain text in the project and answers without a request to the model. The
[checkpoints](../guides/extensions.md) example adds `/undo [--force] [count]` and
`/checkpoints [prune]`, which put back what `write` and `edit` changed and clear the copies
of sessions that no longer exist. Both name the word they could not read and do nothing instead of
guessing at it — a grace period misread as a different number is a prune that deletes the wrong
files. The
[plan-mode](../guides/extensions.md) example adds `/plan [on|off]`, which holds `write` and `edit`
back while the model works out what it would do. The
[budget](../guides/extensions.md) example adds `/budget [$2.50 | 2m | off]`, which limits what a
session may spend and holds the doing tools back when it is spent. The
[changes](../guides/extensions.md) example adds `/changes [text]`: the files this session wrote or
edited, in the order they were first touched, saying which attempts failed. The
[git-context](../guides/extensions.md) example adds `/git`, which says which repository the session
is in, in the same words the model was given, and `/git diff`, which shows the changes themselves to
the person and not to the model.
