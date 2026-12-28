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

use crate::config::Provider;
use crate::upstream;

/// Response body used by every route: either a buffered payload or a live
/// stream from the upstream provider.
pub type ResBody = std::boxed::Box<
    dyn hyper::body::Body<Data = Bytes, Error = hyper::Error> + Send + Unpin + 'static,
>;

/// Process start time, used as `created` in `/v1/models`.
static START: OnceLock<SystemTime> = OnceLock::new();

/// Builds the `/v1/models` listing from the active provider config. The
/// upstream is not contacted: the listing is fully static.
pub fn models(provider: &Provider) -> Response<ResBody> {
    let created = START
        .get_or_init(SystemTime::now)
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let body = serde_json::json!({
        "object": "list",
        "data": [
            {
                "id": provider.model,
                "object": "model",
                "created": created,
                "owned_by": provider.name.as_deref().unwrap_or("llm-api-proxy"),
            }
        ],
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

/// Proxies `POST /v1/chat/completions` to the active provider.
///
/// The provider `url` is an OpenAI-compatible base: the upstream request
/// targets `{base path}/chat/completions`, using the configured path
/// verbatim (no prefix is invented). The request body is parsed as JSON; the
/// provider temperature (when set) always overrides the client-supplied one.
/// Models unknown to `/v1/models` are forwarded as-is (the upstream decides).
pub async fn chat<B>(req: Request<B>, provider: &Provider) -> Response<ResBody>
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

    // The configured temperature always wins over the client-supplied one.
    if let Some(temperature) = provider.temperature {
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

/// `503` for proxy routes when no provider is configured.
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

    fn provider() -> Provider {
        Provider {
            name: Some("local".to_string()),
            url: "http://127.0.0.1:9".to_string(), // discard port: nothing listens
            model: "test-model".to_string(),
            temperature: Some(0.5),
        }
    }

    fn body_json(res: Response<ResBody>) -> serde_json::Value {
        let collected = smol::block_on(res.into_body().collect()).unwrap();
        serde_json::from_slice(&collected.to_bytes()).unwrap()
    }

    #[test]
    fn models_should_list_provider_model() {
        let res = models(&provider());
        assert_eq!(res.status(), StatusCode::OK);

        let value = body_json(res);
        assert_eq!(value["object"], "list");
        assert_eq!(value["data"][0]["id"], "test-model");
        assert_eq!(value["data"][0]["object"], "model");
        assert_eq!(value["data"][0]["owned_by"], "local");
        assert!(value["data"][0]["created"].as_u64().is_some());
    }

    #[test]
    fn chat_should_return_502_when_upstream_is_down() {
        let req = Request::post("/v1/chat/completions")
            .body(Full::new(Bytes::from_static(br#"{"model":"x"}"#)))
            .unwrap();

        let res = smol::block_on(chat(req, &provider()));
        assert_eq!(res.status(), StatusCode::BAD_GATEWAY);
    }

    #[test]
    fn chat_should_reject_invalid_json() {
        let req = Request::post("/v1/chat/completions")
            .body(Full::new(Bytes::from_static(b"not json")))
            .unwrap();

        let res = smol::block_on(chat(req, &provider()));
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    }
}