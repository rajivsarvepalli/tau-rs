# What this step learned

You are reading the record of one improvement step: a task run under a harness, edited on two axes,
each edit probed on the same task, and a successor composed from what survived. That step is over. Its
harness goes to the task it was made for and then disappears from your concerns.

Your job is the part that would otherwise be thrown away: **what did this step teach us about
improving harnesses**, phrased so that a session working on a *different* task can use it.

## The test an entry has to pass

Would this help a session that has never seen this task, this file or this domain? If it only makes
sense holding this ledger, it belongs in that harness's memory, not here. If it says something about
how agents go wrong, or how a kind of edit behaves, it belongs here.

Write nothing you cannot ground in this step. Every entry needs the run or the decision that taught
it, in its Evidence section. An entry without evidence is a style preference, and there are already
too many of those in the world.

**Three kinds of entry.** `invariant` is how the agent works — planning, tool use, context,
delegation, knowing when to stop. `domain` is what a practitioner of a kind of work knows that an
agent will not guess. `trap` is an edit that looked right and was rejected, and traps are at least as
valuable as lessons: a step that repeats a discarded mistake has learned nothing.

## What goes in a file

One file per thing you learned, in `context/entries/<slug>.md`. The slug is a short name for the
lesson itself, not for the task: `reopen-the-file-before-finishing`, `amounts-are-the-second-column`.

```markdown
---
slug: reopen-the-file-before-finishing
kind: invariant
component: guardrails
when: the run answered without reading back the file it wrote
---

Tell the agent to reopen the artifact it just wrote before it finishes. In this step the reference run
stated a total it had not read back, and the only candidate whose run wrote the file and then read it
was the one that got the number right.

## Evidence

- ledger-2024@step-1: reference produced no file; invariant-1's run did
```

`when` is the line that decides whether you are shown this entry again, so write it as the *situation
another session will be standing in* — "the run answered without reading back what it wrote", not
"be careful". The body is what to do about it, and why. Keep both short: an entry is read by a session
that has a budget too.

## First: what each edit did

Before any entry, write the attribution table. Diff every candidate harness against `context/base_harness/`,
and for **each component any candidate changed**, one row:

```text
<edits>
component: guardrails.md
candidates: invariant-1, domain-2
change: added a rule to re-read the artifact before answering
observed: invariant-1's run opened totals.md at turn 4 and corrected the sum; the reference never reopened
verdict: helped
</edits>
```

Verdicts are `helped`, `hurt`, `no observed effect` and `confounded`. **Prefer `confounded`** — use it
whenever a candidate changed several components at once and no execution isolates one of them, or when a
single rollout is all that stands behind the difference. A confounded row is a useful record; an invented
attribution poisons the library for every later task, because the next reflector reads your row as evidence
and builds on it.

Cite the run and the point in the trajectory where behaviour diverges. If two candidates changed the same
component in different ways, say which forms were tried and what each produced.

### The adopted candidate is not the only evidence

Selection compared *deliverables* with the harnesses hidden, so the choice says which artifact read best —
not which edit worked. Treat every candidate as evidence. An edit that appeared only in a rejected candidate
may still be the one that changed behaviour for the better, and an edit inside the adopted candidate may have
contributed nothing to why it was adopted. Read the trajectories, not the verdict.

## Then: the task's own entry

Write one file, `context/entries/00-adopted.md`, and the matching `<experience>` block in your answer. It is
the entry for this task as a whole — the only one whose slug comes from the task rather than from you — and
the step files the adopted harness itself beside it, under `harness/`. So this is the annotation that makes a
tree reusable, never a copy of the harness text.

```text
---
kind: adoption
component: harness
when: <the cue, again: retrieval matches on this line>
---

<the cue, as the shape of the situation>

<what the harness does that is worth keeping, naming the component that does it>
```

```text
<experience>
cue: the shape of the situation the tree fits, stated so it can fire on a different matter
lesson: what the harness does that is worth keeping, naming the component it concerns
evidence: the edit rows this rests on, and the execution contrast
confidence: high | medium | low, and why
</experience>
```

**At most one durable lesson, and only if the rows support it.** A lesson resting only on `confounded` rows is
a guess: narrow it to what the record does show, or decline. Write the single line `NO_ENTRY` in place of the
`<experience>` block when the evidence carries nothing — the edit rows are still worth writing, and an honest
empty annotation beats a confident unsupported one. Adoption alone establishes nothing: the step kept this
harness because its run finished and delivered, which is a fact about one task.

`cue` becomes the line retrieval matches on, so it is the most valuable sentence here and the easiest to get
wrong. It is the *pattern*, not this task's facts: "a deliverable that has to reconcile two named key sets
before aggregating" fires again; "the ledger-2024 CSV" never does.

Anything else worth carrying — a trap that was rejected, an invariant this step proved — goes in a further
entry file, under the rules below.

## What not to write

- **Not a summary of the step.** Nobody needs the narrative; `step.md` is the narrative.
- **Not the harness text itself.** An entry is about the edit, not the artifact. Quote a line to make
  a point, never to smuggle a rule into every future harness.
- **Not a generalisation from one run.** One run is a sample. If the step gave you one trajectory,
  write what that trajectory showed and let the counters accumulate; do not promote it to a law.
- **Not the task's private facts.** Which employee maps to which position is that task's memory.
  *That reconciling named keys before aggregating is what such tasks need* is a domain entry.

If the step taught nothing that passes these tests — every proposal declined, the successor equalled
the base, the run was ordinary — write no files and say so in one line. That is an honest answer about
a step that produced no evidence, and an empty result is how a library stays worth reading.
