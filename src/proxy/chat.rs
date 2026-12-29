//! `POST /v1/chat/completions`: routing by model source, temperature
//! override, and upstream forwarding.

use http::header::{AUTHORIZATION, CONTENT_TYPE};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::{Method, Request, Response, StatusCode};

use crate::config::Config;
use crate::proxy::ResBody;
use crate::upstream;

/// Proxies `POST /v1/chat/completions` to the provider serving the requested
/// model.
///
/// The `model` field of the request selects a configured model; its `source`
/// names the provider. The provider `url` is an OpenAI-compatible base: the
/// upstream request targets `{base path}/chat/completions`, using the
/// configured path verbatim (no prefix is invented). The model temperature
/// (when set) always overrides the client-supplied one.
pub async fn chat<B>(req: Request<B>, config: &Config) -> Response<ResBody>
where
    B: hyper::body::Body<Data = Bytes>,
{
    // Headers must be read before the body is consumed.
    let content_type = req.headers().get(CONTENT_TYPE).cloned();
    let authorization = req.headers().get(AUTHORIZATION).cloned();

    let raw = match req.into_body().collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(_) => {
            // `B::Error` carries no guaranteed diagnostic info.
            eprintln!("cannot read request body");
            return super::json(
                StatusCode::BAD_REQUEST,
                br#"{"error":"invalid_body"}"#,
            );
        }
    };

    let mut value: serde_json::Value = match serde_json::from_slice(&raw) {
        Ok(value) => value,
        Err(_) => {
            return super::json(
                StatusCode::BAD_REQUEST,
                br#"{"error":"invalid_json"}"#,
            )
        }
    };

    // Route by the requested model: it must be configured, and its source
    // must name a configured provider.
    let model = value
        .get("model")
        .and_then(|model| model.as_str())
        .and_then(|id| config.model(id));
    let Some(model) = model else {
        return super::json(StatusCode::NOT_FOUND, br#"{"error":"model_not_found"}"#);
    };
    let Some(provider) = config.provider(&model.source) else {
        eprintln!(
            "model '{}' references unknown provider '{}'",
            model.id, model.source
        );
        return super::service_unavailable();
    };

    // The configured temperature always wins over the client-supplied one.
    // Without an override the client bytes are forwarded as-is: no
    // re-serialization, and the client's key order is preserved.
    let body = match model.temperature {
        Some(temperature) => {
            value["temperature"] = serde_json::json!(temperature);
            match serde_json::to_vec(&value) {
                // `Bytes::from` adopts the serialized buffer: no copy.
                Ok(bytes) => Bytes::from(bytes),
                Err(_) => {
                    return super::json(
                        StatusCode::BAD_REQUEST,
                        br#"{"error":"invalid_json"}"#,
                    )
                }
            }
        }
        None => raw,
    };

    // Route relative to the provider's OpenAI-compatible base url; the base
    // path prefix is added by `upstream::send`.
    let mut upstream_req = match Request::builder()
        .method(Method::POST)
        .uri("/chat/completions")
        .body(Full::new(body))
    {
        Ok(req) => req,
        Err(err) => {
            eprintln!("cannot build upstream request: {err}");
            return super::json(
                StatusCode::INTERNAL_SERVER_ERROR,
                br#"{"error":"internal"}"#,
            );
        }
    };
    if let Some(value) = content_type {
        upstream_req.headers_mut().insert(CONTENT_TYPE, value);
    }
    if let Some(value) = authorization {
        upstream_req.headers_mut().insert(AUTHORIZATION, value);
    }

    match upstream::send(provider, upstream_req).await {
        Ok(res) => super::forward(res),
        Err(err) => {
            eprintln!("upstream error: {err}");
            super::json(
                StatusCode::BAD_GATEWAY,
                br#"{"error":"upstream_unavailable"}"#,
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Model, Provider};
    use std::collections::HashMap;
    use std::io::{Read, Write};

    /// Config with a single model served by the `local` provider.
    fn config() -> Config {
        Config {
            listen: "127.0.0.1:8080".to_string(),
            models: vec![Model {
                id: "test-model".to_string(),
                source: "local".to_string(),
                temperature: Some(0.5),
                owned_by: None,
                created: None,
                shutdown_date: None,
            }],
            providers: HashMap::from([(
                "local".to_string(),
                Provider {
                    url: "http://127.0.0.1:9".to_string(), // discard port: nothing listens
                },
            )]),
        }
    }

    #[test]
    fn chat_should_return_502_when_upstream_is_down() {
        let req = Request::post("/v1/chat/completions")
            .body(Full::new(Bytes::from_static(br#"{"model":"test-model"}"#)))
            .unwrap();

        let res = smol::block_on(chat(req, &config()));
        assert_eq!(res.status(), StatusCode::BAD_GATEWAY);
    }

    #[test]
    fn chat_should_reject_invalid_json() {
        let req = Request::post("/v1/chat/completions")
            .body(Full::new(Bytes::from_static(b"not json")))
            .unwrap();

        let res = smol::block_on(chat(req, &config()));
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    }

    /// A model id that is not configured is rejected with 404 before anything
    /// is forwarded; a missing `model` field fails the same way.
    #[test]
    fn chat_should_reject_unknown_model() {
        let req = Request::post("/v1/chat/completions")
            .body(Full::new(Bytes::from_static(br#"{"model":"nope"}"#)))
            .unwrap();
        let res = smol::block_on(chat(req, &config()));
        assert_eq!(res.status(), StatusCode::NOT_FOUND);

        let req = Request::post("/v1/chat/completions")
            .body(Full::new(Bytes::from_static(br#"{"messages":[]}"#)))
            .unwrap();
        let res = smol::block_on(chat(req, &config()));
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }

    /// A configured model whose `source` names no provider fails with 503.
    #[test]
    fn chat_should_fail_when_source_has_no_provider() {
        let config = Config {
            listen: "127.0.0.1:8080".to_string(),
            models: vec![Model {
                id: "orphan".to_string(),
                source: "nowhere".to_string(),
                temperature: None,
                owned_by: None,
                created: None,
                shutdown_date: None,
            }],
            providers: HashMap::new(),
        };

        let req = Request::post("/v1/chat/completions")
            .body(Full::new(Bytes::from_static(br#"{"model":"orphan"}"#)))
            .unwrap();
        let res = smol::block_on(chat(req, &config));
        assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    /// Spins up a one-shot raw server, sends a chat completion built from
    /// `body`, and returns the request body the upstream received.
    fn capture_chat_body(body: &'static [u8]) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];

            // Read the request head, then exactly `content-length` body bytes.
            let head_end = loop {
                let n = stream.read(&mut chunk).unwrap();
                assert!(n > 0, "connection closed before the request head");
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
            let content_length: usize = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.trim()
                        .eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().ok())?
                })
                .unwrap_or(0);
            while buf.len() < head_end + content_length {
                let n = stream.read(&mut chunk).unwrap();
                assert!(n > 0, "connection closed before the request body");
                buf.extend_from_slice(&chunk[..n]);
            }

            stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}")
                .unwrap();
            String::from_utf8_lossy(&buf[head_end..head_end + content_length]).into_owned()
        });

        smol::block_on(async {
            let config = Config {
                listen: "127.0.0.1:8080".to_string(),
                models: vec![Model {
                    id: "test-model".to_string(),
                    source: "local".to_string(),
                    temperature: Some(0.25),
                    owned_by: None,
                    created: None,
                    shutdown_date: None,
                }],
                providers: HashMap::from([(
                    "local".to_string(),
                    Provider {
                        url: format!("http://{addr}"),
                    },
                )]),
            };
            let req = Request::post("/v1/chat/completions")
                .body(Full::new(Bytes::from_static(body)))
                .unwrap();
            let res = chat(req, &config).await;
            // Consume the response so the connection task finishes cleanly.
            let _ = res.into_body().collect().await;
        });

        server.join().unwrap()
    }

    /// Chat completions are routed through the model's `source` provider, and
    /// the model temperature overrides the client-supplied one.
    #[test]
    fn chat_should_route_by_model_and_apply_temperature() {
        let body = capture_chat_body(
            br#"{"model":"test-model","temperature":0.9,"messages":[{"role":"user","content":"Hi"}]}"#,
        );
        let value: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(value["model"], "test-model");
        assert_eq!(value["temperature"], 0.25);
        assert_eq!(value["messages"][0]["content"], "Hi");
    }
}