//! Typed provider errors: classifies `genai` failures at the provider boundary into [`harness_core::ProviderError`]
//! (harness RFC M4a, M4c).

use std::time::Duration;

pub use harness_core::{ProviderError, is_context_overflow_text};

/// Maps a `genai::Error` into a typed [`ProviderError`].
pub fn from_genai(err: genai::Error) -> ProviderError {
    let message = err.to_string();
    match &err {
        genai::Error::RequiresApiKey { .. }
        | genai::Error::NoAuthResolver { .. }
        | genai::Error::NoAuthData { .. }
        | genai::Error::Resolver { .. } => return ProviderError::Auth(message),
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
        Some(401 | 403) => return ProviderError::Auth(message),
        Some(429) => return ProviderError::RateLimited { retry_after, message },
        _ => {}
    }

    if is_context_overflow_text(&message) {
        return ProviderError::ContextOverflow { limit: None, message };
    }

    match &err {
        genai::Error::WebStream { .. } | genai::Error::StreamParse { .. } => ProviderError::Transport(message),
        genai::Error::WebModelCall { .. } | genai::Error::WebAdapterCall { .. } if status.is_none() => {
            ProviderError::Transport(message)
        }
        _ => ProviderError::Other(message),
    }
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
        let missing = from_genai(genai::Error::NoAuthData { model_iden: iden.clone() });
        assert!(matches!(missing, ProviderError::Auth(_)));
        assert!(missing.to_string().contains("No authentication data"));

        let resolved = from_genai(genai::Error::Resolver {
            model_iden: iden,
            resolver_error: resolver::Error::ApiKeyEnvNotFound { env_name: "ANTHROPIC_API_KEY".into() },
        });
        assert!(matches!(resolved, ProviderError::Auth(_)));
        assert!(resolved.to_string().contains("ApiKeyEnvNotFound"));
    }

    #[test]
    fn http_429_and_context_overflow_classify_into_typed_variants() {
        let rate = from_genai(genai::Error::HttpError {
            status: 429.try_into().unwrap(),
            canonical_reason: "Too Many Requests".into(),
            body: "slow down".into(),
            headers: Box::default(),
        });
        assert!(matches!(rate, ProviderError::RateLimited { retry_after: None, .. }));

        let overflow = from_genai(genai::Error::HttpError {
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
