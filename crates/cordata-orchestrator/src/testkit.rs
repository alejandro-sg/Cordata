//! Test doubles for the executor: a scripted worker and a copy-based checkpoint store. `pub` so the integration
//! tests (and later the state machine's) can use them; nothing here is used in production.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures::future::BoxFuture;
use harness_orchestra::{Allowance, EnvelopeState, Headroom, PoolState, QuotaLedger, Unit, UsageOutcome};

use crate::checkpoints::{Checkpoints, RestoreReport, Snapshot};
use crate::dispatch::Candidate;
use crate::executor::Runnable;
use harness_orchestra::{EventSink, TaskPacket, Worker, WorkerResult};

type Handler = Box<dyn Fn(&TaskPacket, usize) -> WorkerResult + Send + Sync>;

/// A worker whose behaviour is a closure of (task, call number): it may write files under `task.cwd`.
pub struct ScriptedWorker {
    id: String,
    handler: Handler,
    /// Awaited before the handler runs, so concurrent steps really overlap (a synchronous fake finishes a whole step the
    /// first time it is polled).
    delay: Duration,
    pub calls: Mutex<Vec<TaskPacket>>,
    /// What [`Worker::preflight`] reports (`None`: ready).
    pub preflight: Mutex<Option<String>>,
}

impl ScriptedWorker {
    pub fn new(id: &str, handler: impl Fn(&TaskPacket, usize) -> WorkerResult + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self { id: id.into(), handler: Box::new(handler), delay: Duration::ZERO, calls: Mutex::new(Vec::new()), preflight: Mutex::new(None) })
    }

    /// Like [`new`](Self::new), but each call waits `delay` first.
    pub fn slow(id: &str, delay: Duration, handler: impl Fn(&TaskPacket, usize) -> WorkerResult + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self { id: id.into(), handler: Box::new(handler), delay, calls: Mutex::new(Vec::new()), preflight: Mutex::new(None) })
    }
}

impl Worker for ScriptedWorker {
    fn worker_id(&self) -> &str {
        &self.id
    }
    fn run<'a>(&'a self, task: TaskPacket, _events: EventSink) -> BoxFuture<'a, WorkerResult> {
        let n = {
            let mut calls = self.calls.lock().unwrap();
            calls.push(task.clone());
            calls.len()
        };
        Box::pin(async move {
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            (self.handler)(&task, n)
        })
    }
    fn cancel<'a>(&'a self, _task_id: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async { true })
    }
    fn preflight(&self) -> Option<String> {
        self.preflight.lock().unwrap().clone()
    }
}

pub fn runnable(worker: &Arc<ScriptedWorker>, model: &str, family: &str, vendor: &str) -> Runnable {
    Runnable {
        candidate: Candidate { worker_id: worker.worker_id().into(), family: family.into(), model: Some(model.into()), effort: None, model_family: vendor.into() },
        worker: worker.clone(),
    }
}

/// Snapshots by copying the whole project into a side directory; restores by putting the copy back (deleting files
/// that did not exist). Honest about being a double: no history, no dedup, small trees only.
pub struct CopyCheckpoints {
    store: PathBuf,
    next: Mutex<u64>,
}

impl CopyCheckpoints {
    pub fn new(store: &Path) -> Self {
        Self { store: store.to_owned(), next: Mutex::new(0) }
    }
}

fn read_tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(dir: &Path, root: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, root, out);
            } else if let (Ok(rel), Ok(bytes)) = (path.strip_prefix(root), std::fs::read(&path)) {
                out.insert(rel.to_string_lossy().into_owned(), bytes);
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

fn in_paths(path: &str, paths: Option<&[String]>) -> bool {
    paths.is_none_or(|ps| ps.iter().any(|p| path == p || path.starts_with(&format!("{p}/"))))
}

impl Checkpoints for CopyCheckpoints {
    fn take(&self, project: &Path, _session_id: &str, _turn: &str, _call: &str) -> Snapshot {
        let id = {
            let mut n = self.next.lock().unwrap();
            *n += 1;
            format!("cp-{n}")
        };
        let dest = self.store.join(&id);
        for (rel, bytes) in read_tree(project) {
            let target = dest.join(&rel);
            if std::fs::create_dir_all(target.parent().expect("has parent")).and_then(|()| std::fs::write(&target, bytes)).is_err() {
                return Snapshot { ok: false, id: None, reason: "copy failed".into() };
            }
        }
        std::fs::create_dir_all(&dest).ok();
        Snapshot { ok: true, id: Some(id), reason: String::new() }
    }

    fn restore(&self, project: &Path, id: &str, paths: Option<&[String]>, _session_id: &str) -> RestoreReport {
        let saved = read_tree(&self.store.join(id));
        let now = read_tree(project);
        let mut files = Vec::new();
        for (rel, bytes) in &saved {
            if in_paths(rel, paths) && now.get(rel) != Some(bytes) {
                let target = project.join(rel);
                std::fs::create_dir_all(target.parent().expect("has parent")).ok();
                std::fs::write(&target, bytes).ok();
                files.push(rel.clone());
            }
        }
        for rel in now.keys() {
            if in_paths(rel, paths) && !saved.contains_key(rel) {
                std::fs::remove_file(project.join(rel)).ok();
                files.push(rel.clone());
            }
        }
        RestoreReport { ok: true, reason: String::new(), files }
    }

    fn changes_since(&self, project: &Path, id: &str) -> Option<Vec<String>> {
        let saved = read_tree(&self.store.join(id));
        let now = read_tree(project);
        Some(saved.keys().chain(now.keys()).collect::<std::collections::BTreeSet<_>>().into_iter().filter(|p| saved.get(*p) != now.get(*p)).cloned().collect())
    }

    fn diff_since(&self, project: &Path, id: &str, paths: Option<&[String]>) -> (String, String) {
        let saved = read_tree(&self.store.join(id));
        let now = read_tree(project);
        let (mut patch, mut stat) = (String::new(), Vec::new());
        for rel in saved.keys().chain(now.keys()).collect::<std::collections::BTreeSet<_>>() {
            if !in_paths(rel, paths) || saved.get(rel) == now.get(rel) {
                continue;
            }
            let text = |m: &BTreeMap<String, Vec<u8>>| m.get(rel).map(|b| String::from_utf8_lossy(b).into_owned()).unwrap_or_default();
            patch.push_str(&format!("--- a/{rel}\n+++ b/{rel}\n"));
            patch.extend(text(&saved).lines().map(|l| format!("-{l}\n")));
            patch.extend(text(&now).lines().map(|l| format!("+{l}\n")));
            stat.push(format!(" {rel}"));
        }
        (patch, stat.join("\n"))
    }
}

/// Lightweight pool spec for in-memory [`PoolQuota`] test doubles.
#[derive(Debug, Clone)]
pub struct TestPool {
    pub pool_id: String,
    pub family: String,
    pub unit: Unit,
    pub window_limit: Option<f64>,
    pub soft_threshold_pct: f64,
    pub hard_threshold_pct: f64,
    pub concurrency: Option<u32>,
}

impl TestPool {
    pub fn new(pool_id: &str, family: &str) -> Self {
        Self {
            pool_id: pool_id.into(),
            family: family.into(),
            unit: Unit::Tokens,
            window_limit: None,
            soft_threshold_pct: 0.80,
            hard_threshold_pct: 0.95,
            concurrency: None,
        }
    }

    pub fn concurrency(mut self, n: u32) -> Self {
        self.concurrency = Some(n);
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
}

#[derive(Debug, Clone)]
struct RecordedUse {
    session_id: String,
    step_id: Option<String>,
    pool_id: String,
    model: String,
    role: Option<String>,
    worker: Option<String>,
    tokens_in: i64,
    tokens_out: i64,
    cost_usd: f64,
    requests: i64,
    is_error_limit: bool,
    ts: f64,
}

/// In-memory [`QuotaLedger`] for orchestrator unit and integration tests (no SQLite, no `cordata-quota`).
pub struct PoolQuota {
    pools: Vec<TestPool>,
    rows: Mutex<Vec<RecordedUse>>,
}

impl PoolQuota {
    pub fn new(pools: Vec<TestPool>) -> Self {
        Self {
            pools,
            rows: Mutex::new(Vec::new()),
        }
    }

    fn pool_for(&self, family: &str) -> TestPool {
        self.pools
            .iter()
            .find(|p| p.family == family)
            .cloned()
            .unwrap_or_else(|| TestPool::new(family, family))
    }

    pub fn state_of(&self, pool_id: &str) -> PoolState {
        let pool = self
            .pools
            .iter()
            .find(|p| p.pool_id == pool_id)
            .cloned()
            .unwrap_or_else(|| TestPool::new(pool_id, pool_id));
        self.state(&pool)
    }

    fn state(&self, pool: &TestPool) -> PoolState {
        let rows = self.rows.lock().unwrap();
        let amount = |r: &RecordedUse| match pool.unit {
            Unit::Usd => r.cost_usd,
            Unit::Tokens => (r.tokens_in + r.tokens_out) as f64,
            Unit::Requests => r.requests as f64,
        };
        let matching: Vec<&RecordedUse> = rows.iter().filter(|r| r.pool_id == pool.pool_id).collect();
        let used: f64 = matching.iter().map(|r| amount(r)).sum::<f64>() + 0.0;
        let limited = matching.iter().any(|r| r.is_error_limit);
        let limit = pool.window_limit;
        let mut pct = limit.filter(|l| *l != 0.0).map_or(0.0, |l| used / l);
        let level = if limited {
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
        let to_hard = if level == "exhausted" {
            Some(0.0)
        } else {
            limit.map(|l| (l * pool.hard_threshold_pct - used).max(0.0))
        };
        let to_soft = limit.map(|l| (l * pool.soft_threshold_pct - used).max(0.0));
        let oldest = matching.iter().filter(|r| amount(r) > 0.0).map(|r| r.ts).reduce(f64::min);
        PoolState {
            pool_id: pool.pool_id.clone(),
            family: pool.family.clone(),
            unit: pool.unit,
            used,
            limit,
            pct,
            level,
            window_seconds: 5 * 3600,
            weekly_used: used,
            weekly_limit: None,
            limited_until: None,
            to_hard,
            to_soft,
            provider_pct: None,
            resets_at: oldest.map(|t| t + 5.0 * 3600.0),
            source: "meter",
        }
    }

    fn typical_step(&self, pool: &TestPool) -> Option<f64> {
        if pool.unit == Unit::Requests {
            return None;
        }
        let rows = self.rows.lock().unwrap();
        let mut by_step: BTreeMap<(String, String), f64> = BTreeMap::new();
        for r in rows.iter().filter(|r| {
            r.pool_id == pool.pool_id
                && r.step_id.is_some()
                && !r.is_error_limit
                && r.role.as_deref().is_none_or(|role| matches!(role, "execute" | "harden"))
        }) {
            let amt = match pool.unit {
                Unit::Usd => r.cost_usd,
                Unit::Tokens => (r.tokens_in + r.tokens_out) as f64,
                Unit::Requests => 0.0,
            };
            *by_step.entry((r.session_id.clone(), r.step_id.clone().unwrap())).or_default() += amt;
        }
        let mut spends: Vec<f64> = by_step.into_values().filter(|v| *v > 0.0).collect();
        if spends.len() < 3 {
            return None;
        }
        spends.sort_by(f64::total_cmp);
        Some(spends[(spends.len() * 3).div_ceil(4) - 1])
    }
}

impl QuotaLedger for PoolQuota {
    fn pool_id_for(&self, family: &str, _model: Option<&str>) -> String {
        self.pool_for(family).pool_id
    }

    fn level(&self, family: &str, _model: Option<&str>) -> &'static str {
        self.state(&self.pool_for(family)).level
    }

    fn pool_pct(&self, family: &str, _model: Option<&str>) -> f64 {
        self.state(&self.pool_for(family)).pct
    }

    fn states(&self) -> Vec<PoolState> {
        self.pools.iter().map(|p| self.state(p)).collect()
    }

    fn step_allowance(&self, family: &str, _model: Option<&str>) -> Allowance {
        let pool = self.pool_for(family);
        let state = self.state(&pool);
        match (state.to_hard, pool.unit) {
            (None, _) | (_, Unit::Requests) => Allowance::Unbounded,
            (Some(h), Unit::Usd) => Allowance::Usd((h * 1e6).round() / 1e6),
            (Some(h), Unit::Tokens) => Allowance::Tokens(h as i64),
        }
    }

    fn headroom(&self, family: &str, _model: Option<&str>) -> Headroom {
        let pool = self.pool_for(family);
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

    fn hold_back(&self, session_id: &str, budget: Option<f64>) -> Option<f64> {
        let rows = self.rows.lock().unwrap();
        let max_in_run = rows
            .iter()
            .filter(|r| r.session_id == session_id)
            .map(|r| r.cost_usd / r.requests.max(1) as f64)
            .fold(None, |acc: Option<f64>, v| Some(acc.map_or(v, |a| a.max(v))));
        let largest = max_in_run.unwrap_or_else(|| {
            rows.iter()
                .map(|r| r.cost_usd / r.requests.max(1) as f64)
                .fold(0.0, f64::max)
        });
        budget.map(|b| b - (2.0 * largest).max(b / 10.0).min(b / 2.0))
    }

    fn envelope(&self, session_id: &str, max_usd: Option<f64>, max_tokens: Option<i64>) -> EnvelopeState {
        let rows = self.rows.lock().unwrap();
        let (usd, tok) = rows.iter().filter(|r| r.session_id == session_id).fold((0.0, 0i64), |(u, t), r| {
            (u + r.cost_usd, t + r.tokens_in + r.tokens_out)
        });
        let exhausted = max_usd.is_some_and(|m| usd >= m) || max_tokens.is_some_and(|m| tok >= m);
        EnvelopeState {
            session_id: session_id.into(),
            spent_usd: (usd * 1e6).round() / 1e6,
            spent_tokens: tok,
            max_usd,
            max_tokens,
            exhausted,
            remaining_usd: max_usd.map(|m| ((m - usd).max(0.0) * 1e6).round() / 1e6),
            remaining_tokens: max_tokens.map(|m| (m - tok).max(0)),
        }
    }

    fn record_result(
        &self,
        session_id: &str,
        step_id: Option<&str>,
        family: &str,
        model: Option<&str>,
        outcome: &UsageOutcome,
        role: Option<&str>,
        worker: Option<&str>,
    ) -> String {
        let pool = self.pool_for(family);
        let pool_id = pool.pool_id.clone();
        let ts = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        self.rows.lock().unwrap().push(RecordedUse {
            session_id: session_id.into(),
            step_id: step_id.map(Into::into),
            pool_id: pool_id.clone(),
            model: model.or(outcome.model.as_deref()).unwrap_or("").into(),
            role: role.map(Into::into),
            worker: worker.map(Into::into),
            tokens_in: outcome.tokens_in,
            tokens_out: outcome.tokens_out,
            cost_usd: outcome.cost_usd,
            requests: outcome.requests.unwrap_or(1),
            is_error_limit: outcome.rate_limited,
            ts,
        });
        pool_id
    }

    fn concurrency(&self, family: &str, _model: Option<&str>) -> Option<u32> {
        self.pool_for(family).concurrency
    }

    fn run_usage(&self, run_id: &str) -> Vec<serde_json::Value> {
        let rows = self.rows.lock().unwrap();
        let mut groups: BTreeMap<(String, String), (i64, i64, i64, f64)> = BTreeMap::new();
        for r in rows.iter().filter(|r| r.session_id == run_id) {
            let role = r.role.clone().unwrap_or_else(|| "execute".into());
            let worker = r.worker.clone().unwrap_or_else(|| format!("{}:{}", r.pool_id, r.model));
            let entry = groups.entry((role, worker)).or_default();
            entry.0 += r.requests;
            entry.1 += r.tokens_in;
            entry.2 += r.tokens_out;
            entry.3 += r.cost_usd;
        }
        groups
            .into_iter()
            .map(|((role, worker), (calls, tin, tout, cost))| {
                serde_json::json!({"role": role, "worker": worker, "calls": calls, "tokens_in": tin, "tokens_out": tout, "cost_usd": cost})
            })
            .collect()
    }
}
