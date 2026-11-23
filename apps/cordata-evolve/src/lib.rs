//! `cordata-evolve`: frozen L4 recursive self-improvement (RSI) and taste evaluation crate (harness RFC M6c).
//!
//! Moved out of `cordata-orchestrator` so the orchestrator kernel and coding pipeline do not carry
//! Cordata-specific self-evolution logic.

pub mod evolution;
pub mod taste;

pub use evolution::{
    EvolutionConfig, EvolutionReport, EvolutionTarget, FitnessScore, GateResult, ImmutableGuard, ModelProposal,
    TamperingViolation, evaluate_candidate, evaluate_fitness, mutator_profile, proposal_goal, propose_changes,
    propose_with_model, run_evolution_cycle,
};
pub use taste::{
    TasteCategory, TasteFinding, TasteMetrics, TasteResult, TasteSeverity, lint_source_ergonomics,
};
