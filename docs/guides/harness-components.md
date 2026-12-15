# Harness components

A **harness** is one directory holding everything the model is given besides its own weights: the
prompt it runs on, the rules it does not get to skip, the notes that outlive a session, the skills,
the helper scripts, the subagents, and the extensions the run is expected to have. It is the shape
of an agent, kept in files, so that a shape can be named, checked, copied, compared and handed to
another run.

Tau already had every one of these. What it did not have was one place to keep them, or a way to
say "run this project with *that* set of arrangements" and know what was mounted.

```text
system-prompt.md           role and procedure      in context on every request
guardrails.md              standing rules          in context on every request
memory.md                  durable facts           in context on every request
tool-guidance.md           how to use the tools    in context on every request
skills/<name>/SKILL.md     a reusable workflow     read when the model opens it
subagents/<name>/AGENT.md  a delegated agent       runs in a context of its own
scripts/<name>             a deterministic helper  run on demand through bash
plugin/<name>.md           middleware              names an extension in the loop
```

| Component | How it reaches the model | What it costs |
|---|---|---|
| `system-prompt.md` | Replaces Tau's prompt, and `SYSTEM.md` | Every byte, every request |
| `guardrails.md` | A section of the prompt, titled Guardrails | Every byte, every request |
| `memory.md` | A section titled Memory | Every byte, every request |
| `tool-guidance.md` | A section titled Tool guidance | Every byte, every request |
| `skills/` | One line in the prompt; the file is read on demand | A line, until it is opened |
| `subagents/` | Nothing in the parent's prompt | The answer it returns |
| `scripts/` | One line each in a Scripts section | The line, and the run |
| `plugin/` | Nothing directly: it asserts the extension is in the loop | What `tau extensions` says of it |

The four files in the root are what a harness costs. Everything else is paid for when it is used.

## Not the other harness

The word carries two senses in this codebase, and they are easy to mix up.
[`tau_agent::AgentHarness`](../internals/architecture.md) is the loop runner: messages, tools,
events, turns. A harness here is the scaffolding *around* that — what a person edits when they want
the agent to work differently. The first is code. The second is files, and only the second can be
copied, diffed and handed to another run.

## Starting one

```text
$ cd ~/work/deploy && tau harness init
Wrote a skeleton harness to /Users/you/work/deploy/harness.
  Four always-on files, and four empty component directories.
  Point a run at it: tau --harness /Users/you/work/deploy/harness "…"
  Then fill it in from what a run actually did wrong. Every word of the first four files is in context on every request, so add the shortest thing that changes behaviour.
```

That writes `system-prompt.md`, `guardrails.md`, `memory.md` and `tool-guidance.md`, and the four
component directories, each held open by a `.gitkeep` so an empty one survives a commit. Hidden
files are never mounted, and a file no component reads is reported rather than ignored.

## Mounting one

```bash
tau --harness ~/work/deploy/harness "why is staging red?"
```

Mounting is not a second way to run a session. Every component maps onto machinery Tau already
has, with its source pointed at the harness directory:

- `system-prompt.md` becomes the system prompt. It outranks a project's and a user's `SYSTEM.md`.
  `--system-prompt` outranks the harness, because you typed it at this run, and the harness is told
  so in `/resources` rather than being quietly overridden.
- Guardrails, memory and tool guidance are added as prompt sections, in that order, in front of
  `APPEND_SYSTEM.md` and of `--append-system-prompt`. The harness is the arrangement speaking;
  what you append is you adding to it.
- `skills/` is searched last, so a harness skill wins over a project skill or a user skill of the
  same name — the way a project's own skills win over yours.
- `scripts/` are listed in the prompt by name and one-line summary, to be run with `bash`.
- `plugin/*.md` declares the extensions the run is expected to have, and `subagents/*.md` defines
  agents to delegate to. Neither one loads anything: a `tau` built without an extension cannot gain
  it from a directory.

A harness that cannot be read stops the run: a session under a harness nobody mounted is not the
session that was asked for. A harness that is merely incomplete runs, and says what it could not
mount. `/reload` reads the directory again, so editing a harness mid-session works the way editing
`AGENTS.md` does.

## The four always-on files

**`system-prompt.md`** is role and procedure: who the agent is for this work, and the order it
works in. It replaces Tau's prompt entirely, including the guidelines that tell the model how to use
its tools — so a harness prompt that says nothing about the tools leaves the model to work that out
from their descriptions alone. What it does not replace is everything Tau puts after the prompt: the
harness's own standing files, the project's `AGENTS.md`, the index of skills, the date and the
working directory. A harness that restates those is charged for them twice.

**`guardrails.md`** is what must happen, or must not, whatever the task says. It is prose, and the
model can ignore prose. The `hands-off` and `permission-gate` extensions exist because a rule that
holds is a hook, not a paragraph.

**`memory.md`** is durable facts about the work: hostnames, conventions, where things live. It is
paid for on every request, so it holds what applies to every request — which is the opposite of the
[`memory` extension](memory.md), whose notes are recalled when they are relevant to the task at
hand. Write here what is always true; let recall carry what is sometimes true.

**`tool-guidance.md`** says how the tools are to be used in this work: which command answers which
question, what to run before editing, what this project's `bash` invocations look like.

All four are read case-insensitively, because the three platforms disagree about whether the file
system cares. `Memory.md` mounts, and warns that a run on a case-sensitive file system will not
find it.

## skills/ and subagents/

A skill is a directory with a `SKILL.md` in it, exactly as in [skills and prompt
templates](skills-and-prompts.md): the directory name is the skill's name, `description:` in front
matter is the line the model decides from, and the body is read only when the model opens it.
Anything else in the directory belongs to the skill and is mounted with it.

A subagent is a directory with an `AGENT.md` in it, and is a bounded delegation: an input larger
than its answer. Front matter takes `description:`, `tools:` (comma separated) and `max-turns:`;
the body is the whole brief the child is given, and it is not in the parent's context.

Nothing in stock Tau delegates. Definitions mount, are listed by `tau harness components`, and
produce a warning naming the [`subagents` extension](extensions.md), which registers the tool that
would read them. That warning is the point: a harness whose subagents are unreachable is a harness
with a hole in it, and the difference is invisible from the prompt.

## scripts/

Anything in `scripts/` is a component. The first comment line under the shebang, or the first line
of the docstring, becomes the summary in the prompt:

```sh
#!/bin/sh
# Fails when the build directory is missing.
test -d build
```

Scripts cost nothing but their line, which is why they are where work belongs: a deterministic
procedure written once as twelve lines of shell is cheaper and more reliable than the same
procedure explained in prose and re-derived every time. A skill or a standing file that says
`scripts/check.sh` and has no such file is an **error**, because the agent will be told to run
something that is not there.

A script is run by the agent through `bash`, which means it is trusted as far as the prompt is:
a harness you did not write is code you did not read.

## plugin/

A `.md` file whose front matter names an extension:

```markdown
---
extension: permission-gate
description: Ask before writing anything
---
```

The declaration is a requirement, not a loader: it says that a harness of this shape expects to
run with that extension in the loop. What is checked is whether this `tau` has it — a plugin naming
an extension that is not in the build is a warning, because the harness you wrote is not the
harness you are running. A non-`.md` file in `plugin/` is an error: code is not read from a
directory at run time. See [extensions](extensions.md) for what an extension does once it is there,
and `tau extensions` for what one costs.

## Looking at a harness

```text
$ tau harness components
/Users/you/work/deploy/harness  (harness)
component      name              in context  bytes  description
system prompt  system-prompt.md  always on   115
guardrails     guardrails.md     always on   32
memory         memory.md         always on   42
skill          roll-back         on demand   108    Undo the last deploy
script         status.sh         on request  54     Print what is deployed.
  189 B always on across 3 file(s); 1 on demand; 0 in their own context; 0 in the loop
```

`tau harness validate` checks it against the rules below and exits 1 on anything that cannot work;
`tau harness diff A B` lists the files that differ and the change in always-on bytes; `tau harness
init` writes the skeleton. With no directory named, `./harness` is read, or the current directory
when that is itself a harness. A first word that names a directory is read as a directory, so
`tau harness A B` compares two. Every action takes `--json`.

Nothing here starts a model, a session, or a network request: a harness is files, so it is read the
way `tau sessions` reads session files.

| Found | Severity | Why |
|---|---|---|
| A prompt file or skill names a script that is not there | error | The agent is told to run something absent |
| A skill nothing will ever open | error | It opts out of the index and nothing names it |
| A plugin that names no extension | error | Declaring it does nothing |
| The directory has no components at all | error | A run pointed here changes nothing |
| An empty always-on file | warning | It costs a slot in the prompt and says nothing |
| `{{` or `}}` in an always-on file | warning | A placeholder the agent reads literally |
| A skill with no description | warning | The model decides from one line less than nothing |
| A subagent with no description | warning | Nothing can tell when to delegate to it |
| A plugin naming an extension this build lacks | warning | The run is not the harness you wrote |
| Subagent definitions, and nothing that delegates | warning | They are mounted and unreachable |
| A file that is not one of the eight | warning | Nothing mounts it |
| A file over 256 KB, or not UTF-8 | warning | Carried as data, never into a prompt |

## What it costs

`tau harness components` ends with the only honest figure before a run: bytes of text that go into
every request. Four files, a few hundred bytes each, is cheap. Four files and a paragraph of
explanation about the build system that is true once a week is a tax on every question asked in the
project, including "what is 15 percent of 8".

The same arithmetic is why a harness puts its procedures in `skills/` and `scripts/` rather than in
the prompt: the always-on files are read on every request, whether or not they are relevant, and
everything else is read when it is needed.

## Running a task under one

A harness you cannot run is a folder of prose. `tau harness run` gives one a task:

```text
task/
  task.md          the request, verbatim
  source/          the material the work is done from (optional)
```

```bash
tau harness run task path/to/harness --label candidate-1
```

The task's `source/` is copied into a fresh workspace — `task/runs/candidate-1/work/` — and an
ordinary session runs the request there with that harness mounted. Two things come out of it:

```text
task/runs/candidate-1/
  work/            the material, plus whatever the run wrote
  session.jsonl    the whole trajectory, a session file like any other
  execution.json   the record: what happened, and what it cost
```

```text
mini [mini] completed — task
  steps 2 · tool calls 1 · tokens 4213/out 87 · price unknown
  produced `totals.md`
  said: Wrote totals.md.
```

The record says how the run **ended** — `completed`, `out of turns`, `out of time`, `failed` — read
off the transcript rather than inferred from the answer, because a run that was cut off in the
middle of the work is a different fact about a harness than one that stopped when it was done. The
command exits 1 unless the run finished on its own, so a script that chains on `&&` is chaining on
"this harness saw the job through".

A deliverable is a file that was not in the material or that the run changed, so "produced nothing"
means what it says: a fluent answer that wrote no file produced nothing, and that is the costliest
failure on this kind of work. `conditions` in the record names the model, the turn budget, the time
limit, the tools and the extensions the run went out under.

### Comparing two runs

```rust,ignore
let differences = tau_coding::harness::matched(&base, &candidate);
```

Two records are a *behavioural contrast* only if the runs differed in nothing but their harness, and
`matched` returns the list of what else differed — the model, the turn budget, the tool set, whether
skills or project instructions loaded, the extensions in the build. It is a list rather than a
boolean because "these are not comparable" without the reason is not something you can act on.

That is what makes `tau harness run` twice, under two directories, a real experiment: same task,
same material copied fresh for each, same model, same budget. What the two records then disagree
about is what the two harnesses do differently, and `tau harness diff` says how much prompt text the
difference costs.

## What is not here yet

A harness can be copied, edited, diffed, run and recorded, and two runs can be proved comparable.
What is not written is the part that *proposes* an edit: nothing here suggests a change to
`guardrails.md` from what a session did wrong, runs a candidate against a task, composes the
survivors into a successor, or keeps a winner. Nor is there a `/harness` command inside a session.
The pipeline needs exactly what is here — a harness that can be read, a task that can be run, and a
record that can be read back — and the step that closes the loop is the next one.
