//! Health-check endpoints: `GET /health` and `GET /healthz`.

use std::sync::OnceLock;
use std::time::Instant;

use http_body_util::Full;
use hyper::body::Bytes;
use hyper::header::{CONTENT_TYPE, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use serde::Serialize;

/// Process start time, captured on the first health request.
static START: OnceLock<Instant> = OnceLock::new();

const JSON_CONTENT_TYPE: HeaderValue = HeaderValue::from_static("application/json");

#[derive(Serialize)]
struct Health {
    status: &'static str,
    uptime_secs: u64,
    version: &'static str,
}

/// Routes health checks; every other path or method gets a 404.
///
/// Generic over the request body: the body is never inspected, which keeps
/// the handler unit-testable without constructing an `Incoming`.
pub async fn handle<B>(req: Request<B>) -> Response<Full<Bytes>> {
    let is_health =
        req.method() == Method::GET && matches!(req.uri().path(), "/health" | "/healthz");

    if !is_health {
        return json_response(
            StatusCode::NOT_FOUND,
            Full::new(Bytes::from_static(br#"{"error":"not_found"}"#)),
        );
    }

    let start = START.get_or_init(Instant::now);
    let health = Health {
        status: "ok",
        uptime_secs: start.elapsed().as_secs(),
        version: env!("CARGO_PKG_VERSION"),
    };

    match serde_json::to_vec(&health) {
        // `Bytes::from` adopts the serialized buffer: no copy.
        Ok(body) => json_response(StatusCode::OK, Full::new(Bytes::from(body))),
        Err(err) => {
            eprintln!("health serialization error: {err}");
            json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                Full::new(Bytes::from_static(br#"{"error":"internal"}"#)),
            )
        }
    }
}

/// Builds a JSON response; the `Full` body carries the bytes, so static
/// literals and serialized buffers are both forwarded without copying.
fn json_response(status: StatusCode, body: Full<Bytes>) -> Response<Full<Bytes>> {
    let mut res = Response::new(body);
    *res.status_mut() = status;
    res.headers_mut().insert(CONTENT_TYPE, JSON_CONTENT_TYPE);
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;

    fn request(method: Method, path: &str) -> Request<()> {
        Request::builder()
            .method(method)
            .uri(path)
            .body(())
            .unwrap()
    }

    #[test]
    fn health_should_return_ok_json() {
        let res = smol::block_on(handle(request(Method::GET, "/health")));

        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()[CONTENT_TYPE], JSON_CONTENT_TYPE);

        let collected = smol::block_on(res.into_body().collect()).unwrap();
        let value: serde_json::Value =
            serde_json::from_slice(&collected.to_bytes()).unwrap();
        assert_eq!(value["status"], "ok");
        assert!(value["uptime_secs"].as_u64().is_some());
        assert_eq!(value["version"], env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn healthz_should_return_ok_json() {
        let res = smol::block_on(handle(request(Method::GET, "/healthz")));
        assert_eq!(res.status(), StatusCode::OK);
    }

    #[test]
    fn unknown_path_should_return_404() {
        let res = smol::block_on(handle(request(Method::GET, "/nope")));
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn wrong_method_should_return_404() {
        let res = smol::block_on(handle(request(Method::POST, "/health")));
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }
}