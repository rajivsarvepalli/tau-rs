# Sessions

Every conversation is saved as it happens, in one file you can read.

## Where they are

```text
~/.tau/sessions/
  home-me-code-myproject-3fa9c1/                    one directory per project
    0b6d4c1e-7c0e-4b63-9f0c-1f2d3a4b5c6d.jsonl      one file per session
```

The file appears with the first message; opening Tau and leaving again leaves nothing behind.
Each line is one entry: a message, a model change, a summary, a name, a bookmark. Entries are
only ever added. The [files reference](../reference/files.md) describes the format.

There is no separate index. Listing sessions reads the files (and remembers what it found in
a cache file, `.cache.json`, that is safe to delete), so the list cannot disagree with what
is on disk. Beside each session there is also an empty lock file, `.<session id>.jsonl.lock`,
which lets two Tau processes use one session without writing over each other.

## Coming back

```bash
tau -c                 # continue the most recent session of this directory
tau -r 0b6d            # resume by id; a unique prefix is enough
tau -r "Payments retry"  # or by the name it was given, which no id can hold
tau -r path/to/session.jsonl
tau sessions           # list the sessions of this directory
tau sessions --all     # every project
tau sessions --query "rate limiter"   # the ones that say both words
```

From inside a session, the [recall](../../extensions/recall/src/lib.rs) extension answers the same
question for every project: `/recall rate limiter`.

`--query` reads what the sessions *say*, not only what they are called: every word has to turn up
in one thing said — one message, one bookmark, the session's name. Words are not operators; there
is no quoting, no negation and no pattern. What a command printed counts too, but a session where
the words were said is listed before one where they only scrolled past, and each row says where its
match was found. It reads the session files rather than the listing's cache, so it costs more than
listing, in proportion to how many sessions there are.

What is left is ordered by how good each match is, on three whole numbers rather than on a guess:

- **what kind of thing the words were found in.** A bookmark a person placed leads, then a name, then
  what was actually said, then a summary, then a model name, then what a command printed. A name sits
  below a bookmark because half the names in a list are Tau's own guess from the first message, and
  "Initial Greeting" matching a search for greetings tells you nothing you did not already know.
- **whether they came in the order typed.** `rate limiter` as those two words side by side beats a
  message that says "the limiter watches the rate", which still matches — both are answers, and the
  first is the better one.
- **how often the session returns to them,** worth two at most. Forty lines of a failing build are not
  forty answers: no number of matches inside tool output outranks one sentence a person said.

Two sessions that score the same stay newest-first, which is the order the listing gave them. `/recall`
uses the same rule and the same code, and says so in its header — there the order decides not only what
you read first but *which eight you read at all*, because it lists eight and names the total.

A name is tried only after the id rules have had their turn, so a session whose id begins like
another's name still opens by id, and `/rename`d sessions never shadow one another. Whoever typed
`tau -r 0b6d` gets the same session they always did. A name that fits two sessions decides nothing:
both ids are printed and you pick, which is how an ambiguous id prefix is answered already.

In the interface, `/resume` (or Ctrl+R) opens the current project's sessions. **Tab** toggles
all projects; type to filter by name, model or directory. **F2** toggles active and archived
sessions. **Enter** resumes an active session, or offers to restore an archived one.
**Delete** offers to archive or restore the selected file. Tau asks for confirmation and
will not archive the open session or move a session written by the Python version.
`/resume <id>` goes straight to a session; `/new` starts a fresh one with the same model.

When you leave the interface, Tau prints the command that brings you back:

```text
To resume this session: tau --resume 0b6d4c1e-7c0e-4b63-9f0c-1f2d3a4b5c6d
```

A session resumed from another project works in the directory it was started in, if that
directory still exists. Tau tells you when it does that.

A session restarts with the model it last used. If that model's provider has no credentials
any more, Tau says so and uses your default model instead.

`--session-id ID` starts a new session under an id you choose, so that a script knows it
beforehand. The id must be free: Tau refuses one that any project already has, archived or
not. That includes the ids the Python version of Tau holds in the same `~/.tau`: every
session on its lists, written yet or not, and the name it keeps for a project's default
session.

## Names

After your first message Tau asks the model for a short title alongside the answer. It saves
and announces the title before a successful run settles. If the naming request fails, or the
title is not there 20 seconds after the answer, Tau uses the first words of your message. A
cancelled or failed run discards its candidate. `/name <new name>` takes precedence over
an automatic title. Set `session_naming = false` in `config.toml` to turn it off.

## Going back: the session is a tree

`/retry` is the one-step case of that: it goes back to just before the last thing you said, and
says it again. Anything you add after the command is put after the original as its own paragraph, so
`/retry focus on the lock ordering` re-asks the same question with that said — the guidance is part of
what the model is asked, not a mode the session switches into.

**The answer you rejected is not deleted.** It stays in the tree, off the active branch, reachable
with `/tree`, and it is bookmarked `retried` so the dead end explains itself — several abandoned lines
with no reason are harder to read a week later than one. A branch you labelled yourself keeps your
label: `/retry` will not overwrite the one annotation you wrote on purpose. "That was wrong" is not the same request as "never show it to me again", and a second
attempt is quite often worse than the first, so the comparison has to survive. What changes is where
your next message goes.

`/tree` shows the conversation as a tree and lets you go back to any earlier point.
**Ctrl+F** shows only bookmarks, **Ctrl+T** toggles tool-call rows, and **Ctrl+L** toggles
bookmark times. These controls keep your typed search.

- Nothing is deleted. Your next message starts a new branch from that point, and the old
  branch stays in the file and in the tree.
- Going back to one of *your* messages goes back to just before it and puts its text into
  the prompt, so you can edit it and send it again.
- You can keep a summary of the branch you are leaving. The model writes it (what was tried,
  which files were read and changed) and it becomes part of the new branch's context. You can
  also say what the summary should pay attention to.

`/fork` copies the conversation as it is into a new session and continues there, leaving the
original untouched.

`/label <text>` bookmarks the point the conversation is at, and `/tree` shows the bookmark
next to the entry, so you can find your way back to it: type part of the bookmark to filter
the tree down to it. `/label` with no text removes it. To bookmark an earlier point, choose it
in `/tree` and take "Bookmark this point".

## Exporting

```bash
tau export 0b6d                         # HTML, into the current directory
tau export 0b6d --format md -o notes.md
tau export 0b6d --format jsonl
```

Use `/export` to export the open session. The HTML is a single offline file with an active
transcript, the visible branches under **Tree**, and token and cache figures under **Usage**.
It has text and event filters, light and dark themes, and controls to expand or collapse
folded output. It does not load images or scripts from the network.

Before sharing, check the **Tree** tab too. It includes visible entries from branches you
left. Hidden extension entries are not rendered directly. Visible messages and summaries can
still quote anything the model saw, so review the content before sharing. Tau reminds you
when it omits context-only entries, includes a summary, or adds a private attachment. `--include-jsonl`
adds a download of the parsed session, including its header and hidden entries. Inside a
session, `/export --include-system` also includes the
current system prompt. It may contain private instructions or differ from an earlier request's
prompt. Both attachments are off by default, and the HTML footer says which are present.

## Archiving and deleting

```bash
tau rename 0b6d Payments retry   # name it from outside, as many words as the name needs
tau archive "Payments retry"     # hide a session from the lists, named or numbered
tau sessions --archived
tau unarchive "Payments retry"
tau delete 0b6d        # remove its file, after saying which one
```

Archiving moves the file into an `archive` directory next to the others, which is the ordinary
answer to a finished conversation: it is out of the way and still yours. Deleting is the other
answer, and the command is careful about it. It prints what is about to be lost — id, when it last
changed, its title, how many messages, whether it was archived — and asks. `--yes` says so in
advance, and is required when there is no terminal to ask in, because a prompt that reads an empty
line as consent would delete conversations nobody agreed to lose. The lock file beside a session
goes with it, and the answer closes with how many bytes were freed.

All three take a session of the current directory by its id, by the beginning of one, or by the name
it was given — an id that is some session's whole id is never taken for the beginning of another, and
a name never displaces an id — and `tau delete` also takes the path of a file, like `tau export`
does. A name that fits two sessions of this directory is refused with both ids and nothing moves:
`tau delete` in particular will not choose which conversation to lose. `--archived` lets it find one
of the archived sessions of this directory, because an archived session is the usual thing to be
finished with, and being told to bring it back first in order to delete it would be a joke.

### A group at a time

```bash
tau sessions --older-than 90        # what has not been touched in three months
tau delete --older-than 90          # list them and change nothing
tau delete --older-than 90 --yes    # and then mean it
```

Prompts queued with `/later` are counted and said: `queued` appears beside the message count in the
dry run, and the report totals how many were never asked. A queued prompt is the one thing in a
session file that was not answered, so it is not something to discard inside a sentence about bytes.

Age is when a session's file last changed, not when the conversation started: a session opened once
and left is what a retention rule is for, and one you worked in yesterday is not. A group is shown
rather than asked about one at a time, because a prompt in front of forty files gets a yes that
means nothing — so `--older-than` without `--yes` is the dry run, and `--yes` is the decision. Each
session then goes exactly the way a single one goes: its lock taken, its file and its lock file
removed, its bytes counted in the line that says how much was freed. A session written by the Python
version is refused by name and the rest of the group still goes, so a rule that met something it
must not touch does not stop half-done. A session the Python version wrote is left alone and named,
and that is not a failure of the run; a session that could not be removed is, and the command exits
1 for it so a script notices.

## What it cost

```bash
tau usage                    # this directory, one row per model
tau usage --by day           # the shape of the last few days
tau usage --all --days 7     # every project, the answers from this week
```

`/session` totals the conversation you are in. `tau usage` totals the files: it reads the sessions
in the scope and adds up what each provider reported for each answer, priced with the catalog the
running `tau` has. Two things make the two numbers differ, both of them on purpose:

- **The whole file, not the branch you kept.** An answer you retried away from still cost what it
  cost, so it is in the total; `/session` shows the branch you are on.
- **One response, wherever it is written.** `/fork` copies its parent's entries with their ids, so
  the same answer sits in two files. The addition counts each id once and says how many were
  copies. Adding the files together would bill the shared history twice.
- **Work that has no file of its own.** A subagent's run is not saved — that is what makes it cheap —
  but the session that asked for it keeps the figures it reported. Those are counted too, and the
  total says how many of its answers came from runs nobody can open. What makes a record count is its
  shape rather than who wrote it: an extension that writes down `inputTokens` and `outputTokens` is
  included, because `tau` cannot know which extensions a build has and a spend should not need to
  register itself to be added up.

Where the catalog has no price for a model, that row shows `unknown` and the total shows no figure
at all: a cost that quietly skipped the unpriced answers reads like a cheap month. `--json` says
the same thing as `estimatedCost: null` with `unpriced: true` beside it, and reports
`sharedResponses`, `filesUnread`, `linesSkipped`, and `recordedElsewhere` with `recordedResponses`
so a total that is short — or larger than the sessions alone explain — says how.

The scope is the scope of the lists — this directory, `--all` projects, or `--archived` — and
`--days N` keeps the answers from the last N whole days, judged by when each answer was written.
A session with no answers in it is still counted as read, because "I looked at three sessions and
found nothing" is a different statement from "there were no sessions".

## Sessions of the Python version

If the Python version of Tau has used the same `~/.tau`, its sessions are in the lists too,
with the names it gave them, and those it archived count as archived. The session it calls a
project's default, in a file named `default.jsonl`, is listed under the id that version gives
it. Tau reads them and never writes to them or moves them:

- Continuing one continues in a copy, in this version's format, and Tau says so. The copy
  keeps the session's name and the directory it was started in. The original stays as it is.
- `tau rename`, `tau archive` and `tau unarchive` refuse one and tell you to use the Python version, which
  finds its sessions by where they are.
- `tau delete` refuses one too, and for a worse reason than the move: that version keeps an
  `index.jsonl` of the folder listing its sessions by path, so a file deleted here is a broken
  entry in someone else's data. Delete it with the version that made it.

The [files reference](../reference/files.md#a-home-shared-with-the-python-version) has the
rest of what the two versions share.

## When saving fails

### When a file stops being a session

A listing answers "what files are in this folder that read as sessions". A file that reads as
nothing — a write that died before an entry landed, one emptied by hand — is therefore in no list,
no picker, and no command's reach: the conversation has vanished while the folder still holds it.
`tau doctor` reads the files instead of counting them, names up to three of the worst, and counts
the lines it had to skip. Skipped lines on their own are not damage: a session of the Python version
holds entries this version does not read, and one damaged line in the middle of a file costs that
line and not the session.

### When the file cannot be written

If the session file cannot be written (a full disk, a lost network mount), Tau tells you once
and keeps working. What it could not save is written, in order, with the next entry that can
be written, and tried once more when the session closes. If that fails as well, those entries
are lost, and Tau says how many.

The same goes for a file that is moved or deleted while the session is open, for example by
`tau archive` in another terminal. Tau does not start a second file with only the end of the
conversation in it. Bring the file back (`tau unarchive`) while the session is still open, and
it writes what it owes.

## Not saving

`tau --no-session` keeps the session in memory only.
