//! M8c gate: lanes come from the plan DAG. A chain and two loose steps give three lanes; a `lane` label renames a
//! lane but never regroups it; a lane's state is its most urgent member's, in the fixed order.

mod common;

use harness_ui_model::board::{Board, Shown, Status};

#[test]
fn a_chain_and_two_loose_steps_give_three_lanes() {
    let board = Board::new("r-board", &common::plan(), 600.0);
    let lanes: Vec<(&str, Vec<&str>)> = board.lanes.iter().map(|l| (l.name.as_str(), l.steps.iter().map(String::as_str).collect())).collect();
    assert_eq!(lanes, [("core", vec!["s1", "s2"]), ("remote", vec!["s3"]), ("lane 3", vec!["s4"])]);
    assert!(board.lanes.iter().all(|l| l.state == Shown::NotStarted || l.state == Shown::WaitingOn));
}

#[test]
fn a_label_renames_but_never_regroups() {
    let mut plan = common::plan();
    plan[3].lane = Some("core".into()); // s4 claims the chain's name
    plan[0].lane = Some("first".into()); // the chain's first labelled step names it
    let board = Board::new("r-board", &plan, 600.0);
    let names: Vec<&str> = board.lanes.iter().map(|l| l.name.as_str()).collect();
    assert_eq!(names, ["first", "remote", "core"]);
    assert_eq!(board.lanes[2].steps, ["s4"], "s4 stays on its own");
    assert_eq!(board.lanes.len(), 3);
}

#[test]
fn lane_state_follows_the_fixed_order() {
    let order = [Shown::NeedsYou, Shown::Stalled, Shown::Failed, Shown::WaitingOn, Shown::Moving, Shown::NotStarted, Shown::Done, Shown::Unknown];
    assert!(order.windows(2).all(|w| w[0] < w[1]));

    let mut board = Board::new("r-board", &common::plan(), 600.0);
    board.report_runner(Some(true), None);
    for event in common::events() {
        let ts = event.fields.get("ts").and_then(serde_json::Value::as_f64);
        board.reduce(&event, ts).unwrap();
    }
    let state = |name: &str| board.lanes.iter().find(|l| l.name == name).unwrap().state;
    assert_eq!(state("core"), Shown::Moving, "s1 done, s2 moving: the lane moves");
    assert_eq!(state("remote"), Shown::NeedsYou);
    assert_eq!(state("lane 3"), Shown::Failed, "a failed step holds its lane up, shown as failed, not as a stall");
    assert_eq!((board.lanes[0].done, board.lanes[0].total), (1, 2));
    // A worker's "[done]" post changes nothing: s2 is still running, s4 failed despite its worker_done.
    assert_eq!(board.step("s2").unwrap().status, Status::Running);
    assert_eq!(board.step("s4").unwrap().status, Status::Failed);
    let s1 = board.step("s1").unwrap();
    assert_eq!((s1.tokens_in, s1.tokens_out, s1.cost_usd, s1.worker.as_deref()), (1000, 200, 0.05, Some("claude_code:sonnet")));
}
