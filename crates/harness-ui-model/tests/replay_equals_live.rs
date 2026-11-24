//! M8c gate: folding the fixture log to its last seq equals the live board fed the same events, and replay at seq N
//! never shows a post that reached the record after N.

mod common;

use harness_ui_model::board::Board;
use harness_ui_model::replay::{Pacing, pause, replay};

#[test]
fn replay_to_the_last_seq_is_the_live_board() {
    let (plan, events) = (common::plan(), common::events());
    let mut live = Board::new("r-board", &plan, 600.0);
    for event in &events {
        let ts = event.fields.get("ts").and_then(serde_json::Value::as_f64);
        live.reduce(event, ts).unwrap();
    }
    let replayed = replay("r-board", &plan, 600.0, &events, events.len() as u64).unwrap();
    assert_eq!(replayed, live);
    assert_eq!(replayed.head_seq, events.len() as u64);
    assert_eq!(replay("r-board", &plan, 600.0, &events, u64::MAX).unwrap(), live, "past the end is the end");
}

#[test]
fn replay_at_n_never_shows_a_later_post() {
    let (plan, events) = (common::plan(), common::events());
    for n in 0..=events.len() as u64 {
        let board = replay("r-board", &plan, 600.0, &events, n).unwrap();
        assert_eq!(board.head_seq, n);
        assert!(board.posts.iter().all(|p| p.event_seq <= n), "at #{n}");
    }
    assert_eq!(replay("r-board", &plan, 600.0, &events, 6).unwrap().posts.len(), 1, "only the brief by #6");
    assert_eq!(replay("r-board", &plan, 600.0, &events, 7).unwrap().posts.len(), 3);
    let at7 = replay("r-board", &plan, 600.0, &events, 7).unwrap();
    assert!(at7.waits.iter().any(|w| w.from == "s3" && w.seq == Some(2)), "s3's typed question to s2 is a wait");
}

#[test]
fn pacing_is_even_or_one_minute_per_second_clamped() {
    assert_eq!(pause(Pacing::Even, 9999.0), 1.4);
    assert_eq!(pause(Pacing::Time, 120.0), 2.0);
    assert_eq!(pause(Pacing::Time, 1.0), 0.25);
    assert_eq!(pause(Pacing::Time, 3600.0), 4.0);
    assert_eq!(pause(Pacing::Time, -5.0), 0.25);
}
