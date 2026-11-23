//! The two deterministic checks the repo runs itself: refuse a credential in git (`secrets`) and refuse a tool call
//! that would write one or wreck the checkout (`guard`, the pre-tool hook). Masking and home validation moved to
//! `harness-security` (harness RFC M2a); they are re-exported here under their old paths.

pub mod guard;
pub mod secrets;

pub use harness_security::redact;

/// Where Cordata keeps its state (now `harness_security::env`).
pub mod home {
    pub use harness_security::env::{enforce, untrusted};
}
