//! The API key, in the login Keychain and nowhere else (Settings → Account). The item is the one the chat engine
//! reads, so a key saved here is used by the next request — no file, no environment variable, no argv. The Keychain
//! access is `harness_security::credentials::keychain` (one copy; harness RFC M2a).
//!
//! The window never shows the key: only whether one is stored and its last four characters.

use harness_security::credentials::keychain;

pub const SERVICE: &str = harness_security::credentials::ANTHROPIC_SERVICE;

/// `sk-…abcd`, or `None` when no key is stored.
pub fn masked() -> Option<String> {
    let key = keychain::native_read(SERVICE)?;
    let tail: String = key.chars().rev().take(4).collect::<Vec<_>>().into_iter().rev().collect();
    let head: String = key.chars().take(3).collect();
    Some(format!("{head}…{tail}"))
}

pub fn store(key: &str) -> Result<(), String> {
    let key = key.trim();
    if key.is_empty() || key.len() > 512 || key.chars().any(char::is_control) {
        return Err("that does not look like an API key".into());
    }
    keychain::native_store(SERVICE, key)
}

pub fn forget() -> Result<(), String> {
    keychain::native_forget(SERVICE)
}
