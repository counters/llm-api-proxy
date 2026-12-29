//! Request routing: HTTP method + path to handler mapping.

use hyper::body::{Body, Bytes};
use hyper::{Method, Request, Response};

use crate::config::Config;
use crate::proxy::{self, ResBody};
use crate::health;

/// Routes a request to the matching handler.
pub async fn route<B>(req: Request<B>, config: &Config) -> Response<ResBody>
where
    B: Body<Data = Bytes>,
{
    // Own method/path so `req` can be moved into a handler below.
    let (method, path) = (req.method().clone(), req.uri().path().to_string());

    match (method, path.as_str()) {
        (Method::GET, "/health") | (Method::GET, "/healthz") => {
            health::handle(req).await.map(proxy::boxed)
        }
        (Method::GET, "/v1/models") => proxy::models(config, req.uri().query()).await,
        // Everything after the prefix is the model id, so ids containing
        // slashes work too.
        (Method::GET, path) if path.starts_with("/v1/models/") && path.len() > "/v1/models/".len() => {
            let model_id = &path["/v1/models/".len()..];
            proxy::model(config, model_id).await
        }
        (Method::POST, "/v1/chat/completions") => proxy::chat(req, config).await,
        _ => proxy::not_found(),
    }
}