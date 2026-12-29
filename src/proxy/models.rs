//! `GET /v1/models` and `GET /v1/models/{id}`: static listings built from
//! the config; the upstream is never contacted.

use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use hyper::{Response, StatusCode};

use crate::config::{Config, Model};
use crate::proxy::ResBody;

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

/// Builds the `GET /v1/models/{model_id}` response: the model object when the
/// id matches a configured model, `404` otherwise.
pub fn model(config: &Config, model_id: &str) -> Response<ResBody> {
    match config.model(model_id) {
        Some(model) => {
            let body = model_json(model, start_created());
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
    use crate::config::Provider;
    use http_body_util::BodyExt;
    use std::collections::HashMap;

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
}