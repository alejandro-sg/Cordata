//! M8c gate: each stall rule fires on its fixture and names its evidence; asking the person, being paused and
//! waiting on a running dependency are not stalls; a missing runner report shows as unknown, never as moving.

mod common;

use harness_ui_model::Attention;
use harness_ui_model::board::{Board, PlanStep, Runner, Shown};
use harness_ui_model::stall::StallRule;
use serde_json::json;

const T: f64 = 1_700_000_000.0;

fn plan(chain: bool) -> Vec<PlanStep> {
    let s2_deps = if chain { vec!["s1".to_owned()] } else { vec![] };
    vec![
        PlanStep { step_id: "s1".into(), name: "one".into(), depends_on: vec![], lane: None, file_scope: vec![] },
        PlanStep { step_id: "s2".into(), name: "two".into(), depends_on: s2_deps, lane: None, file_scope: vec![] },
    ]
}

fn fold(board: &mut Board, events: &[serde_json::Value]) {
    for e in events {
        let ts = e["ts"].as_f64();
        board.reduce(&common::event(e.clone()), ts).unwrap();
    }
}

fn dispatch(step: &str, at: f64) -> serde_json::Value {
    json!({"kind": "step_dispatch", "run_id": "r", "ts": at, "step_id": step, "worker": "claude_code:sonnet"})
}

#[test]
fn silent_fires_after_quiet_after_s_and_cites_the_last_sign() {
    let mut board = Board::new("r", &plan(false), 600.0);
    board.report_runner(Some(true), Some(T));
    fold(&mut board, &[dispatch("s1", T), json!({"kind": "progress", "run_id": "r", "ts": T + 60.0, "step_id": "s1", "n": 5})]);
    board.report_runner(Some(true), Some(T + 600.0));
    assert!(board.stalls.is_empty(), "590 s since the last sign is not silent yet");
    board.report_runner(Some(true), Some(T + 60.0 + 840.0));
    let stall = &board.stalls[0];
    assert_eq!((stall.rule, stall.step_id.as_deref(), stall.evidence.as_slice()), (StallRule::Silent, Some("s1"), &[2][..]));
    assert!(stall.reason.starts_with("s1 silent 14m · last sign #2 progress"), "{}", stall.reason);
    assert_eq!(board.step("s1").unwrap().shown, Shown::Stalled);
    assert_eq!(board.attention[0].attention, Attention::Escalated);
}

#[test]
fn upstream_failed_names_the_failure() {
    let mut board = Board::new("r", &plan(true), 600.0);
    board.report_runner(Some(true), Some(T));
    fold(&mut board, &[dispatch("s1", T), json!({"kind": "step_result", "run_id": "r", "ts": T + 5.0, "step_id": "s1", "status": "failed"})]);
    let stall = board.stalls.iter().find(|s| s.rule == StallRule::UpstreamFailed).unwrap();
    assert_eq!((stall.step_id.as_deref(), stall.evidence.as_slice()), (Some("s2"), &[2][..]));
    assert_eq!(stall.reason, "s2 never starts · s1 failed #2");
}

#[test]
fn runner_gone_needs_the_hosts_report_and_quiet() {
    let mut board = Board::new("r", &plan(false), 600.0);
    fold(&mut board, &[dispatch("s1", T)]);
    assert_eq!(board.runner, Runner::Unknown { since: Some(T) });
    assert_eq!(board.step("s1").unwrap().shown, Shown::Unknown, "no runner report: unknown, never moving");
    board.report_runner(None, Some(T + 5000.0));
    assert!(board.stalls.iter().all(|s| s.rule != StallRule::RunnerGone), "unknown is not gone");
    board.report_runner(Some(false), Some(T + 100.0));
    assert!(board.stalls.is_empty(), "gone, but not quiet long enough");
    board.report_runner(Some(false), Some(T + 700.0));
    let gone = board.stalls.iter().find(|s| s.rule == StallRule::RunnerGone).unwrap();
    assert_eq!((gone.step_id.as_ref(), gone.evidence.as_slice()), (None, &[1][..]));
    assert_eq!(gone.reason, "runner gone 11m · cordata resume r");
}

#[test]
fn blocked_paused_and_waiting_on_a_running_step_are_not_stalls() {
    let far = T + 100_000.0;
    // Asked the person long ago: that is "needs you", not a stall.
    let mut asked = Board::new("r", &plan(false), 600.0);
    asked.report_runner(Some(true), Some(T));
    fold(&mut asked, &[dispatch("s1", T), json!({"kind": "needs_you", "run_id": "r", "ts": T + 1.0, "step_id": "s1", "question": "which name?"})]);
    asked.report_runner(Some(true), Some(far));
    assert!(asked.stalls.is_empty());
    assert_eq!((asked.step("s1").unwrap().shown, asked.attention[0].attention), (Shown::NeedsYou, Attention::Blocked));

    // Paused long ago.
    let mut paused = Board::new("r", &plan(false), 600.0);
    paused.report_runner(Some(true), Some(T));
    fold(&mut paused, &[dispatch("s1", T), json!({"kind": "paused", "run_id": "r", "ts": T + 1.0, "step_id": "s1", "reason": "user_pause"})]);
    paused.report_runner(Some(true), Some(far));
    assert!(paused.stalls.is_empty());

    // s2 waits on s1, which is running and alive.
    let mut waiting = Board::new("r", &plan(true), 600.0);
    waiting.report_runner(Some(true), Some(T));
    fold(&mut waiting, &[dispatch("s1", T)]);
    waiting.report_runner(Some(true), Some(T + 30.0));
    assert!(waiting.stalls.is_empty());
    assert_eq!(waiting.step("s2").unwrap().shown, Shown::WaitingOn);

    // A plan awaiting approval: nothing running, nothing stalled.
    let mut planning = Board::new("r", &plan(true), 600.0);
    planning.report_runner(Some(true), Some(T));
    fold(&mut planning, &[json!({"kind": "state", "run_id": "r", "ts": T, "state": "plan"})]);
    planning.report_runner(Some(true), Some(far));
    assert!(planning.stalls.is_empty());

    // A run that ended has no stalls.
    let mut ended = Board::new("r", &plan(true), 600.0);
    fold(&mut ended, &[dispatch("s1", T), json!({"kind": "step_result", "run_id": "r", "ts": T, "step_id": "s1", "status": "failed"}), json!({"kind": "state", "run_id": "r", "ts": T, "state": "failed"})]);
    ended.report_runner(Some(false), Some(far));
    assert!(ended.stalls.is_empty());
}

#[test]
fn an_unknown_post_kind_is_a_read_error() {
    let mut board = Board::new("r", &plan(false), 600.0);
    let bad = json!({"kind": "bus_messages", "run_id": "r", "messages": [{"seq": 1, "from_step": "s1", "kind": "doorbell", "body": "wake s2"}]});
    assert!(board.reduce(&common::event(bad), None).is_err());
}
