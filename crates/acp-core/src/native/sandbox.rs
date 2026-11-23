//! Command confinement for the chat engine: the Seatbelt profile and runner now live in `sandbox-seatbelt`, one
//! builder for chat commands and orchestrator workers (harness RFC M2b). Fail closed: when `sandbox-exec` cannot be
//! applied, commands do not run.

pub(crate) use sandbox_seatbelt::chat::{Confinement, hook_command, is_secret_path, run};
