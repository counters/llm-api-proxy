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
    /// completions; each model's `source` picks the serving provider.
    pub models: Vec<Model>,
    /// Upstream providers keyed by name; `models[].source` references these
    /// keys.
    pub providers: HashMap<String, Provider>,
}

/// A model advertised through `/v1/models` and routable for chat completions.
#[derive(Clone, Debug, Deserialize)]
pub struct Model {
    /// Model id, as clients see it in requests and `/v1/models`.
    pub id: String,
    /// Name of the provider (a `providers` key) that serves this model.
    pub source: String,
    /// Temperature applied to this model's chat completions; overrides the
    /// client-supplied one when set.
    #[serde(default)]
    pub temperature: Option<f64>,
    /// Overrides the source provider name as `owned_by`; falls back to
    /// `Model::source`.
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
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen: "127.0.0.1:8080".to_string(),
            models: Vec::new(),
            providers: HashMap::new(),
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
                    "source": "local",
                    "temperature": 0.5
                }
            ],
            "providers": {
                "local": { "url": "http://llm:8080" }
            }
        }"#;
        let config: Config = serde_json::from_str(raw).unwrap();

        assert_eq!(config.listen, "127.0.0.1:9000");
        let model = config.model("test-model").unwrap();
        assert_eq!(model.source, "local");
        assert_eq!(model.temperature, Some(0.5));
        assert_eq!(config.provider("local").unwrap().url, "http://llm:8080");
        assert!(config.model("nope").is_none());
        assert!(config.provider("nope").is_none());
    }

    #[test]
    fn should_default_optional_fields() {
        let raw = r#"{
            "models": [ { "id": "m", "source": "local" } ],
            "providers": { "local": { "url": "http://x" } }
        }"#;
        let config: Config = serde_json::from_str(raw).unwrap();

        // Missing `listen` falls back to the config default.
        assert_eq!(config.listen, "127.0.0.1:8080");
        let model = config.model("m").unwrap();
        assert_eq!(model.temperature, None);
        assert_eq!(model.owned_by, None);
        assert_eq!(model.created, None);
        assert_eq!(model.shutdown_date, None);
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