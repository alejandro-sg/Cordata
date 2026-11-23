//! Context metrics and prompt-composition breakdown (harness RFC M5, B9, T3).
//!
//! Surfaces [`PrefixTracker`] stability counts and [`TokenUsage`] cache-hit totals in [`ContextMetrics`], carried as
//! an additive `#[non_exhaustive]` field on [`ContextBreakdown`].

use harness_protocol::{Msg, TokenUsage};
use serde::{Deserialize, Serialize};

use crate::cache_align::PrefixTracker;

/// Additive telemetry for prompt-cache stability, token usage, compactions, and offloads (B9, T3).
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ContextMetrics {
    /// Total prefix observations (model requests).
    pub prefix_requests: usize,
    /// Number of times the static prefix (system prompt + serialized tools) changed between requests.
    pub prefix_breaks: usize,
    /// Cumulative input tokens reported by the provider.
    pub input_tokens: u64,
    /// Cumulative output tokens reported by the provider.
    pub output_tokens: u64,
    /// Cumulative cached input tokens reported by the provider (`TokenUsage.cached`).
    pub cached_tokens: u64,
    /// Number of history compactions triggered in this session.
    pub compactions: usize,
    /// Number of tool outputs offloaded in this session.
    pub offloads: usize,
}

impl ContextMetrics {
    pub fn new() -> Self {
        Self::default()
    }

    /// Reads the latest `requests` and `breaks` from `tracker` (B9).
    pub fn record_prefix(&mut self, tracker: &PrefixTracker) {
        self.prefix_requests = tracker.requests;
        self.prefix_breaks = tracker.breaks;
    }

    /// Accumulates one provider [`TokenUsage`] sample.
    pub fn record_usage(&mut self, usage: TokenUsage) {
        self.input_tokens = self.input_tokens.saturating_add(usage.input);
        self.output_tokens = self.output_tokens.saturating_add(usage.output);
        self.cached_tokens = self.cached_tokens.saturating_add(usage.cached);
    }

    pub fn record_compaction(&mut self) {
        self.compactions = self.compactions.saturating_add(1);
    }

    pub fn record_offload(&mut self) {
        self.offloads = self.offloads.saturating_add(1);
    }

    /// `prefix_breaks / prefix_requests`, or `0.0` before any request.
    pub fn prefix_break_rate(&self) -> f64 {
        if self.prefix_requests == 0 { 0.0 } else { self.prefix_breaks as f64 / self.prefix_requests as f64 }
    }

    /// `cached_tokens / input_tokens`, or `0.0` when `input_tokens == 0`.
    pub fn cache_hit_rate(&self) -> f64 {
        if self.input_tokens == 0 { 0.0 } else { self.cached_tokens as f64 / self.input_tokens as f64 }
    }

    /// Total input + output tokens observed.
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }
}

/// Observer notified whenever [`ContextMetrics`] updates.
pub trait ContextObserver: Send + Sync {
    fn on_metrics(&self, metrics: &ContextMetrics);
}

/// Default no-op [`ContextObserver`].
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopContextObserver;

impl ContextObserver for NoopContextObserver {
    fn on_metrics(&self, _metrics: &ContextMetrics) {}
}

/// Itemized prompt-context token breakdown plus additive [`ContextMetrics`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ContextBreakdown {
    pub system_tokens: usize,
    pub skills_tokens: usize,
    pub tools_tokens: usize,
    pub pruned_tools_count: usize,
    pub user_tokens: usize,
    pub assistant_tokens: usize,
    pub tool_results_tokens: usize,
    pub total_estimated_tokens: usize,
    /// Additive context metrics (prefix stability, cache hits, compactions, offloads) (harness RFC M5, B9).
    #[serde(default)]
    pub metrics: ContextMetrics,
}

/// Estimates an itemized [`ContextBreakdown`] from the current system prompt, conversation history, serialized tool
/// `(name, schema)` pairs, pruned count, and [`ContextMetrics`].
pub fn estimate_context_breakdown(
    system: &str,
    history: &[Msg],
    tools: &[(&str, &str)],
    pruned_count: usize,
    metrics: ContextMetrics,
) -> ContextBreakdown {
    let est_tok = |text: &str| text.len().div_ceil(4);
    let system_tokens = est_tok(system);
    let skills_tokens = 0;
    let tools_tokens: usize = tools.iter().map(|(name, schema)| est_tok(name) + est_tok(schema)).sum();
    let mut user_tokens = 0;
    let mut assistant_tokens = 0;
    let mut tool_results_tokens = 0;

    for m in history {
        match m {
            Msg::User { text } => user_tokens += est_tok(text),
            Msg::Assistant { text, calls } => {
                assistant_tokens += est_tok(text);
                for c in calls {
                    assistant_tokens += est_tok(&c.name) + est_tok(&c.args.to_string());
                }
            }
            Msg::ToolResult { output, .. } => tool_results_tokens += est_tok(output),
        }
    }
    let total_estimated_tokens = system_tokens + tools_tokens + user_tokens + assistant_tokens + tool_results_tokens;
    ContextBreakdown {
        system_tokens,
        skills_tokens,
        tools_tokens,
        pruned_tools_count: pruned_count,
        user_tokens,
        assistant_tokens,
        tool_results_tokens,
        total_estimated_tokens,
        metrics,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_read_prefix_tracker_and_usage() {
        let mut tracker = PrefixTracker::default();
        tracker.observe("sys", "tools-1");
        tracker.observe("sys", "tools-1");
        tracker.observe("sys", "tools-2");

        let mut m = ContextMetrics::new();
        m.record_prefix(&tracker);
        m.record_usage(TokenUsage { input: 1_000, output: 100, cached: 800 });
        m.record_usage(TokenUsage { input: 1_000, output: 100, cached: 800 });
        m.record_compaction();
        m.record_offload();

        assert_eq!(m.prefix_requests, 3);
        assert_eq!(m.prefix_breaks, 1);
        assert!((m.prefix_break_rate() - 1.0 / 3.0).abs() < 1e-9);
        assert!((m.cache_hit_rate() - 0.8).abs() < 1e-9);
        assert_eq!(m.total_tokens(), 2_200);
        assert_eq!((m.compactions, m.offloads), (1, 1));
    }

    #[test]
    fn context_breakdown_deserializes_without_metrics_field() {
        let legacy = r#"{"system_tokens":10,"skills_tokens":0,"tools_tokens":5,"pruned_tools_count":2,"user_tokens":3,"assistant_tokens":4,"tool_results_tokens":1,"total_estimated_tokens":23}"#;
        let parsed: ContextBreakdown = serde_json::from_str(legacy).unwrap();
        assert_eq!(parsed.total_estimated_tokens, 23);
        assert_eq!(parsed.metrics, ContextMetrics::default());
    }
}
