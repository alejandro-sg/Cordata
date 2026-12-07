//! `harness-security`: the L1 security primitives of the Cordata harness (harness RFC M2a, M3a).
//!
//! * [`env`]          the only reader of `HOME` / `CORDATA_HOME`; home validation without `remove_var`.
//! * [`redact`]       the one `scrub()` (H-14).
//! * [`credentials`]  `CredentialSource` and the Keychain, one copy.
//! * [`guard`]        the pre-tool guard, by `ToolKind` (H-04, H-05).
//! * [`paths`]        where a path lands once its symlinks are followed.
//! * [`policy`]       the person's rules, the auto judge, the hooks spec and the kill switch (H-12).

pub mod credentials;
pub mod env;
pub mod fsio;
pub mod guard;
pub mod paths;
pub mod policy;
pub mod redact;

pub use credentials::{CredError, CredentialSource, CredentialUri, Secret};
pub use env::HarnessEnv;
