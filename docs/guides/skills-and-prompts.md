# Skills and prompt templates

Both are Markdown files you write once and reuse. A **skill** is knowledge the agent picks up
when a task calls for it. A **prompt template** is a prompt you send by name.

## Where they live

| | Yours, for every project | In a project |
|---|---|---|
| Skills | `~/.tau/skills/`, `~/.agents/skills/` | `.tau/skills/`, `.agents/skills/` |
| Prompt templates | `~/.tau/prompts/`, `~/.agents/prompts/` | `.tau/prompts/`, `.agents/prompts/` |

The `.agents` directories are shared with other agents that follow the same layout. When two
places define the same name, the later one in this list wins: `~/.tau`, `~/.agents`,
`.tau`, `.agents`. A project's files are loaded only when you
[trust the project](project-trust.md).

`/resources` shows how many were loaded and what was wrong with any that were not. `/reload`
reads them again.

## Skills

A skill is a directory with a `SKILL.md` in it. The directory's name is the skill's name.

```text
~/.tau/skills/
  release-notes/
    SKILL.md
    template.md        anything else the skill needs
```

```markdown
---
description: Write release notes from the commits since the last tag
---

# Release notes

1. Run `git log $(git describe --tags --abbrev=0)..HEAD --oneline`.
2. Group the commits under Added, Changed and Fixed.
3. Fill in `template.md` from this directory.
```

The system prompt lists each skill's name, description and location. The agent reads the
whole file with its `read` tool when a task matches the description, so a skill costs a line
of context until it is used. Write the description for that purpose: say when the skill
applies.

- Without a `description`, the first line of the file is used.
- `disable-model-invocation: true` keeps a skill out of the system prompt. You can still use
  it yourself.
- Paths inside a skill are relative to the skill's directory.

To use a skill yourself, type `/skill:release-notes`, optionally followed by a request:

```text
/skill:release-notes for version 2.1
```

That sends the skill's text and your request as one message. `/skills` lists the skills to
choose from, and typing `/` completes their names.

## Prompt templates

A prompt template is a Markdown file. Its file name is the command that sends it. With this
in `~/.tau/prompts/review.md`:

```markdown
---
description: Review a change for correctness
---
Review $1 for correctness and missing tests. Focus on: ${@:2}
```

typing

```text
/review src/parser.rs error handling
```

sends "Review src/parser.rs for correctness and missing tests. Focus on: error handling".

Arguments are split on spaces; quotes keep words together. In the template:

| Placeholder | Becomes |
|---|---|
| `$1`, `$2`, ... | The first, second, ... argument. |
| `$@`, `$ARGUMENTS`, `{{ arguments }}` | All arguments. |
| `${1:-main}` | The first argument, or `main` when there is none. |
| `${@:2}` | The arguments from the second on. |
| `${@:2:3}` | Three arguments, starting at the second. |

A template with no placeholder gets the arguments added at the end.

A template cannot take the name or alias of a built-in or extension command. Tau skips it and says so in
`/resources`. `/prompts` lists the templates to choose from.
