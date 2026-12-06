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
    pub fn load(home: Option<&Path>) -> Result<Self, String> {
        if let Some(path) = home.map(user_file).filter(|p| p.is_file()) {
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

pub fn user_file(home: &Path) -> PathBuf {
    home.join("shunt").join("modes.toml")
}

/// Decision 7: only a model the local daemon runs on this machine. `None` when allowed, else why not.
pub fn local_only(model: &str) -> Option<String> {
    let lower = model.to_ascii_lowercase();
    if lower.contains("cloud") {
        return Some(format!("{model}: a cloud model; the shunt is local-only (decision 7), so file text stays on this machine"));
    }
    if harness_providers::OllamaChat::for_model(model).is_none() {
        return Some(format!("{model}: not a local Ollama model; the shunt is local-only (decision 7)"));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_built_in_modes_parse_and_stay_local() {
        let config = Config::parse(BUILT_IN).unwrap();
        assert_eq!(config.policy(), Policy::default());
        assert!(config.mode_for_tool("bulk_read").is_some());
        assert_eq!(config.modes.len(), 5);
        assert!(local_only(&config.backend.model).is_none(), "{}", config.backend.model);
    }

    #[test]
    fn cloud_models_are_refused() {
        for model in ["kimi-k3:cloud", "gpt-oss:120b-cloud", "ollama_cloud::glm-5.4", "claude-sonnet-5-5", "gpt-5"] {
            assert!(local_only(model).is_some(), "{model}");
        }
        assert!(local_only("qwen3:8b").is_none());
    }

    #[test]
    fn a_reserved_tool_name_is_refused() {
        let text = BUILT_IN.replace("tool = \"bulk_read\"", "tool = \"outline\"");
        assert!(Config::parse(&text).is_err());
    }
}
