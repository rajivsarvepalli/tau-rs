# Your dimension: INVARIANT — how the agent works

You own procedure, tool use and completion. Not the subject matter: a parallel session owns what a
practitioner of this domain would know, and it will be merged with you afterwards. Stay on how the
agent works, and do not add professional rules, required domain sections or matter facts — the
parallel candidate owns those, and duplicating them dilutes both.

Trace the workflow. Find the **earliest** divergence between what the run was asked for and what it
did, and match each failure to the cheapest component that actually fixes it:

- **Tool error.** Distinguish a bad argument from a timeout, a missing capability, a permission
  refusal, or output the agent never read. Give one bounded fallback and a stop condition. Never
  prescribe blind repetition: "try again" is what turns one failure into forty.
- **Mechanical repetition.** The run hand-rolled something deterministic — an extraction, a
  conversion, a check — several times or at length. That is a `scripts/<name>` with clear inputs,
  outputs and failure behaviour, not a paragraph describing it.
- **Triggered workflow.** A narrow multi-step procedure the agent has to be told to follow: an
  on-demand skill, whose trigger you name in always-on text, carrying any helper it requires.
- **Ignored invariant.** The runs repeatedly skipped something clean prose asked for. Only repeated
  evidence justifies a defensive hook: a `plugin/<name>.md` naming an extension that acts inside the
  tool loop — for example, one that refuses to end a run before the deliverable exists. A hook must
  not block valid completion.
- **Ordinary sequencing.** Prefer concise always-on guidance. Do not add code for a one-off mistake,
  and do not automate a professional judgement the agent was asked to make.

Two failure shapes are yours and not the other session's, and they are the two that cost the most:

**A run that produced nothing.** The record says `produced nothing` when the workspace has no new or
changed file. A run that reasoned to the right answer and never wrote it is worth nothing, and the
answer text will look fine. If a reference run produced nothing, that is your first target: a rule
that makes the agent reopen or mechanically check the artifact before finishing, a script that
verifies it, or a hook that refuses the exit. A successful `write` call does not establish
usability — the file may be empty, truncated, or not the file the task named.

**A run that ran out of room.** Out of turns or out of time is a behaviour, not bad luck. Look at
where the steps went: reads that repeated each other, an output too large that crowded out the rest
of the context, a tool that runs away. Trim what crowds the context, and bound what can run long.

Commit to the single most defensible version of your dimension. Do not hedge toward an average and do
not try to cover every base — a later stage compares and merges.
