//! `POST /v1/chat/completions`: routing by model provider, temperature
//! override, and upstream forwarding.

use http::header::{AUTHORIZATION, CONTENT_TYPE};
#[cfg(debug_assertions)]
use http::header::HeaderValue;
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::{Method, Request, Response, StatusCode};

use crate::config::Config;
use crate::proxy::ResBody;
use crate::upstream;

/// Proxies `POST /v1/chat/completions` to the provider serving the requested
/// model.
///
/// The `model` field of the request selects a configured model; its `provider`
/// names the provider. A model `token`, when set, requires the incoming
/// `Authorization: Bearer {token}` header to match (401 otherwise); a model
/// without one is open. A provider `token`, when set, replaces the incoming
/// `Authorization` on the way out; otherwise the client's header passes
/// through as-is. The provider `url` is an OpenAI-compatible base: the
/// upstream request targets `{base path}/chat/completions`, using the
/// configured path verbatim (no prefix is invented). The model temperature
/// (when set) always overrides the client-supplied one, and a pinned
/// provider-side model id (`providers.<name>.models[0].id`) replaces the
/// requested model id instead of relying on the provider's own routing.
pub async fn chat<B>(req: Request<B>, config: &Config) -> Response<ResBody>
where
    B: hyper::body::Body<Data = Bytes>,
{
    // Headers must be read before the body is consumed.
    let content_type = req.headers().get(CONTENT_TYPE).cloned();
    let authorization = req.headers().get(AUTHORIZATION).cloned();

    // Debug builds log the incoming request; capture its headers now, while
    // `req` is still alive. Release builds compile all logging out entirely.
    // `Authorization` is masked so client tokens never reach the log.
    #[cfg(debug_assertions)]
    let incoming_headers: Vec<(String, String)> = req
        .headers()
        .iter()
        .map(|(name, value)| {
            let value = if *name == AUTHORIZATION {
                mask_header_value(value)
            } else {
                value.to_str().unwrap_or("<invalid>").to_owned()
            };
            (name.as_str().to_owned(), value)
        })
        .collect();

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

    // Debug builds log the incoming request before routing, so even requests
    // rejected below still show up in the log.
    #[cfg(debug_assertions)]
    {
        eprintln!("[debug] ← POST /v1/chat/completions");
        for (name, header_value) in &incoming_headers {
            eprintln!("[debug]   {name}: {header_value}");
        }
        log_body(&value, config.show_content);
    }

    // Route by the requested model: it must be configured, and its provider
    // must name a configured provider.
    let model = value
        .get("model")
        .and_then(|model| model.as_str())
        .and_then(|id| config.model(id));
    let Some(model) = model else {
        return super::json(StatusCode::NOT_FOUND, br#"{"error":"model_not_found"}"#);
    };

    // A model with a configured token requires a matching incoming
    // `Authorization: Bearer {token}`; a model without one is open. The
    // scheme is case-insensitive per RFC 9110, the token itself is not.
    if let Some(token) = &model.token {
        let authorized = authorization
            .as_ref()
            .is_some_and(|value| {
                value
                    .to_str()
                    .ok()
                    .and_then(|header| header.split_once(' '))
                    .is_some_and(|(scheme, credentials)| {
                        scheme.eq_ignore_ascii_case("bearer") && credentials == token
                    })
            });
        if !authorized {
            return super::json(StatusCode::UNAUTHORIZED, br#"{"error":"unauthorized"}"#);
        }
    }

    let Some(provider) = config.provider(&model.provider) else {
        eprintln!(
            "model '{}' references unknown provider '{}'",
            model.id, model.provider
        );
        return super::service_unavailable();
    };

    // The configured temperature always wins over the client-supplied one,
    // and a pinned provider-side id replaces the requested model id. Without
    // either, the client bytes are forwarded as-is: no re-serialization, and
    // the client's key order is preserved.
    let pinned = provider.pinned_model_id();
    let body = if model.temperature.is_some() || pinned.is_some() {
        if let Some(temperature) = model.temperature {
            value["temperature"] = serde_json::json!(temperature);
        }
        if let Some(pinned) = pinned {
            value["model"] = serde_json::json!(pinned);
        }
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
    } else {
        raw
    };

    // The provider token, when configured, replaces the incoming one; without
    // it the client's `Authorization` passes through as-is.
    let outgoing_auth = match &provider.token {
        Some(token) => match super::bearer_header(token) {
            Some(value) => Some(value),
            None => {
                eprintln!(
                    "provider '{}' has a token that is not a valid header value",
                    model.provider
                );
                return super::json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    br#"{"error":"internal"}"#,
                );
            }
        },
        None => authorization,
    };

    // Debug builds log every outgoing provider request; release builds
    // compile this block out entirely (no logging code in the binary).
    #[cfg(debug_assertions)]
    {
        let base = provider.url.trim_end_matches('/');
        eprintln!("[debug] → POST {base}/chat/completions");
        if let Some(ct) = content_type.as_ref() {
            eprintln!(
                "[debug]   content-type: {}",
                ct.to_str().unwrap_or("<invalid>")
            );
        }
        if let Some(auth) = outgoing_auth.as_ref() {
            eprintln!("[debug]   authorization: {}", mask_header_value(auth));
        }
        log_body(&value, config.show_content);
    }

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
    if let Some(value) = outgoing_auth {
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

/// Masks an `Authorization` header value for the debug log: the scheme stays
/// visible, the credential is reduced to a short head and tail so tokens do
/// not leak into logs. Debug-log only.
#[cfg(debug_assertions)]
fn mask_header_value(value: &HeaderValue) -> String {
    let Ok(header) = value.to_str() else {
        return "<invalid>".to_string();
    };
    let Some((scheme, credentials)) = header.split_once(' ') else {
        return "***".to_string();
    };
    let total = credentials.chars().count();
    if total > 12 {
        let head: String = credentials.chars().take(4).collect();
        let tail: String = credentials.chars().skip(total - 4).collect();
        format!("{scheme} {head}...{tail}")
    } else {
        "***".to_string()
    }
}

/// Prints `value` as a request body line in the debug log, reducing every
/// string `messages[].content` to its first word plus `...` unless
/// `--show_content` was passed.
#[cfg(debug_assertions)]
fn log_body(value: &serde_json::Value, show_content: bool) {
    let mut logged = value.clone();
    if !show_content {
        truncate_message_contents(&mut logged);
    }
    eprintln!(
        "[debug]   body: {}",
        serde_json::to_string(&logged).unwrap_or_default()
    );
}

/// Reduces every string `messages[].content` in `value` to its first word
/// followed by `...`; content of other shapes (e.g. multimodal arrays) is
/// left untouched. Debug-log only.
#[cfg(debug_assertions)]
fn truncate_message_contents(value: &mut serde_json::Value) {
    let Some(messages) = value.get_mut("messages").and_then(|m| m.as_array_mut()) else {
        return;
    };
    for message in messages {
        // Compute the replacement as an owned String first, so the immutable
        // borrow of `message` ends before the assignment below.
        let Some(content) = message.get("content").and_then(|c| c.as_str()) else {
            continue;
        };
        let first_word = content.split_whitespace().next().unwrap_or_default();
        message["content"] = serde_json::Value::String(format!("{first_word}..."));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Model, Provider, ProviderModel};
    use std::collections::HashMap;
    use std::io::{Read, Write};

    /// Config with a single model served by the `local` provider.
    fn config() -> Config {
        Config {
            listen: "127.0.0.1:8080".to_string(),
            models: vec![Model {
                id: "test-model".to_string(),
                provider: "local".to_string(),
                temperature: Some(0.5),
                owned_by: None,
                created: None,
                shutdown_date: None,
                token: None,
            }],
            providers: HashMap::from([(
                "local".to_string(),
                Provider {
                    url: "http://127.0.0.1:9".to_string(), // discard port: nothing listens
                    models: Vec::new(),
                    token: None,
                },
            )]),
            show_content: false,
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

    /// A configured model whose `provider` names no provider fails with 503.
    #[test]
    fn chat_should_fail_when_provider_is_unknown() {
        let config = Config {
            listen: "127.0.0.1:8080".to_string(),
            models: vec![Model {
                id: "orphan".to_string(),
                provider: "nowhere".to_string(),
                temperature: None,
                owned_by: None,
                created: None,
                shutdown_date: None,
                token: None,
            }],
            providers: HashMap::new(),
            show_content: false,
        };

        let req = Request::post("/v1/chat/completions")
            .body(Full::new(Bytes::from_static(br#"{"model":"orphan"}"#)))
            .unwrap();
        let res = smol::block_on(chat(req, &config));
        assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    /// Config factory for the auth tests: one model `test-model` (optional
    /// incoming token) served by provider `local` (optional outgoing token).
    fn auth_config(
        model_token: Option<&'static str>,
        provider_token: Option<&'static str>,
    ) -> impl FnOnce(String) -> Config {
        move |url| Config {
            listen: "127.0.0.1:8080".to_string(),
            models: vec![Model {
                id: "test-model".to_string(),
                provider: "local".to_string(),
                temperature: None,
                owned_by: None,
                created: None,
                shutdown_date: None,
                token: model_token.map(str::to_string),
            }],
            providers: HashMap::from([(
                "local".to_string(),
                Provider {
                    url,
                    models: Vec::new(),
                    token: provider_token.map(str::to_string),
                },
            )]),
            show_content: false,
        }
    }

    /// A request for a token-protected model without a matching
    /// `Authorization` header is rejected with 401 before anything is
    /// forwarded.
    #[test]
    fn chat_should_reject_missing_or_wrong_token() {
        let config = auth_config(Some("client-key"), None)("http://127.0.0.1:9".to_string());

        // No Authorization header at all.
        let req = Request::post("/v1/chat/completions")
            .body(Full::new(Bytes::from_static(br#"{"model":"test-model"}"#)))
            .unwrap();
        let res = smol::block_on(chat(req, &config));
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

        // Wrong token.
        let mut req = Request::post("/v1/chat/completions")
            .body(Full::new(Bytes::from_static(br#"{"model":"test-model"}"#)))
            .unwrap();
        req.headers_mut()
            .insert(AUTHORIZATION, "Bearer wrong".parse().unwrap());
        let res = smol::block_on(chat(req, &config));
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

        // Right scheme, wrong credentials: the token itself is case-sensitive.
        let mut req = Request::post("/v1/chat/completions")
            .body(Full::new(Bytes::from_static(br#"{"model":"test-model"}"#)))
            .unwrap();
        req.headers_mut()
            .insert(AUTHORIZATION, "Bearer CLIENT-KEY".parse().unwrap());
        let res = smol::block_on(chat(req, &config));
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    /// A matching `Bearer {token}` header passes the check; the scheme is
    /// case-insensitive, so `bearer` works too. A model without a token stays
    /// open (the other tests send no auth and reach the upstream).
    #[test]
    fn chat_should_accept_matching_token() {
        let body = br#"{"model":"test-model","messages":[{"role":"user","content":"Hi"}]}"#;

        let (_, upstream_body) = capture_chat(
            auth_config(Some("client-key"), None),
            Some("Bearer client-key"),
            body,
        );
        let value: serde_json::Value = serde_json::from_str(&upstream_body).unwrap();
        assert_eq!(value["model"], "test-model");

        // Lowercase `bearer` scheme.
        let (_, upstream_body) = capture_chat(
            auth_config(Some("client-key"), None),
            Some("bearer client-key"),
            body,
        );
        let value: serde_json::Value = serde_json::from_str(&upstream_body).unwrap();
        assert_eq!(value["model"], "test-model");
    }

    /// The provider token replaces the incoming `Authorization` on the way
    /// out; without a provider token the incoming one passes through as-is.
    #[test]
    fn chat_should_apply_provider_token() {
        let body = br#"{"model":"test-model","messages":[]}"#;

        // The provider token is sent even without an incoming Authorization.
        let (head, _) = capture_chat(auth_config(None, Some("provider-key")), None, body);
        assert!(
            head.to_ascii_lowercase().contains("authorization: bearer provider-key"),
            "upstream must receive the provider token, got: {head}"
        );

        // The provider token overrides a different incoming one.
        let (head, _) = capture_chat(
            auth_config(Some("client-key"), Some("provider-key")),
            Some("Bearer client-key"),
            body,
        );
        let head = head.to_ascii_lowercase();
        assert!(head.contains("authorization: bearer provider-key"));
        assert!(!head.contains("client-key"));

        // Without a provider token the incoming one passes through.
        let (head, _) = capture_chat(
            auth_config(None, None),
            Some("Bearer client-key"),
            body,
        );
        assert!(
            head.to_ascii_lowercase().contains("authorization: bearer client-key"),
            "incoming Authorization must pass through, got: {head}"
        );
    }

    /// Spins up a one-shot raw server, sends a chat completion built from
    /// `body` through `make_config` (given the provider url), optionally
    /// carrying an `Authorization` header, and returns the `(request head,
    /// request body)` the upstream received. Only use it for requests that
    /// reach the upstream: the one-shot server waits for exactly one
    /// connection.
    fn capture_chat(
        make_config: impl FnOnce(String) -> Config,
        authorization: Option<&str>,
        body: &'static [u8],
    ) -> (String, String) {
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
            (
                head,
                String::from_utf8_lossy(&buf[head_end..head_end + content_length]).into_owned(),
            )
        });

        let config = make_config(format!("http://{addr}"));
        smol::block_on(async {
            let mut req = Request::post("/v1/chat/completions")
                .body(Full::new(Bytes::from_static(body)))
                .unwrap();
            if let Some(authorization) = authorization {
                req.headers_mut()
                    .insert(AUTHORIZATION, authorization.parse().unwrap());
            }
            let res = chat(req, &config).await;
            // Consume the response so the connection task finishes cleanly.
            let _ = res.into_body().collect().await;
        });

        server.join().unwrap()
    }

    /// Spins up a one-shot raw server, sends a chat completion built from
    /// `body` through a provider configured with `provider_models` and model
    /// `temperature`, and returns the request body the upstream received.
    fn capture_chat_body_with(
        provider_models: Vec<ProviderModel>,
        temperature: Option<f64>,
        body: &'static [u8],
    ) -> String {
        capture_chat(
            move |url| Config {
                listen: "127.0.0.1:8080".to_string(),
                models: vec![Model {
                    id: "test-model".to_string(),
                    provider: "local".to_string(),
                    temperature,
                    owned_by: None,
                    created: None,
                    shutdown_date: None,
                    token: None,
                }],
                providers: HashMap::from([(
                    "local".to_string(),
                    Provider {
                        url,
                        models: provider_models,
                        token: None,
                    },
                )]),
                show_content: false,
            },
            None,
            body,
        )
        .1
    }

    /// Spins up a one-shot raw server with an unpinned provider and a model
    /// temperature override, and returns the request body the upstream
    /// received.
    fn capture_chat_body(body: &'static [u8]) -> String {
        capture_chat_body_with(Vec::new(), Some(0.25), body)
    }

    /// Chat completions are routed through the model's `provider`, and the
    /// model temperature overrides the client-supplied one.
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

    /// A pinned provider-side model id replaces the requested model id in the
    /// forwarded body, even without a temperature override; the remaining
    /// client fields pass through untouched.
    #[test]
    fn chat_should_replace_model_with_pinned_provider_id() {
        let body = capture_chat_body_with(
            vec![ProviderModel {
                id: "provider-side-id".to_string(),
            }],
            None,
            br#"{"model":"test-model","messages":[{"role":"user","content":"Hi"}]}"#,
        );
        let value: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(value["model"], "provider-side-id");
        assert_eq!(value["messages"][0]["content"], "Hi");
        assert!(value.get("temperature").is_none());
    }

    /// Debug-log truncation: every string `messages[].content` is reduced to
    /// its first word plus `...`; non-string content and missing `messages`
    /// are left untouched, and other fields pass through.
    #[test]
    #[cfg(debug_assertions)]
    fn truncate_message_contents_should_keep_only_first_word() {
        let mut value = serde_json::json!({
            "model": "test-model",
            "messages": [
                {"role": "system", "content": "You are a helpful assistant."},
                {"role": "user", "content": "Привет, как дела?"},
                {"role": "user", "content": [{"type": "text", "text": "multimodal"}]},
                {"role": "user"}
            ]
        });
        truncate_message_contents(&mut value);

        assert_eq!(value["messages"][0]["content"], "You...");
        assert_eq!(value["messages"][1]["content"], "Привет,...");
        // Non-string content is left untouched.
        assert_eq!(value["messages"][2]["content"][0]["text"], "multimodal");
        // A message without content is left untouched.
        assert!(value["messages"][3].get("content").is_none());
        // Fields outside `messages` pass through.
        assert_eq!(value["model"], "test-model");

        // No `messages` key: nothing happens, no panic.
        let mut no_messages = serde_json::json!({"model": "m"});
        truncate_message_contents(&mut no_messages);
        assert_eq!(no_messages["model"], "m");
    }

    /// Debug-log masking: the scheme stays, the credential is reduced to a
    /// short head and tail; short or scheme-less values are fully masked.
    #[test]
    #[cfg(debug_assertions)]
    fn mask_header_value_should_keep_only_head_and_tail() {
        let value = HeaderValue::from_str("Bearer sk-1234567890abcdef").unwrap();
        assert_eq!(mask_header_value(&value), "Bearer sk-1...cdef");

        let short = HeaderValue::from_str("Bearer short").unwrap();
        assert_eq!(mask_header_value(&short), "***");

        let no_scheme = HeaderValue::from_str("no-scheme").unwrap();
        assert_eq!(mask_header_value(&no_scheme), "***");
    }
}