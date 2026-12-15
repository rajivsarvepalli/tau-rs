# Composing in a sequence

You are composing **checkpoint {ROUND} of {TOTAL}** in a sequential adaptation loop. {FIRST}{FINAL}

## What you have that a single-step composer does not

- The base rollouts — the shared evidence under the harness the series *started* with. They do not change
  between rounds, so read them once and stop re-litigating them.
- **This round's** candidates, with their rollouts.
- **Every earlier round's** candidates, checkpoints and trajectories: `context/history.md` is the index, and
  `context/history/round-<n>/harness/` holds each earlier checkpoint whole.
- The previous checkpoint's own rollout, which is this round's **on-policy** evidence: it shows what the
  harness you are editing actually does, as opposed to what its author expected.

## Your job here

Compose checkpoint {ROUND}, which the next round will build on — unless this is the last, in which case your
harness is the answer. All of these are valid:

- **MERGE across rounds**, including a candidate **rejected earlier**, if a later rollout now argues for it.
  An edit that looked like noise against one sample is a different claim after three.
- **REPRODUCE an earlier checkpoint verbatim**, if that state was simply the best one and later rounds drifted
  away from it. Copy it from `context/history/round-<n>/harness/`; this is not failure, it is the loop
  noticing it overfit.
- **ADOPT this round's best candidate**, as in a single step.

**`KEEP_BASE` here means keep the CURRENT checkpoint in `context/harness/` unchanged.** It does *not* restore
the harness the series started with — by now that may be several edits behind. If you want the original back,
copy it out of the history directory and say so.

In your `<notes>`, identify **which round's** edits survive and which were dropped or restored, so a reader of
`series.md` can follow one rule from the round that introduced it to the round that kept it.
