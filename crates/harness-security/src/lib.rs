//! `harness-security`: the L1 security primitives of the Cordata harness (harness RFC M2a).
//!
//! * [`env`]          the only reader of `HOME` / `CORDATA_HOME`; home validation without `remove_var`.
//! * [`redact`]       the one `scrub()` (H-14).
//! * [`credentials`]  `CredentialSource` and the Keychain, one copy.
//!
//! The guard and policy modules join in M3a.

pub mod credentials;
pub mod env;
pub mod redact;

pub use credentials::{CredError, CredentialSource, CredentialUri, Secret};
pub use env::HarnessEnv;
