//! `harness-providers`: L3 model provider adapters (`genai` and local Ollama), the [`Provider`] trait, and
//! [`ProviderError`] (harness RFC M4a).

pub mod error;
pub mod genai;
pub mod ollama;

use std::borrow::Cow;

use futures::future::BoxFuture;
use futures::stream::BoxStream;
use harness_protocol::{Call, Msg, TokenUsage};
use serde_json::Value;

pub use error::ProviderError;
pub use genai::GenaiProvider;
pub use ollama::{DEFAULT_NUM_CTX, OllamaChat};

/// Tool metadata sent to a model provider.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolSpec {
    pub name: Cow<'static, str>,
    pub description: Cow<'static, str>,
    pub schema: Value,
}

/// One streamed piece of a reply.
#[derive(Debug, Clone, PartialEq)]
pub enum Delta {
    Text(String),
    Thought(String),
    Call(Call),
    /// What the request cost, reported once at the end of the reply (when the provider says).
    Usage(TokenUsage),
}

/// The seam between the chat loop and an LLM provider. The loop only sees `Provider`, so tests
/// drive it with a scripted fake and never touch the network.
pub trait Provider: Send + Sync {
    /// The model name shown in the banner.
    fn model(&self) -> &str;

    /// Start a streamed reply to `history`.
    fn stream<'a>(
        &'a self,
        system: &'a str,
        history: Vec<Msg>,
        tools: &'a [ToolSpec],
    ) -> BoxFuture<'a, Result<BoxStream<'a, Result<Delta, ProviderError>>, ProviderError>>;
}

/// Whether a provider's key is set (environment or Keychain), without saying what it is. Reads the Keychain: call it
/// off the UI thread.
pub fn key_present(provider: &str) -> bool {
    harness_security::credentials::resolve_provider(provider).is_some()
}
