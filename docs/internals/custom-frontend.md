# Writing a frontend

A frontend shows a session to someone and sends what they type. Tau has three (the interface,
print mode, RPC), and none of them is special: each opens a `CodingSession`, calls its
methods, and reads its events. You can write a fourth the same way, in Rust against
`tau-coding`, or in any language against [RPC](../reference/rpc.md).

[`crates/tau-coding/examples/repl.rs`](../../crates/tau-coding/examples/repl.rs) is a complete
frontend in about a hundred lines. The pieces below are taken from it.

```bash
cargo run -p tau-coding --example repl
```

## Open a session and listen

```rust
let options = SessionOptions::load(TauPaths::from_env()?, std::env::current_dir()?)?;
let mut session = CodingSession::open(options).await?;
let mut events = session.subscribe();
```

`SessionOptions::load` reads the user's `config.toml` and the provider catalog. The fields of
`SessionOptions` are what the command line's flags set: which session to open, the model,
the tools, the extensions.

`subscribe` gives you every event from now on. A session is a cheap handle that can be
cloned, and all of its methods take `&self`, so one task can read events while another sends
input or cancels.

## Send input

```rust
match session.submit(line.trim(), PromptOptions::default()).await {
    // A prompt started a run: follow its events until the session is idle again.
    Ok(Submission::Prompt(PromptOutcome::Started)) => {
        while let Some(event) = events.recv().await {
            if !render(&event) {
                break;
            }
        }
    }
    Ok(Submission::Prompt(_)) => {}
    // A slash command: it ran in the session, or it asks something of the frontend.
    Ok(Submission::Command(CommandOutcome::Done(output))) => println!("{}", output.unwrap_or_default()),
    Ok(Submission::Command(CommandOutcome::Frontend(FrontendAction::Quit))) => break,
    Ok(Submission::Command(CommandOutcome::Frontend(FrontendAction::SwitchSession(next)))) => {
        events = next.subscribe();
        session = next;
    }
    Ok(Submission::Command(_)) => println!("(this frontend has no screen for that)"),
    // A shell command typed as !command.
    Ok(Submission::Terminal(result)) => println!("{}", result.output.trim_end()),
    Err(error) => println!("{error}"),
}
```

`submit` treats a line the way the prompt box does: `!command` runs in the shell, `/command`
runs a command, anything else goes to the agent. It returns as soon as it knows which; a run
then goes on in the background and tells its story through events.

Slash commands run in the session, so every frontend gets them for free. A command that
needs a screen comes back as a `FrontendAction`: open a list, switch theme, copy text. A
frontend carries out the ones it can and declines the rest.

`/new`, `/resume` and `/fork` hand back another session. Use it from then on, and subscribe
to it.

## Show what happens

```rust
/// Show one event. Returns false when the run is over.
fn render(event: &SessionEvent) -> bool {
    match event {
        SessionEvent::Agent(AgentEvent::MessageUpdate { assistant_message_event: AssistantMessageEvent::TextDelta { delta, .. }, .. }) => {
            print!("{delta}");
            let _ = std::io::stdout().flush();
        }
        SessionEvent::Agent(AgentEvent::ToolExecutionStart { tool_name, args, .. }) => {
            println!("\n[{tool_name} {}]", serde_json::Value::Object(args.clone()));
        }
        SessionEvent::Agent(AgentEvent::ToolExecutionEnd { is_error: true, result, .. }) => {
            println!("[failed: {}]", result.text_content().trim());
        }
        SessionEvent::Agent(AgentEvent::MessageEnd { message }) => {
            if let Some(error) = message.as_assistant().and_then(|assistant| assistant.error_message.as_deref()) {
                println!("\n[error: {error}]");
            }
        }
        SessionEvent::CompactionStart { .. } => println!("\n[compacting the conversation]"),
        SessionEvent::Notice { message, .. } => println!("\n[{message}]"),
        SessionEvent::AgentSettled => {
            println!();
            return false;
        }
        _ => {}
    }
    true
}
```

The [events reference](../reference/events.md) lists them all. Three habits keep a frontend
correct:

- **Wait for `agent_settled`,** not `agent_end`. After `agent_end` the session may still
  compact, retry, or start on a queued message.
- **Treat failures as content.** A failed request is an assistant message with an
  `errorMessage`. Nothing is thrown at you.
- **Draw from the events, keep no state of your own about the run.** For streaming text, use
  the deltas, or the snapshot every `message_update` carries (`message`), which is always the
  whole message so far.

## The rest of the session

Everything a frontend might need is a method on `CodingSession`:

| To | Call |
|---|---|
| Interrupt | `cancel()` |
| Queue a message while the agent works | `prompt(text, options)` with `streaming_behavior` set to steer or follow up |
| Show the conversation after opening a session | `messages()` |
| Show how full the context is | `context_usage()`, `context_window()` |
| Show totals | `stats()` |
| Switch model or thinking level | `set_model`, `set_thinking_level`, `model_choices()` |
| Show and walk the session tree | `tree()`, `branch_to` |
| Ask the user on behalf of an extension | Give the session a `UiBridge` with `set_ui` |
| Ask the user about project trust | Put a `TrustPrompt` into `SessionOptions::trust_prompt` |

The interface in [`crates/tau-tui`](../../crates/tau-tui) uses exactly these and nothing
else.
