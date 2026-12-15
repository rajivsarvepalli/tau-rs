# Print mode

Print mode runs one prompt and exits. It is what you use in scripts, pipes and CI.

```bash
tau -p "what does this repository do"
```

Tau also runs in print mode whenever its input or output is not a terminal, so
`tau "summarize" > out.txt` and `cat notes | tau "summarize"` do what you expect.

## Output formats

`--mode` chooses what is written:

| Mode | Standard output | Standard error |
|---|---|---|
| `text` (default) | The final answer, once the run is over — including an answer a tool *submitted* (`structured_output`), which ends the run without a closing message of its own. | Warnings and errors. |
| `transcript` | The answer as it streams. | Tool calls, their output, retries, compaction. |
| `json` | Every [event](../reference/events.md) as one JSON line. The first is `session_start`, with the session's id. | Warnings before the run. |
| `rpc` | See [RPC](../reference/rpc.md). | |

A prompt that is a command (see [Input](#input)), or that an extension answers by itself,
writes what was said as plain text, in every mode. No events are written for it.

A tool that ends the run by submitting its result (`AgentToolResult::terminating`) is the answer, not a
step towards it: `text` prints it on standard output, `transcript` says the call ran without repeating
the answer underneath, and `json` carries it in the `tool_execution_end` event.

`text` prints nothing but the answer, so it is safe to capture:

```bash
summary=$(tau -p "summarize the last commit in one sentence")
```

`json` gives a program everything the interface sees:

```bash
tau -p --mode json "list the TODO comments" \
  | jq -r 'select(.type == "tool_execution_start") | .toolName'
```

## Input

The prompt is the arguments, joined with spaces. What is piped in is put before it, so the
model reads the material first and your instruction last:

```bash
git diff | tau -p "review this change"
```

A prompt that starts with `/` runs a [slash command](../reference/slash-commands.md), for
example `tau -p "/session"`. Commands that need a list to choose from say so and exit. A prompt
that starts with `!` runs a shell command.

Only the prompt you typed can be a command. What is piped in is text for the model, whatever
it begins with: a file whose first line starts with `!` is not run. For the same reason a
command and piped input cannot be combined; Tau says so and exits with 1. A prompt that
names a [prompt template or a skill](skills-and-prompts.md) is expanded first, and the piped
text still goes before it:

```bash
git diff | tau -p "/review"
```

## Exit status

| Status | Meaning |
|---|---|
| 0 | The run ended normally. |
| 1 | The model request failed, Tau could not start (unknown model, no credentials), or a `!` command that was given as the prompt failed. |
| 2 | The command line was refused: an unknown flag, or flags that do not go together. Nothing ran. |
| 124 | The run outlived the `--timeout` it was given. What had happened is saved and the session is closed, exactly as after a Ctrl+C; the number is the one `timeout(1)` gives a command that ran out of time, so a script can tell "too slow" from "someone stopped me". |
| 130 | Interrupted with Ctrl+C. The first Ctrl+C stops what Tau is doing (the agent, or a command given as the prompt) and lets it end cleanly, with the session saved and closed. A Ctrl+C after that exits at once, without waiting for the run or for the session to close. So does the first one when it comes after the run is over, while the session closes. |

A request that failed and was then retried successfully counts as success.

## Sessions

A print-mode run is saved like any other session. `--no-session` keeps it off disk, `-c`
continues the last session of the directory, and `-r <id>` resumes a particular one:

```bash
tau -p "start a refactoring plan for the parser"
tau -p -c "now do step one"
```

A script that has to find its session again can choose the id, instead of looking for the
session afterwards:

```bash
id="review-$(date +%s)"
tau -p --session-id "$id" "review the current changes"
tau -p -r "$id" "now fix the first problem you found"
```

The session's file is created as soon as the session opens, so two workers that chose the
same id cannot both get it, whatever directories they run in: the second one exits with an
error. Without `--session-id`, a program can read the id from the first line of
`--mode json`.

If the session could not be saved (a full disk), the run still answers, and the last line on
standard error says how many entries were lost.

## Project files

Print mode never asks questions. A project's own instructions, skills and prompt templates
are loaded only if you trusted the project before, or pass `--approve` for this run. When they
are skipped, a line on standard error says so. See [project trust](project-trust.md).

## Useful flags

```bash
tau -p --model anthropic/claude-sonnet-5 "..."     # choose the model
tau -p --thinking high "..."                       # choose the thinking level
tau -p --tools read,bash "..."                     # allow only these tools; an unknown name is an error
tau -p --no-tools "..."                            # no tools at all
tau -p --max-turns 20 "..."                        # stop after 20 model requests
tau -p --timeout 300 "..."                         # or after five minutes: 124, work saved
tau -p -o answer.md "..."                          # write the answer to a file instead of printing it
tau -p -o answer.md --force "..."                  # ...replacing it if it is already there
tau -p --system-prompt prompt.md "..."             # replace the system prompt
tau -p --append-system-prompt "Answer in French." "..."
```

`-o`, `--output <PATH>` sends the answer where standard output would have gone, which for `--mode json`
is the whole event stream. Two things it does deliberately: a file that already exists is left
alone, and the run does not happen then either — replacing something is what `--force` is for, and
a command that discovered halfway through that it would have overwritten your notes has already
wasted your turn. A path whose directory is missing is answered before the model is asked.
The line saying where it wrote goes to standard error, so the file holds the answer and nothing else.

All flags are in the [command line reference](../reference/cli.md).
