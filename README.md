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
    { "id": "local-model", "source": "local", "temperature": 0.7 }
  ],
  "providers": {
    "local": { "url": "http://llm:8080/v1" }
  }
}
```

| Field | Description |
|---|---|
| `listen` | Listen address; overridable by `PORT` env and `--port` |
| `models` | Models advertised through `/v1/models` and routable for chat completions; each entry: `id` (required), `source` (required), `temperature`, `owned_by`, `created`, `shutdown_date` — see below |
| `providers` | Map of provider name → config; `models[].source` references these keys |
| `providers.<name>.url` | OpenAI-compatible base URL. Chat completions go to `{url path}/chat/completions`, using the path verbatim (no prefix is added). HTTP only |

A missing or invalid config file falls back to defaults with a warning; `/v1/models` then lists nothing and chat completions answer `404` until models are configured.

### Models

The root `models` list drives both `/v1/models` and chat-completions routing: a request whose `model` matches an entry is forwarded to that entry's `source` provider.

```json
"models": [
  { "id": "local-model", "source": "local", "owned_by": "local", "created": 1798445923, "shutdown_date": null },
  { "id": "local-model-fast", "source": "local" }
]
```

| Field | Description |
|---|---|
| `id` | Model id (required) |
| `source` | Provider name (a `providers` key) that serves the model (required) |
| `temperature` | Overrides the client-supplied temperature for this model's chat completions |
| `owned_by` | Overrides the source provider name in `/v1/models`; falls back to `source` |
| `created` | Creation time in unix seconds; defaults to the proxy start time |
| `shutdown_date` | Date string forwarded as `shutdown_date`; `null` when unset |

## Run

```sh
cargo run                                  # ./config.json, port from config
cargo run -- --config /path/to/cfg.json   # explicit config
cargo run -- --port 3000                  # override port
PORT=3000 cargo run                       # port from environment
```

Stop with `Ctrl+C` — the server stops accepting and shuts down gracefully.

## Endpoints

### `GET /health` (alias: `GET /healthz`)

`200 OK`:

```json
{"status": "ok", "uptime_secs": 42, "version": "0.1.0"}
```

### `GET /v1/models`

Generated from the configured `models` list (the upstream is not contacted), following the OpenAI schema. Query parameters: `after` (cursor id), `limit` (1..=10000, default 10000), `order` (`asc`/`desc` by `created`, default `desc`); invalid values fall back to the defaults:

```json
{
  "object": "list",
  "data": [
    {"id": "local-model", "object": "model", "created": 1798445923, "owned_by": "local", "shutdown_date": null}
  ],
  "has_more": false,
  "first_id": "local-model",
  "last_id": "local-model"
}
```

### `GET /v1/models/{model_id}`

Returns the model object for a known id (`404` otherwise):

```json
{"id": "local-model", "object": "model", "created": 1798445923, "owned_by": "local", "shutdown_date": null}
```

### `POST /v1/chat/completions`

The `model` field selects a configured model; the request is proxied to that model's `source` provider: the upstream request targets `{providers.<source>.url path}/chat/completions` (the configured base path is used verbatim). The model's `temperature` always overrides the client-supplied one. An unknown model id returns `404` with `{"error": "model_not_found"}`. Responses stream through: `stream: true` (SSE) passes chunk by chunk, buffered responses are delivered as they arrive.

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
