# RPC

`tau --mode rpc` lets another program drive a session: an editor plugin, a web interface, a
test harness. The program writes commands to Tau's standard input and reads responses and
events from its standard output, one JSON object per line.

```text
-> {"id": 1, "type": "prompt", "message": "What does this repository do?"}
<- {"type": "response", "command": "prompt", "success": true, "id": 1, "data": {"outcome": "started"}}
<- {"type": "agent_start"}
<- {"type": "turn_start"}
<- ...
<- {"type": "agent_end", "messages": [...], "willRetry": false}
<- {"type": "agent_settled"}
```

The session is opened with the same flags as any other mode: `tau --mode rpc --model
anthropic/claude-sonnet-5 --cwd ~/project -c`.

## The protocol

- A command is an object with a `type`. An `id` is optional; the response carries it back.
- Every command gets exactly one response:
  `{"type": "response", "command": <type>, "success": true, "data": ...}` or
  `{"type": "response", "command": <type>, "success": false, "error": "..."}`.
  A line that is not a JSON object gets a response with `"command": "parse"`, and so does a line
  that is not UTF-8 or is longer than 16 MB; neither ends the session.
- Everything else Tau writes is an [event](events.md), as it happens.
- Commands run one at a time, in the order they arrive. `abort`, `abort_bash`, `steer`,
  `follow_up` and `extension_ui_response` are handled at once, also while another command is
  still running.
- `prompt` is answered when the run has started. The run's events follow; `agent_settled`
  marks the end.
- When standard input ends, Tau finishes the commands it has, stops the agent and exits. The
  last line it writes is the `session_shutdown` event.
- A session that has closed takes nothing more. A `steer` or `follow_up` sent while the
  server changes to another session reaches the one that is being left: the run it starts
  is stopped when that session closes, and once it has closed the command is answered with
  an error. Wait for the response to `new_session`, `switch_session` or `fork` first.

Project files that need [trust](../guides/project-trust.md) are loaded only when the project
was trusted before or `--approve` is given: RPC mode does not ask.

## Commands

### Talking to the agent

| Command | Fields | Response data |
|---|---|---|
| `prompt` | `message`; `streamingBehavior` (`"steer"` or `"followUp"`), needed while the agent is running; `images` (a list of `{"type": "image", "data": <base64>, "mimeType": ...}`) | `outcome`: `"started"`, `"queued"`, or `"handled"` (an extension dealt with the input; `message` may say something) |
| `steer` | `message` | As `prompt`. The agent reads the message after its current step. |
| `follow_up` | `message` | As `prompt`. The message runs when the agent would otherwise stop. |
| `abort` | | Stops the run. It still ends with `agent_end` and `agent_settled`. |
| `bash` | `command`; `excludeFromContext` | `command`, `output`, `exitCode`, `cancelled`, `addedToContext`. Runs a shell command as the user, like `!` and `!!`. |
| `abort_bash` | | Stops that shell command. |
| `run_command` | `text`: a slash command, as typed | `output`, or an `action` only a frontend can carry out (`quit`, `copy`, `login`, `open_picker`, ...) — `copy` carries the `text` and the `note` saying which answer it was, or the new session after `/new`, `/resume` and `/fork` |

### Reading state

| Command | Response data |
|---|---|
| `get_state` | `model` (`provider`, `id`, `name`, `contextWindow`, `contextWindowSource`, `supportsImages`), `thinkingLevel`, `isStreaming`, `sessionId`, `sessionFile`, `sessionName`, `cwd`, `autoCompactionEnabled`, `messageCount`, `pendingMessageCount`, `contextTokens`, `contextWindow` |
| `get_messages` | `messages`: the conversation as the agent holds it |
| `get_entries` | `entries`: every entry of the session file, all branches; `leafId`: where the conversation is. With `since` (the id of an entry you have), only the entries written after it; an id that is not in the session is an error. |
| `get_tree` | `rows`: the session tree for display, each with `entryId`, `title`, `indent`, `active`, `onActivePath`, `isToolCall`, `label` |
| `get_last_assistant_text` | `text` |
| `get_fork_messages` | `messages`: the user's messages in the conversation, each with `entryId` and `text`: the points a client can offer to `fork` or `branch` from |
| `get_session_stats` | `stats` (turns, tool calls, tokens, estimated cost), `contextTokens`, `contextWindow` |
| `get_commands` | `commands`: built-in and extension commands, prompt templates and skills, each with `name`, `description`, `source`; built-in and extension commands also include `usage` and `aliases` |
| `get_available_models` | `models`: each with `provider`, `providerName`, `model`, `name`, `usable`, `favorite`, `current`, `unlisted` (the current model is kept visible after leaving the list). No network discovery is started. |
| `get_available_thinking_levels` | `levels`, `current` |

### Changing the session

| Command | Fields | Response data |
|---|---|---|
| `set_model` | `provider`, `modelId` | `model` |
| `cycle_model` | `reverse` | `model`, or null when there is no other favorite |
| `set_thinking_level` | `level` | `level` |
| `cycle_thinking_level` | | `level` |
| `compact` | `customInstructions` | `summary`, `tokensBefore`, `estimatedTokensAfter`, `replacedEntryCount`, `firstKeptEntryId` |
| `set_auto_compaction` | `enabled` | |
| `set_session_name` | `name` | `name` |
| `set_label` | `entryId`; `label` (absent removes it) | `entry` |
| `branch` | `entryId`; `summarize`; `customInstructions` | `message`, `inputPrefill`: goes back to an earlier entry |
| `reload` | | `summary` |
| `export` | `format` (`html`, `md`, `jsonl`); `path`; optional `includeJsonl` and `includeSystem` (HTML only) | `path`, optionally `warning` when the export needs review before sharing. Clients written for Pi can send it as `export_html` with `outputPath`. |

### Changing to another session

Each of these makes another session the one the server talks to. The response has its
`sessionId`, `sessionFile` and `messageCount`, and events come from it from then on. The
session that is left closes: its `session_shutdown` event comes before the response.

| Command | Fields |
|---|---|
| `new_session` | |
| `switch_session` | `sessionId` (or a unique prefix), or `sessionPath` |
| `fork` | `entryId`: copy the conversation up to this entry; absent copies it as it is |

## Questions from extensions

An extension can ask the user something. Over RPC the question arrives as

```json
{"type": "extension_ui_request", "id": "ui-1", "method": "select", "title": "Which database?", "options": ["SQLite", "Postgres"]}
```

and the client answers with

```json
{"type": "extension_ui_response", "requestId": "ui-1", "value": 1}
```

| `method` | Fields | `value` in the answer |
|---|---|---|
| `select` | `title`, `options`, `allowTyped` | The index of the chosen option, or the text the person typed instead of taking one. |
| `confirm` | `title`, `message` | `true` or `false`. |
| `input` | `title`, `placeholder` | The text. |

Answer with `"value": null` when the user dismissed the question.

A `select` with `"allowTyped": true` is a question whose person may answer in their own words —
`ask_user_question` asks that way. Send a number to choose an option, a string to answer with your
own words, or `null` for nobody answered. A client that ignores the text and answers with an index
is not wrong: the request is still a choice list.

## A client in a few lines

```python
import json, subprocess

tau = subprocess.Popen(["tau", "--mode", "rpc", "--no-session"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
tau.stdin.write(json.dumps({"type": "prompt", "message": "Say hello."}) + "\n")
tau.stdin.flush()
for line in tau.stdout:
    event = json.loads(line)
    if event["type"] == "message_update" and event["assistantMessageEvent"]["type"] == "text_delta":
        print(event["assistantMessageEvent"]["delta"], end="", flush=True)
    if event["type"] == "agent_settled":
        break
tau.stdin.close()
```
