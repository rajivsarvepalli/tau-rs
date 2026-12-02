# The agent loop

An agent is a loop around a model:

```text
            ┌──────────────────────────────────────────────┐
            ▼                                              │
  send the conversation ──▶ the model answers ──▶ did it call tools?
                                                     │           │
                                                    no          yes
                                                     ▼           ▼
                                                   done     run the tools,
                                                            add their results
```

The model sees the conversation and a list of tools. It answers with text, or asks for tools
to be run. Tau runs them, adds the results to the conversation, and asks again. When the
model answers without asking for a tool, the run is over.

The whole loop is [`agent_loop.rs`](../../crates/tau-agent/src/agent_loop.rs), about 300
lines. This page walks through it.

## One turn

A *turn* is one model response and the tool calls it asked for.

1. **Messages that are waiting join the conversation.** At the start that is your prompt.
   Later it can be a message you sent while the agent was working (*steering*).
2. **The host gets a say** (`before_turn`). It can change the model or the tools for this
   request, or replace the conversation, which is how a session compacts in the middle of a
   run.
3. **The conversation becomes a request.** Roles only the application knows, such as a
   summary, become user messages; a tool call that never got a result gets one that says it
   was interrupted; a response that failed keeps only its text. The host can edit this copy
   (`transform_context`) without changing what is stored. It can also refuse: then nothing is
   sent, and the run ends with the host's reason as its error.
4. **The provider streams the response.** Each fragment becomes a `message_update` event. The
   stream ends with a complete assistant message, which may be a failure.
5. **The assistant message joins the conversation** (`message_end`). A failed or aborted
   response ends the run here.
6. **The tool calls run.** For each call: the arguments are checked against the tool's schema,
   the host may block the call (`before_tool_call`), the tool runs and can report progress
   (`tool_execution_update`), and the host may change the result (`after_tool_call`). Both
   hooks see the arguments the tool runs with, which are the checked ones. Each result joins
   the conversation as a tool result message.
7. **The turn ends** (`turn_end`). If tools ran, there is another turn.

## Tools run together

When a response asks for several tools, they run at the same time, and their results are
added in the order the model asked for them. A tool can declare that it must run alone
(`sequential()`); then the whole batch runs one by one.

A tool that fails does not fail the run. Its error text is the result, marked as an error,
and the model decides what to do about it. The same goes for a tool the model made up, and
for arguments that do not fit the schema: the model is told exactly what was wrong.

A tool can end the run itself by marking its result as *terminating*: when every call of a
turn does, no further model request is made. A tool that hands back a final, structured
answer uses this. A message that is waiting is the exception: steering or a follow-up that
was sent meanwhile still gets its turn.

## Stopping

Interrupting a run cancels one token that everything watches. The model request stops
reading. Running tools are told to stop, and get a moment to do so. Then the loop makes the
conversation whole again: every tool call gets a result, if only "interrupted", and the run
ends with an assistant message whose `stopReason` is `aborted`.

So a run always ends the same way, with `agent_end`, and the conversation is always valid to
continue. There is no state to repair when a session is resumed after an interrupt.

A turn limit (`max_turns`) ends a run the same way, with an error message that says so. So
does a bug: if the loop, a hook of the host or one of the listeners panics, the harness
closes the run. Whatever had begun gets its end event (a message, a running tool, the turn).
A tool that had ended keeps the result it ended with, also when its result message was not
written yet. Recovery fills in only the missing results of that turn, in the order the model
made the calls. A result from an earlier turn cannot hide a call that reused its ID. The run
ends with an error message that names the panic and with `agent_end`, which lists the run's
messages as always. A queued message that the loop had already taken up is not lost: it
joins the conversation and is announced like any other.

An event that a listener fails on still reaches the other listeners and the reader of the
run before the run is closed, so all of them have seen the same run. A listener that fails
once more while the run is being closed is passed over, and so is a panic whose own value
panics again when it is dropped. A listener that fails on `agent_end` changes nothing: the
run had ended.

A host that has a cancel token of its own starts runs under it (`prompt_under`,
`continue_under`). Such a run stops when the host's token is cancelled, and ends at once if
it already was.

## Messages sent while the agent works

| Kind | When the agent reads it |
|---|---|
| Steering | After the current turn, before the next model request. |
| Follow-up | When the agent would otherwise stop. It then goes on with it. |

## The harness

The loop is a function over a conversation.
[`AgentHarness`](../../crates/tau-agent/src/harness.rs) is the object around it that an
application keeps: the conversation, the settings, the queues for steering and follow-up
messages, and listeners.

```rust
let harness = AgentHarness::new(AgentHarnessConfig::new(provider, "my-model", "You are a helpful coding agent."));
let mut events = harness.prompt(AgentMessage::user("Explain this package"))?;
while let Some(event) = events.next().await {
    println!("{}", event.kind());
}
```

Two things about it are worth knowing:

- **A run does not depend on its reader.** The run is its own task. If the reader of the
  events goes away, the run is cancelled, but it still finishes the way every run does, and
  listeners still hear all of it. A session saves messages from a listener, so nothing is
  lost when an interface stops reading.
- **Settings can change during a run.** The model, the tools and the system prompt are read
  again before each model request.

## What the loop does not do

It does not save anything, compact anything, name anything or draw anything. Those belong to
the application, which does them from the hooks and from the events. That is what keeps the
loop short, and what lets `tau-agent` be used for agents that are not coding agents.
