# Project instructions

Tau reads `AGENTS.md` files and puts them into the system prompt, so the agent knows how your
project works before you say anything: how to build it, which conventions to follow, what not
to touch.

```markdown
# AGENTS.md

- Build with `cargo build`, test with `cargo test --workspace`.
- Run `cargo clippy --all-targets` before saying a change is done.
- Never edit files under `vendor/`.
```

## Which files are read

In this order, broadest first, so that more specific files come later and can refine earlier
ones:

1. `~/.tau/AGENTS.md`, then `~/.agents/AGENTS.md`: your own instructions, for every project.
2. Every `AGENTS.md` from the root of the project down to the directory you started Tau in.
   In a monorepo, that is the repository's file, then each package's on the way down.
3. `.tau/AGENTS.md` and `.agents/AGENTS.md` in the directory you started Tau in.

The root of the project is the nearest directory above you that holds `.git`. Outside a Git
repository it is the nearest directory with a project file (`Cargo.toml`, `package.json`,
`pyproject.toml`, `go.mod`, `setup.py`, `uv.lock`, `.hg`), and failing that, the directory you
are in.

A directory that has no `AGENTS.md` may have a `CLAUDE.md` instead; Tau reads it the same way.

Files inside the project (2 and 3) are read only when you
[trust the project](project-trust.md). Your own files (1) always are.

## Seeing what is in effect

- `/context` lists the instruction files in use, broadest first, and says about how much each one
  takes of the context and what share of the instruction text that is. The figures are the same
  estimate the context meters use — a file's size divided by four, not a tokenizer's answer — so
  they are for comparing two files, not for booking a cost. Every one of these files goes with
  every turn, which is why a directory's `AGENTS.md` is worth keeping short.
- `/system` shows the whole system prompt, part by part, with the file or setting each part
  comes from. Nothing about the prompt is hidden.
- `/reload` reads the files again after you change them. The new prompt applies from the next
  message.

## Replacing or extending the system prompt

| File | Effect |
|---|---|
| `.tau/SYSTEM.md` in the project, else `~/.tau/SYSTEM.md` | Replaces Tau's own system prompt. |
| `~/.tau/APPEND_SYSTEM.md`, then `.tau/APPEND_SYSTEM.md` in the project | Added after the system prompt. Both are used when both exist. |

The same from the command line, for one run:

```bash
tau --system-prompt "You are a careful code reviewer."
tau --system-prompt reviewer.md              # a file works too
tau --append-system-prompt "Answer in French."
```

`--system-prompt` wins over any `SYSTEM.md`. Instruction files, skills, the date and the
working directory are still added after a replaced prompt.

## Turning it off

`tau --no-context-files` reads no instruction files for that run.
