//! JSON configuration: listen address, advertised models, upstream providers.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use serde::Deserialize;

/// Top-level configuration file.
#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Address the proxy listens on, e.g. `0.0.0.0:8080`.
    pub listen: String,
    /// Models advertised through `/v1/models` and routable for chat
    /// completions; each model's `provider` picks the serving provider.
    pub models: Vec<Model>,
    /// Upstream providers keyed by name; `models[].provider` references these
    /// keys.
    pub providers: HashMap<String, Provider>,
    /// Show full `messages[].content` in the debug request log; populated
    /// from the `--show_content` CLI flag, never from the file
    /// (`#[serde(skip)]`).
    #[serde(skip)]
    pub show_content: bool,
}

/// A model advertised through `/v1/models` and routable for chat completions.
#[derive(Clone, Debug, Deserialize)]
pub struct Model {
    /// Model id, as clients see it in requests and `/v1/models`.
    pub id: String,
    /// Name of the provider (a `providers` key) that serves this model.
    pub provider: String,
    /// Expected incoming `Authorization` token, bare (without the `Bearer `
    /// prefix). When set, chat completions for this model require a matching
    /// `Authorization: Bearer {token}` header; when unset, no check is made.
    #[serde(default)]
    pub token: Option<String>,
    /// Temperature applied to this model's chat completions; overrides the
    /// client-supplied one when set.
    #[serde(default)]
    pub temperature: Option<f64>,
    /// Overrides the provider name as `owned_by`; falls back to
    /// `Model::provider`.
    #[serde(default)]
    pub owned_by: Option<String>,
    /// Creation time in unix seconds; defaults to the proxy start time.
    #[serde(default)]
    pub created: Option<u64>,
    /// Shutdown date string, forwarded as `shutdown_date` (null when unset).
    #[serde(default)]
    pub shutdown_date: Option<String>,
}

/// A single OpenAI-compatible upstream provider.
#[derive(Clone, Debug, Deserialize)]
pub struct Provider {
    /// OpenAI-compatible base URL, e.g. `http://127.0.0.1:8080/v1`. Chat
    /// completions are sent to `{path}/chat/completions` of this URL, using
    /// the path verbatim; HTTP only (no TLS).
    pub url: String,
    /// Outgoing `Authorization` token, bare (without the `Bearer ` prefix),
    /// sent to the provider on every request. When unset, the incoming
    /// `Authorization` header is forwarded as-is.
    #[serde(default)]
    pub token: Option<String>,
    /// Provider-side models known to this provider. When the first entry
    /// carries an `id`, it pins the provider-side model: `/v1/models`
    /// enrichment queries that model directly, and chat completions replace
    /// the requested model id with it instead of relying on the provider's
    /// own routing.
    #[serde(default)]
    pub models: Vec<ProviderModel>,
}

/// A model known to a provider, referenced by its provider-side id.
#[derive(Clone, Debug, Deserialize)]
pub struct ProviderModel {
    /// Model id as the provider knows it (e.g. the id in the provider's own
    /// `/v1/models` listing).
    pub id: String,
}

impl Provider {
    /// The pinned provider-side model id, when `models[0]` is configured.
    pub fn pinned_model_id(&self) -> Option<&str> {
        self.models.first().map(|model| model.id.as_str())
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen: "127.0.0.1:8080".to_string(),
            models: Vec::new(),
            providers: HashMap::new(),
            show_content: false,
        }
    }
}

impl Config {
    /// Loads the config from `path`. A missing or invalid file falls back to
    /// defaults with a warning on stderr, so the server always starts.
    pub fn load(path: &Path) -> Config {
        match fs::read_to_string(path) {
            Ok(raw) => match serde_json::from_str(&raw) {
                Ok(config) => config,
                Err(err) => {
                    eprintln!(
                        "warning: invalid config {}: {err}; using defaults",
                        path.display()
                    );
                    Config::default()
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                eprintln!(
                    "warning: config {} not found; using defaults",
                    path.display()
                );
                Config::default()
            }
            Err(err) => {
                eprintln!(
                    "warning: cannot read config {}: {err}; using defaults",
                    path.display()
                );
                Config::default()
            }
        }
    }

    /// The model with the given id, if one is configured.
    pub fn model(&self, id: &str) -> Option<&Model> {
        self.models.iter().find(|model| model.id == id)
    }

    /// The provider registered under `name`.
    pub fn provider(&self, name: &str) -> Option<&Provider> {
        self.providers.get(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_parse_full_config() {
        let raw = r#"{
            "listen": "127.0.0.1:9000",
            "models": [
                {
                    "id": "test-model",
                    "provider": "local",
                    "temperature": 0.5,
                    "token": "client-key"
                }
            ],
            "providers": {
                "local": {
                    "url": "http://llm:8080",
                    "token": "provider-key",
                    "models": [ { "id": "provider-side-id" } ]
                }
            }
        }"#;
        let config: Config = serde_json::from_str(raw).unwrap();

        assert_eq!(config.listen, "127.0.0.1:9000");
        let model = config.model("test-model").unwrap();
        assert_eq!(model.provider, "local");
        assert_eq!(model.temperature, Some(0.5));
        assert_eq!(model.token.as_deref(), Some("client-key"));
        let provider = config.provider("local").unwrap();
        assert_eq!(provider.url, "http://llm:8080");
        assert_eq!(provider.token.as_deref(), Some("provider-key"));
        assert_eq!(provider.pinned_model_id(), Some("provider-side-id"));
        assert!(config.model("nope").is_none());
        assert!(config.provider("nope").is_none());
    }

    #[test]
    fn should_default_optional_fields() {
        let raw = r#"{
            "models": [ { "id": "m", "provider": "local" } ],
            "providers": { "local": { "url": "http://x" } }
        }"#;
        let config: Config = serde_json::from_str(raw).unwrap();

        // Missing `listen` falls back to the config default.
        assert_eq!(config.listen, "127.0.0.1:8080");
        let model = config.model("m").unwrap();
        assert_eq!(model.temperature, None);
        assert_eq!(model.token, None);
        assert_eq!(model.owned_by, None);
        assert_eq!(model.created, None);
        assert_eq!(model.shutdown_date, None);
        // Missing `models` leaves the provider unpinned; missing tokens stay
        // unset (open incoming, passthrough outgoing).
        assert_eq!(config.provider("local").unwrap().pinned_model_id(), None);
        assert_eq!(config.provider("local").unwrap().token, None);
    }

    #[test]
    fn missing_file_should_fall_back_to_defaults() {
        let config = Config::load(Path::new("/nonexistent/config.json"));

        assert_eq!(config.listen, "127.0.0.1:8080");
        assert!(config.models.is_empty());
        assert!(config.providers.is_empty());
    }

    #[test]
    fn invalid_json_should_fall_back_to_defaults() {
        let path = std::env::temp_dir().join("llm-api-proxy-invalid-test.json");
        fs::write(&path, "{ not json").unwrap();

        let config = Config::load(&path);
        let _ = fs::remove_file(&path);

        assert!(config.models.is_empty());
        assert!(config.providers.is_empty());
    }
}