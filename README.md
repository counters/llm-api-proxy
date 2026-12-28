# LLM API Proxy

OpenAI-compatible proxy server built on pure Rust: [smol](https://docs.rs/smol) runtime + [hyper](https://docs.rs/hyper) 1.x (HTTP/1.1), with `smol-hyper` as the runtime bridge. Forwards chat completions to an upstream provider, injects the configured temperature, and streams SSE responses through chunk by chunk.

## Requirements

- Rust 1.85+ (edition 2024)

## Configuration

`config.json` (path configurable via `--config`, default `./config.json`):

```json
{
  "listen": "127.0.0.1:8080",
  "providers": [
    {
      "name": "local",
      "url": "http://llm:8080/v1",
      "model": "local-model",
      "temperature": 0.7
    }
  ]
}
```

| Field | Description |
|---|---|
| `listen` | Listen address; overridable by `PORT` env and `--port` |
| `providers[].name` | Provider name, reported as `owned_by` in `/v1/models` |
| `providers[].url` | OpenAI-compatible base URL. Chat completions go to `{url path}/chat/completions`, using the path verbatim (no prefix is added). HTTP only |
| `providers[].model` | Model id advertised via `/v1/models` |
| `providers[].temperature` | Applied to **every** chat completion request, overriding the client value |

A missing or invalid config file falls back to defaults with a warning; proxy routes then answer `503` until a provider is configured. Only the **first** provider in the list is used for now.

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

Generated from the active provider config (the upstream is not contacted):

```json
{"object": "list", "data": [{"id": "local-model", "object": "model", "created": 1798445923, "owned_by": "local"}]}
```

### `POST /v1/chat/completions`

Proxied to the active provider: the upstream request targets `{providers[].url path}/chat/completions` (the configured base path is used verbatim). The configured `temperature` always overrides the client-supplied one; unknown models are forwarded as-is. Responses stream through: `stream: true` (SSE) passes chunk by chunk, buffered responses are delivered as they arrive.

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
