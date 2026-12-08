//! `cordata board RUN_ID [--upto SEQ] [--json]` (harness RFC M8c): the run as a team, folded by the one reducer in
//! `harness-ui-model` from the run's plan and its `events.ndjson`. Nothing here decides a state.
//!
//! Fail closed: an event line that does not parse, or a post of an unknown kind, is an error, not a skipped line.
//! For live local runs (without `--upto`), [`crate::runner::runner_alive`] reports whether `<run>/runner.pid` is alive so
//! running steps show as moving rather than unknown; missing records stay unknown and remote runs never inspect local PIDs.

use std::path::PathBuf;

use cordata_orchestrator::machine;
use cordata_quota::Ledger;
use harness_protocol::{Place, RunEvent};
use harness_ui_model::board::{Board, PlanStep, Shown};
use harness_ui_model::replay::replay;
use serde_json::Value;

struct LoadedBoard {
    plan: Vec<PlanStep>,
    quiet: f64,
    events: Vec<RunEvent>,
    home: PathBuf,
    is_remote: bool,
}

/// The plan's steps from the run record, the stall threshold, the event log, home, and whether the run is remote.
fn load(run_id: &str) -> Result<LoadedBoard, String> {
    let ledger = Ledger::open_default(Vec::new()).map_err(|_| "cannot open the ledger".to_owned())?;
    let record = machine::load(ledger.store(), run_id).ok_or_else(|| format!("no run {run_id}"))?;
    let record = record.to_json();
    let is_remote = record.get("place").is_some_and(|v| {
        matches!(serde_json::from_value::<Place>(v.clone()), Ok(Place::Remote { .. }))
            || v.as_str() == Some("remote")
            || v.get("place").and_then(Value::as_str) == Some("remote")
    });
    let steps = record.pointer("/plan/steps").cloned().unwrap_or(Value::Array(Vec::new()));
    let plan: Vec<PlanStep> = serde_json::from_value(steps).map_err(|e| format!("the run's plan does not read: {e}"))?;
    let quiet = record.pointer("/config/quiet_after_s").and_then(Value::as_f64).unwrap_or(600.0);
    let environ = harness_security::env::vars();
    let home = crate::cli::cordata_home(&environ);
    let path = crate::display::events_path(&home, run_id);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let mut events = Vec::new();
    for (n, line) in text.lines().enumerate().filter(|(_, l)| !l.trim().is_empty()) {
        let value: Value = serde_json::from_str(line).map_err(|e| format!("{} line {}: {e}", path.display(), n + 1))?;
        events.push(RunEvent::from_value(value).map_err(|e| format!("{} line {}: {e}", path.display(), n + 1))?);
    }
    Ok(LoadedBoard { plan, quiet, events, home, is_remote })
}

pub fn board_cmd(run_id: &str, upto: Option<u64>, as_json: bool) -> i32 {
    let LoadedBoard { plan, quiet, events, home, is_remote } = match load(run_id) {
        Ok(loaded) => loaded,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let board = match upto {
        Some(n) => replay(run_id, &plan, quiet, &events, n),
        None => {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_secs_f64());
            let alive = if is_remote { None } else { crate::runner::runner_alive(&home, run_id) };
            replay(run_id, &plan, quiet, &events, u64::MAX).map(|mut b| {
                b.report_runner(alive, now);
                b
            })
        }
    };
    let board = match board {
        Ok(b) => b,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    if as_json {
        let mut value = serde_json::to_value(&board).expect("a board serializes");
        // The whole log's shape, whatever seq is shown, so a player can step and pace post by post and a scrubber
        // knows the end: the number of events, and each post's event seq and time.
        if let Value::Object(map) = &mut value {
            map.insert("total_seq".into(), Value::from(events.len() as u64));
            map.insert("post_index".into(), Value::Array(post_index(&events)));
        }
        println!("{}", serde_json::to_string_pretty(&value).expect("a board serializes"));
    } else {
        print!("{}", render(&board));
    }
    0
}

fn shown(s: Shown) -> &'static str {
    match s {
        Shown::NeedsYou => "needs you",
        Shown::Stalled => "stalled",
        Shown::Failed => "failed",
        Shown::WaitingOn => "waiting on",
        Shown::Moving => "moving",
        Shown::NotStarted => "not started",
        Shown::Done => "done",
        Shown::Unknown => "unknown",
    }
}

/// The board as text, in the terminal's plain style.
pub fn render(board: &Board) -> String {
    let (done, total, needs, stalled) = board.summary();
    let mut out = format!("run {} · {done}/{total} steps done · {needs} needs you · {stalled} stalled · {} lanes · head #{}\n", board.run_id, board.lanes.len(), board.head_seq);
    if !board.attention.is_empty() {
        out.push_str("\nATTENTION\n");
        for item in &board.attention {
            out.push_str(&format!("  {}  {}\n", item.seq.map(|s| format!("#{s}")).unwrap_or_default(), item.text));
        }
    }
    out.push_str("\nLANES\n");
    for lane in &board.lanes {
        let steps: Vec<String> = lane.steps.iter().filter_map(|id| board.step(id)).map(|s| format!("{} {}", s.step_id, shown(s.shown))).collect();
        out.push_str(&format!("  {:<12} {}/{}  {:<11}  {}\n", lane.name, lane.done, lane.total, shown(lane.state), steps.join(" → ")));
    }
    out.push_str("\nMEMBERS\n");
    for s in board.steps.iter().filter(|s| s.worker.is_some()) {
        let quiet = s.last_sign.as_ref().map(|l| format!("last #{} {}", l.seq, l.what)).unwrap_or_default();
        out.push_str(&format!("  {:<4} {:<22} {}k in · {}k out · ${:.2}   {quiet}\n", s.step_id, s.worker.as_deref().unwrap_or(""), s.tokens_in / 1000, s.tokens_out / 1000, s.cost_usd));
    }
    if !board.posts.is_empty() {
        out.push_str("\nPOSTS\n");
        for p in board.posts.iter().rev().take(10).rev() {
            let to = p.to.as_deref().map(|t| format!(" → {t}")).unwrap_or_default();
            out.push_str(&format!("  #{:<4} {:<4} {:<11} {}{to}  {}\n", p.event_seq, p.step, p.kind.as_str(), if p.to_person { "(to you)" } else { "" }, p.line));
        }
    }
    out
}

/// Every post in the whole log: `{event_seq, ts}`, in log order.
fn post_index(events: &[RunEvent]) -> Vec<Value> {
    let mut out = Vec::new();
    for (i, event) in events.iter().enumerate() {
        if event.kind != harness_protocol::RunEventKind::BusMessages {
            continue;
        }
        let event_ts = event.fields.get("ts").and_then(Value::as_f64);
        for m in event.fields.get("messages").and_then(Value::as_array).into_iter().flatten() {
            let ts = m.get("ts").and_then(Value::as_f64).or(event_ts);
            out.push(serde_json::json!({"event_seq": i as u64 + 1, "ts": ts}));
        }
    }
    out
}
