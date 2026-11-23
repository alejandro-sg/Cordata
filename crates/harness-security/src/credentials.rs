//! Where a credential comes from: the one copy of the Keychain access that the chat engine, `cordata doctor` and the
//! native app each kept (harness RFC M2a). A missing or empty credential is an error, never "send without one".
//!
//! Two Keychain paths, on purpose, because an item's access list names the program that created it:
//! * reads of the model keys go through `/usr/bin/security`, which created them (`make key`, `scripts/store-key.sh`),
//!   so reading never raises a Keychain prompt. This is the one process this L1 crate starts
//!   (`scripts/check-layers.sh` lists the exception);
//! * the app's own Settings → Account item is stored, read and removed through Security.framework, as the app has
//!   always done it.

use std::fmt;

/// The Keychain item for the Anthropic key (`make key`; the app's Settings → Account).
pub const ANTHROPIC_SERVICE: &str = "cordata-anthropic-api-key";
/// The Keychain item for the Ollama cloud key.
pub const OLLAMA_SERVICE: &str = "cordata-ollama-api-key";

/// Where to look for one credential.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialUri {
    /// An environment variable (an explicit export is a deliberate override).
    Env(&'static str),
    /// A login-Keychain generic password, by service name, for this user's account.
    Keychain(&'static str),
}

/// A credential's value. Never printed: `Debug` and `Display` show only that it is there.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn into_inner(self) -> String {
        self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(…)")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredError {
    /// Nowhere it was looked for.
    Missing,
    /// This platform has no such store (the Keychain off macOS).
    Unavailable,
}

pub trait CredentialSource: Send + Sync {
    /// The credential at `uri`; missing or empty is `Err`.
    fn get(&self, uri: &CredentialUri) -> Result<Secret, CredError>;
}

/// The process's own environment and the login Keychain.
#[derive(Debug, Default, Clone, Copy)]
pub struct ProcessCredentials;

impl CredentialSource for ProcessCredentials {
    fn get(&self, uri: &CredentialUri) -> Result<Secret, CredError> {
        let value = match uri {
            CredentialUri::Env(name) => std::env::var(name).ok(),
            CredentialUri::Keychain(service) => keychain::find(service)?,
        };
        value.filter(|v| !v.trim().is_empty()).map(Secret).ok_or(CredError::Missing)
    }
}

/// Where a model provider's key is looked for, in order: its usual environment variable, then its Keychain item.
pub fn provider_uris(provider: &str) -> Vec<CredentialUri> {
    let env = match provider {
        "anthropic" => Some("ANTHROPIC_API_KEY"),
        "openai" => Some("OPENAI_API_KEY"),
        "gemini" => Some("GEMINI_API_KEY"),
        "ollama_cloud" => Some("OLLAMA_API_KEY"),
        _ => None,
    };
    let keychain = match provider {
        "anthropic" => Some(ANTHROPIC_SERVICE),
        "ollama" | "ollama_cloud" => Some(OLLAMA_SERVICE),
        _ => None,
    };
    env.map(CredentialUri::Env).into_iter().chain(keychain.map(CredentialUri::Keychain)).collect()
}

/// The first of `uris` that `source` has.
pub fn first(source: &dyn CredentialSource, uris: &[CredentialUri]) -> Option<Secret> {
    uris.iter().find_map(|uri| source.get(uri).ok())
}

/// A provider's key from this process's environment or Keychain.
pub fn resolve_provider(provider: &str) -> Option<Secret> {
    first(&ProcessCredentials, &provider_uris(provider))
}

/// The login Keychain.
pub mod keychain {
    use super::CredError;

    /// The account items are stored under: this user's login name.
    pub fn account() -> String {
        std::env::var("USER").unwrap_or_else(|_| "cordata".into())
    }

    /// The value of the item `service` for this user, read with `/usr/bin/security` (see the module docs).
    #[cfg(target_os = "macos")]
    pub fn find(service: &str) -> Result<Option<String>, CredError> {
        let out = std::process::Command::new("/usr/bin/security")
            .args(["find-generic-password", "-a", &account(), "-s", service, "-w"])
            .output()
            .map_err(|_| CredError::Unavailable)?;
        if !out.status.success() {
            return Ok(None);
        }
        Ok(String::from_utf8(out.stdout).ok().map(|key| key.trim().to_owned()).filter(|key| !key.is_empty()))
    }

    /// Whether an item `service` exists, for any account, without reading its value (no `-w`: nothing secret leaves
    /// the Keychain, and no prompt).
    #[cfg(target_os = "macos")]
    pub fn exists(service: &str) -> bool {
        std::process::Command::new("/usr/bin/security")
            .args(["find-generic-password", "-s", service])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    /// The app's item, read through Security.framework (it stored it that way).
    #[cfg(target_os = "macos")]
    pub fn native_read(service: &str) -> Option<String> {
        let bytes = security_framework::passwords::get_generic_password(service, &account()).ok()?;
        String::from_utf8(bytes).ok().filter(|text| !text.trim().is_empty())
    }

    #[cfg(target_os = "macos")]
    pub fn native_store(service: &str, value: &str) -> Result<(), String> {
        security_framework::passwords::set_generic_password(service, &account(), value.as_bytes()).map_err(|e| e.to_string())
    }

    #[cfg(target_os = "macos")]
    pub fn native_forget(service: &str) -> Result<(), String> {
        match security_framework::passwords::delete_generic_password(service, &account()) {
            Ok(()) => Ok(()),
            // Nothing stored is the state asked for.
            Err(error) if error.code() == -25300 => Ok(()),
            Err(error) => Err(error.to_string()),
        }
    }

    #[cfg(not(target_os = "macos"))]
    pub fn find(_service: &str) -> Result<Option<String>, CredError> {
        Err(CredError::Unavailable)
    }

    #[cfg(not(target_os = "macos"))]
    pub fn exists(_service: &str) -> bool {
        false
    }

    #[cfg(not(target_os = "macos"))]
    pub fn native_read(_service: &str) -> Option<String> {
        None
    }

    #[cfg(not(target_os = "macos"))]
    pub fn native_store(_service: &str, _value: &str) -> Result<(), String> {
        Err("the Keychain is macOS-only".into())
    }

    #[cfg(not(target_os = "macos"))]
    pub fn native_forget(_service: &str) -> Result<(), String> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A source with fixed values: tests never touch the real Keychain.
    struct Fixed(Vec<(CredentialUri, &'static str)>);

    impl CredentialSource for Fixed {
        fn get(&self, uri: &CredentialUri) -> Result<Secret, CredError> {
            self.0.iter().find(|(u, _)| u == uri).map(|(_, v)| *v).filter(|v| !v.trim().is_empty()).map(|v| Secret(v.into())).ok_or(CredError::Missing)
        }
    }

    #[test]
    fn providers_look_in_their_variable_then_their_keychain_item() {
        assert_eq!(provider_uris("anthropic"), [CredentialUri::Env("ANTHROPIC_API_KEY"), CredentialUri::Keychain(ANTHROPIC_SERVICE)]);
        assert_eq!(provider_uris("ollama"), [CredentialUri::Keychain(OLLAMA_SERVICE)], "local Ollama has no variable");
        assert_eq!(provider_uris("openai"), [CredentialUri::Env("OPENAI_API_KEY")]);
        assert!(provider_uris("mystery").is_empty());
    }

    #[test]
    fn the_first_present_one_wins_and_empty_counts_as_missing() {
        let uris = provider_uris("anthropic");
        let env_blank = Fixed(vec![(CredentialUri::Env("ANTHROPIC_API_KEY"), "  "), (CredentialUri::Keychain(ANTHROPIC_SERVICE), "from-keychain")]);
        assert_eq!(first(&env_blank, &uris).unwrap().expose(), "from-keychain");
        assert!(first(&Fixed(vec![]), &uris).is_none());
        assert_eq!(format!("{:?}", Secret("sk-ant-x".into())), "Secret(…)", "never printed");
    }
}
