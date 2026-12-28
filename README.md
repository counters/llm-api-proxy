# LLM API Proxy

Minimal HTTP server built on pure Rust: [smol](https://docs.rs/smol) runtime + [hyper](https://docs.rs/hyper) 1.x (HTTP/1.1), with `smol-hyper` as the runtime bridge.

## Requirements

- Rust 1.85+ (edition 2024)

## Run

```sh
cargo run                 # listens on 0.0.0.0:8080
cargo run -- --port 3000  # explicit port
PORT=3000 cargo run       # port from environment
```

Stop with `Ctrl+C` — the server stops accepting and shuts down gracefully.

## Endpoints

### `GET /health` (alias: `GET /healthz`)

`200 OK`, `Content-Type: application/json`:

```json
{"status": "ok", "uptime_secs": 42, "version": "0.1.0"}
```

Any other path or method returns `404` with `{"error": "not_found"}`.

## Test

```sh
cargo test
```