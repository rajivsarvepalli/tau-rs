# 111. Contrastive Propose-Probe-Compose

**Task.** Raise PR 3 of the Harness^2 implementation: the improvement step, where a harness is
edited by sessions that can see the reference run, each candidate is probed on the same task, and a
third session composes the survivors into a successor.

**Result.** Done. `crates/tau-coding/src/harness/improve/` holds the step; `tau harness improve
TASK [HARNESS]` runs one, and `tau harness adopt STEP_DIR` moves its successor over the live
harness. 17 unit tests in `improve/tests.rs`, three end-to-end CLI tests over a scripted provider,
one of which runs fourteen turns across five sessions and then adopts what came out.

**What landed.**

- `contrastive_step(task, harness, run_dir, base, config)` orchestrates: reference run, one proposal
  per dimension, a probe per candidate, a composition, a successor run. The base harness is copied
  into `context/base_harness/` *before* anything is proposed, so the thing the successor is scored
  against survives a misbehaving session.
- Two dimensions, `invariant` and `domain`, each with its own brief in `prompts/`, over a shared
  preamble. Two sessions asked to "improve this" produce prose at the problem; two sessions each
  forced onto one axis produce things that can be merged.
- An editor session is a real `CodingSession` with four tools (`read`, `write`, `edit`, `bash`)
  rooted at the run directory, no memory, no skills, no `@`-file walk, and no network unless
  `--allow-curl` said otherwise. Its trajectory goes to `stages/<label>.jsonl` whether it finished or
  died: a session that failed to propose is a finding, not a missing file.
- The `<notes>` block the paper's editors emit is parsed into `Decision { action, edit, evidence }`,
  kept verbatim when it does not parse, and re-emitted at `stages/compose.notes.md`. A session that
  *says* it changed something and changed no file gets a note in the candidate's `diff.md` saying
  exactly that.
- The composer is given the union of both proposals as a starting point and a rule against
  "tightening" anything: a candidate that cut a rule to save characters and scored worse is in front
  of it as a rejected candidate, not as an example.
- Successor validation *reports*, it does not revert. A step that produced a broken successor is the
  interesting case; the record holds `successor_problems` and the successor directory on disk.

**Dead ends.** A first cut of `RunDir::candidate_harness` wrote each candidate's harness *in place*
over the working copy, so the composer's "before" was whichever probe had run last. It became
`candidate_dir(label)/harness`, a real copy; the step record's `matched()` comparison stopped being
nonsense after that. The `StageOutcome::changed` list also started life as paths under the working
copy, which made two candidates' edits indistinguishable; it is now relative to whatever directory
the session was pointed at.

**What surprised me.** I wrote the successor-run comparison expecting the interesting case to be a
candidate that scored *better*. In the scripted end-to-end run the notable case is a candidate whose
harness shrank and whose run then produced nothing — the "worse" branch is the common one when an
editor is allowed to shorten, which is exactly what the composer brief says out loud.

**Follow-ups.** The paper's own §Limitations notes that the verifier is task-specific and the
pipeline can overfit the tasks it is shown. Nothing here fixes that; `tau harness adopt` exists
because a human is meant to be in the loop, and the record is meant to be *read*.

**Docs.** `docs/guides/harness-components.md` gains "From one run to a better harness"; the
`tau harness` row of `docs/reference/cli.md` gained `improve`, `adopt`, `--editor-model`,
`--editor-turns`, `--editor-timeout`.
