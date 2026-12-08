# The interface

`tau` with no flags opens the interactive interface.

```text
┌──────────────────────────────────────────────┬──────────────┐
│ the conversation                             │ sidebar      │
│                                              │ (optional)   │
├──────────────────────────────────────────────┤              │
│ status: what Tau is doing                    │              │
│ ──────────────────────────────────────────── │              │
│ › your prompt                                │              │
│ model · thinking · context · cost   where    │              │
└──────────────────────────────────────────────┴──────────────┘
```

The last line shows the model, the thinking level, how full the context is and what the
session has cost so far. At its right end are the session's name, the working directory and,
inside a Git repository, the branch that is checked out.

## Writing a prompt

- **Enter** sends. **Shift+Enter** starts a new line; so does **Ctrl+J**, which works in every
  terminal (Shift+Enter needs a terminal that supports the kitty keyboard protocol; without it
  the terminal sends the same code for Enter and Shift+Enter).
- **Up** and **Down** move through the lines of the prompt and, at its first and last line,
  through your earlier prompts.
- **Ctrl+A / Ctrl+E** go to the start and end of the line, **Alt+B / Alt+F** (or Alt+Left /
  Alt+Right) move by word, **Ctrl+W** deletes a word, **Ctrl+U** deletes to the start of the
  line.
- Pasting works, including several lines at once. A file dragged into the terminal arrives
  as a paste of its path: Tau puts the path into the prompt, in quotes when it has a space in
  it, however your terminal wrote it (escaped, quoted, or as a `file://` address).
- **Ctrl+C** clears the prompt. On an empty prompt it interrupts Tau if it is working, or
  cancels a login that is in progress; otherwise pressing it twice quits. The second press
  counts for two seconds, and only if no other key, and no pasted text, came in between.
  **Ctrl+D** quits when the prompt is empty. While a list or a question is open, both keys go
  to it: Ctrl+C closes it, Ctrl+D does nothing.
- What you enter while Tau starts, before the session is open, is kept and sent in order
  once it is. The status line says how many messages wait.

### Completions

- Type `/` for the commands, prompt templates and skills. Keep typing to narrow the list;
  **Tab** or **Enter** takes the highlighted one. A command you have typed in full is the
  highlighted one, and Enter sends it as it is. Enter also sends a command typed under
  another of its names (`/exit` for `/quit`) or in capitals.
- A prompt you bring back with Up gets no list until you change its text, so Up and Down
  keep going through the earlier prompts, and moving the cursor with Left, Right, Home, End
  or the like does not bring the list back on its own.
- Type `@` for files and directories of the project. The list follows `.gitignore`, and it is
  built in the background, so typing never waits for it. Hidden files such as `.env.example`
  and `.github/` are in it; `.git`, `node_modules` and other folders that tools fill are not.
  Taking a suggestion puts the path into your prompt.
- A reference that leaves the project is completed too: `@../sibling/`, `@~/notes/` and an
  absolute `@/etc/hosts` each list the directory they name, and the path stays written the way
  you typed it. The index stops at the project's edge on purpose — a huge folder is not walked
  because someone opened Tau in the middle of it — so those three are answered by reading the one
  directory, not by indexing the world.
- After `!`, a word that can only be a path is completed: `!cat src/mai` offers `src/main.rs`,
  and `!git ch` offers nothing, because a subcommand and a flag are not files and a list of files
  in front of them is noise.

### Shell commands

`!command` runs a shell command and adds the command and its output to the conversation, so
the model sees them on its next turn. `!!command` runs it and keeps it out of the model's
context; it is still saved in the session and shown in the transcript.

As soon as the prompt starts with `!`, its marker turns from `›` into `$` and the line changes
color, so you can see that Enter will run a command instead of sending a message.

### Images

Mention the path of an image file (png, jpg, gif or webp, up to 5 MB) in your prompt and it is
attached, when the model accepts images. A path with a space in it goes in quotes. Dragging a
file into the terminal writes its path for you.

Use **Shift+arrow** to select and replace prompt text. Pastes over 2,000 characters show as
a short label. The full text is sent; deleting the label drops that paste. If a folded
paste belongs to a command, Enter first expands it for review.

## While Tau is working

- **Esc** interrupts. Tool calls that were running get a result that says they were
  interrupted, so the conversation stays valid.
- **Enter** sends your message as *steering*: the agent reads it after its current step.
- **Alt+Enter** queues a *follow-up*: it runs when the agent would otherwise stop.
- **`/later <prompt>`** hands a message in for when the session is quiet, and it outlives the run.
  Steering and follow-ups belong to the run that is going and live in memory; `/later` is written to
  the session file, so a prompt you handed in before closing Tau is still waiting when you reopen.
  The session then says how many wait and runs nothing until the next settle, or until `/later run`.
  Interrupting spends no part of it — a stop is a stop.
- **Up** on an empty prompt takes back a queued message, to change it or drop it: the
  follow-up you queued last, or the steering message you queued last when no follow-up waits.
- Interrupting gives queued messages back to you: they return to the prompt.
- A message that comes back is never dropped. If you have typed something by the time it
  arrives, it is put in front of that.
- The tab title says `tau · <the session's name>` while it waits, and carries a moving mark at
  the front while a run is going, a command or a session change is still out with the session, or a
  session is still opening. It is the one thing about this
  window visible from another tab, so the mark comes first: a narrow tab bar cuts the name off
  from the right. A question on screen is not shown there — a question asks to be answered, and
  holds the title still.

## Finding what scrolled past

The transcript is a scrollback, and the useful thing in it is usually above the fold. `/find`
searches the conversation you are in and goes to what said it:

```text
/find rate limiter
/find vault schedule
```

Every word has to turn up in one thing said — one message, one answer, one tool's output — which is
the same rule `tau sessions --query` uses across sessions, so the two do not mean different things by
the same shape of question. Ordering is where they part, and deliberately: `--query` ranks, because ten
matching sessions are a list you choose from, while `/find` keeps the conversation in the order it
happened, because a match is also a place in a transcript and offering the *best* one before the
earliest one would make the list useless for reading back through. It searches the conversation rather
than the screen: thinking, and the whole of a tool's output even when the transcript is showing ten
lines of it, are included, and each row says what kind of thing said it. Finding the words inside a
test's failure output is a different answer from finding them in an answer, and the row tells you
which.

Choosing a row puts that thing at the top of the view. Nothing else changes: the conversation is not
re-folded, re-sorted or marked up, because what scrolled past is the record of what happened. Typing
narrows the list from the words you already gave, and Esc comes back to where the view had gone.


## Reading the conversation

- **PageUp / PageDown** scroll, **Ctrl+Home / Ctrl+End** jump to the start and the end, and
  the mouse wheel scrolls. While you are scrolled up, new output does not move what you are
  reading.
- Tool output is cut to six lines. **Ctrl+O** shows it in full, and opens summaries.
- To go back to something already read rather than scroll to it, use
  [ `/find`](#finding-what-scrolled-past): it searches the whole conversation, collapsed output
  included.
- The calls of one answer are grouped under one headline — `┌ 3 tool calls · read ×2, bash` —
  and the rows hang off it. An answer that asks for three files did one thing three times, and
  five unconnected rows make you work that out yourself. A single call gets no headline; there is
  nothing to group. The count is what has arrived so far, so the line stays true while the answer
  streams.
- Thinking is hidden behind a one-line marker. **Ctrl+T** shows it.
- Tau takes the mouse for the wheel, so to select text hold your terminal's modifier while
  dragging (Shift in many terminals, Option in others). `/copy` puts the last answer on the
  clipboard, in terminals that let programs set it (the OSC 52 sequence).

## Lists

`/model`, `/favorites`, `/resume` (or **Ctrl+R**), `/tree`, `/skills`, `/prompts`, `/tools`,
`/theme`, `/login` and `/logout` open a list. Type to filter it, **Enter** chooses, **Esc**
closes.

- In `/model`, **Tab** switches between all models and favorites. **Space** marks or unmarks
  a favorite when the search is empty; **Ctrl+Space** does it with a search. `/favorites`
  also lets you edit the list. **Ctrl+P** and **Alt+P** cycle through favorites in the prompt.
- **Shift+Tab** steps through the thinking levels of the model.

## When Tau asks you something

Tau asks before it loads a project's own instructions (see [project trust](project-trust.md)),
and an extension can ask a question of its own. A question appears over the conversation.

- A question that lists choices also takes an answer typed in place of one of them. Typing filters
  the list, and the last row is what you typed: press **End** and **Enter** to answer with it, and
  it says so while there is nothing typed.
- It takes no keys until the keyboard has been still for a moment, and shows `one moment…`
  until then. What you were typing when it appeared never answers it: the text goes on into
  the prompt, and Enter, Esc and the other keys do nothing until the question takes keys.
- Questions wait their turn: the next one appears when the one on screen is answered. A list
  you open yourself goes in front, and the question comes back when you close the list.
- **Esc** closes a question without an answer; whoever asked is told that nobody answered.
  For the question about trusting a project that is the same as *Not now*: Tau starts
  without the project's instructions and asks again next time.
- **Enter** does nothing while no row matches what you typed.
- A question whose asker has stopped waiting, for example an extension that gave it a time
  limit, leaves the screen by itself.
- A list that Tau opens by itself, the list of providers when no session could be opened,
  waits for a still keyboard in the same way.

## Leaving

When you quit, the terminal is given back at once and the session is closed after that.
Closing stops a run in flight and tells extensions. It waits at most five seconds for a run or
an extension that does not stop; then Tau leaves and says so. If the session was saved, Tau
prints the command that resumes it.

Tau leaves the same way when the terminal is closed or the process is asked to end (the
signals `SIGHUP` and `SIGTERM`, and `SIGINT` when another program sends it): the terminal is
given back and the session is closed. The exit status is then 129, 143 or 130, as a shell
reports a program that a signal ended. A terminal that is gone counts as `SIGHUP` also when
no signal says so. A signal that comes while the session closes ends the wait for it.

## When a part of Tau fails

A failure in a part the rest can go on without (an extension, a background task) is shown as
an error in the conversation, with the place it happened. It is not printed across the screen.
The first three are shown. Later ones are printed when you leave, after the terminal is back
to normal: up to 50 of them, and a count of the rest. So is a failure that ends the
interface, so that you can read it.

## The sidebar

`/sidebar` shows or hides a panel with the session's name, the model, how full the context is,
token and cost totals, queued messages, and status lines from extensions. It needs a terminal
at least 96 columns wide. Set `sidebar_position = "left"` or `"right"` under `[tui]` in
`config.toml` to start with it on that side. Use `"off"` to start hidden (or `sidebar = false`
to start hidden while keeping your preferred side).

Click **Tools**, **Skills**, **Prompt templates** or **Instruction files** in the sidebar.
The keyboard alternatives are `/tools`, `/skills`, `/prompts` and `/context browse`. Enter
reads a tool's description and argument schema or opens an instruction file. In the skills
and prompts lists, Right previews the selected file and Enter inserts its command. These are
read-only views of what the session already loaded. Edit the file in your editor, then run
`/reload` to see the change in Tau.

## Settings

Under `[tui]` in `~/.tau/config.toml`:

```toml
[tui]
theme = "dark"               # ansi (default), dark, light, high-contrast, or your own
sidebar_position = "left"
show_thinking = true
turn_notification = "bell"   # or "desktop"; after runs longer than ten seconds

[tui.keybindings]
toggle_thinking = "f2"
```

See [keys](../reference/keybindings.md) for every action that can be rebound and
[themes](themes.md) for writing a theme.
