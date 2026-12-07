//! Quota/budget seam so L2/L3 orchestrator crates never depend on the L4 `cordata-quota` app crate.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Unit {
    Usd,
    Tokens,
    Requests,
}

impl Unit {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Usd => "usd",
            Self::Tokens => "tokens",
            Self::Requests => "requests",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PoolState {
    pub pool_id: String,
    pub family: String,
    pub unit: Unit,
    pub used: f64,
    pub limit: Option<f64>,
    pub pct: f64,
    /// `ok` | `soft` | `hard` | `exhausted` | `unknown` (the meter could not be read; not offered)
    pub level: &'static str,
    pub window_seconds: i64,
    pub weekly_used: f64,
    pub weekly_limit: Option<f64>,
    pub limited_until: Option<f64>,
    /// How much of `unit` is left before the hard line.
    pub to_hard: Option<f64>,
    pub to_soft: Option<f64>,
    pub provider_pct: Option<f64>,
    /// When the pool next frees up (epoch seconds).
    pub resets_at: Option<f64>,
    /// `meter` | `provider`
    pub source: &'static str,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EnvelopeState {
    pub session_id: String,
    pub spent_usd: f64,
    pub spent_tokens: i64,
    pub max_usd: Option<f64>,
    pub max_tokens: Option<i64>,
    pub exhausted: bool,
    pub remaining_usd: Option<f64>,
    pub remaining_tokens: Option<i64>,
}

/// What one worker run reported for usage/quota metering.
#[derive(Debug, Clone, Default)]
pub struct UsageOutcome {
    pub model: Option<String>,
    pub tokens_in: i64,
    pub tokens_out: i64,
    pub cost_usd: f64,
    pub requests: Option<i64>,
    pub rate_limited: bool,
    /// `{"status": …, "resets_at": …, "windows": {name: {"utilization": f, "resets_at": f}}}`
    pub provider_quota: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Headroom {
    Fits,
    Short { pool_id: String, unit: Unit, left: f64, typical: f64, resets_at: Option<f64> },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Allowance {
    Unbounded,
    Usd(f64),
    Tokens(i64),
}

impl Allowance {
    pub fn to_json(&self) -> Value {
        match self {
            Self::Unbounded => serde_json::json!({}),
            Self::Usd(v) => serde_json::json!({"budget_usd": v}),
            Self::Tokens(v) => serde_json::json!({"budget_tokens": v}),
        }
    }
}

/// Quota/budget oracle consumed by the orchestrator; implemented by `cordata-quota` (L4) and test doubles.
pub trait QuotaLedger: Send + Sync {
    fn pool_id_for(&self, family: &str, model: Option<&str>) -> String;
    fn level(&self, family: &str, model: Option<&str>) -> &'static str;
    fn pool_pct(&self, family: &str, model: Option<&str>) -> f64;
    fn states(&self) -> Vec<PoolState>;
    fn step_allowance(&self, family: &str, model: Option<&str>) -> Allowance;
    fn headroom(&self, family: &str, model: Option<&str>) -> Headroom;
    fn hold_back(&self, session_id: &str, budget: Option<f64>) -> Option<f64>;
    fn envelope(&self, session_id: &str, max_usd: Option<f64>, max_tokens: Option<i64>) -> EnvelopeState;
    #[allow(clippy::too_many_arguments)]
    fn record_result(
        &self,
        session_id: &str,
        step_id: Option<&str>,
        family: &str,
        model: Option<&str>,
        outcome: &UsageOutcome,
        role: Option<&str>,
        worker: Option<&str>,
    ) -> String;
    fn run_usage(&self, run_id: &str) -> Vec<Value>;
    /// Simultaneous tasks the pool serving `family`/`model` allows (`orchestrator.pools[].concurrency`). `None`: the
    /// ledger does not know, and the executor only spreads work, it does not hold any back.
    fn concurrency(&self, _family: &str, _model: Option<&str>) -> Option<u32> {
        None
    }
}

/// Families reached through the person's own flat-rate login (Claude Code's `claude`, Antigravity's `agy`, Grok
/// Build's `grok`). The dollars they report are a list-price estimate, not money spent: a run's `--max-usd` does not
/// bound them unless the person set it explicitly ([`bounded_envelope`]). Their pools still bound them.
pub const SUBSCRIPTION_FAMILIES: [&str; 3] = ["claude_code", "antigravity", "grok_build"];

/// Whether `family` (or a pool id or worker key that starts with one, such as `antigravity_claude` or
/// `claude_code:opus`) is billed by subscription, so its `cost_usd` is notional.
pub fn is_subscription(family: &str) -> bool {
    SUBSCRIPTION_FAMILIES.iter().any(|f| family == *f || family.strip_prefix(f).is_some_and(|rest| rest.starts_with([':', '_', '@'])))
}

/// The run's envelope as the orchestrator enforces it. With `count_all` (the person passed `--max-usd`), every
/// dollar counts, list-price estimates included. Without it, `max_usd` bounds only pay-as-you-go spend: the
/// subscription families' notional dollars are left out of `spent_usd`, so a default budget never cuts off work the
/// person's plan already pays for. The token bound always counts everything.
pub fn bounded_envelope(quota: &dyn QuotaLedger, session_id: &str, max_usd: Option<f64>, max_tokens: Option<i64>, count_all: bool) -> EnvelopeState {
    if count_all || max_usd.is_none() {
        return quota.envelope(session_id, max_usd, max_tokens);
    }
    let mut env = quota.envelope(session_id, None, max_tokens);
    let paid: f64 = quota
        .run_usage(session_id)
        .iter()
        .filter(|row| !row.get("worker").and_then(Value::as_str).is_some_and(is_subscription))
        .map(|row| row.get("cost_usd").and_then(Value::as_f64).unwrap_or(0.0))
        .sum::<f64>()
        + 0.0;
    let max = max_usd.unwrap_or(f64::INFINITY);
    env.spent_usd = (paid * 1e6).round() / 1e6;
    env.max_usd = max_usd;
    env.remaining_usd = Some((((max - paid).max(0.0)) * 1e6).round() / 1e6);
    env.exhausted = env.exhausted || paid >= max;
    env
}

/// Unbounded no-op quota oracle for tests or embedded runs without quota pools.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopQuota;

impl QuotaLedger for NoopQuota {
    fn pool_id_for(&self, family: &str, _model: Option<&str>) -> String {
        family.to_owned()
    }
    fn level(&self, _family: &str, _model: Option<&str>) -> &'static str {
        "ok"
    }
    fn pool_pct(&self, _family: &str, _model: Option<&str>) -> f64 {
        0.0
    }
    fn states(&self) -> Vec<PoolState> {
        Vec::new()
    }
    fn step_allowance(&self, _family: &str, _model: Option<&str>) -> Allowance {
        Allowance::Unbounded
    }
    fn headroom(&self, _family: &str, _model: Option<&str>) -> Headroom {
        Headroom::Fits
    }
    fn hold_back(&self, _session_id: &str, budget: Option<f64>) -> Option<f64> {
        budget
    }
    fn envelope(&self, session_id: &str, max_usd: Option<f64>, max_tokens: Option<i64>) -> EnvelopeState {
        EnvelopeState {
            session_id: session_id.to_owned(),
            spent_usd: 0.0,
            spent_tokens: 0,
            max_usd,
            max_tokens,
            exhausted: false,
            remaining_usd: max_usd,
            remaining_tokens: max_tokens,
        }
    }
    fn record_result(
        &self,
        _session_id: &str,
        _step_id: Option<&str>,
        family: &str,
        _model: Option<&str>,
        _outcome: &UsageOutcome,
        _role: Option<&str>,
        _worker: Option<&str>,
    ) -> String {
        family.to_owned()
    }
    fn run_usage(&self, _run_id: &str) -> Vec<Value> {
        Vec::new()
    }
}
