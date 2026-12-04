# Context and compaction

A model can only read so much at once: its *context window*. Everything in a request counts
against it: the system prompt, the tool definitions, and the whole conversation so far. Tau
keeps track of how full the window is and summarizes older conversation before it overflows.

## How full is it?

The footer of the interface shows the share of the window in use, and `/session` shows the
figures:

```text
Context: about 46.2k of 200.0k tokens (23%), window from the catalog
  measured by the provider: 45.1k, estimated since: 1.1k
Automatic compaction: above 183.6k tokens
```

- When the provider reports token usage, the last report is exact for everything up to that
  response, and Tau only estimates what came after it.
- Without a report, Tau estimates everything: four bytes of text per token, and a fixed
  amount per image.
- The window size comes from the provider when it can report one, otherwise from the catalog,
  otherwise it is assumed to be 128k. `/session` says which.

## Compaction

Compaction replaces the older part of the conversation with a summary and keeps the recent
part as it is.

```text
before:  [ older messages ................ ][ recent messages ]
after:   [ summary ][ recent messages ]
```

The session file keeps every message. Compaction adds one entry that says "from here on, read
this summary instead of everything before entry X". Exports and `/tree` still show the whole
conversation.

The summary is written by the model you are using, in a fixed shape (goal, constraints,
progress, decisions, next steps, critical context), followed by the files the summarized part
read and changed. When a conversation is compacted a second time, the earlier summary is
*updated* with what happened since, not summarized again, so details are not lost twice over.

### When it happens

| Trigger | When |
|---|---|
| `/compact [instructions]` | When you ask. The instructions tell the summarizer what to pay attention to. |
| Automatically | When the context is above the threshold: before each model request, also in the middle of a long run of tool calls, and after a run ends. |
| After an overflow | When the provider rejects a request because it does not fit. Tau compacts and sends the request again, once. |

Each one is announced: the interface and the event stream show a compaction starting and
ending, with the reason.

### How much is kept

The threshold and the amount of recent conversation kept depend on the model's window:

| Window | Compaction starts above | Recent conversation kept |
|---|---|---|
| 200,000 tokens | 183,616 (the window minus 16,384) | about 20,000 tokens |
| 32,000 tokens | 25,600 (four fifths of the window) | about 12,800 tokens |
| 8,192 tokens | 6,554 | about 3,277 tokens |

The room left free is 16,384 tokens or a fifth of the window, whichever is smaller. The part
kept is 20,000 tokens or half the threshold, whichever is smaller. So a small local model
compacts in time too, instead of silently losing the start of its prompt.

The kept part starts at the beginning of one of your messages where it can, so a turn stays
whole. Inside one very long turn it may start at an assistant message, never at a tool result,
which would be left without its call.

After an overflow the context has to shrink whatever it takes. If even the recent part is
larger than the threshold (one enormous tool result, for example), only the summary is kept.

### Settings

```toml
# ~/.tau/config.toml
auto_compact = true              # false turns automatic compaction off
auto_compact_threshold = 120000  # compact above this many tokens instead
```

With automatic compaction off, `/compact` and the recovery after an overflow still work.

For one run, `tau --no-auto-compact` says so at the command line — the same switch, kept out of your
configuration. A script that must not lose detail uses it, and `/session` then reads
`Automatic compaction: off` so the next person to open the session knows why it is long. It cannot be
combined with `--auto-compact-threshold`, which is a different answer about the same pressure.

### When compaction fails

The summary is one more model request, and it can fail. Then nothing changes: the
conversation stays as it was, the interface says why, and Tau does not try again during the
same run. A summary request that is itself too large for the model is retried once with half
the text.
