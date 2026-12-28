//! JSON configuration: listen address and upstream providers.

use std::fs;
use std::path::Path;

use serde::Deserialize;

/// Top-level configuration file.
#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Address the proxy listens on, e.g. `0.0.0.0:8080`.
    pub listen: String,
    /// Upstream providers; the first one is currently active.
    pub providers: Vec<Provider>,
}

/// A single OpenAI-compatible upstream provider.
#[derive(Clone, Debug, Deserialize)]
pub struct Provider {
    /// Human-readable provider name; used as `owned_by` in `/v1/models`.
    #[serde(default)]
    pub name: Option<String>,
    /// OpenAI-compatible base URL, e.g. `http://127.0.0.1:8080/v1`. Chat
    /// completions are sent to `{path}/chat/completions` of this URL, using
    /// the path verbatim; HTTP only (no TLS).
    pub url: String,
    /// Model id advertised through `/v1/models`.
    pub model: String,
    /// Temperature applied to every chat completion request.
    #[serde(default)]
    pub temperature: Option<f64>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen: "127.0.0.1:8080".to_string(),
            providers: Vec::new(),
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

    /// The provider currently serving requests: the first one in the list.
    pub fn active_provider(&self) -> Option<&Provider> {
        self.providers.first()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_parse_full_config() {
        let raw = r#"{
            "listen": "127.0.0.1:9000",
            "providers": [
                {
                    "name": "local",
                    "url": "http://llm:8080",
                    "model": "test-model",
                    "temperature": 0.5
                }
            ]
        }"#;
        let config: Config = serde_json::from_str(raw).unwrap();

        assert_eq!(config.listen, "127.0.0.1:9000");
        let provider = config.active_provider().unwrap();
        assert_eq!(provider.name.as_deref(), Some("local"));
        assert_eq!(provider.url, "http://llm:8080");
        assert_eq!(provider.model, "test-model");
        assert_eq!(provider.temperature, Some(0.5));
    }

    #[test]
    fn should_default_optional_fields() {
        let raw = r#"{ "providers": [ { "url": "http://x", "model": "m" } ] }"#;
        let config: Config = serde_json::from_str(raw).unwrap();

        // Missing `listen` falls back to the config default.
        assert_eq!(config.listen, "127.0.0.1:8080");
        let provider = config.active_provider().unwrap();
        assert_eq!(provider.name, None);
        assert_eq!(provider.temperature, None);
    }

    #[test]
    fn missing_file_should_fall_back_to_defaults() {
        let config = Config::load(Path::new("/nonexistent/config.json"));

        assert_eq!(config.listen, "127.0.0.1:8080");
        assert!(config.active_provider().is_none());
    }

    #[test]
    fn invalid_json_should_fall_back_to_defaults() {
        let path = std::env::temp_dir().join("llm-api-proxy-invalid-test.json");
        fs::write(&path, "{ not json").unwrap();

        let config = Config::load(&path);
        let _ = fs::remove_file(&path);

        assert!(config.active_provider().is_none());
    }
}
