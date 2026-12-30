# LLM API Proxy

An ultra-lightweight, minimalist proxy server for local OpenAI-compatible APIs, written in pure Rust: no C dependencies, no TLS libraries, no build scripts.

## Features

- OpenAI-compatible API: `POST /v1/chat/completions` and `GET /v1/models` with pagination (`after`/`limit`/`order`)
- Model-based routing: each request is forwarded to the provider configured for the requested model
- Provider-side model pinning: the proxy replaces the requested model id with the provider's own id
- Per-model temperature override for chat completions
- Optional token auth: per-model incoming `Bearer` token on chat completions, per-provider outgoing token
- True streaming: SSE responses are forwarded chunk by chunk, never buffered
- `/v1/models` enrichment with provider model cards, including load status (2 s timeout)
- Health endpoints: `GET /health` / `GET /healthz` with uptime and version
- Graceful shutdown on `Ctrl+C`
- Zero-copy, zero-cost design: `Bytes` response bodies, `Arc<Config>` shared across requests, in-place header filtering
- Debug builds log every outgoing provider request (headers and body; message contents are reduced unless `--show_content`)

## Requirements

- Rust 1.85+ (edition 2024)

## Configuration

`config.json` (path configurable via `--config`, default `./config.json`); a ready-to-adapt template lives in `config_sample.json`:

```json
{
  "listen": "127.0.0.1:8080",
  "models": [
    { "id": "local-model", "provider": "local", "temperature": 0.7, "token": "client-api-key" },
    { "id": "open-model", "provider": "local" },
    { "id": "remote-model", "provider": "remote" }
  ],
  "providers": {
    "local": {
      "url": "http://llm:8080/v1"
    },
    "remote": {
      "url": "http://remote:8080/v1",
      "token": "provider-api-key",
      "models": [ { "id": "provider-side-model-id" } ]
    }
  }
}
```

| Field | Description |
|---|---|
| `listen` | Listen address; overridable by `PORT` env and `--port` |
| `models` | Models advertised through `/v1/models` and routable for chat completions; each entry: `id` (required), `provider` (required), `token`, `temperature`, `owned_by`, `created`, `shutdown_date` (see below) |
| `models[].token` | Optional incoming token: chat completions for this model must carry `Authorization: Bearer {token}`, otherwise `401` (see Authentication) |
| `providers` | Map of provider name → config; `models[].provider` references these keys |
| `providers.<name>.url` | OpenAI-compatible base URL. Chat completions go to `{url path}/chat/completions`, using the path verbatim (no prefix is added). HTTP only |
| `providers.<name>.token` | Optional outgoing token: requests to this provider carry `Authorization: Bearer {token}`, replacing the incoming header (see Authentication) |
| `providers.<name>.models` | Optional provider-side models; `models[0].id` pins the provider-side model (see below) |

A missing or invalid config file falls back to defaults with a warning; `/v1/models` then lists nothing and chat completions answer `404` until models are configured.

### Models

The root `models` list drives both `/v1/models` and chat-completions routing: a request whose `model` matches an entry is forwarded to that entry's `provider`.

```json
"models": [
  { "id": "local-model", "provider": "local", "token": "client-api-key", "owned_by": "local", "created": 1798445923, "shutdown_date": null },
  { "id": "open-model", "provider": "local" }
]
```

| Field | Description |
|---|---|
| `id` | Model id (required) |
| `provider` | Provider name (a `providers` key) that serves the model (required) |
| `token` | Optional incoming token for this model's chat completions; a model without one is open (see Authentication) |
| `temperature` | Overrides the client-supplied temperature for this model's chat completions |
| `owned_by` | Overrides the provider name in `/v1/models`; falls back to `provider` |
| `created` | Creation time in unix seconds; defaults to the provider card value, then the proxy start time |
| `shutdown_date` | Date string forwarded as `shutdown_date`; `null` when unset |

### Provider-side model pinning

`providers.<name>.models[0].id` optionally pins the model id as the provider knows it:

- **Chat completions**: the forwarded request's `model` is replaced with the pinned id instead of relying on the provider's own routing.
- **`/v1/models` enrichment**: the provider's model card is fetched directly (`GET {url path}/models/{pinned id}`), without scanning the provider's listing.

When no id is pinned, enrichment falls back to `GET {url path}/models` and picks the first entry whose `status.value` is `"loaded"`.

### Authentication

Tokens in the config are bare (`"sk-..."`): the proxy adds the `Bearer ` prefix itself when sending a token to a provider, and expects clients to carry `Authorization: Bearer {token}` when checking one.

- **Incoming (`models[].token`)**: `POST /v1/chat/completions` for a token-protected model must carry `Authorization: Bearer {token}`, otherwise `401 {"error":"unauthorized"}`. The scheme is case-insensitive, the token itself is not. A model without a token is open. Only chat completions are protected: `/v1/models` and `/health` stay open.
- **Outgoing (`providers.<name>.token`)**: when set, every request to this provider (chat completions and `/v1/models` enrichment) carries `Authorization: Bearer {token}`, replacing the incoming header. When unset, the client's `Authorization` passes through as-is.

Precedence for a chat completion: unknown model → `404`, missing or wrong token → `401`, unknown provider → `503`.

Debug builds mask the `authorization` header in the request log: the scheme stays visible, the credential is reduced to a short head and tail, or `***` when short.

## Run

```sh
cargo run                                  # ./config.json, port from config
cargo run -- --config /path/to/cfg.json   # explicit config
cargo run -- --port 3000                  # override port
PORT=3000 cargo run                       # port from environment
```

Stop with `Ctrl+C`: the server stops accepting and shuts down gracefully.

Debug builds (`cargo run`) log incoming and outgoing requests to stderr; message contents are reduced to their first word plus `...`, and the `authorization` header is masked. Pass `--show_content` to log contents in full (debug builds only):

```sh
cargo run -- --show_content
```

## Endpoints

### `GET /health` (alias: `GET /healthz`)

`200 OK`:

```json
{"status": "ok", "uptime_secs": 42, "version": "<crate version>"}
```

Any other path or method returns `404` with `{"error": "not_found"}`.

## Test

```sh
cargo test
```

### Streaming smoke test

A single command, no extra files needed: `curl -N` disables buffering, so SSE chunks are printed as they arrive from the upstream:

```sh
curl -N http://127.0.0.1:8080/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -H 'Authorization: Bearer client-api-key' \
  -d '{"model": "local-model", "messages": [{"role": "user", "content": "Hi!"}], "stream": true}'
```

To visually confirm chunks arrive incrementally (a timestamp per line), pipe through `while read` (pure bash):

```sh
curl -N http://127.0.0.1:8080/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -H 'Authorization: Bearer client-api-key' \
  -d '{"model": "local-model", "messages": [{"role": "user", "content": "Hi!"}], "stream": true}' \
  | while IFS= read -r line; do
      [ -n "$line" ] && printf '[%s] %s\n' "$(date +%S)" "$line"
    done
```

The `data: {...}` lines should appear spread over time, not all at once.
