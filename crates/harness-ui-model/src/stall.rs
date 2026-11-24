//! Three stall rules, each with a named reason and the event seqs that prove it (harness RFC M8c). No model and no
//! guess: a rule holds or it does not, from the board's facts and the `now` the host passes in.
//!
//! Not stalls: a step that asked the person (that is "needs you"), a step waiting on a dependency still running, a
//! paused step, a plan awaiting approval, and anything in a run that has ended.

use serde::Serialize;

use crate::board::{Board, Runner, Status};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StallRule {
    /// A running step with no sign of life (step event, bus post, progress tick) for `quiet_after_s`.
    Silent,
    /// A pending step whose dependency failed or was cancelled: it will never start.
    UpstreamFailed,
    /// The run has not ended, the host reports no runner process, and nothing happened for `quiet_after_s`.
    RunnerGone,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Stall {
    pub rule: StallRule,
    /// `None` for the run as a whole.
    pub step_id: Option<String>,
    pub since: Option<f64>,
    pub evidence: Vec<u64>,
    pub reason: String,
}

fn minutes(seconds: f64) -> String {
    format!("{}m", (seconds / 60.0).floor() as i64)
}

/// Every stall that holds now. Without `now`, no time-based rule can hold.
pub fn evaluate(board: &Board, now: Option<f64>) -> Vec<Stall> {
    if board.terminal() {
        return Vec::new();
    }
    let quiet = board.quiet_after_s;
    let mut out = Vec::new();
    for step in &board.steps {
        match step.status {
            Status::Running => {
                let Some(sign) = &step.last_sign else { continue };
                if let (Some(t), Some(now)) = (sign.ts, now)
                    && now - t >= quiet
                    && board.runner != Runner::Gone
                {
                    out.push(Stall {
                        rule: StallRule::Silent,
                        step_id: Some(step.step_id.clone()),
                        since: Some(t),
                        evidence: vec![sign.seq],
                        reason: format!("{} silent {} · last sign #{} {}", step.step_id, minutes(now - t), sign.seq, sign.what),
                    });
                }
            }
            Status::Pending => {
                let failed = step.depends_on.iter().filter_map(|d| board.step(d)).find(|d| matches!(d.status, Status::Failed | Status::Cancelled));
                if let Some(dep) = failed {
                    let word = if dep.status == Status::Failed { "failed" } else { "was cancelled" };
                    out.push(Stall {
                        rule: StallRule::UpstreamFailed,
                        step_id: Some(step.step_id.clone()),
                        since: dep.last_sign.as_ref().and_then(|s| s.ts),
                        evidence: dep.since_seq.into_iter().collect(),
                        reason: format!("{} never starts · {} {word} #{}", step.step_id, dep.step_id, dep.since_seq.unwrap_or_default()),
                    });
                }
            }
            _ => {}
        }
    }
    if board.runner == Runner::Gone
        && let (Some(t), Some(now)) = (board.head_ts, now)
        && now - t >= quiet
    {
        out.push(Stall {
            rule: StallRule::RunnerGone,
            step_id: None,
            since: Some(t),
            evidence: vec![board.head_seq],
            reason: format!("runner gone {} · cordata resume {}", minutes(now - t), board.run_id),
        });
    }
    out
}
