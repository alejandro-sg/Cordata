//! Modes and thresholds from TOML: the built-in `modes.toml`, or `<cordata home>/shunt/modes.toml` when present.

use std::path::{Path, PathBuf};

use serde::Deserialize;
use shunt_core::Policy;

pub const BUILT_IN: &str = include_str!("../modes.toml");

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub policy: PolicyToml,
    pub backend: Backend,
    #[serde(default, rename = "mode")]
    pub modes: Vec<Mode>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct PolicyToml {
    pub max_lines: Option<usize>,
    pub max_bytes: Option<usize>,
    pub max_tokens: Option<usize>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Backend {
    pub model: String,
    #[serde(default = "default_max_input")]
    pub max_input_bytes: usize,
}

fn default_max_input() -> usize {
    400_000
}

#[derive(Debug, Clone, Deserialize)]
pub struct Mode {
    pub id: String,
    pub tool: String,
    pub description: String,
    pub prompt: String,
}

impl Config {
    pub fn parse(text: &str) -> Result<Self, String> {
        let config: Config = toml::from_str(text).map_err(|e| format!("modes.toml: {e}"))?;
        for mode in &config.modes {
            if mode.tool == "outline" || !mode.tool.chars().all(|c| c.is_ascii_lowercase() || c == '_') {
                return Err(format!("modes.toml: tool name {:?} is reserved or not snake_case", mode.tool));
            }
        }
        Ok(config)
    }

    /// The person's file when it exists, else the built-in one.
    /// The file named in `CORDATA_SHUNT_CONFIG` (a confined worker's copy) wins over the Cordata home's.
    pub fn load(home: Option<&Path>) -> Result<Self, String> {
        let named = std::env::var_os(CONFIG_ENV).filter(|v| !v.is_empty()).map(PathBuf::from);
        if let Some(path) = named.or_else(|| home.map(user_file)).filter(|p| p.is_file()) {
            let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            return Self::parse(&text);
        }
        Self::parse(BUILT_IN)
    }

    pub fn policy(&self) -> Policy {
        let d = Policy::default();
        Policy {
            max_lines: self.policy.max_lines.unwrap_or(d.max_lines),
            max_bytes: self.policy.max_bytes.unwrap_or(d.max_bytes),
            max_tokens: self.policy.max_tokens.unwrap_or(d.max_tokens),
        }
    }

    pub fn mode_for_tool(&self, tool: &str) -> Option<&Mode> {
        self.modes.iter().find(|m| m.tool == tool)
    }
}

/// The variable the orchestrator sets for a confined worker, which cannot read the Cordata home.
pub const CONFIG_ENV: &str = "CORDATA_SHUNT_CONFIG";

pub fn user_file(home: &Path) -> PathBuf {
    home.join("shunt").join("modes.toml")
}

/// Decision 7 (revised 2026-12-06): Ollama only. An `ollama_cloud::` model (Ollama Cloud, with Cordata's Keychain key)
/// or a model the local daemon runs. Any other provider is refused, and so is a `:cloud` / `-cloud` tag, which the local
/// daemon would forward to Ollama Cloud by a route that bypasses the explicit prefix. `None` when allowed, else why not.
pub fn ollama_only(model: &str) -> Option<String> {
    if model.strip_prefix("ollama_cloud::").is_some_and(|m| !m.trim().is_empty()) {
        return None;
    }
    let lower = model.to_ascii_lowercase();
    if lower.contains("cloud") {
        return Some(format!("{model}: name an Ollama Cloud model as `ollama_cloud::<model>`; the shunt sends file text only to Ollama"));
    }
    if harness_providers::OllamaChat::for_model(model).is_none() {
        return Some(format!("{model}: not an Ollama model; the shunt sends file text only to Ollama"));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_built_in_modes_parse_and_use_ollama() {
        let config = Config::parse(BUILT_IN).unwrap();
        assert_eq!(config.policy(), Policy::default());
        assert!(config.mode_for_tool("bulk_read").is_some());
        assert_eq!(config.modes.len(), 5);
        assert!(ollama_only(&config.backend.model).is_none(), "{}", config.backend.model);
    }

    #[test]
    fn only_ollama_models_are_allowed() {
        for model in ["kimi-k3:cloud", "gpt-oss:120b-cloud", "ollama_cloud::", "claude-sonnet-5-5", "gpt-5", "gemini-3-pro"] {
            assert!(ollama_only(model).is_some(), "{model}");
        }
        assert!(ollama_only("qwen3:8b").is_none());
        assert!(ollama_only("ollama_cloud::deepseek-v4.1-flash").is_none());
    }

    #[test]
    fn a_reserved_tool_name_is_refused() {
        let text = BUILT_IN.replace("tool = \"bulk_read\"", "tool = \"outline\"");
        assert!(Config::parse(&text).is_err());
    }
}
