//! `harness-protocol`: the L0 types of the Cordata harness (harness RFC, milestone M1b). Every enum that two crates, two
//! processes or two machines must agree on lives here, so a spelling mismatch is a compile error or a refused line
//! instead of a control that silently does nothing (B1: the window wrote `"allow"`, the runner read `"allowed"`).
//!
//! Serde only: no runtime, no I/O, no other Cordata crate (`scripts/check-layers.sh`).

pub mod app;
pub mod control;
pub mod msg;
pub mod post;
pub mod run;
pub mod tool;
pub mod view;

pub use app::{AppAction, AppCommand, AppResponse};
pub use control::{ControlCommand, ControlLine, Decision};
pub use msg::{Call, Msg, Part, TokenUsage, Usage};
pub use post::PostKind;
pub use run::{RunEvent, RunEventKind, RunState, TERMINAL, strip_harness_keys};
pub use tool::ToolKind;
pub use view::{Attention, HandshakeError, Hello, PeerKind, Place, decode_ndjson_line, encode_ndjson_line};

/// The protocol's version. Front ends compare it in [`Hello`]; a breaking change to any type here bumps it.
/// 2 (M8c): the `progress` event and [`PostKind`], so an older peer is refused at `Hello`.
/// 3 (R2): the `awaiting_secrets` run state.
pub const SCHEMA_VERSION: u32 = 3;
