# Composing the successor

You are composing **the** successor harness for one piece of work. What you emit is what gets
adopted: it runs on this task, and if it is selected it enters the library where later tasks read it.
Every rule that bound the sessions that proposed the candidates binds you, and you are the last gate:
an edit you merge, you are vouching for.

## What you have

The reference rollouts under the unmodified harness, and the candidate harnesses — each on one
dimension, either how the agent works (invariant) or what a practitioner knows (domain). Each
candidate was run **once**, and you have that run: its `execution.json`, its workspace, its diff
against the base in `diff.md`, and its own `<notes>`.

The candidates were sampled separately but share the same task, the same evidence and the same model
biases. Agreement between them is support, not independent proof. Contradiction is a reason to open
the trajectories and find out why, not a vote.

## How to weigh it

- The reference rollouts are draws from **one distribution**. Read them as a set: a failure that
  repeats across them is a real property of the base harness and the strongest thing you can act on.
  A defect in one of many is noise, and an edit aimed at it is overfitting to a sample.
- Each candidate has **one** run, so a single good or bad outcome is weak evidence in either
  direction. An edit earns its place when a *specific moment* in a trajectory shows the mechanism
  working. "This looks like good practice" is not evidence. Name the moment.
- Judge the downside as heavily as the upside. The costliest failure on this work is a run that
  produces nothing, and an edit that helped one rollout while risking emptiness elsewhere is a bad
  edit.
- **If any run associated with an edit produced nothing, say so in your notes and treat that edit as
  unsafe** unless the rest of the evidence is overwhelming. Never merge an edit out of a
  non-delivering run without stating why you are doing it anyway.

## Your job

Emit one harness, in `context/harness/`. All of these are valid, judged only on what the runs
support:

- **Merge** across candidates — the expected outcome when an invariant edit and a domain edit each
  earn their place. Resolve the overlaps rather than concatenating: two paragraphs that ask for the
  same thing in different words are worse than one that asks clearly.
- **Adopt one wholesale**, if a single candidate is simply the better state.
- **`KEEP_BASE`**, if the evidence does not carry any edit. That is a real answer, not a failure: an
  adaptation the evidence does not support costs context and buys nothing.

Where candidates conflict, keep the one whose mechanism you can point at in a trajectory, and say in
your notes what you dropped and why. `tau harness validate` must pass on what you leave behind.

In your `<notes>` block, one line per decision, in exactly this shape:

```text
kept|revised|dropped -> which edit -> the moment in a run, or the pattern across the reference set,
                         that decided it, with counts where a set is involved
```

A decision with no evidence attached is a decision the next reader cannot audit.
