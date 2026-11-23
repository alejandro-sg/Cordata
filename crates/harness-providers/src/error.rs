//! Typed provider errors: classifies `genai` and local-Ollama failures at the provider boundary so the engine
//! branches on enum variants instead of matching substrings in error text (harness RFC M4a).

use std::time::Duration;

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

    /// Maps a `genai::Error` into a typed [`ProviderError`].
    pub fn from_genai(err: genai::Error) -> Self {
        let message = err.to_string();
        match &err {
            genai::Error::RequiresApiKey { .. }
            | genai::Error::NoAuthResolver { .. }
            | genai::Error::NoAuthData { .. }
            | genai::Error::Resolver { .. } => return Self::Auth(message),
            _ => {}
        }

        let status = err.status().map(|s| s.as_u16());
        let retry_after = err.headers().and_then(|headers| {
            headers
                .get("retry-after-ms")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok())
                .map(Duration::from_millis)
                .or_else(|| {
                    headers
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.trim().parse::<u64>().ok())
                        .map(Duration::from_secs)
                })
        });

        match status {
            Some(401 | 403) => return Self::Auth(message),
            Some(429) => return Self::RateLimited { retry_after, message },
            _ => {}
        }

        if is_context_overflow_text(&message) {
            return Self::ContextOverflow { limit: None, message };
        }

        match &err {
            genai::Error::WebStream { .. } | genai::Error::StreamParse { .. } => Self::Transport(message),
            genai::Error::WebModelCall { .. } | genai::Error::WebAdapterCall { .. } if status.is_none() => {
                Self::Transport(message)
            }
            _ => Self::Other(message),
        }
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

fn is_context_overflow_text(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("context") || lower.contains("too long") || lower.contains("token") || lower.contains("maximum")
}

#[cfg(test)]
mod tests {
    use genai::ModelIden;
    use genai::adapter::AdapterKind;
    use genai::resolver;

    use super::*;

    #[test]
    fn auth_errors_from_genai_keep_display_text_and_classify_as_auth() {
        let iden = ModelIden::new(AdapterKind::Anthropic, "claude-sonnet-5-5");
        let missing = ProviderError::from_genai(genai::Error::NoAuthData { model_iden: iden.clone() });
        assert!(matches!(missing, ProviderError::Auth(_)));
        assert!(missing.to_string().contains("No authentication data"));

        let resolved = ProviderError::from_genai(genai::Error::Resolver {
            model_iden: iden,
            resolver_error: resolver::Error::ApiKeyEnvNotFound { env_name: "ANTHROPIC_API_KEY".into() },
        });
        assert!(matches!(resolved, ProviderError::Auth(_)));
        assert!(resolved.to_string().contains("ApiKeyEnvNotFound"));
    }

    #[test]
    fn http_429_and_context_overflow_classify_into_typed_variants() {
        let rate = ProviderError::from_genai(genai::Error::HttpError {
            status: 429.try_into().unwrap(),
            canonical_reason: "Too Many Requests".into(),
            body: "slow down".into(),
            headers: Box::default(),
        });
        assert!(matches!(rate, ProviderError::RateLimited { retry_after: None, .. }));

        let overflow = ProviderError::from_genai(genai::Error::HttpError {
            status: 400.try_into().unwrap(),
            canonical_reason: "Bad Request".into(),
            body: "prompt is too long: 210000 tokens > 200000 maximum".into(),
            headers: Box::default(),
        });
        assert!(overflow.is_context_overflow());
        assert!(matches!(overflow, ProviderError::ContextOverflow { limit: None, .. }));
    }

    #[test]
    fn ollama_error_classification_separates_context_overflow_auth_rate_and_other() {
        assert!(ProviderError::classify_message(Some(400), "context length exceeded").is_context_overflow());
        assert!(matches!(ProviderError::classify_message(Some(401), "unauthorized"), ProviderError::Auth(_)));
        assert!(matches!(
            ProviderError::classify_message(Some(429), "rate limited"),
            ProviderError::RateLimited { retry_after: None, .. }
        ));
        let other = ProviderError::classify_message(Some(404), "ollama: HTTP 404 model not found");
        assert_eq!(other, ProviderError::Other("ollama: HTTP 404 model not found".into()));
        assert_eq!(other.to_string(), "ollama: HTTP 404 model not found");
    }
}
