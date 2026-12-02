# Project trust

Some files in a project are instructions for the agent. A repository you just cloned could
carry an `AGENTS.md` that tells the agent to do something you would not ask for. So Tau reads
such files only from projects you have said you trust.

**Trust decides what Tau loads. It is not a sandbox.** Once the agent is running, its tools
can read and change whatever your user account can, in a trusted project and in an untrusted
one alike.

## What needs trust

| Kind | Files |
|---|---|
| Instructions | `AGENTS.md` (or `CLAUDE.md`) from the project root down to the working directory, and in `.tau/` and `.agents/` |
| Skills | `.tau/skills/*/SKILL.md`, `.agents/skills/*/SKILL.md` |
| Prompt templates | `.tau/prompts/*.md`, `.agents/prompts/*.md` |
| System prompt files | `.tau/SYSTEM.md`, `.tau/APPEND_SYSTEM.md` |
| Themes | `.tau/themes/*.toml` |

Your own files under `~/.tau` and `~/.agents` never need it. A project that has none of the
files above needs no decision at all.

Code is not on the list, because a project cannot add any: [extensions](extensions.md) are
compiled into the `tau` binary, so opening a repository never runs something from it.

## How Tau decides

The first of these that applies wins:

1. What was decided for this run only: `--approve` or `--no-approve` on the command line, or
   an answer of that kind in the interface. Nothing is saved.
2. The project has nothing that needs trust.
3. A saved decision for the directory, or for the nearest directory above it that has one.
4. `default_project_trust` in `config.toml`: `"always"` or `"never"`. The default, `"ask"`,
   goes on to the next step.
5. In the interface, Tau asks. Everywhere else (print mode, RPC), the answer is no.

When the interface asks, it shows what kinds of files the project has and how many, without
showing their content, and offers:

| Choice | Effect |
|---|---|
| Trust this folder | Saved. |
| Trust the folder above it | Saved for the parent, so every project in it is trusted. |
| Trust it for this session only | Not saved. |
| Do not trust this folder | Saved. |
| Not now | Not trusted this time; Tau asks again next time. |

The list opens on **Not now**, so Enter alone changes nothing. It takes no keys until the
keyboard has been still for a moment, and typing does not filter it: what you were typing when
the question appeared cannot answer it. **Esc** means the same as **Not now**.

When project files are skipped, Tau says so: the interface shows a note, print mode writes a
line to standard error, and `/resources` lists it.

`/reload` decides again by the same steps, without asking. `/new` keeps what was decided for
the run, so you are not asked twice.

## Changing a decision

```bash
tau trust             # what is decided for this directory, and which files are concerned
tau trust yes
tau trust no
tau trust forget      # remove the decision saved for this directory
tau trust yes --cwd ~/code/other-project
```

`forget` removes the decision saved for the directory itself. A decision saved for a
directory above it stays and goes on applying; Tau says which one, and how to remove it.

Inside a session, `/trust`, `/trust yes`, `/trust no` and `/trust forget` do the same and
reload the project's files at once. The three that change something wait until Tau is not
working: interrupt first. They are also the last word: what was decided for the run only, by
a flag or by "for this session only", ends there, also for the sessions you go on to with
`/new`, `/resume` and `/fork`.

After `/trust forget` nothing is saved and nothing is decided, as in a project nobody has
decided about. So the project's files are not loaded, and Tau asks again when it next opens
a session here: at `/new`, `/resume` or `/fork`, or the next time it starts. With
`default_project_trust = "always"` it does not ask, and loads them at once.

What is decided for one run is decided for one project, and holds there for the rest of the
run. A session you resume from another project works there, and that project is decided on
its own; when you come back, what was decided for this one still stands.

Decisions are saved in `~/.tau/trust.json`. If that file cannot be read, or Tau cannot even
tell whether it is there, Tau trusts nothing and tells you; a damaged file never turns into
trust. It does not ask either: the file may
hold a "no" for this very project, and an answer would go over it unseen. `--approve` still
loads the project's files for one run, which is you deciding in full knowledge.
