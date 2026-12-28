//! Minimal HTTP/1 client for upstream providers.

use std::fmt;

use http::header::{HeaderValue, HOST};
use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use hyper::client::conn::http1;
use hyper::Response;
use hyper::Uri;
use smol::net::TcpStream;
use smol_hyper::rt::FuturesIo;

use crate::config::Provider;

/// Errors that can happen while talking to an upstream provider.
#[derive(Debug)]
pub enum UpstreamError {
    /// The provider URL could not be parsed.
    Url(String),
    /// TCP connection failed.
    Connect(std::io::Error),
    /// HTTP/1 handshake failed.
    Handshake(hyper::Error),
    /// Sending the request or reading the response head failed.
    Request(hyper::Error),
}

impl fmt::Display for UpstreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Url(err) => write!(f, "invalid provider url: {err}"),
            Self::Connect(err) => write!(f, "connect error: {err}"),
            Self::Handshake(err) => write!(f, "handshake error: {err}"),
            Self::Request(err) => write!(f, "request error: {err}"),
        }
    }
}

impl std::error::Error for UpstreamError {}

/// Sends `req` to the provider's upstream and returns its response.
///
/// The connection is single-use: a detached task drives it, and the returned
/// body keeps the request sender alive until fully consumed or dropped.
pub async fn send(
    provider: &Provider,
    req: hyper::Request<Full<Bytes>>,
) -> Result<Response<Guarded>, UpstreamError> {
    let base: Uri = provider
        .url
        .parse::<Uri>()
        .map_err(|err| UpstreamError::Url(err.to_string()))?;

    let authority = base
        .authority()
        .ok_or_else(|| UpstreamError::Url("missing authority".to_string()))?;

    let host = authority.host();
    let port = authority.port_u16().unwrap_or(80);
    let stream = TcpStream::connect((host, port))
        .await
        .map_err(UpstreamError::Connect)?;

    // The client builder has no timer; timeouts, if ever needed, belong on
    // the caller side.
    let (mut sender, connection) = http1::Builder::new()
        .handshake(FuturesIo::new(stream))
        .await
        .map_err(UpstreamError::Handshake)?;

    // Drive the connection in the background; the codec lives as long as the
    // detached task or until the peer closes.
    smol::spawn(connection).detach();

    // The provider url is an OpenAI-compatible base (e.g. `http://host/v1`):
    // its path is used verbatim as the prefix of the API routes, with no
    // defaults invented and nothing corrected. The low-level client forwards
    // the request URI verbatim, so the joined path must stay origin-form
    // (path only): an absolute URI would end up in the request line, and
    // strict upstream routers reject it. The client never adds Host on its
    // own, so set it explicitly.
    let base_path = base.path().trim_end_matches('/');
    let route = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/");
    let uri = Uri::builder()
        .path_and_query(format!("{base_path}{route}"))
        .build()
        .map_err(|err| UpstreamError::Url(err.to_string()))?;

    let mut req = req;
    *req.uri_mut() = uri;
    req.headers_mut().insert(
        HOST,
        HeaderValue::from_str(authority.as_str())
            .map_err(|_| UpstreamError::Url("invalid authority".to_string()))?,
    );

    let res = sender
        .send_request(req)
        .await
        .map_err(UpstreamError::Request)?;

    let status = res.status();
    let headers = res.headers().clone();

    let mut out = Response::new(Guarded {
        body: res.into_body(),
        // Keeping the sender alive guarantees the connection (and thus the
        // response stream) stays up until the body is consumed.
        _sender: sender,
    });
    *out.status_mut() = status;
    *out.headers_mut() = headers;
    Ok(out)
}

/// Response body paired with the client sender that keeps its connection
/// alive while the body is being streamed.
pub struct Guarded {
    body: Incoming,
    _sender: http1::SendRequest<Full<Bytes>>,
}

impl hyper::body::Body for Guarded {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Bytes>, Self::Error>>> {
        // The wrapped body is Unpin, so a fresh pinned reborrow is valid.
        std::pin::Pin::new(&mut self.as_mut().get_mut().body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.body.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;
    use std::io::{Read, Write};

    /// Spins up a one-shot raw server on a random port, sends `route` to a
    /// provider whose url is `http://{addr}{url_suffix}`, and returns
    /// `(addr, raw request head)` so tests can assert on the wire format.
    fn capture_request(url_suffix: &str, route: &'static str) -> (String, String) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        // One-shot raw server: captures the request and replies with `{}`.
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let n = stream.read(&mut chunk).unwrap();
                assert!(n > 0, "connection closed before the request head");
                buf.extend_from_slice(&chunk[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&buf).into_owned();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}")
                .unwrap();
            request
        });

        smol::block_on(async {
            let provider = Provider {
                name: None,
                url: format!("http://{addr}{url_suffix}"),
                model: "test-model".to_string(),
                temperature: None,
            };
            let req = hyper::Request::post(route)
                .body(Full::new(Bytes::from_static(br#"{"model":"m"}"#)))
                .unwrap();

            let res = send(&provider, req).await.unwrap();
            assert_eq!(res.status(), hyper::StatusCode::OK);
            let body = res.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(&body[..], b"{}");
        });

        (addr.to_string(), server.join().unwrap())
    }

    /// Wire-level regression test: the provider base path prefixes the route,
    /// the request line stays origin-form, and an explicit Host is present.
    #[test]
    fn send_should_prefix_base_path() {
        let (addr, request) = capture_request("/v1", "/chat/completions");
        assert!(
            request.starts_with("POST /v1/chat/completions HTTP/1.1"),
            "request line must be origin-form, got: {request}"
        );
        assert!(
            request
                .to_ascii_lowercase()
                .contains(&format!("host: {addr}")),
            "missing Host header in: {request}"
        );
    }

    /// No path in the url means no invented prefix: the route goes out as-is.
    #[test]
    fn send_should_not_invent_missing_base_path() {
        let (_addr, request) = capture_request("", "/chat/completions");
        assert!(
            request.starts_with("POST /chat/completions HTTP/1.1"),
            "must not invent a /v1 prefix, got: {request}"
        );
    }

    /// A trailing slash on the base path is trimmed, not doubled into `//`.
    #[test]
    fn send_should_trim_trailing_slash_in_base_path() {
        let (_addr, request) = capture_request("/v1/", "/chat/completions");
        assert!(
            request.starts_with("POST /v1/chat/completions HTTP/1.1"),
            "trailing slash must not produce //, got: {request}"
        );
    }
}