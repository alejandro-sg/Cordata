//! `cordata-quota`: Cordata's subscription quota pools, rolling windows, provider quota signals, and per-run spend
//! envelopes, backed by [`store_sqlite::SqliteStore`] (`state.db`) and implementing [`harness_orchestra::QuotaLedger`]
//! (harness RFC M6a).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

pub use harness_orchestra::{
    Allowance, EnvelopeState, Headroom, PoolState, QuotaLedger, Unit, UsageOutcome as Outcome,
};
use regex::Regex;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use store_sqlite::SqliteStore;

pub mod forecast;
pub mod signals;

pub const FIVE_HOURS: i64 = 5 * 3600;
pub const WEEK: f64 = 7.0 * 24.0 * 3600.0;
/// A 30-day meter for Ollama's monthly dollar allowance. The balance route's `included.period` is the vendor clock;
/// this window is what the ledger uses until a parser stores that period.
pub const THIRTY_DAYS: i64 = 30 * 24 * 3600;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("quota store: {0}")]
    Store(#[from] harness_store::StoreError),
    #[error("quota database: {0}")]
    Db(#[from] rusqlite::Error),
    #[error("quota file: {0}")]
    Io(#[from] std::io::Error),
    #[error("pool {0:?}: unit must be usd, tokens or requests")]
    Unit(String),
    #[error("pool {pool:?}: bad model regex: {source}")]
    Regex { pool: String, source: regex::Error },
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pool {
    pub pool_id: String,
    pub family: String,
    #[serde(default = "any")]
    pub model_regex: String,
    #[serde(default = "tokens")]
    pub unit: Unit,
    /// `None` is uncapped.
    #[serde(default)]
    pub window_limit: Option<f64>,
    #[serde(default = "five_hours")]
    pub window_seconds: i64,
    #[serde(default = "soft")]
    pub soft_threshold_pct: f64,
    #[serde(default = "hard")]
    pub hard_threshold_pct: f64,
    #[serde(default)]
    pub weekly_limit: Option<f64>,
    /// Simultaneous requests the vendor allows. `None` means the ledger does not know.
    #[serde(default)]
    pub concurrency: Option<u32>,
}

fn any() -> String {
    ".*".into()
}
fn tokens() -> Unit {
    Unit::Tokens
}
fn five_hours() -> i64 {
    FIVE_HOURS
}
fn soft() -> f64 {
    0.80
}
fn hard() -> f64 {
    0.95
}

impl Pool {
    pub fn new(pool_id: &str, family: &str) -> Self {
        Self {
            pool_id: pool_id.into(),
            family: family.into(),
            model_regex: any(),
            unit: Unit::Tokens,
            window_limit: None,
            window_seconds: FIVE_HOURS,
            soft_threshold_pct: 0.80,
            hard_threshold_pct: 0.95,
            weekly_limit: None,
            concurrency: None,
        }
    }

    pub fn model(mut self, regex: &str) -> Self {
        self.model_regex = regex.into();
        self
    }
    pub fn unit(mut self, unit: Unit) -> Self {
        self.unit = unit;
        self
    }
    pub fn limit(mut self, limit: f64) -> Self {
        self.window_limit = Some(limit);
        self
    }
    pub fn window(mut self, seconds: i64) -> Self {
        self.window_seconds = seconds;
        self
    }
    pub fn weekly(mut self, limit: f64) -> Self {
        self.weekly_limit = Some(limit);
        self
    }
    pub fn concurrency(mut self, n: u32) -> Self {
        self.concurrency = Some(n);
        self
    }

    /// Family equal and the model regex matching the *whole* model name (Python's `re.fullmatch`).
    /// Each pattern is compiled once per process: the router asks every pool on every dispatch.
    pub fn matches(&self, family: &str, model: Option<&str>) -> bool {
        type Compiled = std::sync::Mutex<std::collections::HashMap<String, Option<Regex>>>;
        static COMPILED: std::sync::LazyLock<Compiled> = std::sync::LazyLock::new(Default::default);
        if self.family != family {
            return false;
        }
        let cached = COMPILED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&self.model_regex).cloned();
        let re = cached.unwrap_or_else(|| {
            let re = Regex::new(&format!("^(?:{})$", self.model_regex)).ok();
            let mut compiled = COMPILED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if compiled.len() >= 256 {
                compiled.clear();
            }
            compiled.insert(self.model_regex.clone(), re.clone());
            re
        });
        re.is_some_and(|re| re.is_match(model.unwrap_or("")))
    }
}

/// Meters the vendors actually publish. A pool with no `window_limit` has no remaining-quota percentage: `pool_pct`
/// stays 0 until a parser stores a utilization the signal carried. That 0 is "no reading", and the dispatcher formula
/// is unchanged until a reading exists.
pub fn default_pools() -> Vec<Pool> {
    vec![
        Pool::new("claude_code", "claude_code")
            .unit(Unit::Usd)
            .limit(20.0)
            .weekly(150.0),
        // Claude and Gemini are separate Antigravity groups. No token cap is published, and there is no GPT group.
        Pool::new("antigravity_claude", "antigravity").model("claude-.*"),
        Pool::new("antigravity", "antigravity").model("gemini-.*"),
        Pool::new("ollama_local", "ollama")
            .model(r".*:local|local/.*")
            .unit(Unit::Requests),
        // Current Pro: $60 of monthly credit, concurrency 3, no five-hour or weekly window.
        Pool::new("ollama_cloud", "ollama")
            .unit(Unit::Usd)
            .limit(60.0)
            .window(THIRTY_DAYS)
            .concurrency(3),
        // Weekly pool, size unpublished. Scarcity stays unknown.
        Pool::new("grok_build", "grok_build")
            .unit(Unit::Usd)
            .window(7 * 24 * 3600),
    ]
}

/// `orchestrator.pools` from settings (a JSON list, or a string holding one). A malformed entry is skipped — never
/// a reason to run with *no* caps.
pub fn pools_from_settings(raw: Option<&Value>) -> Vec<Pool> {
    let parsed;
    let list = match raw {
        Some(Value::String(text)) => match serde_json::from_str::<Value>(text) {
            Ok(value) => {
                parsed = value;
                &parsed
            }
            Err(_) => return default_pools(),
        },
        Some(value) => value,
        None => return default_pools(),
    };
    let pools: Vec<Pool> = list
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| serde_json::from_value::<Pool>(item.clone()).ok())
                .filter(|p| Regex::new(&p.model_regex).is_ok())
                .collect()
        })
        .unwrap_or_default();
    if pools.is_empty() {
        default_pools()
    } else {
        pools
    }
}

pub fn bad_pool_regexes(raw: Option<&Value>) -> Vec<String> {
    let parsed = match raw {
        Some(Value::String(text)) => serde_json::from_str::<Value>(text).unwrap_or(Value::Null),
        Some(v) => v.clone(),
        None => Value::Null,
    };
    parsed
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| serde_json::from_value::<Pool>(item.clone()).ok())
        .filter(|p| Regex::new(&p.model_regex).is_err())
        .map(|p| format!("{} (model_regex `{}`)", p.pool_id, p.model_regex))
        .collect()
}

#[derive(Debug, Clone, PartialEq)]
pub struct UsageRow {
    pub session_id: String,
    pub pool_id: String,
    pub model: String,
    pub tokens_in: i64,
    pub tokens_out: i64,
    pub cost_usd: f64,
    pub requests: i64,
    pub step_id: Option<String>,
    pub is_error_limit: bool,
    pub reset_ts: Option<f64>,
    pub ts: f64,
    pub role: Option<String>,
    pub worker: Option<String>,
}

impl UsageRow {
    pub fn new(session_id: &str, pool_id: &str, model: &str, ts: f64) -> Self {
        Self {
            session_id: session_id.into(),
            pool_id: pool_id.into(),
            model: model.into(),
            tokens_in: 0,
            tokens_out: 0,
            cost_usd: 0.0,
            requests: 1,
            step_id: None,
            is_error_limit: false,
            reset_ts: None,
            ts,
            role: None,
            worker: None,
        }
    }
}

const QUOTA_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS quota_pools (
    pool_id            TEXT PRIMARY KEY,
    family             TEXT NOT NULL,
    model_regex        TEXT NOT NULL,
    unit               TEXT NOT NULL,
    soft_threshold_pct REAL NOT NULL DEFAULT 0.80,
    hard_threshold_pct REAL NOT NULL DEFAULT 0.95,
    window_seconds     INTEGER NOT NULL DEFAULT 18000,
    window_limit       REAL,
    weekly_limit       REAL
);
CREATE TABLE IF NOT EXISTS quota_usage (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    ts             REAL NOT NULL,
    session_id     TEXT NOT NULL,
    step_id        TEXT,
    pool_id        TEXT NOT NULL,
    model          TEXT NOT NULL,
    tokens_in      INTEGER NOT NULL DEFAULT 0,
    tokens_out     INTEGER NOT NULL DEFAULT 0,
    cost_usd       REAL NOT NULL DEFAULT 0.0,
    is_error_limit INTEGER NOT NULL DEFAULT 0,
    requests       INTEGER NOT NULL DEFAULT 1,
    reset_ts       REAL,
    role           TEXT,
    worker         TEXT
);
CREATE INDEX IF NOT EXISTS quota_usage_pool_ts ON quota_usage(pool_id, ts);
CREATE INDEX IF NOT EXISTS quota_usage_session ON quota_usage(session_id);
CREATE TABLE IF NOT EXISTS quota_signals (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    ts          REAL NOT NULL,
    pool_id     TEXT NOT NULL,
    window      TEXT NOT NULL,
    utilization REAL NOT NULL,
    resets_at   REAL,
    status      TEXT
);
CREATE INDEX IF NOT EXISTS quota_signals_pool_ts ON quota_signals(pool_id, ts);
";

/// Signal readings older than this are dropped when a new one is recorded for the pool.
const SIGNAL_KEEP_SECONDS: f64 = 8.0 * 86_400.0;

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

fn round(value: f64, places: i32) -> f64 {
    let scale = 10f64.powi(places);
    (value * scale).round() / scale
}

pub struct Ledger {
    store: SqliteStore,
    pub pools: Vec<Pool>,
    clock: Arc<dyn Fn() -> f64 + Send + Sync>,
    unrecorded: Mutex<Vec<UsageRow>>,
}

impl Drop for Ledger {
    fn drop(&mut self) {
        let rows = std::mem::take(&mut *self.unrecorded.lock().unwrap_or_else(|e| e.into_inner()));
        for row in rows {
            let _ = self.record(&row);
        }
    }
}

impl Ledger {
    pub fn open_default(pools: Vec<Pool>) -> Result<Self> {
        let store = SqliteStore::open_default()?;
        Self::from_store(store, pools)
    }

    pub fn open(path: &Path, pools: Vec<Pool>) -> Result<Self> {
        let store = SqliteStore::open(path)?;
        Self::from_store(store, pools)
    }

    pub fn from_store(store: SqliteStore, mut pools: Vec<Pool>) -> Result<Self> {
        store.with_conn(|conn| -> std::result::Result<(), rusqlite::Error> {
            conn.execute_batch(QUOTA_SCHEMA)?;
            add_columns(conn)?;
            Ok(())
        })?;
        let missing: Vec<Pool> = default_pools()
            .into_iter()
            .filter(|d| !pools.iter().any(|p| p.pool_id == d.pool_id))
            .collect();
        pools.extend(missing);
        let ledger = Self {
            store,
            pools,
            clock: Arc::new(now),
            unrecorded: Mutex::default(),
        };
        ledger.sync_pools()?;
        Ok(ledger)
    }

    pub fn with_clock(mut self, clock: impl Fn() -> f64 + Send + Sync + 'static) -> Self {
        let clock: Arc<dyn Fn() -> f64 + Send + Sync> = Arc::new(clock);
        let store_clock = clock.clone();
        self.store = self.store.clone().with_clock(move || store_clock());
        self.clock = clock;
        self
    }

    pub fn store(&self) -> &SqliteStore {
        &self.store
    }

    /// Writes only the pools whose stored row is missing or differs: opening the ledger (every status-line update)
    /// must not write when nothing changed.
    fn sync_pools(&self) -> Result<()> {
        self.store.with_conn(|conn| {
            type Row = (String, String, String, f64, f64, i64, Option<f64>, Option<f64>);
            let mut stored: BTreeMap<String, Row> = BTreeMap::new();
            let mut stmt = conn.prepare("SELECT pool_id, family, model_regex, unit, soft_threshold_pct, hard_threshold_pct, window_seconds, window_limit, weekly_limit FROM quota_pools")?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, (r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?))))?;
            for row in rows.flatten() {
                stored.insert(row.0, row.1);
            }
            for p in &self.pools {
                let want: Row = (p.family.clone(), p.model_regex.clone(), p.unit.as_str().to_owned(), p.soft_threshold_pct, p.hard_threshold_pct, p.window_seconds, p.window_limit, p.weekly_limit);
                if stored.get(&p.pool_id) == Some(&want) {
                    continue;
                }
                conn.execute(
                    "INSERT OR REPLACE INTO quota_pools (pool_id, family, model_regex, unit, soft_threshold_pct, hard_threshold_pct, window_seconds, window_limit, weekly_limit) VALUES (?,?,?,?,?,?,?,?,?)",
                    params![p.pool_id, p.family, p.model_regex, p.unit.as_str(), p.soft_threshold_pct, p.hard_threshold_pct, p.window_seconds, p.window_limit, p.weekly_limit],
                )?;
            }
            Ok(())
        })
    }

    pub fn pool_for(&self, family: &str, model: Option<&str>) -> Pool {
        self.pools
            .iter()
            .find(|p| p.matches(family, model))
            .cloned()
            .unwrap_or_else(|| Pool::new(family, family))
    }

    pub fn record(&self, row: &UsageRow) -> Result<()> {
        self.store.with_conn(|conn| {
            conn.execute(
                "INSERT INTO quota_usage (ts, session_id, step_id, pool_id, model, tokens_in, tokens_out, cost_usd, is_error_limit, requests, reset_ts, role, worker) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)",
                params![
                    row.ts,
                    row.session_id,
                    row.step_id,
                    row.pool_id,
                    row.model,
                    row.tokens_in,
                    row.tokens_out,
                    row.cost_usd,
                    row.is_error_limit as i64,
                    row.requests,
                    row.reset_ts,
                    row.role,
                    row.worker,
                ],
            )?;
            Ok(())
        })
    }

    pub fn record_signal(&self, pool_id: &str, quota: &Value) -> Result<()> {
        let Some(windows) = quota.get("windows").and_then(Value::as_object) else {
            return Ok(());
        };
        let status = quota.get("status").and_then(Value::as_str).unwrap_or("");
        let ts = (self.clock)();
        self.store.with_conn(|conn| {
            // Bounded by the `(pool_id, ts)` index; deletes nothing on most calls.
            conn.execute("DELETE FROM quota_signals WHERE pool_id = ? AND ts < ?", params![pool_id, ts - SIGNAL_KEEP_SECONDS])?;
            for (name, window) in windows {
                let Some(utilization) = window.get("utilization").and_then(Value::as_f64) else {
                    continue;
                };
                conn.execute(
                    "INSERT INTO quota_signals (ts, pool_id, window, utilization, resets_at, status) VALUES (?,?,?,?,?,?)",
                    params![ts, pool_id, name, utilization, window.get("resets_at").and_then(Value::as_f64), status],
                )?;
            }
            Ok(())
        })
    }

    pub fn provider_reading(&self, pool: &Pool) -> Option<f64> {
        let now = (self.clock)();
        self.store.with_conn(|conn| {
            let mut stmt = conn
                .prepare("SELECT window, utilization, resets_at, ts FROM quota_signals WHERE pool_id = ? AND ts > ? ORDER BY ts DESC, id DESC")
                .ok()?;
            let rows = stmt
                .query_map(params![pool.pool_id, now - WEEK], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?, r.get::<_, Option<f64>>(2)?, r.get::<_, f64>(3)?))
                })
                .ok()?;
            let mut latest: BTreeMap<String, f64> = BTreeMap::new();
            let mut seen = std::collections::HashSet::new();
            for (window, utilization, resets_at, ts) in rows.flatten() {
                if !seen.insert(window.clone()) {
                    continue;
                }
                let fresh = match resets_at {
                    Some(reset) => reset > now,
                    None => ts > now - pool.window_seconds as f64,
                };
                if fresh {
                    latest.insert(window, utilization);
                }
            }
            latest.values().copied().reduce(f64::max)
        })
    }

    /// The newest reading of each provider window still in force: `{window, utilization, resets_at, ts}`, sorted by
    /// window name. What the floor draws one bar per window from.
    pub fn provider_windows(&self, pool: &Pool) -> Vec<Value> {
        let now = (self.clock)();
        self.store
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare("SELECT window, utilization, resets_at, ts FROM quota_signals WHERE pool_id = ? AND ts > ? ORDER BY ts DESC, id DESC")
                    .ok()?;
                let rows = stmt
                    .query_map(params![pool.pool_id, now - WEEK], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?, r.get::<_, Option<f64>>(2)?, r.get::<_, f64>(3)?))
                    })
                    .ok()?;
                let mut latest: BTreeMap<String, Value> = BTreeMap::new();
                for (window, utilization, resets_at, ts) in rows.flatten() {
                    if latest.contains_key(&window) {
                        continue;
                    }
                    let fresh = match resets_at {
                        Some(reset) => reset > now,
                        None => ts > now - pool.window_seconds.max(FIVE_HOURS) as f64,
                    };
                    let value = if fresh {
                        json!({"window": window, "utilization": utilization, "resets_at": resets_at, "ts": ts})
                    } else {
                        Value::Null
                    };
                    latest.insert(window, value);
                }
                Some(latest.into_values().filter(|v| !v.is_null()).collect())
            })
            .unwrap_or_default()
    }

    /// Every reading of one provider window since `since`, oldest first: `(ts, utilization, resets_at)`. What the
    /// relay's forecast fits a line through.
    pub fn signal_history(&self, pool_id: &str, window: &str, since: f64) -> Vec<(f64, f64, Option<f64>)> {
        self.store
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare("SELECT ts, utilization, resets_at FROM quota_signals WHERE pool_id = ? AND window = ? AND ts > ? ORDER BY ts, id")
                    .ok()?;
                let rows = stmt
                    .query_map(params![pool_id, window, since], |r| Ok((r.get::<_, f64>(0)?, r.get::<_, f64>(1)?, r.get::<_, Option<f64>>(2)?)))
                    .ok()?;
                Some(rows.flatten().collect())
            })
            .unwrap_or_default()
    }

    /// The ledger's clock (tests inject one).
    pub fn now(&self) -> f64 {
        (self.clock)()
    }

    fn provider_reset(&self, pool: &Pool, now: f64) -> Option<f64> {
        self.store.with_conn(|conn| {
            conn.query_row(
                "SELECT MIN(resets_at) FROM quota_signals WHERE pool_id = ? AND resets_at > ?",
                params![pool.pool_id, now],
                |r| r.get::<_, Option<f64>>(0),
            )
            .ok()
            .flatten()
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_result(
        &self,
        session_id: &str,
        step_id: Option<&str>,
        family: &str,
        model: Option<&str>,
        outcome: &Outcome,
        role: Option<&str>,
        worker: Option<&str>,
    ) -> UsageRow {
        let used_model = model.or(outcome.model.as_deref());
        let pool = self.pool_for(family, used_model);
        if outcome.provider_quota.is_object() {
            let _ = self.record_signal(&pool.pool_id, &outcome.provider_quota);
        }
        let row = UsageRow {
            session_id: session_id.into(),
            pool_id: pool.pool_id,
            model: used_model.unwrap_or("").into(),
            tokens_in: outcome.tokens_in,
            tokens_out: outcome.tokens_out,
            cost_usd: outcome.cost_usd,
            requests: outcome.requests.unwrap_or(1),
            step_id: step_id.map(Into::into),
            is_error_limit: outcome.rate_limited,
            reset_ts: if outcome.rate_limited {
                outcome
                    .provider_quota
                    .get("resets_at")
                    .and_then(Value::as_f64)
            } else {
                None
            },
            ts: (self.clock)(),
            role: role.map(Into::into),
            worker: worker.map(Into::into),
        };
        if self.record(&row).is_err() && self.record(&row).is_err() {
            self.unrecorded
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(row.clone());
        }
        row
    }

    pub fn state_of(&self, pool_id: &str) -> PoolState {
        let pool = self
            .pools
            .iter()
            .find(|p| p.pool_id == pool_id)
            .cloned()
            .unwrap_or_else(|| Pool::new(pool_id, pool_id));
        self.state(&pool)
    }

    pub fn steps_left(&self, pool_id: &str) -> Option<i64> {
        let pool = self.pools.iter().find(|p| p.pool_id == pool_id)?;
        let left = self.state(pool).to_hard?;
        let typical = self.typical_step(pool)?;
        Some((left / typical).floor() as i64)
    }

    pub fn state(&self, pool: &Pool) -> PoolState {
        let now = (self.clock)();
        let horizon = (pool.window_seconds as f64).max(if pool.weekly_limit.is_some() {
            WEEK
        } else {
            0.0
        });
        let rows = self.usage_rows(&pool.pool_id, now - horizon);
        // The meter could not be read (a locked or broken database): say so, not "exhausted" (R13). The pool is not
        // offered while unknown, and a pause says why.
        let Ok(rows) = rows else {
            return PoolState {
                pool_id: pool.pool_id.clone(),
                family: pool.family.clone(),
                unit: pool.unit,
                used: 0.0,
                limit: None,
                pct: 0.0,
                level: "unknown",
                window_seconds: pool.window_seconds,
                weekly_used: 0.0,
                weekly_limit: None,
                limited_until: None,
                to_hard: None,
                to_soft: None,
                provider_pct: None,
                resets_at: None,
                source: "meter",
            };
        };
        let window_start = now - pool.window_seconds as f64;
        let amount = |r: &Row| match pool.unit {
            Unit::Usd => r.cost_usd,
            Unit::Tokens => (r.tokens_in + r.tokens_out) as f64,
            Unit::Requests => r.requests as f64,
        };
        let used: f64 = rows
            .iter()
            .filter(|r| r.ts > window_start)
            .map(&amount)
            .sum::<f64>()
            + 0.0;
        let weekly: f64 = if pool.weekly_limit.is_some() {
            rows.iter().map(&amount).sum::<f64>() + 0.0
        } else {
            0.0
        };
        let mut limited_until: Option<f64> = None;
        for r in rows.iter().filter(|r| r.is_error_limit) {
            // Only a reset the signal reported. Inventing `ts + window` marks the pool exhausted on a guess.
            let Some(until) = r.reset_ts.filter(|t| *t != 0.0) else {
                continue;
            };
            if until > now {
                limited_until = Some(limited_until.unwrap_or(0.0).max(until));
            }
        }
        let limit = pool.window_limit;
        let mut metered = limit.filter(|l| *l != 0.0).map_or(0.0, |l| used / l);
        if let Some(weekly_limit) = pool.weekly_limit {
            metered = metered.max(weekly / weekly_limit);
        }
        let provider = self.provider_reading(pool);
        let mut pct = provider.map_or(metered, |p| metered.max(p));
        let source = if provider.is_some_and(|p| p >= metered) {
            "provider"
        } else {
            "meter"
        };
        let level = if limited_until.is_some() {
            pct = pct.max(1.0);
            "exhausted"
        } else if pct >= 1.0 {
            "exhausted"
        } else if pct >= pool.hard_threshold_pct {
            "hard"
        } else if pct >= pool.soft_threshold_pct {
            "soft"
        } else {
            "ok"
        };
        let (mut to_hard, mut to_soft) = (None, None);
        if let Some(l) = limit {
            to_hard = Some((l * pool.hard_threshold_pct - used).max(0.0));
            to_soft = Some((l * pool.soft_threshold_pct - used).max(0.0));
        }
        if let Some(weekly_limit) = pool.weekly_limit {
            let left = (weekly_limit * pool.hard_threshold_pct - weekly).max(0.0);
            to_hard = Some(to_hard.map_or(left, |h: f64| h.min(left)));
        }
        if let (Some(p), Some(l)) = (provider, limit)
            && p > metered
        {
            to_hard = Some(
                to_hard
                    .unwrap_or(f64::INFINITY)
                    .min(((pool.hard_threshold_pct - p) * l).max(0.0)),
            );
            to_soft = Some(((pool.soft_threshold_pct - p) * l).max(0.0));
        }
        if level == "exhausted" {
            to_hard = Some(0.0);
        }
        let oldest_in_window = rows
            .iter()
            .filter(|r| r.ts > window_start && amount(r) > 0.0)
            .map(|r| r.ts)
            .reduce(f64::min);
        let resets_at = limited_until
            .or_else(|| self.provider_reset(pool, now))
            .or(oldest_in_window.map(|ts| ts + pool.window_seconds as f64));
        PoolState {
            pool_id: pool.pool_id.clone(),
            family: pool.family.clone(),
            unit: pool.unit,
            used: round(used, 6),
            limit,
            pct: round(pct, 4),
            level,
            window_seconds: pool.window_seconds,
            weekly_used: round(weekly, 6),
            weekly_limit: pool.weekly_limit,
            limited_until,
            to_hard,
            to_soft,
            provider_pct: provider,
            resets_at,
            source,
        }
    }

    pub fn states(&self) -> Vec<PoolState> {
        self.pools.iter().map(|p| self.state(p)).collect()
    }

    pub fn level(&self, family: &str, model: Option<&str>) -> &'static str {
        self.state(&self.pool_for(family, model)).level
    }

    pub fn step_allowance(&self, family: &str, model: Option<&str>) -> Allowance {
        let pool = self.pool_for(family, model);
        let state = self.state(&pool);
        match (state.to_hard, pool.unit) {
            (None, _) | (_, Unit::Requests) => Allowance::Unbounded,
            (Some(h), Unit::Usd) => Allowance::Usd(round(h, 6)),
            (Some(h), Unit::Tokens) => Allowance::Tokens(h as i64),
        }
    }

    pub fn typical_step(&self, pool: &Pool) -> Option<f64> {
        let amount = match pool.unit {
            Unit::Usd => "SUM(cost_usd)",
            Unit::Tokens => "CAST(SUM(tokens_in + tokens_out) AS REAL)",
            Unit::Requests => return None,
        };
        let sql = format!(
            "SELECT {amount} FROM quota_usage WHERE pool_id = ? AND step_id IS NOT NULL AND is_error_limit = 0 \
             AND (role IS NULL OR role IN ('execute', 'harden')) GROUP BY session_id, step_id ORDER BY MAX(ts) DESC LIMIT 20"
        );
        self.store.with_conn(|conn| {
            let mut stmt = conn.prepare(&sql).ok()?;
            let mut spends: Vec<f64> = stmt
                .query_map(params![pool.pool_id], |r| r.get::<_, f64>(0))
                .ok()?
                .filter_map(|r| r.ok())
                .filter(|v| *v > 0.0)
                .collect();
            if spends.len() < 3 {
                return None;
            }
            spends.sort_by(f64::total_cmp);
            Some(spends[(spends.len() * 3).div_ceil(4) - 1])
        })
    }

    pub fn headroom(&self, family: &str, model: Option<&str>) -> Headroom {
        let pool = self.pool_for(family, model);
        let state = self.state(&pool);
        match (state.to_hard, self.typical_step(&pool)) {
            (Some(left), Some(typical)) if left < typical => Headroom::Short {
                pool_id: pool.pool_id,
                unit: pool.unit,
                left,
                typical,
                resets_at: state.resets_at,
            },
            _ => Headroom::Fits,
        }
    }

    pub fn hold_back(&self, session_id: &str, budget: Option<f64>) -> Option<f64> {
        let per_request = "MAX(cost_usd / MAX(requests, 1))";
        let largest = self.store.with_conn(|conn| {
            let costliest = |sql: &str, args: &[&dyn rusqlite::ToSql]| {
                conn.query_row(sql, args, |r| r.get::<_, Option<f64>>(0))
            };
            let in_run = costliest(
                &format!("SELECT {per_request} FROM quota_usage WHERE session_id = ?"),
                &[&session_id],
            );
            match in_run {
                Ok(Some(v)) => Ok(v),
                Ok(None) => costliest(&format!("SELECT {per_request} FROM quota_usage"), &[])
                    .map(|v| v.unwrap_or(0.0)),
                Err(e) => Err(e),
            }
        });
        let unrecorded = self
            .unrecorded
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|r| r.cost_usd / r.requests.max(1) as f64)
            .fold(0.0, f64::max);
        budget.map(|b| {
            b - largest
                .map_or(b / 2.0, |l| (2.0 * l.max(unrecorded)).max(b / 10.0))
                .min(b / 2.0)
        })
    }

    pub fn envelope(
        &self,
        session_id: &str,
        max_usd: Option<f64>,
        max_tokens: Option<i64>,
    ) -> EnvelopeState {
        let sums = self.store.with_conn(|conn| {
            conn.query_row(
                "SELECT COALESCE(SUM(cost_usd),0), COALESCE(SUM(tokens_in+tokens_out),0) FROM quota_usage WHERE session_id = ?",
                params![session_id],
                |r| Ok((r.get::<_, f64>(0)?, r.get::<_, i64>(1)?)),
            )
        });
        let lost = self
            .unrecorded
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|u| u.session_id == session_id)
            .fold((0.0, 0), |(u, t), r| {
                (u + r.cost_usd, t + r.tokens_in + r.tokens_out)
            });
        let sums = sums.map(|(u, t)| (u + lost.0, t + lost.1));
        let Ok((usd, tok)) = sums else {
            return EnvelopeState {
                session_id: session_id.into(),
                spent_usd: 0.0,
                spent_tokens: 0,
                max_usd,
                max_tokens,
                exhausted: true,
                remaining_usd: None,
                remaining_tokens: None,
            };
        };
        let exhausted = max_usd.is_some_and(|m| usd >= m) || max_tokens.is_some_and(|m| tok >= m);
        EnvelopeState {
            session_id: session_id.into(),
            spent_usd: round(usd, 6),
            spent_tokens: tok,
            max_usd,
            max_tokens,
            exhausted,
            remaining_usd: max_usd.map(|m| round((m - usd).max(0.0), 6)),
            remaining_tokens: max_tokens.map(|m| (m - tok).max(0)),
        }
    }

    pub fn run_usage(&self, run_id: &str) -> Vec<Value> {
        let rows: Vec<_> = self.store.with_conn(|conn| {
            let Ok(mut stmt) = conn.prepare(
                "SELECT step_id, pool_id, model, role, worker, requests, tokens_in, tokens_out, cost_usd FROM quota_usage WHERE session_id = ? ORDER BY id",
            ) else {
                return Vec::new();
            };
            let Ok(rows) = stmt.query_map(params![run_id], |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<i64>>(5)?,
                    r.get::<_, Option<i64>>(6)?,
                    r.get::<_, Option<i64>>(7)?,
                    r.get::<_, Option<f64>>(8)?,
                ))
            }) else {
                return Vec::new();
            };
            rows.flatten().collect()
        });
        let mut groups: BTreeMap<(String, String), (i64, i64, i64, f64)> = BTreeMap::new();
        for (step, pool, model, role, worker, requests, tin, tout, cost) in rows {
            let role = role.filter(|r| !r.is_empty()).unwrap_or_else(|| {
                match step.as_deref().unwrap_or("") {
                    s @ ("plan" | "research" | "conformance" | "harden" | "audit") => s.to_owned(),
                    _ => "execute".to_owned(),
                }
            });
            let worker = worker.filter(|w| !w.is_empty()).unwrap_or_else(|| {
                format!("{}:{}", pool.unwrap_or_default(), model.unwrap_or_default())
            });
            let entry = groups.entry((role, worker)).or_default();
            entry.0 += requests.unwrap_or(1);
            entry.1 += tin.unwrap_or(0);
            entry.2 += tout.unwrap_or(0);
            entry.3 += cost.unwrap_or(0.0);
        }
        groups
            .into_iter()
            .map(|((role, worker), (calls, tin, tout, cost))| {
                json!({"role": role, "worker": worker, "calls": calls, "tokens_in": tin, "tokens_out": tout, "cost_usd": round(cost, 6)})
            })
            .collect()
    }

    fn usage_rows(&self, pool_id: &str, since: f64) -> Result<Vec<Row>> {
        let mut rows = self.store.with_conn(|conn| -> std::result::Result<Vec<Row>, rusqlite::Error> {
            let mut stmt = conn.prepare("SELECT ts, tokens_in, tokens_out, cost_usd, requests, is_error_limit, reset_ts FROM quota_usage WHERE pool_id = ? AND ts > ?")?;
            let collected = stmt
                .query_map(params![pool_id, since], |r| {
                    Ok(Row {
                        ts: r.get(0)?,
                        tokens_in: r.get(1)?,
                        tokens_out: r.get(2)?,
                        cost_usd: r.get(3)?,
                        requests: r.get(4)?,
                        is_error_limit: r.get::<_, i64>(5)? != 0,
                        reset_ts: r.get(6)?,
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(collected)
        })?;
        let unrecorded = self.unrecorded.lock().unwrap_or_else(|e| e.into_inner());
        rows.extend(
            unrecorded
                .iter()
                .filter(|u| u.pool_id == pool_id && u.ts > since)
                .map(|u| Row {
                    ts: u.ts,
                    tokens_in: u.tokens_in,
                    tokens_out: u.tokens_out,
                    cost_usd: u.cost_usd,
                    requests: u.requests,
                    is_error_limit: u.is_error_limit,
                    reset_ts: u.reset_ts,
                }),
        );
        Ok(rows)
    }
}

impl QuotaLedger for Ledger {
    fn concurrency(&self, family: &str, model: Option<&str>) -> Option<u32> {
        self.pool_for(family, model).concurrency
    }

    fn pool_id_for(&self, family: &str, model: Option<&str>) -> String {
        self.pool_for(family, model).pool_id
    }

    fn level(&self, family: &str, model: Option<&str>) -> &'static str {
        Ledger::level(self, family, model)
    }

    fn pool_pct(&self, family: &str, model: Option<&str>) -> f64 {
        let pool = self.pool_for(family, model);
        self.state(&pool).pct
    }

    fn states(&self) -> Vec<PoolState> {
        Ledger::states(self)
    }

    fn step_allowance(&self, family: &str, model: Option<&str>) -> Allowance {
        Ledger::step_allowance(self, family, model)
    }

    fn headroom(&self, family: &str, model: Option<&str>) -> Headroom {
        Ledger::headroom(self, family, model)
    }

    fn hold_back(&self, session_id: &str, budget: Option<f64>) -> Option<f64> {
        Ledger::hold_back(self, session_id, budget)
    }

    fn envelope(
        &self,
        session_id: &str,
        max_usd: Option<f64>,
        max_tokens: Option<i64>,
    ) -> EnvelopeState {
        Ledger::envelope(self, session_id, max_usd, max_tokens)
    }

    fn record_result(
        &self,
        session_id: &str,
        step_id: Option<&str>,
        family: &str,
        model: Option<&str>,
        outcome: &Outcome,
        role: Option<&str>,
        worker: Option<&str>,
    ) -> String {
        Ledger::record_result(
            self, session_id, step_id, family, model, outcome, role, worker,
        )
        .pool_id
    }

    fn run_usage(&self, run_id: &str) -> Vec<Value> {
        Ledger::run_usage(self, run_id)
    }
}

struct Row {
    ts: f64,
    tokens_in: i64,
    tokens_out: i64,
    cost_usd: f64,
    requests: i64,
    is_error_limit: bool,
    reset_ts: Option<f64>,
}

fn add_columns(conn: &Connection) -> std::result::Result<(), rusqlite::Error> {
    let have: Vec<String> = conn
        .prepare("PRAGMA table_info(quota_usage)")?
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<std::result::Result<_, _>>()?;
    for column in ["role", "worker"] {
        if !have.iter().any(|c| c == column) {
            let _ = conn.execute(
                &format!("ALTER TABLE quota_usage ADD COLUMN {column} TEXT"),
                [],
            );
        }
    }
    Ok(())
}
