//! Where the orchestrator stands: read from `state.db`, no model call, no tokens. Each
//! pool's headroom, the recent runs and the recent handoffs.

use harness_orchestra::handoff::HandoffPacket;
use cordata_orchestrator::machine;
use cordata_quota::Ledger;
use harness_orchestra::HandoffStore as _;
use serde_json::{Value, json};

use crate::local_time;

pub const GAUGE_WIDTH: usize = 12;

/// `{"calls", "tokens", "cost_usd"}` summed over a run's (role, worker) rows.
pub fn usage_totals(rows: &[Value]) -> Value {
    let int = |k: &str| {
        rows.iter()
            .map(|r| r.get(k).and_then(Value::as_i64).unwrap_or(0))
            .sum::<i64>()
    };
    let cost: f64 = rows
        .iter()
        .map(|r| r.get("cost_usd").and_then(Value::as_f64).unwrap_or(0.0))
        .sum::<f64>()
        + 0.0;
    json!({"calls": int("calls"), "tokens": int("tokens_in") + int("tokens_out"), "cost_usd": (cost * 1e6).round() / 1e6})
}

pub fn status_data(ledger: &Ledger, limit: usize) -> Value {
    let home = crate::cli::cordata_home(&harness_security::env::vars());
    let runs: Vec<Value> = machine::recent(ledger.store(), limit)
        .iter()
        .map(|r| {
            let usage = if r.usage.is_empty() { ledger.run_usage(&r.run_id) } else { r.usage.clone() };
            let mut run = json!({
                "run_id": r.run_id, "state": r.state, "goal": r.goal.chars().take(120).collect::<String>(), "cwd": r.cwd, "updated": r.updated,
                "handoffs": r.handoffs.len(), "drift_retries": r.drift_retries, "replans": r.replans, "reason": r.reason.chars().take(200).collect::<String>(),
                "usage": usage_totals(&usage),
                "needs_you": needs_you(r),
            });
            if let Some(progress) = progress(r) {
                run["progress"] = progress;
            }
            // A run in a working state whose process is gone has stopped, whatever its record says.
            if crate::runner::EXECUTING.contains(&r.state.as_str())
                && let Some(alive) = crate::runner::runner_alive(&home, &r.run_id)
            {
                run["runner_alive"] = json!(alive);
            }
            run
        })
        .collect();
    let handoffs: Vec<Value> = ledger
        .store()
        .recent_handoffs(limit)
        .iter()
        .filter_map(HandoffPacket::from_json)
        .map(|p| {
            let j = p.to_json();
            let mut out = serde_json::Map::new();
            for k in [
                "handoff_id",
                "session_id",
                "timestamp",
                "reason",
                "step_id",
                "step_status",
                "from_worker",
                "to_worker",
            ] {
                out.insert(k.into(), j[k].clone());
            }
            Value::Object(out)
        })
        .collect();
    let pools: Vec<Value> = ledger
        .pools
        .iter()
        .map(|spec| {
            let state = ledger.state(spec);
            let mut pool = serde_json::to_value(&state).unwrap_or(Value::Null);
            if let Some(obj) = pool.as_object_mut() {
                if let Some(n) = ledger.steps_left(&state.pool_id) {
                    obj.insert("steps_left".into(), json!(n));
                }
                // One entry per provider window still in force (five_hour, seven_day, month): the floor's bars.
                let mut windows = ledger.provider_windows(spec);
                // Time to each window's limit at the current pace (the relay's forecast); unknown is left out.
                for w in &mut windows {
                    let name = w.get("window").and_then(Value::as_str).unwrap_or("").to_owned();
                    let now = ledger.now();
                    let history = ledger.signal_history(&spec.pool_id, &name, now - cordata_quota::forecast::HORIZON);
                    let used = w.get("utilization").and_then(Value::as_f64).unwrap_or(0.0);
                    let label = cordata_quota::forecast::forecast(&history, now, 1.0).shown(used);
                    if !label.is_empty() {
                        w["forecast"] = json!(label);
                    }
                }
                if !windows.is_empty() {
                    obj.insert("windows".into(), json!(windows));
                }
                if let Some(n) = spec.concurrency {
                    obj.insert("concurrency".into(), json!(n));
                }
            }
            pool
        })
        .collect();
    let mut data = json!({"pools": pools, "runs": runs, "handoffs": handoffs, "ts": harness_checkpoints::now()});
    // Every run that has not ended, not only the recent ones: `remote destroy` reads this over SSH. Left out when the
    // ledger cannot be read, so a reader can never take a failed read for "none".
    if let Ok(open) = open_runs(ledger) {
        let updated = run_updated(ledger);
        data["open_runs"] = json!(
            open.into_iter()
                .map(|(id, state)| {
                    let mut run = json!({"run_id": id, "state": state});
                    // When it last moved, so a reader can tell a live run from one left open weeks ago.
                    if let Some(ts) = updated.get(&id) {
                        run["updated"] = json!(ts);
                    }
                    run
                })
                .collect::<Vec<_>>()
        );
    }
    data
}

/// `run_id -> updated_ts` of every run in the ledger (empty when it cannot be read).
fn run_updated(ledger: &Ledger) -> std::collections::HashMap<String, f64> {
    ledger.store().with_conn(|conn| {
        let Ok(mut stmt) = conn.prepare("SELECT run_id, updated_ts FROM orch_runs") else {
            return Default::default();
        };
        stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?)))
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default()
    })
}

/// `(run_id, state)` of every run whose state is not terminal, oldest first.
pub fn open_runs(ledger: &Ledger) -> Result<Vec<(String, String)>, String> {
    ledger.store().with_conn(|conn| {
        let mut stmt = conn
            .prepare("SELECT run_id, state FROM orch_runs ORDER BY created_ts")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(|e| e.to_string())?;
        let mut open = Vec::new();
        for row in rows {
            let pair = row.map_err(|e| e.to_string())?;
            if !harness_protocol::RunState::is_terminal_str(&pair.1) {
                open.push(pair);
            }
        }
        Ok(open)
    })
}

/// How far a planned run is: steps completed of the plan's, and the first step in progress with its worker.
pub fn progress(run: &machine::RunRecord) -> Option<Value> {
    let steps = run.plan.as_ref()?.get("steps")?.as_array()?;
    let status = |s: &Value| s.get("status").and_then(Value::as_str).unwrap_or("").to_owned();
    let done = steps.iter().filter(|s| matches!(status(s).as_str(), "completed" | "skipped")).count();
    let current = steps.iter().find(|s| !matches!(status(s).as_str(), "completed" | "skipped" | "failed" | "cancelled" | "blocked" | "pending" | ""));
    let text = |s: Option<&Value>, k: &str| s.and_then(|s| s.get(k)).and_then(Value::as_str).map(str::to_owned);
    Some(json!({"done": done, "total": steps.len(), "step": text(current, "step_id"), "worker": text(current, "worker")}))
}

/// What in a run waits on the person, and the command that answers it: a question a worker stopped on, a plan held
/// for reading (`--review-plan`), or a result left to review (`to_review`).
pub fn needs_you(run: &machine::RunRecord) -> Vec<Value> {
    let id = &run.run_id;
    let held_reason = run.history.last().and_then(|h| h.get("reason")).and_then(Value::as_str);
    if run.state == "paused" && held_reason == Some("plan_review") {
        return vec![json!({"step_id": "", "question": "plan ready to read", "answer": format!("cordata show {id}, then cordata resume {id}")})];
    }
    if run.state == "to_review" {
        let failing = run.audit.as_ref().and_then(|a| a.get("checks")).and_then(Value::as_array)
            .map_or(0, |c| c.iter().filter(|c| c.get("ok").and_then(Value::as_bool) == Some(false)).count());
        let checks = if failing == 0 { String::new() } else { format!(" · {failing} check{} failing", if failing == 1 { "" } else { "s" }) };
        return vec![json!({"step_id": "", "question": format!("ready to review{checks}"), "answer": format!("cordata review {id}")})];
    }
    let steps = run
        .plan
        .as_ref()
        .and_then(|p| p.get("steps"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    steps
        .iter()
        .filter(|s| s.get("status").and_then(Value::as_str) == Some("blocked"))
        .map(|s| {
            let step = s.get("step_id").and_then(Value::as_str).unwrap_or("");
            let reason = s.get("blocked_reason").and_then(Value::as_str).unwrap_or("needs you");
            let question = reason.strip_prefix(cordata_orchestrator::executor::ASKS).unwrap_or(reason);
            json!({"step_id": step, "question": question.chars().take(300).collect::<String>(), "answer": format!("cordata answer {} \"…\"", run.run_id)})
        })
        .collect()
}

pub fn gauge(pct: Option<f64>, width: usize) -> String {
    match pct {
        None => "·".repeat(width),
        Some(p) => {
            let filled = ((p * width as f64).round().clamp(0.0, width as f64)) as usize;
            format!("{}{}", "█".repeat(filled), "░".repeat(width - filled))
        }
    }
}

/// Python's `_compact`.
pub fn compact(n: f64) -> String {
    if n >= 1_000_000.0 {
        return format!("{:.1}M", n / 1_000_000.0).replace(".0M", "M");
    }
    if n >= 10_000.0 {
        return format!("{:.0}k", n / 1000.0);
    }
    if n.fract() != 0.0 {
        format!("{n:.2}")
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_owned()
    } else {
        format!("{n:.0}")
    }
}

fn level_mark(level: &str) -> &'static str {
    match level {
        "ok" => "🟢",
        "soft" => "🟡",
        "hard" => "🟠",
        "exhausted" => "🔴",
        _ => "",
    }
}

fn pad(text: &str, width: usize) -> String {
    format!("{text:<width$}")
}

/// `claude_code  ███████░░░░░  58%  soft  11.6/20 usd · provider` — one pool, one line.
pub fn pool_line(pool: &Value, marks: bool) -> String {
    let limit = pool
        .get("limit")
        .and_then(Value::as_f64)
        .filter(|l| *l != 0.0);
    let pct = pool.get("pct").and_then(Value::as_f64);
    let capped = limit.is_some() || pool.get("provider_pct").is_some_and(|v| !v.is_null());
    let used = pool.get("used").and_then(Value::as_f64).unwrap_or(0.0);
    let unit = pool.get("unit").and_then(Value::as_str).unwrap_or("");
    let used = format!(
        "{}/{} {unit}",
        compact(used),
        limit.map_or("∞".to_owned(), compact)
    );
    let level = pool.get("level").and_then(Value::as_str).unwrap_or("ok");
    let mark = if marks {
        format!("{} ", level_mark(level))
    } else {
        String::new()
    };
    let source = if pool.get("source").and_then(Value::as_str) == Some("provider") {
        " · provider"
    } else {
        ""
    };
    let until = pool
        .get("limited_until")
        .and_then(Value::as_f64)
        .filter(|t| *t != 0.0)
        .map_or(String::new(), |t| {
            format!(" · resets {}", local_time(t, "%H:%M"))
        });
    let steps = pool
        .get("steps_left")
        .and_then(Value::as_i64)
        .map_or(String::new(), |n| {
            format!(" · ~{n} step{} left", if n == 1 { "" } else { "s" })
        });
    let pct_text = if capped && pct.is_some() {
        format!("{:4.0}%", pct.unwrap_or(0.0) * 100.0)
    } else {
        "  — ".to_owned()
    };
    format!(
        "{mark}{} {} {pct_text}  {}{used}{source}{steps}{until}",
        pad(
            pool.get("pool_id").and_then(Value::as_str).unwrap_or(""),
            18
        ),
        gauge(if capped { pct } else { None }, GAUGE_WIDTH),
        pad(level, 9) + " "
    )
}

pub fn handoff_line(item: &Value) -> String {
    let s = |k: &str| item.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
    let to = item
        .get("to_worker")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .unwrap_or("—")
        .to_owned();
    format!(
        "{} {} · step {} · {} → {to}",
        local_time(
            item.get("timestamp").and_then(Value::as_f64).unwrap_or(0.0),
            "%H:%M"
        ),
        s("reason"),
        s("step_id"),
        s("from_worker")
    )
}

pub fn run_line(run: &Value) -> String {
    let n = run.get("handoffs").and_then(Value::as_i64).unwrap_or(0);
    let extra = if n > 0 {
        format!(" · {n} handoff(s)")
    } else {
        String::new()
    };
    let goal: String = run
        .get("goal")
        .and_then(Value::as_str)
        .unwrap_or("")
        .chars()
        .take(70)
        .collect();
    format!(
        "{} {}: {goal}{extra}",
        run.get("run_id").and_then(Value::as_str).unwrap_or(""),
        run.get("state").and_then(Value::as_str).unwrap_or("")
    )
}

pub fn render(data: &Value, marks: bool) -> String {
    let width = 72;
    let top = format!("╭── Quota Pools {}╮", "─".repeat(width - 16));
    let bot = format!("╰{}╯", "─".repeat(width));
    let list = |key: &str| {
        data.get(key)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    let mut lines = vec![top];
    lines.extend(
        list("pools")
            .iter()
            .map(|p| format!("│  {}", pool_line(p, marks))),
    );
    lines.push(bot.clone());
    let runs = list("runs");
    lines.push(format!("╭── Orchestrator Runs {}╮", "─".repeat(width - 22)));
    if runs.is_empty() {
        lines.push("│  (none)".into());
    } else {
        lines.extend(runs.iter().map(|r| format!("│  {}", run_line(r))));
    }
    lines.push(bot.clone());
    let waiting: Vec<(String, &Value)> = runs
        .iter()
        .flat_map(|r| {
            r.get("needs_you")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(move |n| {
                    (
                        r.get("run_id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                        n,
                    )
                })
        })
        .collect();
    if !waiting.is_empty() {
        lines.push(format!("╭── Needs You {}╮", "─".repeat(width - 14)));
        for (run_id, n) in &waiting {
            let text = |k: &str| n.get(k).and_then(Value::as_str).unwrap_or("");
            if text("step_id").is_empty() {
                lines.push(format!("│  {run_id} · {}", text("question")));
            } else {
                lines.push(format!(
                    "│  {run_id} · step {} asks: {}",
                    text("step_id"),
                    text("question")
                ));
            }
            lines.push(format!("│    answer: {}", text("answer")));
        }
        lines.push(bot.clone());
    }
    let handoffs = list("handoffs");
    lines.push(format!("╭── Recent Handoffs {}╮", "─".repeat(width - 20)));
    if handoffs.is_empty() {
        lines.push("│  (none)".into());
    } else {
        lines.extend(handoffs.iter().map(|h| format!("│  {}", handoff_line(h))));
    }
    lines.push(bot);
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_parked_step_is_listed_under_needs_you_with_the_way_to_answer() {
        let mut run = machine::RunRecord::new("run-9", "goal", "/p", "general", None);
        run.plan = Some(json!({"steps": [
            {"step_id": "s1", "status": "blocked", "blocked_reason": "asks: sqlite or postgres?"},
            {"step_id": "s2", "status": "completed"},
        ]}));
        let rows = needs_you(&run);
        assert_eq!(
            rows,
            vec![
                json!({"step_id": "s1", "question": "sqlite or postgres?", "answer": "cordata answer run-9 \"…\""})
            ]
        );
        let mut held = machine::RunRecord::new("run-p", "goal", "/p", "general", None);
        held.state = "paused".into();
        held.history.push(json!({"state": "paused", "reason": "plan_review"}));
        assert_eq!(needs_you(&held)[0]["answer"], "cordata show run-p, then cordata resume run-p");
        let mut review = machine::RunRecord::new("run-r", "goal", "/p", "general", None);
        review.state = "to_review".into();
        review.audit = Some(json!({"checks": [{"ok": true}, {"ok": false}]}));
        assert_eq!(needs_you(&review), vec![json!({"step_id": "", "question": "ready to review · 1 check failing", "answer": "cordata review run-r"})]);
        let text = render(
            &json!({"pools": [], "handoffs": [], "runs": [{"run_id": "run-9", "state": "execute", "goal": "goal", "needs_you": rows}]}),
            false,
        );
        assert!(
            text.contains("Needs You")
                && text.contains("run-9 · step s1 asks: sqlite or postgres?")
                && text.contains("answer: cordata answer run-9"),
            "{text}"
        );
        let quiet = render(&json!({"pools": [], "handoffs": [], "runs": []}), false);
        assert!(!quiet.contains("Needs You"));
    }

    #[test]
    fn compact_and_gauge_match_the_python_helpers() {
        assert_eq!(
            [
                compact(0.0),
                compact(3.0),
                compact(11.6),
                compact(9999.0),
                compact(12_345.0),
                compact(1_500_000.0),
                compact(2_000_000.0),
                compact(0.125)
            ],
            ["0", "3", "11.6", "9999", "12k", "1.5M", "2M", "0.12"]
        );
        assert_eq!(gauge(Some(0.5), 12), "██████░░░░░░");
        assert_eq!(gauge(None, 4), "····");
        assert_eq!(gauge(Some(1.7), 4), "████");
    }
}
