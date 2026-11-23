//! API keys: the provider's usual environment variable first, then the login Keychain. The lookup itself is
//! `harness_security::credentials` (one copy for the chat engine, `cordata doctor` and the app; harness RFC M2a).
//! Nothing is ever written here, and the key never touches argv beyond the lookup's service name.

/// Environment first (an explicit export is a deliberate override), then the Keychain.
pub(crate) fn resolve(provider: &str) -> Option<String> {
    harness_security::credentials::resolve_provider(provider).map(harness_security::Secret::into_inner)
}

#[cfg(test)]
mod tests {
    use harness_security::credentials::{ANTHROPIC_SERVICE, CredentialUri, OLLAMA_SERVICE, provider_uris};

    #[test]
    fn services_match_backend_items() {
        assert!(provider_uris("anthropic").contains(&CredentialUri::Keychain(ANTHROPIC_SERVICE)));
        assert_eq!(ANTHROPIC_SERVICE, "cordata-anthropic-api-key");
        assert_eq!(OLLAMA_SERVICE, "cordata-ollama-api-key");
        assert!(!provider_uris("openai").iter().any(|u| matches!(u, CredentialUri::Keychain(_))));
    }

    #[test]
    fn local_ollama_needs_no_key() {
        assert!(!provider_uris("ollama").iter().any(|u| matches!(u, CredentialUri::Env(_))));
    }
}
