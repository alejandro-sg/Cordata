//! `worker-cli`: L3 subprocess workers (`claude -p`, `agy`) behind one engine ([`cli::CliWorker`]) that spawns,
//! confines, streams, meters, and stops CLI agents (extracted from `cordata-orchestrator/src/workers/`, harness RFC M6d).

pub mod agy;
pub mod claude;
pub mod cli;
pub mod confine;
pub mod egress;
pub mod prompting;
pub mod scope;
pub mod tree;

pub use cli::{CliWorker, Dialect, LineParser, ParserState, Seatbelt, schema_problem, seatbelt_works};
pub use egress::{Direct, Egress, Refused, RulesEgress};

/// The vendor behind a model, for the harden role's "different family than the executor" rule.
pub fn model_family_of(family: &str, model: Option<&str>) -> String {
    match family {
        "claude_code" => "anthropic".into(),
        "antigravity" => agy::model_family(model).into(),
        _ => family.into(),
    }
}
