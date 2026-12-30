//! `GET /v1/models` and `GET /v1/models/{id}`: config-driven listings
//! enriched with each model's provider card.

use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use http::header::AUTHORIZATION;
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::{Method, Request, Response, StatusCode};

use crate::config::{Config, Model, Provider};
use crate::proxy::ResBody;
use crate::upstream;

/// Process start time, used as the default `created` in `/v1/models`.
static START: OnceLock<SystemTime> = OnceLock::new();

/// Default and maximum page size for `/v1/models`, per the OpenAI spec.
const MODELS_PAGE_SIZE: u32 = 10000;

/// Budget for one provider enrichment request: a hung provider must not
/// stall the models endpoints.
const FETCH_TIMEOUT: Duration = Duration::from_secs(2);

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

/// Builds one advertised model object from the config, enriched with the
/// provider card when one was fetched. Precedence:
///
/// - `id`: always the configured id; a pinned fetch may return a card under
///   the provider-side id, which is replaced here.
/// - `created`: config, then card, then the proxy start time.
/// - `owned_by`: config, then card, then the provider name.
/// - `shutdown_date`: config only.
/// - everything else on the card (`status`, `limit`, `meta`, …): as-is.
///
/// Without a card the model is advertised with `status.value =
/// "not_loaded"` (the OpenAI spec has no model status field; the convention
/// follows the provider's own `status.value`).
fn model_json(
    model: &Model,
    provider_name: &str,
    card: Option<&serde_json::Value>,
    created: u64,
) -> serde_json::Value {
    let mut out = serde_json::json!({
        "id": model.id,
        "object": "model",
        "shutdown_date": model.shutdown_date,
    });

    let card_created = card
        .and_then(|card| card.get("created"))
        .and_then(|created| created.as_u64());
    out["created"] = serde_json::json!(model.created.or(card_created).unwrap_or(created));

    let card_owned_by = card
        .and_then(|card| card.get("owned_by"))
        .and_then(|owned_by| owned_by.as_str());
    out["owned_by"] = serde_json::json!(
        model.owned_by.as_deref().or(card_owned_by).unwrap_or(provider_name)
    );

    match card {
        Some(card) => {
            if let Some(fields) = card.as_object() {
                for (key, value) in fields {
                    // Resolved above or owned by the config.
                    if matches!(
                        key.as_str(),
                        "id" | "object" | "created" | "owned_by" | "shutdown_date"
                    ) {
                        continue;
                    }
                    out[key] = value.clone();
                }
            }
        }
        None => {
            out["status"] = serde_json::json!({ "value": "not_loaded" });
        }
    }

    out
}

/// Resolves the provider serving `model` and fetches its card. `None` when
/// the provider is unknown or the fetch fails.
async fn provider_card(config: &Config, model: &Model) -> Option<serde_json::Value> {
    fetch_card(config.provider(&model.provider)?).await
}

/// Fetches the provider card within [`FETCH_TIMEOUT`]: the pinned
/// provider-side model when configured, otherwise the first loaded entry of
/// the provider listing.
async fn fetch_card(provider: &Provider) -> Option<serde_json::Value> {
    smol::future::or(
        fetch_card_inner(provider),
        async {
            smol::Timer::after(FETCH_TIMEOUT).await;
            None
        },
    )
    .await
}

/// The unpinned fetch: a direct card request for the pinned id, or a listing
/// scan for the first entry whose `status.value` is `"loaded"`.
async fn fetch_card_inner(provider: &Provider) -> Option<serde_json::Value> {
    if let Some(pinned) = provider.pinned_model_id() {
        let uri = format!("/models/{pinned}");
        let req = enrichment_request(&uri, provider)?;
        return get_json(provider, req).await;
    }

    let req = enrichment_request("/models", provider)?;
    let listing = get_json(provider, req).await?;
    let data = listing.get("data")?.as_array()?;
    data.iter()
        .find(|entry| entry["status"]["value"] == serde_json::json!("loaded"))
        .cloned()
}

/// Builds one enrichment GET, carrying the provider token as `Authorization`
/// when the provider configures one; `None` when the token is not a valid
/// header value (the fetch then proceeds unauthenticated and fails naturally).
fn enrichment_request(uri: &str, provider: &Provider) -> Option<Request<Full<Bytes>>> {
    let mut req = Request::builder()
        .method(Method::GET)
        .uri(uri)
        .body(Full::new(Bytes::new()))
        .ok()?;
    if let Some(token) = &provider.token {
        req.headers_mut()
            .insert(AUTHORIZATION, super::bearer_header(token)?);
    }
    Some(req)
}

/// Sends `req` to the provider and parses a `200` JSON body; `None` on any
/// failure (connection, status, body read, parsing).
async fn get_json(
    provider: &Provider,
    req: Request<Full<Bytes>>,
) -> Option<serde_json::Value> {
    let res = upstream::send(provider, req).await.ok()?;
    if res.status() != StatusCode::OK {
        return None;
    }
    let collected = res.into_body().collect().await.ok()?;
    serde_json::from_slice(&collected.to_bytes()).ok()
}

/// Builds the `GET /v1/models` listing from the configured models, enriched
/// with each model's provider card, following the OpenAI schema (`object`,
/// `data`, `has_more`, `first_id`, `last_id`) with `after`/`limit`/`order`
/// query support.
pub async fn models(config: &Config, query: Option<&str>) -> Response<ResBody> {
    let created = start_created();
    let query = ModelsQuery::parse(query);

    let mut models: Vec<serde_json::Value> = Vec::with_capacity(config.models.len());
    for model in &config.models {
        let card = provider_card(config, model).await;
        models.push(model_json(model, &model.provider, card.as_ref(), created));
    }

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
        Ok(bytes) => super::json_owned(StatusCode::OK, bytes),
        Err(err) => {
            eprintln!("models serialization error: {err}");
            super::json(
                StatusCode::INTERNAL_SERVER_ERROR,
                br#"{"error":"internal"}"#,
            )
        }
    }
}

/// Builds the `GET /v1/models/{model_id}` response: the enriched model
/// object when the id matches a configured model, `404` otherwise.
pub async fn model(config: &Config, model_id: &str) -> Response<ResBody> {
    match config.model(model_id) {
        Some(model) => {
            let card = provider_card(config, model).await;
            let body = model_json(model, &model.provider, card.as_ref(), start_created());
            match serde_json::to_vec(&body) {
                Ok(bytes) => super::json_owned(StatusCode::OK, bytes),
                Err(err) => {
                    eprintln!("model serialization error: {err}");
                    super::json(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        br#"{"error":"internal"}"#,
                    )
                }
            }
        }
        None => super::not_found(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProviderModel;
    use std::collections::HashMap;
    use std::io::{Read, Write};

    /// Config with a single model served by the `local` provider (discard
    /// port: the enrichment fetch fails fast, the model is advertised
    /// not-loaded).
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

    fn body_json(res: Response<ResBody>) -> serde_json::Value {
        let collected = smol::block_on(res.into_body().collect()).unwrap();
        serde_json::from_slice(&collected.to_bytes()).unwrap()
    }

    /// Reads a response body inside a running async context.
    async fn body_json_async(res: Response<ResBody>) -> serde_json::Value {
        let collected = res.into_body().collect().await.unwrap();
        serde_json::from_slice(&collected.to_bytes()).unwrap()
    }

    /// Config with two models, exercising per-model metadata and the
    /// `owned_by` fallback to `provider`.
    fn models_config() -> Config {
        Config {
            listen: "127.0.0.1:8080".to_string(),
            models: vec![
                Model {
                    id: "alpha".to_string(),
                    provider: "local".to_string(),
                    temperature: None,
                    owned_by: Some("team-a".to_string()),
                    created: Some(100),
                    shutdown_date: Some("2027-01-01".to_string()),
                    token: None,
                },
                Model {
                    id: "beta".to_string(),
                    provider: "local".to_string(),
                    temperature: None,
                    owned_by: None,
                    created: Some(200),
                    shutdown_date: None,
                    token: None,
                },
            ],
            providers: HashMap::from([(
                "local".to_string(),
                Provider {
                    url: "http://127.0.0.1:9".to_string(),
                    models: Vec::new(),
                    token: None,
                },
            )]),
            show_content: false,
        }
    }

    /// A raw HTTP/1.1 response: `status` with `payload` as the body.
    fn raw_response(status: u16, payload: &str) -> String {
        format!(
            "HTTP/1.1 {status} {reason}\r\ncontent-length: {len}\r\n\r\n{payload}",
            status = status,
            reason = hyper::StatusCode::from_u16(status)
                .unwrap()
                .canonical_reason()
                .unwrap_or(""),
            len = payload.len(),
        )
    }

    /// Which models endpoint the provider capture calls.
    enum Call {
        List,
        Model(&'static str),
    }

    /// Spins up a one-shot raw server answering `response` under a provider
    /// at `/v1` (optionally with an outgoing `provider_token`), runs `call`
    /// against the resulting config (one model `test-model` served by `local`
    /// with `provider_models`), and returns `(request head, parsed response
    /// body)`.
    fn capture_provider(
        provider_models: Vec<ProviderModel>,
        provider_token: Option<&'static str>,
        response: String,
        call: Call,
    ) -> (String, serde_json::Value) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];

            // Read the request head; the enrichment GETs carry no body.
            loop {
                let n = stream.read(&mut chunk).unwrap();
                assert!(n > 0, "connection closed before the request head");
                buf.extend_from_slice(&chunk[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }

            stream.write_all(response.as_bytes()).unwrap();
            String::from_utf8_lossy(&buf).into_owned()
        });

        let value = smol::block_on(async {
            let config = Config {
                listen: "127.0.0.1:8080".to_string(),
                models: vec![Model {
                    id: "test-model".to_string(),
                    provider: "local".to_string(),
                    temperature: None,
                    owned_by: None,
                    created: None,
                    shutdown_date: None,
                    token: None,
                }],
                providers: HashMap::from([(
                    "local".to_string(),
                    Provider {
                        url: format!("http://{addr}/v1"),
                        models: provider_models,
                        token: provider_token.map(str::to_string),
                    },
                )]),
                show_content: false,
            };
            let res = match call {
                Call::List => models(&config, None).await,
                Call::Model(id) => model(&config, id).await,
            };
            body_json_async(res).await
        });

        (server.join().unwrap(), value)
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
        let res = smol::block_on(models(&config(), None));
        assert_eq!(res.status(), StatusCode::OK);

        let value = body_json(res);
        assert_eq!(value["object"], "list");
        assert_eq!(value["data"][0]["id"], "test-model");
        assert_eq!(value["data"][0]["object"], "model");
        // `owned_by` falls back to the model's provider name.
        assert_eq!(value["data"][0]["owned_by"], "local");
        assert!(value["data"][0]["created"].as_u64().is_some());
    }

    /// The list response must keep every required field; with a single
    /// configured model the cursor fields pin its id.
    #[test]
    fn models_should_keep_every_required_field() {
        let res = smol::block_on(models(&config(), None));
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
        let res = smol::block_on(models(&models_config(), None));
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
        let value = body_json(smol::block_on(models(&models_config(), Some("order=asc"))));
        assert_list_fields(&value);
        let data = value["data"].as_array().unwrap();
        assert_eq!(data[0]["id"], "alpha");
        assert_eq!(data[1]["id"], "beta");

        // limit truncates the page and sets has_more.
        let value = body_json(smol::block_on(models(&models_config(), Some("limit=1"))));
        assert_list_fields(&value);
        let data = value["data"].as_array().unwrap();
        assert_eq!(data.len(), 1);
        assert_eq!(value["has_more"], true);
        assert_eq!(value["first_id"], value["last_id"]);

        // after: the cursor skips everything up to and including the id.
        let value = body_json(smol::block_on(models(&models_config(), Some("after=beta"))));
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
            show_content: false,
        };

        let res = smol::block_on(models(&config, None));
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
        let res = smol::block_on(model(&config(), "test-model"));
        assert_eq!(res.status(), StatusCode::OK);

        let value = body_json(res);
        assert_model_fields(&value);
        assert_eq!(value["id"], "test-model");
        // `owned_by` falls back to the model's provider name.
        assert_eq!(value["owned_by"], "local");

        let res = smol::block_on(model(&config(), "nope"));
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }

    /// The unpinned enrichment scans the provider listing, skips unloaded
    /// entries, and merges the loaded card: our `id` stays, provider fields
    /// pass through, `created`/`owned_by` come from the card when the config
    /// sets neither.
    #[test]
    fn models_should_merge_loaded_provider_card() {
        let listing = serde_json::json!({
            "object": "list",
            "data": [
                { "id": "other-model", "object": "model", "status": { "value": "unloaded" } },
                {
                    "id": "provider-side",
                    "object": "model",
                    "created": 1700000000,
                    "owned_by": "provider-team",
                    "status": { "value": "loaded" },
                    "limit": 4096,
                    "context_length": 32768
                }
            ]
        });
        let (head, value) = capture_provider(
            Vec::new(),
            None,
            raw_response(200, &listing.to_string()),
            Call::List,
        );
        assert!(
            head.starts_with("GET /v1/models HTTP/1.1"),
            "unpinned enrichment must list the provider models, got: {head}"
        );

        let data = value["data"].as_array().unwrap();
        assert_eq!(data.len(), 1);
        assert_eq!(data[0]["id"], "test-model");
        assert_eq!(data[0]["status"]["value"], "loaded");
        assert_eq!(data[0]["created"], 1700000000);
        assert_eq!(data[0]["owned_by"], "provider-team");
        assert_eq!(data[0]["limit"], 4096);
        assert_eq!(data[0]["context_length"], 32768);
    }

    /// A pinned provider-side id is fetched directly: the request targets
    /// `/models/{pinned id}` and the card merges under our id.
    #[test]
    fn models_should_fetch_pinned_provider_model() {
        let card = serde_json::json!({
            "id": "provider-side",
            "object": "model",
            "created": 1700000000,
            "status": { "value": "loaded" },
            "limit": 8192
        });
        let (head, value) = capture_provider(
            vec![ProviderModel {
                id: "provider-side".to_string(),
            }],
            None,
            raw_response(200, &card.to_string()),
            Call::List,
        );
        assert!(
            head.starts_with("GET /v1/models/provider-side HTTP/1.1"),
            "pinned enrichment must target the pinned id, got: {head}"
        );

        let data = value["data"].as_array().unwrap();
        assert_eq!(data[0]["id"], "test-model");
        assert_eq!(data[0]["status"]["value"], "loaded");
        assert_eq!(data[0]["limit"], 8192);
        // No `owned_by` on the card: falls back to the provider name.
        assert_eq!(data[0]["owned_by"], "local");
    }

    /// `/v1/models/{id}` enriches the same way as the listing.
    #[test]
    fn model_should_merge_provider_card() {
        // Unpinned provider: the enrichment scans the listing for the
        // loaded entry, exactly as for `GET /v1/models`.
        let listing = serde_json::json!({
            "object": "list",
            "data": [
                {
                    "id": "provider-side",
                    "object": "model",
                    "created": 1700000000,
                    "status": { "value": "loaded" }
                }
            ]
        });
        let (_head, value) = capture_provider(
            Vec::new(),
            None,
            raw_response(200, &listing.to_string()),
            Call::Model("test-model"),
        );
        assert_model_fields(&value);
        assert_eq!(value["id"], "test-model");
        assert_eq!(value["status"]["value"], "loaded");
        assert_eq!(value["created"], 1700000000);
    }

    /// An unreachable provider leaves the model advertised with a non-loaded
    /// status.
    #[test]
    fn models_should_mark_unreachable_provider_not_loaded() {
        let value = body_json(smol::block_on(models(&config(), None)));
        assert_eq!(value["data"][0]["status"]["value"], "not_loaded");
    }

    /// A non-200 provider answer counts as unavailable.
    #[test]
    fn models_should_mark_non_200_provider_not_loaded() {
        let (_head, value) = capture_provider(
            Vec::new(),
            None,
            raw_response(500, "{}"),
            Call::List,
        );
        assert_eq!(value["data"][0]["status"]["value"], "not_loaded");
    }

    /// A configured provider token rides along on the enrichment request.
    #[test]
    fn models_should_send_provider_token_on_enrichment() {
        let listing = serde_json::json!({
            "object": "list",
            "data": [
                {
                    "id": "provider-side",
                    "object": "model",
                    "created": 1700000000,
                    "status": { "value": "loaded" }
                }
            ]
        });
        let (head, value) = capture_provider(
            Vec::new(),
            Some("provider-key"),
            raw_response(200, &listing.to_string()),
            Call::List,
        );
        assert!(
            head.to_ascii_lowercase().contains("authorization: bearer provider-key"),
            "enrichment must carry the provider token, got: {head}"
        );
        assert_eq!(value["data"][0]["status"]["value"], "loaded");
    }
}