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
