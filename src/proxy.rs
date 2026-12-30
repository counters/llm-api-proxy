//! OpenAI-compatible proxy endpoints: `/v1/models` and `/v1/chat/completions`.
//!
//! This facade owns the shared response plumbing (body type, JSON helpers,
//! upstream forwarding); the `models` and `chat` submodules hold the
//! endpoint logic.

mod chat;
mod models;

pub use chat::chat;
pub use models::{model, models};

use http::header::{
    CONNECTION, CONTENT_TYPE, HOST, PROXY_AUTHENTICATE, TE, TRAILER, TRANSFER_ENCODING, UPGRADE,
};
use hyper::body::Bytes;
use hyper::header::HeaderValue;
use hyper::{Response, StatusCode};
use http_body_util::Full;

use crate::upstream;

/// Response body used by every route: either a buffered payload or a live
/// stream from the upstream provider.
pub type ResBody = std::boxed::Box<
    dyn hyper::body::Body<Data = Bytes, Error = hyper::Error> + Send + Unpin + 'static,
>;

/// `404` for unknown routes.
pub fn not_found() -> Response<ResBody> {
    json(StatusCode::NOT_FOUND, br#"{"error":"not_found"}"#)
}

/// `503` when a requested model's `provider` names no configured provider.
fn service_unavailable() -> Response<ResBody> {
    json(
        StatusCode::SERVICE_UNAVAILABLE,
        br#"{"error":"upstream_not_configured"}"#,
    )
}

/// Forwards an upstream response to the client, streaming the body chunk by
/// chunk (SSE responses pass through transparently; buffered responses are
/// simply delivered as they arrive from the upstream).
fn forward(res: Response<upstream::Guarded>) -> Response<ResBody> {
    let (mut parts, body) = res.into_parts();

    let mut out = Response::new(Box::new(body) as ResBody);
    *out.status_mut() = parts.status;
    // Move the upstream headers into the response instead of cloning them.
    std::mem::swap(out.headers_mut(), &mut parts.headers);

    // Hop-by-hop headers belong to the upstream connection, not to us.
    out.headers_mut().retain(|name, _| {
        !matches!(
            name,
            &CONNECTION | &TRANSFER_ENCODING | &PROXY_AUTHENTICATE | &TE | &TRAILER
                | &UPGRADE | &HOST
        )
    });

    out
}

/// JSON response from a static literal: `Bytes` borrows the literal, so the
/// body is forwarded without copying.
fn json(status: StatusCode, body: &'static [u8]) -> Response<ResBody> {
    let mut res = Response::new(boxed(Full::new(Bytes::from_static(body))));
    *res.status_mut() = status;
    res.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    res
}

/// JSON response from a serialized buffer: `Bytes` adopts the allocation, so
/// the body is forwarded without copying.
fn json_owned(status: StatusCode, bytes: Vec<u8>) -> Response<ResBody> {
    let mut res = Response::new(boxed(Full::new(Bytes::from(bytes))));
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

/// Builds the `Authorization: Bearer {token}` header value from a configured
/// bare token (no `Bearer ` prefix in the config); `None` when the token is
/// not a valid header value.
fn bearer_header(token: &str) -> Option<HeaderValue> {
    HeaderValue::from_str(&format!("Bearer {token}")).ok()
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