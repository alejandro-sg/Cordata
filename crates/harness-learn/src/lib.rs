//! `harness-learn` (L2): every learned artifact goes through one gate (harness RFC M10, decision D5, H-13).
//!
//! Propose freely, adopt rarely, revert always:
//!
//! 1. A [`Learner`] (crate `harness-learner`) proposes a parent and a child [`Tree`] for one [`Surface`]. Only L4
//!    hosts may depend on this crate, so a learner cannot import the grader.
//! 2. [`spec`]: the [`spec::SurfaceSpec`] validator checks the repo against the host's, paths (parent and child),
//!    size caps, secrets and grader words. [`propose::propose`] gives the problems back verbatim, once; a second
//!    failure keeps the base.
//! 3. [`gate`]: the replay gate scores the base and the child on the host's fixed replay set. The base is always in
//!    the pool and wins ties; a grader that abstains keeps the base. Only an improvement yields a
//!    [`gate::ReplayPassed`], which owns the validated proposal, and [`log::AdoptionLog::adopt`] takes one, so
//!    adopting without replay does not compile.
//! 4. [`log`]: adoption checks the files hold the parent, changes them to the child, and logs SHA-256 fingerprints,
//!    evidence and who approved. Nothing adopts without the person unless automatic adoption is switched on, and
//!    then only low-blast-radius surfaces, at most 3 per repo per 7 days (Q9). [`log::AdoptionLog::revert`] restores
//!    the parent byte for byte.
//!
//! Learned state lives under `~/.cordata/learned` ([`default_dir`]), which every Seatbelt profile denies (H-13; on
//! the box it belongs to uid `cordata`, R0a).

mod fsat;
pub mod gate;
pub mod log;
pub mod propose;
pub mod spec;

use std::path::PathBuf;

pub use harness_learner::{BlastRadius, Learner, Proposal, Surface, Tree};

/// Where learned state lives: `<cordata home>/learned`. `None` without a home (then nothing is learned).
pub fn default_dir() -> Option<PathBuf> {
    harness_security::env::cordata_home().map(|home| home.join("learned"))
}

#[cfg(test)]
mod tests;
