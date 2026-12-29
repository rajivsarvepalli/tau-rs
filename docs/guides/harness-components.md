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

**Each component is also read under the name the paper gives it** (Table 5), so a tree written for
OpenCode — or taken from Harness^2's own artifacts — mounts here instead of validating as an empty
directory: `systemprompt.md`, `LongTermMEMORY.md`, `tool_descriptions/tool_guidance.md`,
`sub_agents/<name>/AGENT.md`, and `plugin/<name>.ts`. This is acceptance, not adoption: `tau harness init`
writes the names above, `tau harness components` displays those, and a tree is never renamed under its
owner. If a directory carries **both** spellings of one component, Tau's own name wins, the other is
ignored, and a warning says so — two files claiming the same slot is a question worth being asked, and
reading them as two components would double the always-on cost and hand the model the same rule twice.

A `plugin/<name>.ts` is a component but an inert one: Tau compiles its extensions into the binary, so no
TypeScript is loaded at run time. It is reported as a warning naming the file — *"changes nothing when the
harness mounts"* — rather than the error it used to be. Calling the paper's own C8 format invalid meant
`tau harness validate` exited 1 on a tree that is perfectly fine, which is a worse failure than a warning
nobody can act on. Fixing it means writing a Tau extension, not adding front matter to a `.ts`.

`tau harness init` writes those levers into the skeleton for you. Each on-demand directory gets a
`README.md` naming the lever — what a skill's front matter needs, what a subagent costs, that a script is run
through `bash` — because an empty directory is *invisible*: a session that lists the tree sees nothing there
and concludes the component kind does not exist, so it never reaches for the cheapest parts a harness has. The
paper's stock harness ships placeholders for the same reason (D.1). The file is not a component and is not
counted, listed, or warned about; it says so in its own last line.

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
model can ignore prose. A rule that must hold is a hook, not a paragraph: an extension can enforce
it with `before_tool_call`.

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
produce a warning when no tool in the run can read them. An extension can register a delegation
tool to make them reachable. That warning is the point: a harness whose subagents are unreachable
is a harness with a hole in it, and the difference is invisible from the prompt.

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
extension: keep-secrets
description: Keep sensitive files out of the conversation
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

## From one run to a better harness

A harness is a hypothesis about what a task needs, so it is worth trying to improve one. The first
thing that requires is somewhere to put what happened, and the run directory above is the unit of
evidence: the request, the harness that produced the behaviour, what came back, and what the run
actually wrote. Everything else follows from having that record.

**Editing a harness by hand is measured to make it worse.** The paper's own ablation of this loop
(Figure 7) compares three ways of improving a harness on the same tasks: refine it directly — a model reading
the task and rewriting the files, with no runs involved — versus the contrastive step. Direct editing *loses*
to the untouched base harness: 73.4 to 63.2 on Code, 69.9 to 65.0 on Web. Intuition about what an agent needs
does not survive contact with what the agent actually does, and a confident paragraph costs context on every
request whether or not it changed anything. A library accumulated from one round of the step restores base
performance; five rounds' library beats the base outright.

That is the reason this section is about running things. Every stage here exists to make the edit answer to a
trajectory: proposals cite a moment in a run, candidates are probed before they are merged, and the composer
is told to name the evidence or drop the edit.

`tau harness improve TASK [HARNESS]` runs one step. It costs model calls — four runs of the task and
three short sessions — and it says so before it starts.

```bash
tau harness improve task harness --model anthropic/claude-sonnet-4-5
```

The step is one round of propose, probe, compose:

1. **The reference.** The task runs under the current harness. This is the thing to beat, and the
   thing to read.
2. **Proposals, on two axes.** A session is asked to improve the harness in place, and the sessions
   are given different axes: the **invariant** one — the procedure, the tool use, when the model lets
   go of a task — and the **domain** one — the practitioner knowledge a correct answer takes, and the
   contract the deliverable has to satisfy. Two sessions asked to "improve this" write prose at the
   problem; two sessions each held to one axis write things that can be merged. Each closes with a
   `<notes>` block: one line per change, `action -> location: content -> why`.
3. **A probe for each proposal.** Every candidate that changed a file runs the task, in a workspace of
   its own, from the same staged source. The candidate's record is compared to the reference's.
4. **The composition.** A third session reads both proposals, both sets of notes, the diffs and all
   the records, and writes the successor. It is told that two editors agreeing is support, not
   independent proof — they read the same trajectory and will agree on a bad idea — and shown the
   edits the step rejected, so a rejected candidate is never an example to copy.
5. **The successor runs the task once too.** A harness change that was never run against anything is a
   guess, so the successor's record is part of the step.

The step never edits the harness it was given. The base is copied into the run directory before
anything is proposed, so the thing the successor is scored against survives even if a session
misbehaves. The successor is the working copy the composer wrote — `context/harness/` — and it sits
there, next to the record of what it did, for you to read. `tau harness adopt STEP_DIR` is what moves
it over the live harness: it validates the successor first, refuses one that does not validate, and
leaves the replaced harness beside the live one named for the step that replaced it. Pass `--out` to
write it somewhere else instead.

```text
steps/step-1700000000/
  step.json            the step: base, candidates, references, decisions, successor
  step.md              the same, readable
  context/
    task.md            source/            base_harness/
    reference/         execution.json + work/ — the run everything is compared to
    candidates/<label>/  harness/  diff.md  execution.json  work/
  context/proposals/<label>/  the copy each editor actually edited
  stages/              one .jsonl and one .notes.md per editor session
  context/harness/     the successor
```

Why a step ended is computed rather than recorded: `changed` (the successor differs from the base and
its run delivered), `worse` (it differs and its run did less), or `unchanged` (it is the base again).
`improve` exits 1 on the first and last of those two that lost.

Each candidate is validated by the step itself — a skill nothing will ever open, a script that is
named and not there, a plugin that names no extension — and the answer is written into its `diff.md`
and handed to the composer as a warning. The brief also tells the session to run `tau harness validate`,
but the step does not depend on `tau` being on a sandbox's PATH for the gate to hold.

A probe is a weak check on purpose: one task, one run. `matched()` reports what differs instead of
deciding whether the difference is acceptable, because with a sample of one that judgement is yours.
And the model is not trusted with its own bookkeeping: each session must state what it changed and
where, and the step's own diff of the working copy is what gets checked against that statement.

## Recursion: more proposals, then more steps

One step is a weak instrument. Two knobs make it less so, and both are on the same command.

`--parallel K` widens the step, in all three of the places the paper widens it. K sessions per axis are
asked the same question at the same time, each editing a copy of the base of its own — two editors sharing a
directory would each be reading the other's work and calling it its own. K **reference runs** of the
unmodified harness are collected, because a composer's strongest signal is a failure that *repeats* across
the base set and one run cannot show repetition. And **K composition sessions** run, each handed the whole
pool — every base rollout and every candidate with its run — and each writing a successor of its own under
`context/composers/compose-j/`. One of them becomes the step's successor and the rest stay in the record,
because the successor that came second by a hair is the thing worth comparing the winner against.

That last part is the reason for K composers rather than one. The aggregators do not see each other, so they
do not converge on the safe answer; each commits to the harness it can defend. A single composer over K
candidates is one guess with extra steps, and it throws away the variety the budget paid for.

Which one is chosen, without `--select`, is a rule and not a judgement: it must validate, its run must
finish and deliver, and among those it is the cheapest to keep in context. `step.md` lists every composition
and marks the one that was chosen, with the reason.

`--rounds N` recurs. Round 2's base harness is round 1's successor, so a harness accumulates the edits
that survived being run.

```bash
tau harness improve task harness --rounds 4 --parallel 2 --editor-model anthropic/claude-opus-4-5
```

Which costs, per round: 2 base rollouts + 4 proposals + up to 4 probes + 2 compositions + 2 successor runs.
`k` is the width of one step, not its depth — depth is `--rounds`.

A round's composer is asked a **different question** from a single step's composer, and is told so. Round 2
of 4 gets the round number, the earlier rounds summarised, and each earlier checkpoint copied whole into
`context/history/round-<n>/harness/` — because three of its options do not exist for a lone step:

- **merge across rounds**, including a candidate rejected earlier, if a later rollout now argues for it;
- **reproduce an earlier checkpoint verbatim**, if that state was simply the best one and later rounds drifted
  away from it — the loop noticing it overfit, which is only actionable if the past is readable;
- read the previous checkpoint's own run as **on-policy** evidence: what the harness you are editing actually
  does, not what its author expected.

`KEEP_BASE` changes meaning mid-series, so it is redefined where the change happens: in a round it means
"leave the **current** checkpoint alone", not "restore the harness the series started with" — by round 3 that
may be several edits behind. The first round is told its evidence is all there is; the last is told to compose
the final harness from the whole history. `--rounds 1` is not "round 1 of 1": a lone step is still asked the
single-step question, with no round number and no history it has no use for.

A round is carried forward only when its successor changed the harness, ran the task to the end,
produced what its base's run produced, and validates. A round that ended `worse` leaves its successor
on disk, unread by the next round and not deleted: it is evidence. A round that could not run at all —
a leftover directory from an interrupted series, say — is recorded as `failed` and the series stops,
rather than continuing from a state nothing has read. A round that changed nothing ends it too, unless
you ask for the trace with `--keep-going`.

```text
steps/series-1700000000/
  series.json     every round: base, outcome, always-on bytes, deliverables, cost
  series.md       the trace as a table
  step-1/ step-2/ …   a whole step each
```

`tau harness adopt` on a series directory takes `best_harness`: the round a `--select` comparison picked, or when there was none, the last round worth carrying. `--editor-model`
is the paper's default shape made available: a stronger model proposes and composes, the model that
will actually run the work stays where it was.

### A task may not carry its own answer

One thing is refused before any session starts: a task directory, or a harness directory, that contains
material reading like the answer to its own grading — `answer_key.json`, `rubric.md`, `reference_solution.py`,
a `verdict`. The rule is the paper's (D.2): *"A guard refuses to hand over any working directory that contains
a grader verdict, rubric, or score."*

It matters here for two reasons at once. The loop's only evidence is the contrast between runs, so an answer
key does not sharpen that evidence, it replaces it: the harness that comes out teaches nothing about the task.
And a benchmark's held-out grading must not be reachable by a task-local process on the way to writing a
harness, or the number at the end is not the number you think it is.

Refusal is the default and it names the file. `TAU_ALLOW_GRADING_MATERIAL=1` says the file is genuinely your
input — a finance task does legitimately ship `scores.csv`, and the matcher is deliberately restricted to
names that do not occur in real input data, because a guard that cries wolf is a guard people switch off.
`tau harness run` and `tau harness improve` both check the task when it opens and the harness before anything
is staged, so nothing is copied and no tokens are spent before the refusal.

### A tree that will not mount is repaired once, then refused

Every session in a step finishes by writing files, and a written tree can be broken in ways that are not
typos: a skill that opts out of the model's index without naming a trigger is a skill nothing will ever
open, a `plugin/x.md` with no `extension:` line mounts nothing, an always-on file can name a script that is
not there. The step runs `tau harness validate` on each tree itself — a sandboxed session may have no `tau`
on its `PATH`, so trusting the session to have checked is trusting the wrong thing.

What happens next is a rule, from the paper's implementation notes: *"A session that returns an invalid tree
is retried once with the validator's message; if it fails again the stage inherits the tree it started from,
and the fallback is recorded."*

- **The message is the validator's own text**, not a paraphrase. Told "your harness is invalid" a session
  guesses at which of eight components it broke; told `plugin/x.md names no extension, so mounting it does
  nothing`, it has the file and the missing key.
- **Once, not until it passes.** A second failure means the session cannot see what the validator sees, and
  a third session pays for the same blindness. The repair is its own session (`stages/repair-<label>.jsonl`,
  `stages/repair-<label>.notes.md`) so its account is readable beside the first one's.
- **The fallback is recorded, not silent.** A proposal that reverted appears in the record as declined, with
  the reason in its notes, and it is *never probed*: running a task under a harness that cannot mount
  measures the failure to mount it, not the idea, and a probe is the expensive half of the step. A
  composition that reverted leaves the step's successor equal to the base, so the round reports `unchanged`
  and the next round builds on something that works rather than on a hole.

The earlier behaviour was to keep an invalid tree and report it. That was wrong in a way worth naming: an
unusable successor becomes the base of the next round, so one bad tree quietly poisons every round after it.

### Choosing which answer to deliver

A rule can tell you a round finished and delivered. It cannot tell you the answer is *shaped wrong* — the
right totals in a table with two extra columns and a header row the request never asked for. That is what
`--select` is for: after the rounds, one more session looks at the artifacts and picks one.

```bash
tau harness improve task harness --rounds 3 --select
```

The comparison is **blind**, and that is the mechanism rather than a flourish. Each executed state — the
reference run under the harness you started with, and one successor per carried round — is rendered to
`select/context/candidates/<id>.md` under an id that is a hash: nothing in it says `base` or `round-2`. The
selector is told plainly that some of these came from the unmodified harness and that picking one is a
completely valid outcome, because a judge who suspects the newest thing is the best thing will find reasons
to agree.

Two limits hold it in place:

- **It sees artifacts, not harnesses.** The candidates are the produced files, the request and the source
  material. No diffs, no trajectories, no records — a selector that could see which harness made an answer
  would grade the story instead of the deliverable.
- **It cannot write.** Its tool set is one tool, `read`. Given `write` it would fix the artifact it was
  comparing, and the series would credit an improvement to a harness that never made it. The restriction is
  in the session's registry, so an attempt comes back as *"Tool write not found"* in the transcript rather
  than as a rule in a prompt that hopes.

It answers with `<why>` and one id. An id that was never shown is refused and recorded as a fallback — the
series keeps the harness the carry-forward rule chose, and `series.md` says the selection did not resolve,
rather than quietly defaulting to candidate one. `series.json` carries the whole pool with the mapping from
ids back to origins, written *after* the choice, so the decision can be re-read and argued with.

Selection is off by default: it costs a session, and the rule is enough when the rounds differ in facts.
`select_seed` in `SeriesConfig` fixes the anonymisation, so a selection can be replayed.

## The other loop: what the steps taught

Four rounds against one task improve that task's harness. They do not improve the thing that improves
harnesses — and without that second loop, every new task starts from a blank page and rediscovers the
same three mistakes.

A library is a directory of what previous steps learned:

```text
library/
  INDEX.md                       one line per entry, most reliable first; what a step reads
  entries/<slug>/EXPERIENCE.md   front matter, then the lesson and when to reach for it
  entries/<slug>/harness/        the adopted harness itself, in full
  retired/<slug>/                entries that stopped holding, kept rather than deleted
```

```bash
tau harness improve task harness --library ~/.tau/harness-library --learn
tau harness library ~/.tau/harness-library
tau harness library ~/.tau/harness-library reopen-the-file
```

`--library` makes the step read the library before it proposes: the entries whose `when` line speaks to
this task are written into the run at `context/library.md`, and the editor brief points at them — a
hint from another task, not a rule for this one; use it only if something in *this* step's evidence
points the same way. `--learn` holds one more session afterwards, over the finished step rather than
the task, asking what this step taught about improving harnesses in general.

**An entry that adopted a harness ships it, not a description of it.** When a step names a library, its
successor is filed there as the task's adopted tree, under `entries/<task>/harness/`, with the reflector's
annotation beside it in `EXPERIENCE.md`. That is deliberate. The paper keeps the tree for a reason worth
quoting: *"an entry is the full adopted tree of a task plus an EXPERIENCE.md … executable components are
retained rather than summarised as prose"*. A paragraph saying an earlier task used a checklist cannot be
opened, diffed or copied; the tree can, and an editor told where it lives will copy a whole component that
already survived a task rather than invent one. In the paper's own measurements that is where much of the
library's value is: it is the largest single contributor in its ablation (3.1 and 1.8 points without it,
more than either scoping or composition), and its reuse study counts adopted files copied or adapted from
earlier entries, up to 78% in one area. Pass `--no-adopt` to keep a step's tree out of the library, which
is the right answer only when the task is private or the series is a rehearsal.

Adoption is filed by the step and not by a session, and it is filed even without `--learn`: a harness the
loop chose is a fact about the run, and keeping it should not depend on a model bothering to describe it.
`tau harness library DIR SLUG` prints the entry and then names the files it ships.

**An entry also keeps the attribution table.** `--learn` writes one row per component any candidate changed —
what it changed, the execution difference, and a verdict of `helped`, `hurt`, `no observed effect` or
`confounded` — into `entries/<task>/EDITS.md`, beside the tree it describes. The rows survive even when the
lesson does not: selection compared *artifacts* with the harnesses hidden, so the adopted candidate is not
evidence that its edits worked. An edit that appeared only in a rejected candidate may be the one that changed
behaviour, and one inside the winner may have contributed nothing. After a single step most rows should read
`confounded` — one rollout per candidate isolates nothing — and that is the honest state of the evidence, kept
rather than tidied away.

**The counters are the part worth trusting, and the model never writes them.** `applied` and
`delivered` move only from a step record: an editor cites what it used as `applied -> <slug>`, and if
the successor's run finished and delivered, the cited entries count one more hold. A draft that arrives
claiming `applied: 400` is filed at zero — an entry's prose is an author's claim, its counters are what
happened. A name that is not in the library is reported in `step.json` as an unknown citation rather
than being fatal: the step ran, and the invention is a fact about it.

Three kinds of entry, because three kinds of thing are worth carrying: **invariant** (how agents go
wrong, whatever the domain), **domain** (what a practitioner knows that will not be guessed), and
**trap** — an edit that looked right and was rejected. Traps are the reason the library is not just
more skills: nothing else in the tree remembers a discarded mistake, so a step four tasks later
proposes it again with a straight face.

Retrieval matches on `when`, whole words only: an entry whose lesson merely *contains* a word this task
happens to use is not about this task. Nothing is excluded for failing to match, because a library that
says nothing to a step is a library that never gets consulted again — the matching ones rank first, the
most-tried follow. `tau harness library` exits 1 when a file in the directory will not parse.

This is not the same thing as `memory.md`, and the difference matters when you decide which to use: a
memory is written by the agent that will read it, at the moment it is confident, and it says what the
agent believed. A library entry is written afterwards, by a session whose only input is the record of
what happened, and it carries the counters of what happened since. When they disagree, believe the
counters.

## Against the paper

This machinery is an implementation of *Harness^2: Recursive Agent Harnessing for an Open World*
(arXiv:2610.14224), checked claim by claim rather than inspired by it. The table is what a reader who has
read the paper needs: which claim is where, and which is not here.

| The paper | Here |
|---|---|
| A harness is `H = (c1, …, cK)` of file components, `K = 8` (Fig. 2, Table 5) | `harness/components.rs`: eight `ComponentKind`s, five activation states, and the upstream file names accepted as aliases |
| Each component is *mounted* into an existing agent runtime | `harness/mount.rs` — mounting is not a second runtime: prompt sections, skill search path, script list |
| An execution record `e = (τ, y)`: trajectory and deliverable | `harness/run.rs` `ExecutionRecord` — a session file beside `execution.json`, deliverables fingerprinted by SHA-256 so `b,2 → b,9` counts as a change |
| Candidates are probed "under matched model and environment configurations" | `run::matched(a, b)` returns the list of what differed, not a boolean |
| One contrastive step `Φ(q, H, E; R) → (H′, e′, ξ)` (§2.2.1) | `improve::contrastive_step` returns the step record `ξ` — reference, candidates and probes, composition decisions, successor |
| Two editor scopes: invariant and domain (ablation: removing scoping costs 2.9 / 3.7 points) | `improve::Dimension`, one brief per axis, sessions editing separate copies of the base |
| Parallel recursion: `k` reference executions, `2k` candidates, `k` independent composers each receiving the whole pool (Eq. 2) | width `k` in all three places; `context/composers/compose-j/` |
| Sequential recursion chains `k` steps, each conditioned on the accumulated history (Eq. 3) | `improve/series.rs`, with earlier checkpoints and `context/history.md` handed to each later composer |
| A terminal **blind** selector over the executed states, ids anonymised, artifacts only (Prompt 5) | `improve/select.rs`, `--select`; one tool, `read`, and a choice that refuses an id it was not shown |
| The library keeps the **adopted tree** plus `EXPERIENCE.md`, indexed; "executable components are retained rather than summarised as prose" (D.2) | `library/`: `entries/<slug>/EXPERIENCE.md` beside `entries/<slug>/harness/`, filed by the step rather than by a session |
| Consult the library, then reinforce what was cited; "an entry's prose is an author's claim; its counters are what happened" | `Library::consult` / `digest_for` / `stage_trees` / `reinforce` — the counters move only from a step record |
| Reflect after each task: edit-attribution rows with a `confounded` verdict, and **at most one** durable lesson (Prompt 6) | `library/extract.rs` parses `<edits>` and `<experience>`; `entries/<task>/EDITS.md` |
| An invalid tree is retried **once** with the validator's message, then the stage inherits the tree it started from, and the fallback is recorded (D.2) | `improve::tree_after_repair` |
| "A guard refuses to hand over any working directory that contains a grader verdict, rubric, or score" (D.2) | `harness/guard.rs`, checked where a task opens and where a harness is staged |
| Every session receives its evidence as **files in a working directory**, not inlined in a prompt (D.2) | the run directory is the session's cwd; the brief names the one subtree it may edit |
| Stock on-demand directories hold a placeholder **naming the lever** (D.1) | `tau harness init` writes a `README.md` per lever, which the scanner skips |

**And what is not, said plainly.**

- **C8 is not middleware here.** The paper's eighth component is `plugin/<name>.ts`, code interposed in the
  tool loop outside the model's discretion. Tau compiles its extensions into the binary and loads nothing at
  run time, so a `.md` plugin *declares* that an extension is in the loop and a `.ts` is reported as inert.
  The lever's effect — behaviour the model cannot skim past — is real in Tau, but it is reached by building,
  not by editing a harness.
- **No verifier, and no numbers.** The paper's benchmarks grade outside the loop; nothing here grades at all.
  Every test runs on a scripted provider. So every claim in this guide is that the *machinery* is the
  paper's — `series.md` is an instrument for measuring the effect, and it has only ever been filled in by
  scripted models. Read it as an instrument, not as a result.
- **One task at a time.** Every round is chosen against the same request, so a series converges on that task
  and four rounds of it is a fast way to overfit. `series.md` shows the shape of that failure — always-on
  bytes climbing while deliverables stop changing — and nothing detects it for you. There is no held-out
  task, no cross-task selection, no budget shared across rounds.
- **Nothing adopts on its own.** `improve` leaves a successor beside the record of what it did; `adopt` is the
  command that replaces your harness, so a person reads the diff first. The library is the same: `--library`
  is somebody's decision.

## What is not here yet

Nothing adopts on its own. `improve` leaves a successor beside the record of what it did, and `adopt`
is the command that replaces your harness, so that a person reads the diff first.
