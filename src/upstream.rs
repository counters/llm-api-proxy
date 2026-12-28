//! Minimal HTTP/1 client for upstream providers.

use std::fmt;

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

    // Rebuild the request URI against the provider base: same scheme/host,
    // the path the router assigned.
    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/");
    let uri = Uri::builder()
        .scheme(base.scheme().cloned().unwrap_or(http::uri::Scheme::HTTP))
        .authority(authority.clone())
        .path_and_query(path_and_query)
        .build()
        .map_err(|err| UpstreamError::Url(err.to_string()))?;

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

    let mut req = req;
    *req.uri_mut() = uri;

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