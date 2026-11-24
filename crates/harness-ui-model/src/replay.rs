//! Replay (harness RFC M8c): the board at any seq is the same reducer stopped there, so replay at the last seq is the
//! live board, and replay at N never shows a post that reached the record after N. Pacing for a player.

use harness_protocol::RunEvent;

use crate::board::{Board, BoardError, PlanStep};

/// Fold `events` up to and including seq `upto` (the event's 1-based position). `now` at each step is that event's
/// own time, as a live board fed the same events at that moment would have it; no runner report is assumed.
pub fn replay(run_id: &str, plan: &[PlanStep], quiet_after_s: f64, events: &[RunEvent], upto: u64) -> Result<Board, BoardError> {
    let mut board = Board::new(run_id, plan, quiet_after_s);
    for event in events.iter().take(usize::try_from(upto).unwrap_or(usize::MAX)) {
        let ts = event.fields.get("ts").and_then(serde_json::Value::as_f64).or(board.head_ts);
        board.reduce(event, ts)?;
    }
    Ok(board)
}

/// How a player moves from one post to the next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pacing {
    /// The same pause between every post.
    Even,
    /// One minute of the run per second of replay, each pause clamped.
    Time,
}

pub const EVEN_S: f64 = 1.4;
pub const TIME_MIN_S: f64 = 0.25;
pub const TIME_MAX_S: f64 = 4.0;

/// Seconds to wait before showing the next post, `gap_s` of run time after the last.
pub fn pause(pacing: Pacing, gap_s: f64) -> f64 {
    match pacing {
        Pacing::Even => EVEN_S,
        Pacing::Time => (gap_s.max(0.0) / 60.0).clamp(TIME_MIN_S, TIME_MAX_S),
    }
}
