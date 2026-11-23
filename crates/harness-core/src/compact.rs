//! Context-window estimation, tool-result aging, and compaction helpers for the chat engine,
//! delegating to [`harness_context`] (harness RFC M5).

use harness_context::{ContextMetrics, Profile};
use harness_protocol::Msg;

use crate::events::ContextBreakdown;
use crate::provider::ToolSpec;

pub(crate) fn age_history(history: &mut [Msg], profile: &Profile) {
    harness_context::age_history(history, profile);
}

pub(crate) fn estimate_context_breakdown(
    system: &str,
    history: &[Msg],
    specs: &[ToolSpec],
    pruned_count: usize,
    metrics: ContextMetrics,
) -> ContextBreakdown {
    let serialized: Vec<(String, String)> = specs.iter().map(|s| (s.name.to_string(), s.schema.to_string())).collect();
    let refs: Vec<(&str, &str)> = serialized.iter().map(|(n, s)| (n.as_str(), s.as_str())).collect();
    harness_context::estimate_context_breakdown(system, history, &refs, pruned_count, metrics)
}

pub(crate) fn compact_history_if_needed(history: &mut Vec<Msg>, window_tokens: usize) -> Option<(usize, usize, String)> {
    let outcome = harness_context::compact_history(history, window_tokens)?;
    Some((outcome.before_tokens, outcome.after_tokens, outcome.summary))
}

pub(crate) fn force_compact_history(history: &mut Vec<Msg>) -> Option<(usize, usize, String)> {
    let outcome = harness_context::force_compact_history(history)?;
    Some((outcome.before_tokens, outcome.after_tokens, outcome.summary))
}
