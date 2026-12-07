//! The orchestrator: the run state machine and everything it drives.
//!
//! * [`scope`]: which paths a step may change
//! * [`bandit`] + [`dispatch`]: the learned dispatch policy
//! * [`synthesizer`]: copy-on-write step sandboxes, harvest, and the SYNTHESIZE consistency check
//! * [`checkpoints`]: the checkpoint contract the executor drives
//! * [`workers`]: the Claude Code and `agy` subprocess workers
//! * [`executor`]: the EXECUTE phase: checkpoints, quota-aware worker choice, handoffs, waves
//!
//! The plan, handoff, tape and worker contract live in `harness_orchestra`; the audit and research phases in
//! `pipeline_coding`. Import them from there.

pub mod bandit;
pub mod checkpoints;
pub mod dispatch;
pub mod executor;
pub mod knowledge;
pub mod machine;
pub mod scope;
pub mod synthesizer;
pub mod testkit;
pub mod workers;
