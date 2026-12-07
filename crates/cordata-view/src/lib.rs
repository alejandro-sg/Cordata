//! Cordata's front-end state, for the terminal client (`apps/acp-tui`).
//!
//! Everything here is plain state and pure-ish functions over it: the conversation reducer ([`app::App::on_event`] turns
//! harness's events into messages, tool cards, pending approvals, gauges), the slash commands, the composer's input
//! model, menus, `@` mentions, `!` shell, custom commands, the settings schema and its editor and the run
//! board. Nothing draws: no ratatui, no terminal. Keys and pointer events arrive as [`key`]'s neutral types;
//! the full-screen overlays are the front end's, behind [`overlay::View`].
//!
//! Moved here from acp-tui unchanged in behaviour; acp-tui re-exports each module under its old
//! path, so its renderers and tests did not change.

pub mod app;
pub mod commands;
pub mod config_ui;
pub mod custom;
pub mod extras;
pub mod input;
pub mod key;
pub mod mentions;
pub mod menu;
pub mod models;
pub mod overlay;
pub mod runs;
pub mod settings;
pub mod shell;
pub mod telemetry;
pub mod view;
