//! Provider traits and streaming types for the L2 chat engine (harness RFC M4a, M4c).

use std::borrow::Cow;
use std::time::Duration;

use futures::future::BoxFuture;
use futures::stream::BoxStream;
use harness_protocol::{Call, Msg, TokenUsage};
use serde_json::Value;

/// Failure starting or reading a model stream.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProviderError {
    /// The prompt and history exceeded the model's context window.
    #[error("{message}")]
    ContextOverflow { limit: Option<u32>, message: String },
    /// The provider throttled the request (HTTP 429 or equivalent).
    #[error("{message}")]
    RateLimited { retry_after: Option<Duration>, message: String },
    /// Missing, invalid, or rejected credentials.
    #[error("{0}")]
    Auth(String),
    /// Network, socket, timeout, or stream-framing failure.
    #[error("{0}")]
    Transport(String),
    /// Any other provider failure.
    #[error("{0}")]
    Other(String),
}

impl ProviderError {
    /// Whether this error indicates the request exceeded the model's context window.
    pub fn is_context_overflow(&self) -> bool {
        matches!(self, Self::ContextOverflow { .. })
    }

    /// Classifies an HTTP status and/or provider error message (e.g. from local Ollama).
    pub fn classify_message(status: Option<u16>, message: impl Into<String>) -> Self {
        let message = message.into();
        match status {
            Some(401 | 403) => Self::Auth(message),
            Some(429) => Self::RateLimited { retry_after: None, message },
            _ if is_context_overflow_text(&message) => Self::ContextOverflow { limit: None, message },
            _ => Self::Other(message),
        }
    }
}

/// Checks whether a provider error message indicates context-window exhaustion.
pub fn is_context_overflow_text(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("context") || lower.contains("too long") || lower.contains("token") || lower.contains("maximum")
}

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

    /// Context window in tokens for this provider/model (feeds the compactor, T2/B4).
    fn window(&self) -> usize {
        harness_context::window_for_model(self.model())
    }

    /// Start a streamed reply to `history`.
    fn stream<'a>(
        &'a self,
        system: &'a str,
        history: Vec<Msg>,
        tools: &'a [ToolSpec],
    ) -> BoxFuture<'a, Result<BoxStream<'a, Result<Delta, ProviderError>>, ProviderError>>;
}
