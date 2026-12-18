# Tools

Tau gives the model four tools. They are enough to work on a codebase, and few enough to
read: each is one file in [`crates/tau-coding/src/tools`](../../crates/tau-coding/src/tools).

A tool is a name, a description, a JSON schema for its arguments, and an async function. Tau
checks the model's arguments against the schema before the function runs. Arguments that do
not fit never reach the tool: the model gets an error that names what is wrong and tries
again.

Relative paths are resolved against the session's working directory, and `~` is your home
directory. The tools can reach anything your user account can; Tau is not a sandbox.

## `read`

Read a file.

| Argument | Meaning |
|---|---|
| `path` | The file. Required. |
| `offset` | The line to start at, counting from 1. |
| `limit` | The most lines to return. |

- Text comes back as it is, cut to 2,000 lines or 50 KB, whichever comes first. The result
  then says how to continue with `offset`.
- Images (jpg, png, gif, webp, bmp) are attached for models that accept images, scaled down
  when they are larger than 2,000 pixels on a side or 5 MB. For other models the result says
  that the image could not be shown.
- Other binary files are refused with a message, not dumped into the context.
- A file larger than 256 MB is refused, and the message says how to read part of it with
  `bash`. The bound is on the bytes actually read, not on the size the file reports for
  itself: a pipe or a device says it is empty and then answers for as long as you read it.

## `write`

Create a file, or replace its whole content.

| Argument | Meaning |
|---|---|
| `path` | The file. Required. |
| `content` | The new content. Required. |

Missing directories on the way are created.

## `edit`

Replace exact pieces of text in one file.

| Argument | Meaning |
|---|---|
| `path` | The file. Required. |
| `edits` | One or more replacements, each with `oldText` and `newText`. Required. |

- Every `oldText` must occur exactly once in the file. Zero or several matches is an error
  that says which, so the model adds context instead of changing the wrong place.
- All replacements are matched against the file as it was, they must not overlap, and either
  all are applied or none.
- When an `oldText` is not found as written, Tau tries once more ignoring spaces and tabs at
  the ends of lines, and says so in the result when that is what matched.
- Line endings and a byte-order mark are kept: a file with Windows line endings still has
  them after the edit.
- The result carries a diff, which frontends show.
- An edit loads the whole file to change part of it, so the 256 MB ceiling of `read` holds here
  too: a larger file is refused rather than read twice into memory.

## `bash`

Run a shell command in the working directory.

| Argument | Meaning |
|---|---|
| `command` | The command. Required. |
| `description` | A few words on what it is for, shown to you while it runs. Required. |
| `timeout` | Seconds after which the command is stopped. Without it, there is no limit. |
| `input` | Text sent to the command's standard input, then the input is closed. Omit it to give the command no input. |

- The command runs with `bash` when it is installed, otherwise with the system shell. `bash` is
  looked for on `PATH`; where it is not found, `cmd.exe` answers on Windows and `/bin/sh`
  everywhere else, and the same shell then carries `shell_command_prefix`. It never
  has a terminal of its own: with no `input` its standard input is the end of the data, so a
  program that reads gets no answer instead of taking keystrokes from you. Tau also sets a
  non-interactive environment (`TERM=dumb`, `PAGER=cat`, `GIT_TERMINAL_PROMPT=0`, and similar)
  unless you already set one of them, so a pager, an editor, or a credential prompt prints
  plainly or fails fast rather than redrawing over the interface. `input` answers a prompt that
  a program reads from standard input; one that insists on a real terminal (a password over
  ssh, an interactive editor) is asked of you to run yourself.
- Output streams to the interface while the command runs. The model gets the last 2,000 lines
  or 50 KB; when more was printed, the whole output is saved to a file under the system's
  temporary directory, and the result names it.
- A command that prints *nothing* says so: after two seconds of silence the row reads
  `(no output after 2s; still running)`, and the count grows. A build that buffers its output and
  a command that has stopped being heard from look identical otherwise, and the second one is
  worth interrupting.
- A command that exits with a status other than 0 is an error result that includes its
  output and the status.
- Interrupting Tau, or the timeout, stops the command and everything it started: the whole process
  group is killed, so a build's compiler processes and a server's children go with the shell. Windows
  has no process groups, and the same promise is kept there by walking the shell's process tree and
  stopping every process in it — a command that has detached itself from that tree before the walk is
  not in it, which is the one case a Unix group catches and a Windows tree does not. The timeout, the
  interrupt, and the message that says which happened all work the same on both.
- `shell_command_prefix` in [`config.toml`](configuration.md) is run before every command,
  for example to load aliases.

## Running several at once

When the model asks for several tools in one step, Tau runs them at the same time and hands
the results back in the order they were asked for. `write` and `edit` on the same file take
turns.

## More tools

[Extensions](../guides/extensions.md) add tools, and can replace one of these four by
registering a tool with its name — [tasks](../../extensions/tasks/src/lib.rs), for example,
adds `tasks`, the list of steps being kept for the job. `tau --tools read,bash` limits a run to the tools named,
and `tau --no-tools` gives the model none.

The [search](../../extensions/search/src/lib.rs) example adds two tools of its own, `search`
and `find_files`: a regular expression over the text of the project, and the same walk by file
name. Both skip what the project's own ignore rules skip, and stop at a bound rather than fill
the context. It is the usual shape of a tool that is worth having and not worth putting in the
core.

An extension can also take one of these four away: a `before_tool_call` gate that blocks a tool
names what it holds back and why, and the model reads the reason as the result of its call.
[plan-mode](../../extensions/plan-mode/src/lib.rs) is that gate -- `/plan` holds `write` and
`edit` back while the model works out what it would do, and announces a command asked of `bash`
before it runs.

The [background](../../extensions/background/src/lib.rs) example answers the other limit of
`bash`: it waits. `bg_start` begins a command that keeps running and answers with an id at once;
`bg_output`, `bg_wait`, `bg_stop` and `bg_list` read it, wait for it, stop it and name what is
going. Commands are started by the same code as `bash` starts them, so they get the same
environment and the same process group.
