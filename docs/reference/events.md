# Events

Everything a frontend knows about a session, it learns from events. The interface, print
mode, RPC clients and extensions all read the same stream; none of them reaches into the
agent.

In Rust the type is `tau_coding::SessionEvent`, read from `CodingSession::subscribe()`. As
JSON (`tau --mode json`, [RPC](rpc.md)) every event is one object with a `type` and camelCase
fields.

## One run

A run is what happens between your prompt and the agent stopping. This is a run in which the
model calls one tool and then answers:

```text
agent_start
  turn_start
    message_start      role: user
    message_end        role: user
    message_start      role: assistant
    message_update     thinking_start, thinking_delta ..., thinking_end
    message_update     toolcall_start, toolcall_delta ..., toolcall_end
    message_end        role: assistant
    tool_execution_start
    tool_execution_update ...
    tool_execution_end
    message_start      role: toolResult
    message_end        role: toolResult
  turn_end
  turn_start
    message_start      role: assistant
    message_update     text_start, text_delta ..., text_end
    message_end        role: assistant
  turn_end
agent_end
agent_settled
```

A *turn* is one model response and the tool calls it asked for. The run goes on with another
turn for as long as the model calls tools.

`agent_settled` is the one signal for "Tau is idle". It comes after everything a run can
bring with it: compaction, a retry, the session's name, queued messages that started another
run. Wait for it, not for `agent_end`.

Starts and ends pair up, whatever happens. A run that is interrupted, that hits its turn
limit, or that Tau itself fails in still ends every message, tool, turn, compaction and retry
it began, and then ends with `agent_end`. A frontend that shows something as "in progress"
between a start and its end is never left showing it.

## The agent's events

| Event | Fields | Meaning |
|---|---|---|
| `agent_start` | | A run began. |
| `agent_end` | `messages`, `willRetry` | The run is over. `messages` are the messages it added. `willRetry` says the session is about to recover from a failure and run again. |
| `turn_start` | | A turn began. |
| `turn_end` | `message`, `toolResults` | The turn's assistant message and the results of its tool calls. |
| `message_start` | `message` | A message began. |
| `message_update` | `assistantMessageEvent` | A step of the assistant message that is streaming. See below. |
| `message_end` | `message` | The message is complete and part of the conversation. This is when it is saved. |
| `tool_execution_start` | `toolCallId`, `toolName`, `args` | A tool began to run. |
| `tool_execution_update` | `toolCallId`, `toolName`, `args`, `partialResult` | Progress of a running tool, for example the output of a command so far. |
| `tool_execution_end` | `toolCallId`, `toolName`, `result`, `isError` | The tool finished. `result.content` is what the model sees; `result.details` is structured data for frontends, such as a diff. |
| `provider_retry` | `attempt`, `maxAttempts`, `delayMs`, `message` | A request failed and is about to be sent again. |

### Streaming steps

`assistantMessageEvent` has its own `type`. A response is made of blocks, each at a
`contentIndex`: text, thinking and tool calls.

| Step | Fields |
|---|---|
| `text_start`, `thinking_start` | `contentIndex` |
| `text_delta`, `thinking_delta` | `contentIndex`, `delta`: the new text |
| `text_end`, `thinking_end` | `contentIndex`, `content`: the whole text of the block |
| `toolcall_start` | `contentIndex`, `toolCallId`, `toolName` |
| `toolcall_delta` | `contentIndex`, `delta`: a fragment of the call's JSON arguments |
| `toolcall_end` | `contentIndex`, `toolCall`: the complete call |

In Rust, every step also carries a snapshot of the message so far, shared and free to keep.
The JSON form leaves it out: sent with every delta, it would make the output of one response
grow with the square of its length. A JSON consumer adds up the deltas, or waits for
`message_end`, which has the whole message.

## The session's events

| Event | Fields | Meaning |
|---|---|---|
| `session_start` | `reason`, `sessionId` | A session became active: `startup`, `new`, `resume` or `reload`. |
| `session_shutdown` | | The session has closed. It is the last event of a session: the stream ends after it. |
| `agent_settled` | | Nothing is in flight any more. |
| `queue_update` | `steering`, `followUp` | The messages waiting for the running agent changed: one was queued, taken back, or taken up by the agent. Both are lists of texts. |
| `compaction_start` | `reason` | A compaction began: `manual`, `threshold` or `overflow`. |
| `compaction_end` | `reason`, `result`, `aborted`, `willRetry`, `errorMessage` | It ended. `result` has the `summary`, `tokensBefore`, `estimatedTokensAfter`, `replacedEntryCount` and `firstKeptEntryId`. With `aborted`, `errorMessage` says why. |
| `auto_retry_start` | `attempt`, `maxAttempts`, `delayMs`, `errorMessage` | The run failed in a way the session can recover from, and it is running again. |
| `auto_retry_end` | `success`, `attempt`, `finalError` | The retry is over. |
| `model_changed` | `provider`, `model` | The model was switched. |
| `thinking_level_changed` | `level` | The thinking level changed. Absent when the model has none. |
| `session_info_changed` | `name` | The session was named or renamed. |
| `entry_appended` | `entry` | An entry that is not a message was added to the session: a bookmark, or an extension's data. |
| `notice` | `level`, `message`, `source` | Something to tell the user that is not part of the conversation. `level` is `info`, `warning` or `error`; `source` names the extension that sent it. |
| `status` | `source`, `key`, `text` | An extension set a status line, or removed it when `text` is absent. |

## Messages

A message has a `role` and the fields of that role.

| Role | Fields | What it is |
|---|---|---|
| `user` | `content`, `timestamp` | What you sent. `content` is a string, or a list of text and image blocks. |
| `assistant` | `content`, `stopReason`, `errorMessage`, `usage`, `model`, `provider`, `api`, `timing`, `timestamp` | A model response. `content` is a list of `text`, `thinking` and `toolCall` blocks. `stopReason` is `stop`, `length`, `toolUse`, `error` or `aborted`. |
| `toolResult` | `toolCallId`, `toolName`, `content`, `details`, `isError`, `timestamp` | The result of a tool call. |
| `bashExecution` | `command`, `output`, `exitCode`, `cancelled`, `truncated`, `fullOutputPath`, `excludeFromContext`, `timestamp` | A shell command you ran with `!` or `!!`. |
| `custom` | `customType`, `content`, `display`, `details`, `timestamp` | A message from an extension. |
| `compactionSummary` | `summary`, `tokensBefore`, `timestamp` | The summary that stands in for compacted conversation. |
| `branchSummary` | `summary`, `fromId`, `timestamp` | The summary of a branch the conversation came back from. |

The first three are what a model understands. The others are the session's own; they reach
the model as user messages, except a `bashExecution` with `excludeFromContext`, which does not
reach it at all.

A failed response is a message too: an `assistant` message with `stopReason` `error` and an
`errorMessage`. Errors arrive in the stream like everything else, never as something a
frontend has to catch.

`usage` counts tokens: `input` (not from the cache), `output`, `cacheRead`, `cacheWrite`,
`totalTokens`. Timestamps are milliseconds since 1970.
