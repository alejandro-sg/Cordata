//! The deterministic check the repo runs itself: refuse a credential in git (`secrets`, run by the `cordata-secrets`
//! binary). The tool-call guard, masking and home validation live in `harness-security`.

pub mod secrets;
