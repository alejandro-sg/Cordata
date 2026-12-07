//! `pipeline-coding`: L3 coding-specific orchestrator pipeline phases (harness RFC M6c).
//!
//! * [`research`]  Evidence-grounded pre-plan repository exploration (`Research`, `FileResearch`, `verify_brief`).
//! * [`audit`]     Command screening, Tier 1 deterministic checks, Tier 2 model audit, and conformance verification.
//! * [`baseline`]  The plan's command checks run once before any step, so failures already there are not blamed on the work.
//! * [`checks`]    Full builds and test runs skipped when they already passed on the same tree (content digest).
//! * [`review`]    The fresh-context review loop after harden (`RunConfig::review`, harness RFC M9b).
//! * [`phases`]    Coding pipeline phases (`research`, `plan`, `execute`, `synthesize`, `harden`, `audit`, `conformance`)
//!   driving `harness_orchestra::Kernel`.

mod artifacts;
pub mod audit;
pub mod baseline;
pub mod checks;
mod harden;
mod lead;
pub mod phases;
pub mod research;
pub mod review;

pub use audit::{AuditEnv, AuditReport, CheckResult, CommandGuard, Gap, PatternGuard, Screen, ScreenedGuard};
pub use phases::{
    BusFactory, CodingMachine, CodingPipeline, CodingWorld, LessonHook, PLAN_BRIEF, Synthesis, across_families,
    draft_schema, render_artifacts, resume, walkthrough,
};
pub use research::{FileResearch, RESEARCH_BRIEF, Research, Verified, render_brief, research_prompt, research_schema, verify_brief};
