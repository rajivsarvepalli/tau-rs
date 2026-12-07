# Providers and models

A *provider* is a service that serves models: Anthropic, OpenAI, Amazon Bedrock, a local
server. Tau knows its providers from a catalog that is plain data, and you can add your own.

```bash
tau providers            # every provider, and whether it is ready to use
tau models               # the models of the providers that are ready
tau models --all         # the models of every provider
tau models --provider anthropic
```

## Connecting a provider

| Way | How |
|---|---|
| An account | `tau login openai-codex` (a ChatGPT subscription), `tau login anthropic` (a Claude subscription), `tau login github-copilot`. The short names `codex`, `chatgpt`, `claude` and `copilot` work too, and `anthropic-subscription` and `anthropic-api` name Anthropic's two ways of logging in. |
| An API key, saved | `tau login <provider>` and paste the key. It is stored in `~/.tau/credentials.json`, readable by you only. |
| An API key, in the environment | Set the provider's variable, for example `ANTHROPIC_API_KEY`. `tau providers` shows each provider's variable. |
| A local or hosted OpenAI-compatible server | `tau login NAME --url URL --model ID`, or `tau login` and choose **add**. Saves the endpoint to `providers.json` and, if you give one, the key to `credentials.json`. |
| AWS credentials | For Amazon Bedrock. See below. |

Inside Tau, `/login` and `/logout` do the same. A saved login or key is used before an
environment variable. `tau logout <provider>` removes what was saved.

Account logins are refreshed when they expire. Several Tau processes can share one login:
they take turns refreshing it and read the result from the credentials file.

### When the browser is not on this machine

An account login sends you to the provider in a browser and waits for the browser to bring a
code back to Tau. The address is fixed by the provider, and so is the port Tau listens on:

| Login | Tau waits on |
|---|---|
| OpenAI Codex | `http://localhost:1455/auth/callback` |
| Anthropic | `http://localhost:53692/callback` |
| GitHub Copilot | no port at all. A device code instead. |

Tau prints the URL before it opens anything, and opening the browser is best effort — `open` on
macOS, `cmd /C start` on Windows, `xdg-open` elsewhere, and silence if none of them is there. So
a machine with no browser finishes a login the way a machine with one does: open the URL wherever
you can, and paste back what the browser was redirected to. Tau accepts the whole redirect URL, a
bare query string, a code with the `state` after a `#`, or the code on its own. The `state` Tau
issued is checked against whatever comes back, so a paste left over from an earlier attempt is
refused rather than spent.

Copilot is the login that never needs a redirect. It asks first whether the account is on a GitHub
Enterprise Server domain — blank means `github.com`, and what you answer is stored with the login,
because the address of the models is derived from it — then shows a code and the page to type it
into, and polls. It polls at the interval GitHub asks for, waits longer when GitHub answers
`slow_down`, and stops when the code expires, saying which of the three happened. Esc gives up.

`localhost` is the part that is wrong when Tau and the browser are on different machines: WSL2, a
container, an SSH session on a server. Two ways through:

- **Paste the redirect**, as above. Nothing needs to bind, and this is the way that always works.
- **Bind the callback where the browser can reach it**: `TAU_OAUTH_CALLBACK_HOST=0.0.0.0 tau login
  anthropic`, with the port forwarded or the machine directly reachable. When the bind fails Tau
  does not try another interface; it waits for a paste, and the login still finishes.

A stored login carries the time it stops working, pulled back by five minutes so Tau renews it
before the provider starts refusing it, and the last minute of that is treated as expired as well.
If a login stops working anyway, `tau logout <provider>` and `tau login <provider>` start it over.
What the file holds, and how the Python version shares it, is in
[files on disk](../reference/files.md#the-tau-home-tau).

### Through a proxy

Every request Tau makes outside the model answers — the model requests themselves, a catalog
refresh, `tau models --probe`, a login — goes through an HTTP client that reads the environment:

| Variable | Covers |
|---|---|
| `ALL_PROXY` | every request |
| `HTTPS_PROXY` | the `https` ones, which in practice is all of them |
| `HTTP_PROXY` | a plain `http` endpoint, such as a server on your own machine |
| `NO_PROXY` | the hosts that skip the proxy |

Each is also read in lowercase, and on macOS and Windows the system's own proxy settings are used
where the environment says nothing. `socks://` is taken as `socks5://`, and `socks5h://` lets the
proxy resolve the hostname. There is no proxy setting in `config.toml`: the environment and the
system are the two places Tau looks.

Two things go wrong through a proxy in a way that is easy to misread:

- **A proxy that is set and not running looks like an outage.** The failure is a connection that
  was refused, and the message does not contain the word *proxy*, because it was the HTTP client
  that could not reach it: `tunnel error: failed to create underlying connection: tcp connect
  error: Connection refused`. Unset the variable or start the proxy. `tau doctor` reports
  configuration and never sends a request, so it cannot tell you which of the two it is.
- **A local endpoint is a host like any other to a proxy.** Keep `localhost` and `127.0.0.1` in
  `NO_PROXY`, or a server you are running on your own machine is reached through the proxy and
  fails there.

`--offline` and `TAU_OFFLINE` have nothing to do with proxies: they stop model discovery and the
public catalog refresh. Model requests still go out, and still use the proxy.

## Choosing a model

```bash
tau --model anthropic/claude-sonnet-5      # provider/model
tau --provider anthropic                   # the provider's default model
tau --model claude-sonnet-5                # a bare id: a provider that is ready wins
```

In the interface, `/model` opens the list and `/model <provider/model>` switches directly. The
switch applies from the next model request, even in the middle of a run.

A name typed from memory that matches nothing is answered with the names it resembled:

```text
tau: Model claudio-sonnet-4-5 is not configured for provider anthropic.
     Did you mean `claude-sonnet-4-5` or `claude-sonnet-4-6`?
```

At most three are offered, and only when they are close — within one edit per three characters typed,
or a stem of the name either way round. A bare name is compared against model names *and* against
`provider/model` keys, so mistyping the provider does not hide the model that exists:
`antropic/claude-sonnet-4-5` leads with `anthropic/claude-sonnet-4-5`, not with a gateway's
differently spelled cousin. When nothing is close, it says so and points at `tau models` rather than
guessing, and a provider with many models stops printing its entire list at you.

With no flags, Tau picks, in this order:

1. the model the session was using, when you resume one;
2. `default_provider` and `default_model` from `config.toml`;
3. the model you used last;
4. the default model of the first provider that is ready.

Mark models as favorites in `/favorites`; **Ctrl+P** and **Alt+P** step through them.

## Refreshing model lists

Tau starts from the catalog shipped with the binary and the last complete public refresh on
this machine. `tau models` reads those lists without making a network request. To refresh
explicitly, run `tau update --models`. The terminal's `/model` picker shows its existing list
first, then refreshes in the background when the public cache is four hours old or missing.
Esc cancels an in-flight refresh. The picker keeps the current search and any selected row that
is still listed. A refresh never switches the model in use.

The public requests go to models.dev and NVIDIA without provider credentials. The cache takes
only model facts (for example, name, limits and price) for text models that advertise tool
calling. It never changes which service or protocol a provider uses. Providers with a changed
endpoint or protocol are left alone. For services where the wire protocol varies by model,
Tau takes facts only for already configured models. NVIDIA additions must also be in its NIM
list. If either fetch fails, the previous complete cache stays in place. Shipped, explicitly
configured, and extension models stay, and `removed_models` takes precedence over the cache.
To pin a feed-only model, add its id to the provider's `models` in `config.toml`.

If a Codex login is already valid, `/model` can show the models that account has instead of
the shipped Codex list. Tau doesn't renew a login just to look up the list. Account listings
stay in that session's memory. The model you pick is still recorded, and resuming restores its
id without asking for a listing. A model that is still active after it leaves the list is marked
as no longer listed. If the account request fails, the picker uses the shipped and configured
options.

`--offline`, `TAU_OFFLINE=1`, and `offline = true` leave the on-disk public cache usable but
skip discovery. Print and RPC mode also use the offline catalog. Model prompts and explicit
login commands still use the network when needed.

## Thinking levels

Models that can reason before answering take a thinking level:

`off` · `minimal` · `low` · `medium` · `high` · `xhigh` · `max`

Not every model has every level; `/thinking` lists the ones the active model has, `/thinking
high` sets one, and **Shift+Tab** steps through them. `tau --thinking high` sets it for one
run. Tau turns the level into whatever the provider's API calls it: an effort word, a token
budget, or adaptive thinking with an effort hint.

Tau remembers the level you chose for each model. For a model you have not chosen one for, it
takes `default_thinking` from `config.toml`, or `medium` if you set none. A model that does
not have that level starts at the provider's default for it, and failing that at its first
level. When you switch models in a session, the model you switch to gets the level you last
chose for it. If you never chose one for it, the level you had stays, if the new model has
it; otherwise it starts as it would in a new session.

A model has levels only where something declares them: a built-in catalog entry, a provider
table in `config.toml`, or what a server answered when `tau login` added it. Nothing is guessed
at request time, so a model that says nothing about reasoning is asked for none. `tau models
--provider NAME --probe` asks an OpenAI-compatible server what it says about its models, and
prints the `config.toml` lines that write the answer down.

## Amazon Bedrock

Bedrock uses your AWS credentials, in this order:

1. a Bedrock API key saved with `tau login bedrock`, or in `AWS_BEARER_TOKEN_BEDROCK`;
2. `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY` (with `AWS_SESSION_TOKEN`, if set);
3. the profile named by `AWS_PROFILE`, or by `AWS_DEFAULT_PROFILE`, or `default`: its static
   keys, or its `credential_process`.

The two standard files are read from `~/.aws/config` and `~/.aws/credentials`, or from wherever
`AWS_CONFIG_FILE` and `AWS_SHARED_CREDENTIALS_FILE` point.

Profiles that need SSO or role assumption are not resolved by Tau; the error says so and
suggests exporting the credentials or using a `credential_process`.

The region is `AWS_REGION`, then `AWS_DEFAULT_REGION`, then the profile's region, then
`us-east-1`. To pin a profile and a region for Tau only:

```toml
# ~/.tau/config.toml
[[providers]]
name = "bedrock"
aws_profile = "dev"
region = "us-west-2"
```

Model ids are Bedrock's own, for example `global.anthropic.claude-sonnet-5-5`.

## Local models

Use `/local` and `tau local` with an independently run llama.cpp server. See
[local models](local-models.md) for endpoint setup, the model picker, and router management.
For a different local server, add it with `tau login` (below) or as a provider in `config.toml`.

## Adding a provider

To connect a model served by an OpenAI-compatible endpoint (a local server, or a hosted
gateway) during setup, run `tau login` and choose **add**, or do it in one line:

```bash
tau login local --url http://localhost:11434/v1 --model qwen3-coder
```

Tau asks the server what it serves before asking you. A server that lists its models answers
for itself: their ids, the thinking levels each takes and the word it takes them as, and the
context they were loaded with are saved with the provider, and `/thinking` works from the start.
Press enter at the model question to take every model it lists. Where the server is silent, Tau
asks: an API key (press enter when the server needs none), the thinking levels (`low medium
high`, say) and how it takes the choice (`qwen`, `deepseek`, or blank for the OpenAI
`reasoning_effort` default). What you give on the command line stands in for what the server
says.

The provider's connection facts (name, URL, model ids, thinking levels and their words, context
windows) are saved to `~/.tau/providers.json`, which Tau owns and rewrites, and the key, if any,
to `~/.tau/credentials.json`. `tau providers`, `tau models`, `/model` and
`/login` then show it like any other provider. Use it with
`tau --provider local --model qwen3-coder`.

Ask a server again later with `tau models --provider local --probe`. It prints what the models
can do and changes nothing, because a table in `config.toml` is yours to edit:

```text
$ tau models --provider local --probe
Local answers for 1 model:
  qwen3-coder  262144 ctx  thinking off,low,medium,high (default medium)

What the server offers, as lines for its table in /Users/you/.tau/config.toml:
thinking_levels = ["off", "low", "medium", "high"]
...
```

A table written in `config.toml` wins over a saved provider of the same name, so you can edit
by hand and Tau will not shadow it. To set up a protocol other than OpenAI-compatible, or to
pin context windows and other fields, add a `[[providers]]` table as shown below.

Any server that speaks one of the protocols Tau knows can be added in `config.toml`. A local
OpenAI-compatible server:

```toml
[[providers]]
name = "local"
display_name = "Local server"
kind = "openai-compatible"
base_url = "http://localhost:11434/v1"
models = ["qwen3-coder"]
default_model = "qwen3-coder"

[providers.context_windows]
qwen3-coder = 64000
```

A provider with no `api_key_env` needs no key. Give it one to read a key from the environment:

```toml
[[providers]]
name = "my-gateway"
kind = "anthropic"
base_url = "https://llm.example.com"
api_key_env = "MY_GATEWAY_KEY"
models = ["claude-sonnet-5"]
```

`kind` is the family of API the provider speaks:

| `kind` | Protocol |
|---|---|
| `openai-compatible` | OpenAI Chat Completions, or the Responses API with `api = "openai-responses"` |
| `anthropic` | Anthropic Messages |
| `google-generative-ai` | Gemini |
| `mistral-conversations` | Mistral |
| `bedrock` | Amazon Bedrock Converse |
| `openai-codex` | The ChatGPT subscription backend |

## Changing a built-in provider

A table with the name of a built-in provider changes just the parts it names:

```toml
[[providers]]
name = "anthropic"
models = ["claude-next-preview"]     # added in front of the built-in models
timeout_seconds = 300                # longest silence tolerated while a response streams

[providers.model_metadata.claude-next-preview]
context_window = 500000
max_tokens = 64000
input = ["text", "image"]
```

This is how you use a model that came out after your copy of Tau was built. Everything a
table can say is in the [configuration reference](../reference/configuration.md).

## Costs and limits

`/session` and the sidebar show token totals, and an estimated cost when the catalog knows the
model's prices. A model with no known price shows no cost rather than a wrong one.

When a provider can report a model's context window, Tau asks for it in the background and
uses it instead of the catalog's figure. `offline = true` in `config.toml` (or `--offline`)
turns that off.
