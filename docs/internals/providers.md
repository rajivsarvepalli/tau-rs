# Providers, from the inside

What happens between the coding layer handing over a request and the events coming back.
This is the machinery under [providers and models](../guides/providers-and-models.md): that page
says what to set, this one says why a request behaved the way it did, and where in
`crates/tau-ai` to go read about it.

## The whole of the contract

```text
CodingSession ──▶ StreamRequest ──▶ ModelProvider::stream(request, signal)
                                          │
                                          ▼
                              EventStream of AssistantMessageEvent,
                              ending in exactly one terminal event: done or error
```

Two types meet the layers above, and that is the surface: `Message` going in,
`AssistantMessageEvent` coming out. An adapter knows nothing about agents, tools that run, session
files, configuration or terminals. It does not know what a thinking level is, and it never looks in
a catalog: the coding layer resolves a level into a `Reasoning` value before the request is built, so
`Effort("high")` and `Budget(8000)` are all an adapter has to translate.

A request is one flat struct:

| Field | What it is for |
|---|---|
| `model` | Tau's model id, the one recorded on the response and in the session file. |
| `wire_model` | The name to put on the wire when it differs, for a gateway route suffix. |
| `system` | The system prompt, already assembled. |
| `messages` | The conversation: user, assistant and tool-result messages. |
| `tools` | Name, description and JSON Schema for each tool the model may call. |
| `reasoning` | `Default`, `Off`, `Effort`, `Budget` or `Adaptive`, in the provider's own terms. |
| `max_tokens` | The output limit, when the caller has one. |
| `supports_images` | Whether to send images or the placeholder that replaces them. |
| `session_id` | A stable id a provider may use for routing or prompt-cache affinity. |

`ProviderError` is separate from the stream: it is for a request that never started — no
credentials, a base URL that is not a URL, a model that is not configured. Once a stream exists, its
failure is an `error` event inside it, because the consumer has already seen the start.

## One stream, whichever the vendor

A response is `start`, then blocks, then one terminal event. A block is text, thinking or a tool
call; each is opened, extended and closed in order — `*_start`, zero or more `*_delta`, `*_end` — and
`content_index` is its position in the finished message's `content` array. That index is what makes a
response with thinking, prose and three tool calls replayable to a provider that expects them in the
shape it sent.

Every block event carries `partial`: a snapshot of the message as it stands. Snapshots are
reference-counted and copy-on-write, so a frontend that draws each frame costs no copying, and one
that drops each event before pulling the next costs nothing at all. **They are left out of the JSON
form of an event.** Written with every delta, they would make one response's output grow with the
square of its length; a JSON consumer therefore gets the deltas and, at the end, the whole message.
That is the difference between what `--mode json` writes and what the interface draws.

`retry` sits outside the lifecycle: it may come before `start`, it never carries content, and it says
that a failed attempt is about to be repeated. The [events reference](../reference/events.md) lists
the events as a consumer sees them.

Why a response ended is one of three normal reasons — `stop`, `length`, `tool_use` — mapped from
whatever the vendor called it:

| Provider says | Tau says |
|---|---|
| `tool_calls`, `tool_use`, `function_call` | `ToolUse` |
| `length`, `max_tokens`, `incomplete`, `model_length` | `Length` |
| anything else, including nothing at all | `Stop` |

A message that contains tool calls is always `ToolUse`, whatever the provider claimed, because the
loop's next step is decided by what is in the message rather than by a word in the trailer. An
abnormal end is `Aborted` or `Error`, and the distinction survives into the session: an interrupt is
recorded as an interrupted response, which is a different fact from a failure and gets a different
sentence from the model that reads it later.

## StreamBuilder: the bookkeeping nobody else does

An adapter reports what the wire said — "a text fragment arrived", "tool call `k` got more argument
JSON", "the response finished" — and `StreamBuilder` owns the sequence. No adapter tracks
`content_index` by hand, which is why the same event shape comes out of seven different protocols.

**Text and thinking relate two ways**, and the adapter picks one with `BlockMode`. `Sequential` ends
the open block when the response switches from text to thinking or back, which is what Anthropic and
Bedrock do. `Channels` treats them as two independent blocks, each staying open until a tool call or
the end, because Chat Completions servers interleave `content` and `reasoning_content` in whatever
order fragments arrive.

**Identity is sticky.** Some servers send a tool call's id and name in the first fragment and empty
strings in every fragment after, so an empty value never overwrites a known one. That was issue #815
in the Python version, and the fix lives here rather than in each adapter.

**Arguments are parsed twice on purpose.** The final parse decides what the tool runs. Alongside it,
a best-effort parse feeds the live snapshot, so the interface can show a `write` whose content is
still arriving. Re-parsing every byte of a 200 KB argument string would be quadratic, so arguments
are re-parsed eagerly up to 4 KiB and afterwards only every 2 KiB of new text.

When the final parse fails, the text is not thrown away: it is kept under `_raw_arguments`, so the
agent loop can report exactly what the model sent instead of running the tool with no arguments and
letting the model guess what went wrong.

## The driver: one request loop

Every HTTP adapter shares `providers/driver.rs`: an adapter supplies a request factory and a parser,
and the driver sends, retries while that is still safe, feeds the body to the parser, and always ends
the stream with exactly one terminal event.

The retry rules, all of them:

| Situation | What happens |
|---|---|
| A transport error, or HTTP 408, 409, 425, 429, or any 5xx | Retried, up to two repeats: three attempts in all. |
| A 429 whose body says the quota or balance is gone | Not retried. Retrying cannot refill it. |
| Nothing has streamed yet | The only case in which a retry happens at all. |
| Text or a tool call has already been yielded | The failure is terminal, so visible output is never duplicated. |
| A transient error inside a stream that started with 200 | Retried, if named by one of the nine markers (`overloaded`, `rate_limit`, `timeout`, `throttl`, …) and not a quota message. |
| A stream that ends before the response completed | An error, and a retryable one, with that sentence as its reason. |
| The wait between attempts | 250 ms, doubling, capped at `max_retry_delay_seconds` (1 s by default). |
| A `Retry-After` header | Followed instead, in seconds or as an HTTP date, up to 60 s. A longer wait fails rather than being shortened. |

Each repeat emits a `retry` event first, in the form `Retrying provider request 2/3 after HTTP 503 in
0.25s.`, so the interface says what it is doing during the pause instead of appearing stuck.

When attempts run out, the error carries the provider's own detail: the status, the body cut to 4000
characters, and how many attempts were spent. The message a reader sees is built the same way every
time — `<provider> request failed with status <code> for model <model>: <detail>` — and the failure is
appended to `logs/provider-errors.jsonl`, which holds the error and never the conversation, and stops
growing at 2 MB. [Files on disk](../reference/files.md) says where it lives; the proxy and
credential paths a request can fail on are in
[providers and models](../guides/providers-and-models.md).

The Hugging Face router is the one endpoint that can fail sideways: when a request fails on a
serving route, the driver reroutes the repeat to another one and says so in the `retry` reason.

## Reading the wire

Two framings, chosen per provider:

- **Server-sent events.** The format as written — `event` and `data` fields, a blank line dispatches,
  `:` comments, LF or CRLF — with two tolerances real servers need: empty or blank data frames are
  dropped, and a server that forgets the blank line between two JSON events still yields two events.
- **AWS event-stream frames**, for Bedrock: total length, headers length, a CRC32 of those eight
  bytes, the headers, the payload, and a CRC32 of everything before it, all big-endian. A frame
  larger than 16 MB is refused rather than buffered.

`http.rs` is the rest of the plumbing: one client setup, sends and body reads that stop when the
cancellation token fires, and error text with no secrets in it. The connect timeout is 30 s and the
read timeout 120 s, meaning the longest tolerated *silence* while a response streams rather than a
total limit; `timeout_seconds` per provider changes the second.

What a response *is* decides what happens next. Only a 2xx is an answer: a redirect — which the
router client is built not to follow, on purpose — is named by its status and its `location`, and is
not retried, because asking again gets the same redirect. The body of a failure is read to 1 MB, and
a body that stops arriving says so in the message rather than arriving empty: an empty `429` has
nothing to say, and a `429` whose `quota exceeded` was lost on the way is a permanent error that must
not be retried.

`tau-ai` prints nothing and writes no log of its own. It returns events; the layers above decide what
is shown, what is kept in the session, and what goes to `logs/provider-errors.jsonl`.

## What goes out, and what comes back

Two conversions happen on the way out that are worth knowing about, because both leave a trace in a
transcript that is otherwise confusing.

**An image the model cannot see is announced, not dropped.** When `supports_images` is false, the
request carries a line instead of the bytes: *"image omitted: current model does not support image
input; image contents are unavailable, do not infer or describe them"*, with a longer variant for
images that came from a tool result, which adds that asking for a vision-capable model is the way
through. Silent omission would leave the model to invent what was in the picture and no trace of why.

**Tool-call ids are made portable.** A provider's id is kept exactly as it arrived when it will
survive another provider: 64 bytes or fewer of letters, digits, `-` and `_`. Anything else — an id
with a colon in it, one twice the length — is replaced by `tc_` followed by forty hexadecimal
characters of its SHA-256. That is what lets a conversation started on one provider be continued on
another whose API rejects the first one's id format, instead of failing at the point where the
transcript is replayed back.

What comes back is counted carefully, and absence is not zero. `Usage` reports fresh input, output,
cache reads and cache writes, with `cacheWrite1H` and `reasoning` as optional fields precisely
because a provider that does not report the 1-hour cache write is in a different state from one that
reports none. `prompt_tokens` is the sum of input and both cache figures, which is what a provider's
own bill for the prompt usually is. Cost is the catalog's price applied to those figures, and a model
the running `tau` has no price for makes its row's cost `None` rather than a total that is quietly too
low; the rule that a response is charged once however many session files carry its copy belongs to
[sessions](../guides/sessions.md#what-it-cost).

Discovery is the other thing that comes back: an authenticated provider may report the models its
account can use and their live limits, and a reported window wins over the catalog's, which wins over
the assumed 128k. Where a provider asks that a share of the window be left free, Tau multiplies it out
before deciding anything else, and the auto-compact limit is either the one that provider named or nine
tenths of the window it reported, never more than the usable part of it. `/session` says which source
the number came from, and [context and compaction](../guides/context.md) owns what is done with it.

## Adding a provider

Three routes, in the order most people need them:

1. **As data.** A `[[providers]]` table with the right `api` and `base_url` is a working provider:
   `openai-completions`, `openai-responses`, `anthropic-messages`, `google-generative-ai`,
   `mistral-conversations`, `bedrock-converse` or `openai-codex-responses`. Where an imitator leaves
   something out, `compat` says so — streaming usage, `reasoning_effort`, `store`, the name of the
   output limit. The keys are in the
   [configuration reference](../reference/configuration.md#compatibility-switches).
2. **As an extension.** `register_provider` adds the same table from code;
   `register_provider_factory` supplies your own `ModelProvider` for a provider's models, which is
   how a local runtime gets in without an HTTP server at all. The trait asks for one method —
   `stream(request, signal)` — and offers two more that default to *this provider reports nothing
   about its models*: `discover_models` and `discover_model_limits`. The contract on the one method is
   strict: the stream always ends with `done` or `error`, it never ends silently and never panics over
   a provider failure, and cancelling the signal ends it promptly with an `aborted` error.
   [The extension guide](../guides/extensions.md) has both registrations.
3. **As a protocol in this repository.** A module in `crates/tau-ai/src/providers/`, an `Api` variant
   in `crates/tau-coding/src/catalog.rs`, a case in the runtime that builds it, and tests. A new
   adapter is mostly a parser: assemble a `Call` — settings, the API label, the model, a `BlockMode`, a
   `Wire`, a request factory that resolves auth and signs, and a parser — hand it to `driver::run`
   with the cancellation token, and translate each wire event into `StreamBuilder` calls. A parser
   implements `event` and, optionally, `end`; `end` defaults to *the body stopped before the terminal
   marker*, so an adapter that forgets to recognise its own finish gets the pessimistic answer. Do not
   hand out `content_index` values, do not emit a terminal event yourself, and do not retry — the
   driver owns all three.

What no route needs is a network or a real model. Adapters are tested against local servers that
speak their framing; everything above them runs on `FakeProvider`, whose turns are scripted.
[Testing](testing.md) is the page for that, and it is the reason a change here can be proven on a
laptop.

## Reading it in order

The file inventory is in [architecture](architecture.md). This is the order that makes the layer
make sense, which is not alphabetical:

1. `provider.rs` — the trait, `StreamRequest`, `Reasoning`. It is short, and it bounds the rest.
2. `event.rs` — the stream a provider owes its consumer, including why `partial` is not in the JSON.
3. `builder.rs` — one response assembled from fragments, and the three rules it exists to enforce:
   indexes, sticky identity, one terminal event.
4. `providers/driver.rs` with `retry.rs` beside it — the loop every HTTP adapter shares, and the
   whole of the retry policy in one screen.
5. One adapter, `providers/anthropic.rs` or `providers/openai.rs`, read against `sse.rs`: this is
   what the layer above never sees, and how little of it there is.
6. `providers/aws.rs` and `eventstream.rs`, if you are curious about the one protocol that is not
   JSON-over-SSE.

Bedrock deserves more than a line in a list. Signing, the credential chain and the framing are
written here rather than pulled from the AWS SDK, because the SDK is larger than the rest of Tau
together. The credential order follows the AWS CLI for the sources that are supported — environment,
static keys in the shared credentials file, `credential_process`, then static keys in the config
file — and SSO, role assumption and instance metadata are refused with an error that says what to do
instead. It was proven before it was trusted: a local stand-in that checks every signature with
botocore, and then the one live run this project is authorized to make, recorded in
[the build journal](../../dev-notes/README.md#against-real-services).
