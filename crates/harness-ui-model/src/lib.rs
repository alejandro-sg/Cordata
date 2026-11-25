//! `harness-ui-model`: what every front end agrees to show, with no I/O (harness RFC M8a, L1). The reducers decide;
//! the hosts (terminal, window, phone relay) run the [`Effect`]s.
//!
//! * [`attention`]  one total order over every chat thread and run, each item carrying its [`Place`] and [`Link`].
//! * [`board`], [`stall`], [`replay`]  the run board (M8c): lanes, members, posts, waits, stalls, replay.
//!
//! `cordata-view` still holds the conversation reducer; it moves here, I/O stripped, in a later step (see M8a notes).

pub mod attention;
pub mod board;
pub mod merged;
pub mod replay;
pub mod stall;

pub use attention::{Effect, Item, Link, Notification, queue, rank_key};
pub use harness_protocol::{Attention, Place};
