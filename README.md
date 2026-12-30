# LLM API Proxy

OpenAI-compatible proxy server built on pure Rust: [smol](https://docs.rs/smol) runtime + [hyper](https://docs.rs/hyper) 1.x (HTTP/1.1), with `smol-hyper` as the runtime bridge. Routes chat completions to the upstream provider configured for the requested model, injects the model temperature, and streams SSE responses through chunk by chunk.

## Requirements

- Rust 1.85+ (edition 2024)

## Configuration

`config.json` (path configurable via `--config`, default `./config.json`); a ready-to-adapt template lives in `config_sample.json`:

```json
{
  "listen": "127.0.0.1:8080",
  "models": [
    { "id": "local-model", "provider": "local", "temperature": 0.7 }
  ],
  "providers": {
    "local": {
      "url": "http://llm:8080/v1",
      "models": [ { "id": "provider-side-model-id" } ]
    }
  }
}
```

| Field | Description |
|---|---|
| `listen` | Listen address; overridable by `PORT` env and `--port` |
| `models` | Models advertised through `/v1/models` and routable for chat completions; each entry: `id` (required), `provider` (required), `temperature`, `owned_by`, `created`, `shutdown_date` — see below |
| `providers` | Map of provider name → config; `models[].provider` references these keys |
| `providers.<name>.url` | OpenAI-compatible base URL. Chat completions go to `{url path}/chat/completions`, using the path verbatim (no prefix is added). HTTP only |
| `providers.<name>.models` | Optional provider-side models; `models[0].id` pins the provider-side model — see below |

A missing or invalid config file falls back to defaults with a warning; `/v1/models` then lists nothing and chat completions answer `404` until models are configured.

### Models

The root `models` list drives both `/v1/models` and chat-completions routing: a request whose `model` matches an entry is forwarded to that entry's `provider`.

```json
"models": [
  { "id": "local-model", "provider": "local", "owned_by": "local", "created": 1798445923, "shutdown_date": null },
  { "id": "local-model-fast", "provider": "local" }
]
```

| Field | Description |
|---|---|
| `id` | Model id (required) |
| `provider` | Provider name (a `providers` key) that serves the model (required) |
| `temperature` | Overrides the client-supplied temperature for this model's chat completions |
| `owned_by` | Overrides the provider name in `/v1/models`; falls back to `provider` |
| `created` | Creation time in unix seconds; defaults to the provider card value, then the proxy start time |
| `shutdown_date` | Date string forwarded as `shutdown_date`; `null` when unset |

### Provider-side model pinning

`providers.<name>.models[0].id` optionally pins the model id as the provider knows it:

- **Chat completions**: the forwarded request's `model` is replaced with the pinned id instead of relying on the provider's own routing.
- **`/v1/models` enrichment**: the provider's model card is fetched directly (`GET {url path}/models/{pinned id}`), without scanning the provider's listing.

When no id is pinned, enrichment falls back to `GET {url path}/models` and picks the first entry whose `status.value` is `"loaded"`.

## Run

```sh
cargo run                                  # ./config.json, port from config
cargo run -- --config /path/to/cfg.json   # explicit config
cargo run -- --port 3000                  # override port
PORT=3000 cargo run                       # port from environment
```

Stop with `Ctrl+C` — the server stops accepting and shuts down gracefully.

Debug builds (`cargo run`) log incoming and outgoing requests to stderr; message contents are reduced to their first word plus `...`. Pass `--show_content` to log contents in full (debug builds only):

```sh
cargo run -- --show_content
```

## Endpoints

### `GET /health` (alias: `GET /healthz`)

`200 OK`:

```json
{"status": "ok", "uptime_secs": 42, "version": "0.1.0"}
```

### `GET /v1/models`

Generated from the configured `models` list, enriched with each model's provider card (see below), following the OpenAI schema. Query parameters: `after` (cursor id), `limit` (1..=10000, default 10000), `order` (`asc`/`desc` by `created`, default `desc`); invalid values fall back to the defaults:

```json
{
  "object": "list",
  "data": [
    {"id": "local-model", "object": "model", "created": 1798445923, "owned_by": "local", "shutdown_date": null, "status": {"value": "loaded"}}
  ],
  "has_more": false,
  "first_id": "local-model",
  "last_id": "local-model"
}
```

### `GET /v1/models/{model_id}`

Returns the model object for a known id (`404` otherwise), enriched the same way:

```json
{"id": "local-model", "object": "model", "created": 1798445923, "owned_by": "local", "shutdown_date": null, "status": {"value": "loaded"}}
```

### Provider enrichment

Both models endpoints enrich every advertised model with data from its provider (2-second timeout per provider request):

- If `providers.<name>.models[0].id` is pinned, the card is fetched via `GET {url path}/models/{pinned id}`.
- Otherwise the provider listing `GET {url path}/models` is fetched and the first entry whose `status.value` is `"loaded"` is used.
- Merged fields: `id` stays the configured one; `created` prefers the config, then the card, then the proxy start time; `owned_by` prefers the config, then the card, then the provider name; `shutdown_date` comes from the config only; everything else on the card (`status`, `limit`, `meta`, `architecture`, …) passes through as-is.
- When the provider is unreachable, times out, answers non-200, or has no loaded entry, the model is advertised with `status: {"value": "not_loaded"}` and no provider fields. The OpenAI spec has no model `status` field; the convention follows the provider's own `status.value`.

### `POST /v1/chat/completions`

The `model` field selects a configured model; the request is proxied to that model's `provider`: the upstream request targets `{providers.<provider>.url path}/chat/completions` (the configured base path is used verbatim). The model's `temperature` always overrides the client-supplied one, and a pinned provider-side id (`providers.<provider>.models[0].id`) replaces the requested `model` id in the forwarded body. An unknown model id returns `404` with `{"error": "model_not_found"}`. Responses stream through: `stream: true` (SSE) passes chunk by chunk, buffered responses are delivered as they arrive.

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
  -d '{"model": "local-model", "messages": [{"role": "user", "content": "Hi!"}], "stream": true}'
```

To visually confirm chunks arrive incrementally (a timestamp per line), pipe through `while read` — pure bash:

```sh
curl -N http://127.0.0.1:8080/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -d '{"model": "local-model", "messages": [{"role": "user", "content": "Hi!"}], "stream": true}' \
  | while IFS= read -r line; do
      [ -n "$line" ] && printf '[%s] %s\n' "$(date +%S)" "$line"
    done
```

The `data: {...}` lines should appear spread over time, not all at once.
