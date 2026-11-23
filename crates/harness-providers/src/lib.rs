//! `harness-providers`: L3 model provider adapters (`genai` and local Ollama), re-exporting [`Provider`],
//! [`ProviderError`], [`Delta`], and [`ToolSpec`] from `harness-core` (harness RFC M4a, M4c).

pub mod error;
pub mod genai;
pub mod ollama;

pub use error::from_genai;
pub use genai::GenaiProvider;
pub use harness_core::{Delta, Provider, ProviderError, ToolSpec};
pub use ollama::{DEFAULT_NUM_CTX, OllamaChat};

/// Whether a provider's key is set (environment or Keychain), without saying what it is. Reads the Keychain: call it
/// off the UI thread.
pub fn key_present(provider: &str) -> bool {
    harness_security::credentials::resolve_provider(provider).is_some()
}
