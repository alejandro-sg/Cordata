//! `sandbox-seatbelt`: the macOS backend of `harness_sandbox::Sandbox` (harness RFC M2b, L3). One crate builds every
//! Seatbelt profile Cordata applies, so the chat engine and the orchestrator share the denials:
//!
//! * [`chat`]    a chat command's profile and runner (`run_command`, project hooks), moved from harness;
//! * [`worker`]  an orchestrator worker's profile (scope rules from the orchestrator, then the same denials).
//! * [`egress`]  the H-09 egress rules as Seatbelt network rules: offline plus a route to the proxy (M9c).
//!
//! The generated text is pinned byte for byte (`tests/seatbelt_profile_golden.rs`).

pub mod chat;
pub mod egress;
pub mod sandbox;
pub mod worker;

pub use sandbox::SeatbeltSandbox;

/// Every `.env` file, read or written.
pub const DOTENV_DENY: &str = r#"(deny file-read* file-write* (regex #"(^|/)\.env($|\.[^/]*$)"))"#;
/// …but the committed templates (`.env.example`) stay readable.
pub const DOTENV_TEMPLATES_ALLOW: &str = r#"(allow file-read* (regex #"(^|/)\.env\.(example|sample|template|dist)$"))"#;
