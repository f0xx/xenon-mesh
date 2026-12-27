//! Local Hermes agent.
//!
//! Hermes serves one OpenAI-compatible model on loopback. The key stays in
//! the daemon user's Hermes settings and is never written into this repo.
//! A machine that is not listening does not get a provider.

use crate::config::{AppConfig, ProviderConfig};
use std::path::PathBuf;
use std::time::Duration;

pub const PROVIDER_ID: &str = "hermes";
const DEFAULT_URL: &str = "http://127.0.0.1:8642";
const DEFAULT_MODEL: &str = "hermes-agent";

/// Catalog id for a Hermes model that only this node can reach.
pub fn catalog_id(node: &str, model: &str) -> String {
    format!("{node}/{model}")
}

pub fn is_loopback_hermes(base_url: &str) -> bool {
    let base = base_url.to_ascii_lowercase();
    base.contains(":8642") && (base.contains("127.0.0.1") || base.contains("localhost"))
}

/// Read `API_SERVER_KEY` from a Hermes env file. Other lines are ignored.
pub fn key_from_env_text(text: &str) -> Option<String> {
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(value) = line.strip_prefix("API_SERVER_KEY=") else {
            continue;
        };
        let value = value.trim().trim_matches('"').trim_matches('\'').trim();
        if !value.is_empty() {
            return Some(value.to_string());
        }
    }
    None
}

fn key_file(cfg: &AppConfig) -> PathBuf {
    let configured = cfg.models.hermes_key_file.trim();
    if !configured.is_empty() {
        return PathBuf::from(configured);
    }
    let Ok(home) = std::env::var("HOME") else {
        return PathBuf::new();
    };
    PathBuf::from(home).join(".hermes").join(".env")
}

fn load_key(cfg: &AppConfig) -> Option<String> {
    if let Ok(value) = std::env::var("API_SERVER_KEY") {
        let value = value.trim();
        if !value.is_empty() {
            return Some(value.to_string());
        }
    }
    let text = std::fs::read_to_string(key_file(cfg)).ok()?;
    key_from_env_text(&text)
}

fn already_configured(cfg: &AppConfig) -> bool {
    cfg.models
        .providers
        .iter()
        .any(|provider| provider.id == PROVIDER_ID)
}

/// Probe the local Hermes API. `None` means this machine is not serving it.
pub async fn detect(cfg: &AppConfig) -> Option<ProviderConfig> {
    if cfg.models.hermes == Some(false) || already_configured(cfg) {
        return None;
    }
    let root = cfg.models.hermes_url.trim();
    let root = if root.is_empty() { DEFAULT_URL } else { root };
    let root = root.trim_end_matches('/');
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .ok()?;
    let health = client.get(format!("{root}/health")).send().await.ok()?;
    if !health.status().is_success() {
        return None;
    }
    let key = load_key(cfg)?;
    let listed = client
        .get(format!("{root}/v1/models"))
        .bearer_auth(&key)
        .send()
        .await
        .ok()?;
    if !listed.status().is_success() {
        return None;
    }
    let body: serde_json::Value = listed.json().await.ok()?;
    let model = body
        .get("data")
        .and_then(|rows| rows.as_array())
        .and_then(|rows| rows.first())
        .and_then(|row| row.get("id"))
        .and_then(|id| id.as_str())
        .filter(|id| !id.is_empty())
        .unwrap_or(DEFAULT_MODEL)
        .to_string();
    Some(ProviderConfig {
        id: PROVIDER_ID.into(),
        host: cfg.node.id.clone(),
        kind: "openai".into(),
        base_url: format!("{root}/v1"),
        api_key: key,
        chat_model: model.clone(),
        models: vec![model],
        discover: true,
        coding_bias: false,
        timeout_secs: 900,
        ..ProviderConfig::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_api_key_and_skips_comments() {
        let text = "# local\nAPI_SERVER_ENABLED=true\nAPI_SERVER_KEY=\"lab-key\"\n";
        assert_eq!(key_from_env_text(text).as_deref(), Some("lab-key"));
        assert!(key_from_env_text("API_SERVER_ENABLED=true\n").is_none());
    }

    #[test]
    fn catalog_id_keeps_two_nodes_apart() {
        assert_eq!(
            catalog_id("creative", "hermes-agent"),
            "creative/hermes-agent"
        );
        assert_ne!(
            catalog_id("creative", "hermes-agent"),
            catalog_id("zenbook-ux582l", "hermes-agent")
        );
        assert!(is_loopback_hermes("http://127.0.0.1:8642/v1"));
        assert!(!is_loopback_hermes("http://127.0.0.1:11434/v1"));
    }
}
