# Local models with llama.cpp

Tau can use a llama.cpp server you run separately. It does not install it, start it, scan
for it, or write model files. A normal single-model server works for inference. A compatible
router can also load, unload and download models.

## Connect and choose a model

Start `llama-server` according to the [llama.cpp server guide](https://github.com/ggml-org/llama.cpp/tree/master/tools/server).
Then use `/local` in the terminal and choose **Refresh**, or run:

```bash
tau local refresh
tau local status
tau models --provider llama.cpp
tau --provider llama.cpp --model 'exact-model-id'
```

`/local` works even before a session opens. Press Esc to leave the login list if it is open.
Choose a model marked ready, loaded or sleeping, then choose **Use this model**. In an open
session, `/local use MODEL` and `/model` also work. If more than one local model is usable,
name the exact one. Tau does not choose a local provider as an automatic fallback.

Tau contacts only one endpoint. Put `llama_base_url = "http://127.0.0.1:8080"` in your
`config.toml`, or set `LLAMA_BASE_URL`. The config setting wins. Either a server root or its
`/v1` address works. Without either setting Tau offers `http://127.0.0.1:8080`. Remote servers
require HTTPS. The integration does not follow redirects or use a proxy.

If the server requires a key, use `tau login llama.cpp --api-key` or `/login llama.cpp`.
Tau saves the key for this exact endpoint, including its port and path. An environment-only
key, `LLAMA_API_KEY`, belongs to the `LLAMA_BASE_URL` endpoint (or the default loopback if that
variable is unset). Hugging Face search does not use either key.

Starting Tau, listing models and `/local status` use the last saved snapshot; they do not
contact the server. If a refresh fails, it leaves the last snapshot alone. The real server
still has to accept the next prompt. Offline mode disables discovery and management, but a
prompt explicitly aimed at a cached model still goes to its server.

## Guided setup

Run `tau local setup` in a terminal for an interactive walkthrough. Tau asks for the server URL
(defaulting to the configured endpoint), checks the server properties and model list, and explains
whether the server is inference-only or supports router management. It does not install or start
`llama-server`, and it does not rewrite `config.toml`.

If you enter a different URL, setup prints the `llama_base_url` line to add to your own
`config.toml` for future runs. A failed check includes what to verify: the server is running, the
endpoint is correct, and the API key is valid.

On a compatible router, setup can offer a GGUF download after showing the exact operation for
confirmation. It then refreshes the server status and prints readable percentage and byte progress
without repeating the download request. Ctrl+C stops waiting; it does not cancel an operation the
server has already accepted. `--yes` skips that final confirmation, and `--offline` refuses the
network flow.

```bash
tau local setup
tau local setup --yes
```

## Manage a router

Tau enables management only when `/props` identifies a router in the upstream-tested llama.cpp
build range **b9688 to b10595** and the server returns a recognized status list. Other servers
can still expose models through standard discovery.

Use `/local` to see statuses and choose an action, or use the same actions in commands:

```bash
tau local search 'small code model'
tau local download owner/repository:Q4_K_M
tau local load 'exact-model-id'
tau local unload 'exact-model-id'
tau local cancel-download owner/repository:Q4_K_M
```

Search shows public repositories, including gating and quantization sizes when Hugging Face
reports them. For a gated download, the independently running server needs its own access.
No search result starts a download. Loading and downloading can consume substantial server
memory and disk. The router controls eviction; Tau never asks it to unload a second model
as part of a load.

A mutation requires confirmation for the endpoint, action and exact model. In the interface,
read the confirmation (scroll if needed) and press **y**. In a script, `--yes` is that confirmation. Tau sends the request once and reads status again. An
acknowledged request can still be loading or downloading. When the outcome is unknown,
refresh status before trying again. Esc in the interface stops waiting; it does not undo a
request the server has already received. A download can continue on the server. Refresh to
see the percentage and readable byte counts it reports, refresh status, or explicitly cancel it.

Only the inventory and observed status are saved in `local-models.json`. Changing the
configured server does not reuse the last server's list or saved key. For a different local
server, add it with `tau login NAME --url URL` (see
[providers and models](providers-and-models.md#adding-a-provider)) or a `[[providers]]` table.
