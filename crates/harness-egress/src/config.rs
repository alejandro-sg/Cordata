//! The proxy's configuration. Anything that does not load is an error and the proxy does not start (fail closed).

use harness_security::policy::egress::{EgressDecision, EgressPolicy, EgressRuleError};
use harness_security::CredentialUri;
use serde::Deserialize;

#[derive(Debug)]
pub enum ConfigError {
    Json(String),
    Rule(EgressRuleError),
    Swap(String),
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Json(e) => write!(f, "egress config does not parse: {e}"),
            Self::Rule(e) => write!(f, "{e}"),
            Self::Swap(e) => write!(f, "egress swap rule: {e}"),
        }
    }
}

impl std::error::Error for ConfigError {}

impl From<EgressRuleError> for ConfigError {
    fn from(e: EgressRuleError) -> Self {
        Self::Rule(e)
    }
}

/// Swap `placeholder` for the credential named `credential`, only on requests to `host` (port 443 unless `port`).
#[derive(Debug, Clone)]
pub struct SwapRule {
    pub host: String,
    pub port: u16,
    pub placeholder: String,
    pub credential: CredentialUri,
}

#[derive(Debug, Clone, Default)]
pub struct EgressConfig {
    pub policy: EgressPolicy,
    pub swaps: Vec<SwapRule>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    allow: Vec<String>,
    #[serde(default)]
    swaps: Vec<RawSwap>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSwap {
    host: String,
    #[serde(default)]
    port: Option<u16>,
    placeholder: String,
    credential: String,
}

impl EgressConfig {
    /// `{"allow": ["api.example.com:443", "*.example.org"], "swaps": [{"host", "port"?, "placeholder", "credential"}]}`.
    /// `credential` is a [`CredentialUri::Named`] name. A swap host must be allowed by an `allow` rule; a placeholder
    /// is at least 12 bytes of header-safe text and belongs to one swap.
    pub fn from_json(text: &str) -> Result<Self, ConfigError> {
        let raw: RawConfig = serde_json::from_str(text).map_err(|e| ConfigError::Json(e.to_string()))?;
        let policy = EgressPolicy::parse(&raw.allow)?;
        let mut swaps: Vec<SwapRule> = Vec::new();
        for s in raw.swaps {
            let port = s.port.unwrap_or(443);
            let host = s.host.trim().trim_end_matches('.').to_ascii_lowercase();
            if !matches!(policy.decide(&host, port), EgressDecision::Allow(_)) {
                return Err(ConfigError::Swap(format!("{host}:{port} is not allowed by any allow rule")));
            }
            if s.placeholder.len() < 12 || !s.placeholder.bytes().all(|b| b.is_ascii_graphic()) {
                return Err(ConfigError::Swap("a placeholder is 12 or more printable, non-space bytes".into()));
            }
            if s.credential.trim().is_empty() {
                return Err(ConfigError::Swap("a swap needs a credential name".into()));
            }
            if swaps.iter().any(|o| o.placeholder == s.placeholder) {
                return Err(ConfigError::Swap("two swaps share a placeholder".into()));
            }
            swaps.push(SwapRule { host, port, placeholder: s.placeholder, credential: CredentialUri::Named(s.credential) });
        }
        Ok(Self { policy, swaps })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_and_fails_closed() {
        let ok = r#"{"allow":["api.example.com"],"swaps":[{"host":"API.example.com","placeholder":"placeholder-0001","credential":"model"}]}"#;
        let c = EgressConfig::from_json(ok).unwrap();
        assert_eq!(c.swaps[0].host, "api.example.com");
        for bad in [
            "",
            "{}",
            r#"{"allow":["1.2.3.4"]}"#,
            r#"{"allow":["a.com"],"extra":1}"#,
            // H-09: a tie (same host and port) is rejected at load, here as in the Seatbelt compiler (M9c).
            r#"{"allow":["a.com:443","A.com:443"]}"#,
            r#"{"allow":["a.com"],"swaps":[{"host":"b.com","placeholder":"placeholder-0001","credential":"m"}]}"#,
            r#"{"allow":["a.com"],"swaps":[{"host":"a.com","placeholder":"short","credential":"m"}]}"#,
            r#"{"allow":["a.com"],"swaps":[{"host":"a.com","placeholder":"placeholder-0001","credential":""}]}"#,
        ] {
            assert!(EgressConfig::from_json(bad).is_err(), "{bad}");
        }
    }
}
