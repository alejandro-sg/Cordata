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
    /// A credential by runtime name: an entry of [`MemoryCredentials`] or a file of [`SystemdCredentials`] (R0b).
    Named(String),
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
            CredentialUri::Named(_) => return Err(CredError::Unavailable),
        };
        value.filter(|v| !v.trim().is_empty()).map(Secret).ok_or(CredError::Missing)
    }
}

/// Credentials held in memory only (a Cordata box's egress proxy, pushed from the laptop's Keychain at session start).
/// Never written anywhere; `Debug` shows the names, not the values.
#[derive(Default)]
pub struct MemoryCredentials(std::sync::RwLock<std::collections::HashMap<String, Secret>>);

impl MemoryCredentials {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&self, name: &str, value: &str) {
        self.0.write().unwrap_or_else(|e| e.into_inner()).insert(name.to_string(), Secret(value.to_string()));
    }

    pub fn remove(&self, name: &str) {
        self.0.write().unwrap_or_else(|e| e.into_inner()).remove(name);
    }
}

impl fmt::Debug for MemoryCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<String> = self.0.read().unwrap_or_else(|e| e.into_inner()).keys().cloned().collect();
        f.debug_struct("MemoryCredentials").field("names", &names).finish()
    }
}

impl CredentialSource for MemoryCredentials {
    fn get(&self, uri: &CredentialUri) -> Result<Secret, CredError> {
        let CredentialUri::Named(name) = uri else { return Err(CredError::Unavailable) };
        let map = self.0.read().unwrap_or_else(|e| e.into_inner());
        map.get(name).filter(|s| !s.expose().trim().is_empty()).cloned().ok_or(CredError::Missing)
    }
}

/// `systemd-creds` / `LoadCredential=` files: one file per credential in a directory (`$CREDENTIALS_DIRECTORY`).
/// The directory is injected; [`SystemdCredentials::from_process`] asks `env::credentials_directory`. A name that is
/// not a plain file name (a path separator, `..`, empty) is refused, so a name never escapes the directory.
#[derive(Debug, Clone)]
pub struct SystemdCredentials {
    dir: std::path::PathBuf,
}

impl SystemdCredentials {
    pub fn new(dir: impl Into<std::path::PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// `None` when the process was not started with a credentials directory.
    pub fn from_process() -> Option<Self> {
        crate::env::credentials_directory().map(Self::new)
    }
}

impl CredentialSource for SystemdCredentials {
    fn get(&self, uri: &CredentialUri) -> Result<Secret, CredError> {
        let CredentialUri::Named(name) = uri else { return Err(CredError::Unavailable) };
        if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', '\0']) {
            return Err(CredError::Missing);
        }
        let text = std::fs::read_to_string(self.dir.join(name)).map_err(|_| CredError::Missing)?;
        let value = text.trim_end_matches(['\n', '\r']);
        if value.trim().is_empty() {
            return Err(CredError::Missing);
        }
        Ok(Secret(value.to_string()))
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

    #[test]
    fn memory_backend_serves_named_secrets_only() {
        let m = MemoryCredentials::new();
        m.set("model", "sk-live");
        m.set("blank", "  ");
        assert_eq!(m.get(&CredentialUri::Named("model".into())).unwrap().expose(), "sk-live");
        assert_eq!(m.get(&CredentialUri::Named("blank".into())), Err(CredError::Missing));
        assert_eq!(m.get(&CredentialUri::Named("nope".into())), Err(CredError::Missing));
        assert_eq!(m.get(&CredentialUri::Env("X")), Err(CredError::Unavailable));
        assert!(!format!("{m:?}").contains("sk-live"));
        m.remove("model");
        assert!(m.get(&CredentialUri::Named("model".into())).is_err());
    }

    #[test]
    fn systemd_backend_reads_files_and_refuses_escapes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("model"), "sk-file\n").unwrap();
        std::fs::write(dir.path().join("empty"), "\n").unwrap();
        let s = SystemdCredentials::new(dir.path());
        assert_eq!(s.get(&CredentialUri::Named("model".into())).unwrap().expose(), "sk-file");
        assert!(s.get(&CredentialUri::Named("empty".into())).is_err());
        for bad in ["../model", "a/b", "..", "", "/etc/passwd"] {
            assert_eq!(s.get(&CredentialUri::Named(bad.into())), Err(CredError::Missing), "{bad}");
        }
        assert_eq!(s.get(&CredentialUri::Keychain("k")), Err(CredError::Unavailable));
    }
}
