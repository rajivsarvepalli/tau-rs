# Quickstart

## 1. Build

```bash
cargo build --release
```

The binary is `target/release/tau`. `cargo install --path crates/tau-cli` puts it on your PATH.
Once it is there, `tau completions zsh` prints the script that teaches your shell the commands —
bash, elvish, fish, powershell or zsh — and [shell completion](reference/cli.md#shell-completion)
says where each one wants the file.

## 2. Connect a provider

Pick one:

```bash
tau login                         # choose a provider, log in or paste an API key
tau login local --url http://localhost:11434/v1 --model qwen3-coder   # a local OpenAI-compatible server
export ANTHROPIC_API_KEY=...      # or use an environment variable
AWS_PROFILE=dev tau --provider bedrock   # or AWS credentials, for Amazon Bedrock
```

With no arguments `tau login` lists the providers and offers **add**, which connects a model
served by a local or hosted OpenAI-compatible endpoint: it asks for the URL, the model ids and
an optional API key, then saves them. `tau providers` lists every provider with the environment variable it reads and whether it is
ready. `tau doctor` checks the whole setup.

## 3. Ask for something

```bash
cd my-project
tau
```

Type a request and press Enter. Tau streams its answer; when it wants to read a file, edit one
or run a command, you see the tool call and its result.

Things to try in the interface:

| Type | What happens |
|---|---|
| `/help` | The commands. |
| `/model` | Choose another model. |
| `@` | Complete a file or directory path. |
| `!git status` | Run a shell command and show its output to the model. |
| `!!git status` | Run it without showing the model. |
| Esc | Interrupt the agent. |
| Ctrl+C twice | Quit. |

## 4. Without the interface

```bash
tau -p "summarize the last commit"          # prints the answer
tau -p --mode transcript "run the tests"    # streams the answer; tool calls go to stderr
tau -p --mode json "list TODOs" | jq .type  # every event as a JSON line
cat error.log | tau -p "what went wrong?"   # what is piped in goes before the prompt
```

## 5. Come back later

Every session is saved. `tau -c` continues the last one of the current directory, `tau
sessions` lists them, and `tau -r <id>` resumes one by id (the first few characters are
enough). When you remember the words rather than the id, `tau sessions --query "rate limiter"`
reads the saved files and answers best match first: a bookmark or a sentence a person said comes
before a build log that repeats them. Inside the interface, `/resume` shows the list, `/recall
<words>` searches every project the same way, and `/tree` goes back to an earlier point of the
conversation.

## Next

- [Concepts](concepts.md): the few ideas the rest builds on.
- [The interface](guides/tui.md), [sessions](guides/sessions.md),
  [providers and models](guides/providers-and-models.md).
- [When it does not work](guides/troubleshooting.md): the message you saw, what it means, what to do.
- [Configuration](reference/configuration.md).
