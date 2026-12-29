//! OpenAI-compatible proxy endpoints: `/v1/models` and `/v1/chat/completions`.

use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use http::header::{
    AUTHORIZATION, CONNECTION, CONTENT_TYPE, HOST, PROXY_AUTHENTICATE, TE, TRAILER,
    TRANSFER_ENCODING, UPGRADE,
};
use hyper::body::Bytes;
use hyper::header::HeaderValue;
use hyper::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};

use crate::config::{Config, Model};
use crate::upstream;

/// Response body used by every route: either a buffered payload or a live
/// stream from the upstream provider.
pub type ResBody = std::boxed::Box<
    dyn hyper::body::Body<Data = Bytes, Error = hyper::Error> + Send + Unpin + 'static,
>;

/// Process start time, used as the default `created` in `/v1/models`.
static START: OnceLock<SystemTime> = OnceLock::new();

/// Default and maximum page size for `/v1/models`, per the OpenAI spec.
const MODELS_PAGE_SIZE: u32 = 10000;

/// The process start time as unix seconds: the default `created` timestamp
/// for models whose config does not set one.
fn start_created() -> u64 {
    START
        .get_or_init(SystemTime::now)
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Parsed `GET /v1/models` query parameters: `after`, `limit`, `order`.
/// Invalid values fall back to the documented defaults.
struct ModelsQuery {
    after: Option<String>,
    limit: Option<u32>,
    order: Option<String>,
}

impl ModelsQuery {
    fn parse(query: Option<&str>) -> Self {
        let mut parsed = Self {
            after: None,
            limit: None,
            order: None,
        };
        let Some(query) = query else {
            return parsed;
        };
        for pair in query.split('&') {
            let Some((key, value)) = pair.split_once('=') else {
                continue;
            };
            match key {
                "after" if !value.is_empty() => parsed.after = Some(value.to_string()),
                "limit" => parsed.limit = value.parse().ok(),
                "order" => parsed.order = Some(value.to_ascii_lowercase()),
                _ => {}
            }
        }
        parsed
    }

    /// Sort direction by `created`: `asc` or the default `desc`.
    fn order(&self) -> &'static str {
        if self.order.as_deref() == Some("asc") {
            "asc"
        } else {
            "desc"
        }
    }
}

/// Builds one advertised model object, applying the `owned_by` fallback to
/// the model's source provider name and the process start time for `created`.
fn model_json(model: &Model, created: u64) -> serde_json::Value {
    serde_json::json!({
        "id": model.id,
        "object": "model",
        "created": model.created.unwrap_or(created),
        "owned_by": model.owned_by.as_deref().unwrap_or(&model.source),
        "shutdown_date": model.shutdown_date,
    })
}

/// Builds the `GET /v1/models` listing from the configured models, following
/// the OpenAI schema (`object`, `data`, `has_more`, `first_id`, `last_id`)
/// with `after`/`limit`/`order` query support. The upstream is not contacted:
/// the listing is fully static.
pub fn models(config: &Config, query: Option<&str>) -> Response<ResBody> {
    let created = start_created();
    let query = ModelsQuery::parse(query);

    let mut models: Vec<serde_json::Value> = config
        .models
        .iter()
        .map(|model| model_json(model, created))
        .collect();

    // `order`: sort by `created`; the sort is stable, so equal timestamps
    // keep their config order. Default is `desc` (newest first).
    if query.order() == "asc" {
        models.sort_by_key(|model| model["created"].as_u64().unwrap_or(0));
    } else {
        models.sort_by_key(|model| {
            std::cmp::Reverse(model["created"].as_u64().unwrap_or(0))
        });
    }

    // `after`: cursor — keep only the models after the given id; an unknown
    // cursor yields an empty page.
    if let Some(after) = &query.after {
        match models.iter().position(|model| model["id"].as_str() == Some(after)) {
            Some(position) => models = models.split_off(position + 1),
            None => models.clear(),
        }
    }

    // `limit`: page size, clamped to the documented 1..=10000 range.
    let limit = query.limit.unwrap_or(MODELS_PAGE_SIZE).clamp(1, MODELS_PAGE_SIZE) as usize;
    let has_more = models.len() > limit;
    models.truncate(limit);

    let body = serde_json::json!({
        "object": "list",
        "data": models,
        "has_more": has_more,
        "first_id": models.first().map(|model| model["id"].clone()),
        "last_id": models.last().map(|model| model["id"].clone()),
    });

    match serde_json::to_vec(&body) {
        Ok(bytes) => json(StatusCode::OK, &bytes),
        Err(err) => {
            eprintln!("models serialization error: {err}");
            json(
                StatusCode::INTERNAL_SERVER_ERROR,
                br#"{"error":"internal"}"#,
            )
        }
    }
}

/// Builds the `GET /v1/models/{model_id}` response: the model object when the
/// id matches a configured model, `404` otherwise.
pub fn model(config: &Config, model_id: &str) -> Response<ResBody> {
    match config.model(model_id) {
        Some(model) => {
            let body = model_json(model, start_created());
            match serde_json::to_vec(&body) {
                Ok(bytes) => json(StatusCode::OK, &bytes),
                Err(err) => {
                    eprintln!("model serialization error: {err}");
                    json(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        br#"{"error":"internal"}"#,
                    )
                }
            }
        }
        None => not_found(),
    }
}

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
            return json(
                StatusCode::BAD_REQUEST,
                br#"{"error":"invalid_body"}"#,
            );
        }
    };

    let mut value: serde_json::Value = match serde_json::from_slice(&raw) {
        Ok(value) => value,
        Err(_) => {
            return json(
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
        return json(StatusCode::NOT_FOUND, br#"{"error":"model_not_found"}"#);
    };
    let Some(provider) = config.provider(&model.source) else {
        eprintln!(
            "model '{}' references unknown provider '{}'",
            model.id, model.source
        );
        return service_unavailable();
    };

    // The configured temperature always wins over the client-supplied one.
    if let Some(temperature) = model.temperature {
        value["temperature"] = serde_json::json!(temperature);
    }

    let body = match serde_json::to_vec(&value) {
        Ok(bytes) => bytes,
        Err(_) => {
            return json(
                StatusCode::BAD_REQUEST,
                br#"{"error":"invalid_json"}"#,
            )
        }
    };

    // Route relative to the provider's OpenAI-compatible base url; the base
    // path prefix is added by `upstream::send`.
    let mut upstream_req = match Request::builder()
        .method(Method::POST)
        .uri("/chat/completions")
        .body(Full::new(Bytes::from(body)))
    {
        Ok(req) => req,
        Err(err) => {
            eprintln!("cannot build upstream request: {err}");
            return json(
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
        Ok(res) => forward(res),
        Err(err) => {
            eprintln!("upstream error: {err}");
            json(
                StatusCode::BAD_GATEWAY,
                br#"{"error":"upstream_unavailable"}"#,
            )
        }
    }
}

/// `503` when a requested model's `source` names no configured provider.
pub fn service_unavailable() -> Response<ResBody> {
    json(
        StatusCode::SERVICE_UNAVAILABLE,
        br#"{"error":"upstream_not_configured"}"#,
    )
}

/// `404` for unknown routes.
pub fn not_found() -> Response<ResBody> {
    json(StatusCode::NOT_FOUND, br#"{"error":"not_found"}"#)
}

/// Forwards an upstream response to the client, streaming the body chunk by
/// chunk (SSE responses pass through transparently; buffered responses are
/// simply delivered as they arrive from the upstream).
fn forward(res: Response<upstream::Guarded>) -> Response<ResBody> {
    let status = res.status();
    let headers = res.headers().clone();
    let mut out = Response::new(Box::new(res.into_body()) as ResBody);
    *out.status_mut() = status;

    for (name, value) in headers.iter() {
        // Hop-by-hop headers belong to the upstream connection, not to us.
        if matches!(
            name,
            &CONNECTION | &TRANSFER_ENCODING | &PROXY_AUTHENTICATE | &TE | &TRAILER
                | &UPGRADE | &HOST
        ) {
            continue;
        }
        out.headers_mut().append(name, value.clone());
    }

    out
}

fn json(status: StatusCode, body: &[u8]) -> Response<ResBody> {
    let mut res = Response::new(boxed(Full::new(Bytes::copy_from_slice(body))));
    *res.status_mut() = status;
    res.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    res
}

/// Boxes a buffered, infallible body (e.g. from [`crate::health`]) into
/// [`ResBody`].
pub fn boxed(body: Full<Bytes>) -> ResBody {
    Box::new(InfallibleBody(body))
}

/// Adapts an infallible body to [`ResBody`]'s `hyper::Error` error type.
struct InfallibleBody(Full<Bytes>);

impl hyper::body::Body for InfallibleBody {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Bytes>, Self::Error>>> {
        // The wrapped body is Unpin, so a fresh pinned reborrow is valid.
        std::pin::Pin::new(&mut self.as_mut().get_mut().0)
            .poll_frame(cx)
            .map_err(|never| match never {})
    }

    fn is_end_stream(&self) -> bool {
        self.0.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.0.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Provider;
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

    fn body_json(res: Response<ResBody>) -> serde_json::Value {
        let collected = smol::block_on(res.into_body().collect()).unwrap();
        serde_json::from_slice(&collected.to_bytes()).unwrap()
    }

    /// Config with two models, exercising per-model metadata and the
    /// `owned_by` fallback to `source`.
    fn models_config() -> Config {
        Config {
            listen: "127.0.0.1:8080".to_string(),
            models: vec![
                Model {
                    id: "alpha".to_string(),
                    source: "local".to_string(),
                    temperature: None,
                    owned_by: Some("team-a".to_string()),
                    created: Some(100),
                    shutdown_date: Some("2027-01-01".to_string()),
                },
                Model {
                    id: "beta".to_string(),
                    source: "local".to_string(),
                    temperature: None,
                    owned_by: None,
                    created: Some(200),
                    shutdown_date: None,
                },
            ],
            providers: HashMap::from([(
                "local".to_string(),
                Provider {
                    url: "http://127.0.0.1:9".to_string(),
                },
            )]),
        }
    }

    /// Contract for one model object: every field the OpenAI spec requires
    /// must be present. Extra fields are tolerated on purpose — additions are
    /// not a problem, only the disappearance of a field is.
    fn assert_model_fields(value: &serde_json::Value) {
        assert!(
            value["id"].as_str().is_some_and(|id| !id.is_empty()),
            "model.id must be a non-empty string"
        );
        assert_eq!(value["object"], "model", "model.object must be \"model\"");
        assert!(
            value["created"].as_u64().is_some(),
            "model.created must be a unix timestamp"
        );
        assert!(
            value["owned_by"].as_str().is_some(),
            "model.owned_by must be a string"
        );
        assert!(
            value.get("shutdown_date").is_some(),
            "model.shutdown_date must be present (null allowed)"
        );
    }

    /// Same contract for the list response: required fields present, extras OK.
    fn assert_list_fields(value: &serde_json::Value) {
        assert_eq!(value["object"], "list", "list.object must be \"list\"");
        let data = value["data"].as_array().expect("data must be an array");
        assert!(
            value["has_more"].as_bool().is_some(),
            "has_more must be a boolean"
        );
        assert!(
            value.get("first_id").is_some(),
            "first_id must be present (null allowed)"
        );
        assert!(
            value.get("last_id").is_some(),
            "last_id must be present (null allowed)"
        );
        for model in data {
            assert_model_fields(model);
        }
    }

    #[test]
    fn models_should_list_configured_model() {
        let res = models(&config(), None);
        assert_eq!(res.status(), StatusCode::OK);

        let value = body_json(res);
        assert_eq!(value["object"], "list");
        assert_eq!(value["data"][0]["id"], "test-model");
        assert_eq!(value["data"][0]["object"], "model");
        // `owned_by` falls back to the model's source provider name.
        assert_eq!(value["data"][0]["owned_by"], "local");
        assert!(value["data"][0]["created"].as_u64().is_some());
    }

    /// The list response must keep every required field; with a single
    /// configured model the cursor fields pin its id.
    #[test]
    fn models_should_keep_every_required_field() {
        let res = models(&config(), None);
        assert_eq!(res.status(), StatusCode::OK);

        let value = body_json(res);
        assert_list_fields(&value);

        let id = value["data"][0]["id"].as_str().unwrap();
        assert_eq!(value["first_id"], id);
        assert_eq!(value["last_id"], id);
        assert_eq!(value["has_more"], false);
    }

    /// `models[]` entries are advertised with their metadata: `owned_by`
    /// overrides the provider name, `created` and `shutdown_date` pass
    /// through; default order is `desc` by created.
    #[test]
    fn models_should_list_configured_models_with_metadata() {
        let res = models(&models_config(), None);
        assert_eq!(res.status(), StatusCode::OK);

        let value = body_json(res);
        assert_list_fields(&value);

        let data = value["data"].as_array().unwrap();
        assert_eq!(data.len(), 2);

        assert_eq!(data[0]["id"], "beta");
        assert_eq!(data[0]["owned_by"], "local");
        assert_eq!(data[0]["created"], 200);
        assert_eq!(data[0]["shutdown_date"], serde_json::Value::Null);

        assert_eq!(data[1]["id"], "alpha");
        assert_eq!(data[1]["owned_by"], "team-a");
        assert_eq!(data[1]["created"], 100);
        assert_eq!(data[1]["shutdown_date"], "2027-01-01");
    }

    /// `order`, `limit` and `after` behave per the OpenAI spec, and the
    /// response keeps its full shape in every case.
    #[test]
    fn models_should_apply_query_parameters() {
        // order=asc flips the page.
        let value = body_json(models(&models_config(), Some("order=asc")));
        assert_list_fields(&value);
        let data = value["data"].as_array().unwrap();
        assert_eq!(data[0]["id"], "alpha");
        assert_eq!(data[1]["id"], "beta");

        // limit truncates the page and sets has_more.
        let value = body_json(models(&models_config(), Some("limit=1")));
        assert_list_fields(&value);
        let data = value["data"].as_array().unwrap();
        assert_eq!(data.len(), 1);
        assert_eq!(value["has_more"], true);
        assert_eq!(value["first_id"], value["last_id"]);

        // after: the cursor skips everything up to and including the id.
        let value = body_json(models(&models_config(), Some("after=beta")));
        assert_list_fields(&value);
        let data = value["data"].as_array().unwrap();
        assert_eq!(data.len(), 1);
        assert_eq!(data[0]["id"], "alpha");
        assert_eq!(value["has_more"], false);
    }

    /// An empty config still answers with the full response shape: empty
    /// data, null cursors, has_more false.
    #[test]
    fn models_should_keep_fields_when_no_models_configured() {
        let config = Config {
            listen: "127.0.0.1:8080".to_string(),
            models: Vec::new(),
            providers: HashMap::new(),
        };

        let res = models(&config, None);
        assert_eq!(res.status(), StatusCode::OK);

        let value = body_json(res);
        assert_list_fields(&value);
        assert_eq!(value["data"].as_array().unwrap().len(), 0);
        assert_eq!(value["first_id"], serde_json::Value::Null);
        assert_eq!(value["last_id"], serde_json::Value::Null);
        assert_eq!(value["has_more"], false);
    }

    /// `GET /v1/models/{id}` returns the model object with every required
    /// field, and 404s for an unknown id.
    #[test]
    fn model_should_keep_every_required_field() {
        let res = model(&config(), "test-model");
        assert_eq!(res.status(), StatusCode::OK);

        let value = body_json(res);
        assert_model_fields(&value);
        assert_eq!(value["id"], "test-model");
        // `owned_by` falls back to the model's source provider name.
        assert_eq!(value["owned_by"], "local");

        assert_eq!(model(&config(), "nope").status(), StatusCode::NOT_FOUND);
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