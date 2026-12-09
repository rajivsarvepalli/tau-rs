# Configuration

Tau's settings are in one file, `~/.tau/config.toml`. You write it; Tau reads it when it
starts and never changes it. The file is optional, and so is every setting in it.

What Tau itself needs to remember (the model you used last, your favorites, saved logins) is
kept in other files, described in [files on disk](files.md).

A setting Tau does not know is reported and ignored, so a file written for a newer Tau still
loads. A known setting with a wrong value is an error that says which one. `tau doctor` checks
the file.

## Settings

```toml
default_provider = "anthropic"
default_model = "claude-sonnet-5"
default_thinking = "medium"
default_project_trust = "ask"
shell_command_prefix = "source ~/.config/tau/aliases.sh"
auto_compact = true
auto_compact_threshold = 120000
session_naming = true
offline = false

[extensions]
off = ["browser"]
```

| Setting | Meaning | Default |
|---|---|---|
| `default_provider` | The provider a new session starts with. | The provider of the model you used last, else the first one that is ready. |
| `default_model` | The model a new session starts with: a model id, or `provider/model`. | The provider's default model. |
| `default_thinking` | The thinking level for models you have not chosen one for: `off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`. A model that lacks the level starts at its provider's default. | `medium` |
| `default_project_trust` | What to do with a project nothing is decided for: `"ask"`, `"always"` or `"never"`. See [project trust](../guides/project-trust.md). | `"ask"` |
| `shell_command_prefix` | Shell text run before every command of the `bash` tool and of `!` commands, for example to load aliases. | None. |
| `auto_compact` | Summarize older conversation automatically when the context fills up. See [context](../guides/context.md). | `true` |
| `auto_compact_threshold` | Compact above this many tokens, instead of a threshold derived from the model's window. | Derived. |
| `session_naming` | Name a new session from its first message. | `true` |
| `offline` | Disable model discovery and router management. Model requests still work. | `false` |
| `llama_base_url` | The root or `/v1` URL of your [llama.cpp server](../guides/local-models.md). | `LLAMA_BASE_URL`, then loopback port 8080. |
| `extensions` (`off`) | Names of extensions in this build to leave out, as `tau extensions` shows them. See [leaving one out](../guides/extensions.md#leaving-one-out). | Nothing is left out. |
| `extensions` (`only`) | Names to use and no others. It narrows what the binary has; it cannot reach one it does not have, and a name that matches nothing is reported. | Not set, which uses everything the build has that `off` does not remove. An empty list uses none of them. |

### Leaving an extension out

`[extensions]` holds two lists, and both subtract. Which extensions *exist* is decided by which
crates were compiled into the binary, which is what `tau install` does; no setting can add one, and a
project's file cannot either.

`off = ["browser"]` leaves named ones out. `only = ["memory", "search"]` keeps named ones and leaves
out everything else, which is the shape for a build with nine examples installed and two wanted.
Where both appear, a name in `off` wins: an allowlist cannot put back what was excluded on purpose.
Several scopes may each set one, and the set that survives is their intersection, so a project's list
can narrow what the person's settings allowed but never widen it. There is still no `on` list, and
there cannot be one — `on = ["search"]` reads as "load this", and nothing in a settings file can load
a crate the binary does not have; that spelling is reported as an unknown setting rather than left
looking like it worked.

Three places say it, and all three apply:

| Where | Shape | Applies to |
|---|---|---|
| `~/.tau/config.toml` | `[extensions]` `off = ["browser"]`, `only = ["memory"]` | every project |
| `<project>/.tau/config.toml` | the same table | this project, once you trust it |
| the command line | `--without-extension browser`, `--only-extension memory` | this run |

A project's `config.toml` is read for `[extensions]` and nothing else, and only after the project
is [trusted](../guides/project-trust.md). Any other setting in it is reported as not read, rather
than ignored quietly: a file that looked like it set `default_model` and did nothing would be
worse than one that could not say it.

A name that matches no extension of the build is a warning at startup, with the file it came from.
The setting's whole job is removal, so a typo that removed nothing has to be visible from
somewhere other than the file itself.

```text
$ tau "list files"
warning: extensions: keep-sekrets turned off by /home/you/.tau/config.toml names no
         extension of this build; `tau extensions` lists what it has
```

## The interface

```toml
[tui]
theme = "dark"
sidebar = true
show_thinking = false
turn_notification = "bell"

[tui.keybindings]
toggle_thinking = "f2"
```

| Setting | Meaning | Default |
|---|---|---|
| `theme` | The [theme](../guides/themes.md) to start with. | The one you chose last, else `ansi`. |
| `sidebar` | Show or hide the sidebar at startup, unless `sidebar_position` is `"off"`. | Shown if a side is set, otherwise hidden. |
| `sidebar_position` | Pick `"left"`, `"right"`, or `"off"`. `/sidebar` can still open it for this run. | Opens on the right if no side is set. |
| `show_thinking` | Start with the model's thinking shown. | `false` |
| `turn_notification` | How to tell you that a run longer than ten seconds has finished: `"off"`, `"bell"` (the terminal bell) or `"desktop"` (a notification, in terminals that support it). | `"off"` |
| `[tui.keybindings]` | Keys for the interface's actions. See [keys](keybindings.md). | |

## Providers

Each `[[providers]]` table adds a provider, or changes the built-in provider of the same name.
The [providers guide](../guides/providers-and-models.md) has worked examples.

```toml
[[providers]]
name = "local"
kind = "openai-compatible"
base_url = "http://localhost:11434/v1"
models = ["qwen3-coder"]
default_model = "qwen3-coder"

[providers.context_windows]
qwen3-coder = 64000
```

| Key | Meaning |
|---|---|
| `name` | The provider's name, as used with `--provider`. Required. |
| `display_name` | The name shown in lists. |
| `kind` | The family of API: `openai-compatible`, `anthropic`, `google-generative-ai`, `mistral-conversations`, `bedrock`, `openai-codex`. Required for a new provider. |
| `base_url` | Where the API is. Required for a new provider, except `bedrock`. |
| `api` | The protocol, when it is not the default of the kind: `openai-completions`, `openai-responses`, `anthropic-messages`, `google-generative-ai`, `mistral-conversations`, `bedrock-converse`, `openai-codex-responses`. |
| `api_key_env` | The environment variable that holds the API key. A provider with neither this nor `credential_name` needs no key. |
| `credential_name` | The name the provider's saved key or login is stored under in `credentials.json`. Default: the provider's name. |
| `auth_methods` | How `tau login` can connect it: `"api_key"`, `"oauth"`, `"aws"`. |
| `models` | The model ids. For a built-in provider, these are added in front of its own. |
| `removed_models` | Model ids to take out of a built-in provider. |
| `default_model` | The model used when only the provider is chosen. Default: the first model. |
| `docs_url` | Where to get a key; `tau login` shows it. |
| `headers` | Extra HTTP headers for every request. |
| `timeout_seconds` | The longest silence tolerated while a response streams. Default: 120. |
| `max_retries` | How often a failed request is repeated. Default: 2. |
| `max_retry_delay_seconds` | The longest wait between repeats. Default: 1. A `Retry-After` from the server is followed instead when there is one. |
| `context_windows` | A table of model id to context window, in tokens. |
| `model_metadata` | A table of model id to what Tau should know about the model. See [models](#models). |
| `thinking_levels` | The thinking levels the provider's models have. A provider added with `tau login` gets them from the server's own model list; a table written here is what you declare. |
| `thinking_models` | The models that have them. When absent, all do. |
| `thinking_default` | The level a model starts with when it does not have the level you asked for (`default_thinking`, or `medium`). |
| `thinking_parameter` | How the level is sent, for example `reasoning.effort`. |
| `compat` | Switches for servers that differ from the API they imitate. See below. |
| `inference_providers` | Hugging Face only: a table of model IDs listed in `models` to fixed inference providers. A route starts with an ASCII letter or digit; the remaining characters can also include `.`, `_` or `-`. `fastest`, `cheapest` and `preferred` are not fixed routes. |
| `region`, `aws_profile` | Bedrock only: the AWS region and the profile to take credentials from. |

For the built-in Hugging Face Chat Completions router, Tau remembers the first valid
`x-inference-provider` from a completed automatic response for the current session and model.
A fixed route or a caller-supplied wire model takes priority. If a learned route returns a
transient HTTP error before output, Tau can retry without the suffix, within `max_retries`
and honoring `Retry-After`. Custom endpoints do not use automatic routing.

### Models

`[providers.model_metadata.<model id>]`, under a provider's table, describes one model. Every
key is optional.

```toml
[[providers]]
name = "local"

[providers.model_metadata.qwen3-coder]
name = "Qwen3 Coder"
context_window = 64000
max_tokens = 8192
input = ["text", "image"]
reasoning = false
cost = { input = 0.2, output = 0.6 }
```

| Key | Meaning |
|---|---|
| `name` | The name shown in lists. |
| `context_window` | The context window in tokens. |
| `max_tokens` | The most output tokens to ask for, on APIs that need a limit. |
| `input` | What the model accepts: `"text"`, `"image"`. Without `"image"`, images are replaced by a note. |
| `reasoning` | `true` for a model that can think: it gets the levels `off` to `high`, unless the provider lists its own. `false` for a model with no thinking to configure. |
| `cost` | Prices in US dollars per million tokens: `input`, `output`, `cacheRead`, `cacheWrite`, `cacheWrite1h`. |
| `cost_tiers` | A list of prices by prompt size: each has `max_input_tokens` and the price keys; the last one has no limit. |
| `api`, `base_url`, `headers`, `compat` | As for the provider, for this model only. |
| `thinking_level_map` | The provider's word for a level, where it differs: `{ xhigh = "max" }`. |
| `unsupported_thinking_levels` | Levels this model does not have. |

### Compatibility switches

Servers that imitate the OpenAI or Anthropic API often leave something out. Tau knows the
quirks of the providers in its catalog; for your own, set what differs under `compat`:

```toml
[[providers]]
name = "local"
compat = { supportsUsageInStreaming = false, maxTokensField = "max_tokens" }
```

| Key | Meaning | Default |
|---|---|---|
| `supportsUsageInStreaming` | The server reports token usage while streaming. | `true` |
| `supportsReasoningEffort` | The server accepts `reasoning_effort`. | `true` |
| `supportsStore` | The server accepts the `store` field. | `true` |
| `maxTokensField` | The name of the output limit: `"max_completion_tokens"` or `"max_tokens"`. | `"max_completion_tokens"` |
| `thinkingFormat` | How thinking is requested and returned: `"openai"`, `"openrouter"`, `"deepseek"`, `"zai"`, `"qwen"`, `"qwen-chat-template"`, `"together"`. | `"openai"` |
| `requiresReasoningContentOnAssistantMessages` | Earlier thinking must be sent back with each assistant message. | `false` |
| `supportsPromptCacheKey` | The server accepts a prompt cache key. | Only for api.openai.com. |
| `supportsCacheControl` | Anthropic-style cache markers are accepted. | Only for api.anthropic.com and Bedrock's Claude and Nova models. |
| `supportsCacheControlOnTools` | Cache markers are accepted on tool definitions. | `true` |
| `supportsLongCacheRetention` | The one-hour cache is available. | `true` |
| `forceAdaptiveThinking` | The model takes adaptive thinking with an effort hint instead of a token budget. | `false` |
| `sendSessionAffinityHeaders`, `sessionAffinityFormat` | Send a session id header so requests of one session reach the same server: `"openai"`, `"openrouter"`, `"opencode"`. | Off, except where Tau knows a provider needs it. |

## Environment variables

| Variable | Meaning |
|---|---|
| `TAU_HOME` | Tau's home directory instead of `~/.tau`: `config.toml` and everything else is looked for there. |
| `OPENAI_BASE_URL` | The address of the built-in `openai` provider, when set. |

The [command line reference](cli.md#environment) lists the others.
