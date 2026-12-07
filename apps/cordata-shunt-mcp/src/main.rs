//! `cordata-shunt-mcp`: the answering MCP server behind `cordata-shunt mcp`, which execs this binary from beside it.
//!
//! The server loop ([`cordata_shunt::mcp::Server`]) is the library's; this binary adds the one thing the hook must not
//! link: the Ollama model client (`harness-providers`, an HTTP and TLS stack and an async runtime). The hook runs on
//! every tool call of every worker, so it stays small and starts fast.

use std::path::PathBuf;
use std::process::ExitCode;

use cordata_shunt::config::Config;
use cordata_shunt::mcp::{Answer, Answerer, Server};

/// The local Ollama daemon or Ollama Cloud through `harness-providers` (no second HTTP client).
pub struct OllamaModel {
    runtime: tokio::runtime::Runtime,
}

impl OllamaModel {
    pub fn new() -> Result<Self, String> {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
        Ok(Self { runtime })
    }
}

impl Answerer for OllamaModel {
    fn answer(&self, model: &str, system: &str, user: &str) -> Result<Answer, String> {
        use futures::StreamExt as _;
        use harness_core::provider::{Delta, Provider as _};
        if let Some(why) = ollama_only(model) {
            return Err(why);
        }
        let provider = harness_providers::GenaiProvider::new(model).map_err(|e| e.to_string())?;
        self.runtime.block_on(async {
            let history = vec![harness_protocol::Msg::User { text: user.to_owned() }];
            let mut stream = provider
                .stream(system, history, &[])
                .await
                .map_err(|e| match model.strip_prefix("ollama_cloud::") {
                    Some(_) => format!("{model} on Ollama Cloud: {e} (key: `make key` stores cordata-ollama-api-key)"),
                    None => format!("{model} on the local Ollama daemon: {e} (is it pulled? `ollama pull {model}`)"),
                })?;
            let mut answer = Answer::default();
            while let Some(delta) = stream.next().await {
                match delta.map_err(|e| e.to_string())? {
                    Delta::Text(t) => answer.text.push_str(&t),
                    Delta::Usage(u) => answer.usage = Some((u.input, u.output)),
                    _ => {}
                }
            }
            Ok(answer)
        })
    }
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

fn main() -> ExitCode {
    let home = harness_security::env::cordata_home();
    let root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let served = Config::load(home.as_deref()).and_then(|config| {
        let server = Server { config, root, home, answerer: OllamaModel::new()? };
        server.serve(std::io::stdin().lock(), std::io::stdout().lock()).map_err(|e| e.to_string())
    });
    match served {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("cordata-shunt: {message}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_built_in_backend_is_ollama() {
        let config = Config::parse(cordata_shunt::config::BUILT_IN).unwrap();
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
    fn the_real_backend_refuses_a_non_ollama_model_before_any_request() {
        let err = OllamaModel::new().unwrap().answer("claude-sonnet-5-5", "s", "u").unwrap_err();
        assert!(err.contains("only to Ollama"), "{err}");
    }
}
