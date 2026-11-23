//! Wall-clock timing of a command, for `scripts/bench.sh` (replaces its Python timer: AGENTS.md invariant 1).
//! A measurement, never a gate: timing is noisy.

use std::process::{Command, Stdio};
use std::time::Instant;

/// Median wall time of `runs` runs of `program args`, in milliseconds. Output is discarded; a run that cannot start
/// is an error.
pub fn median_ms(program: &str, args: &[String], runs: usize) -> std::io::Result<f64> {
    let mut times = Vec::with_capacity(runs.max(1));
    for _ in 0..runs.max(1) {
        let start = Instant::now();
        Command::new(program).args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status()?;
        times.push(start.elapsed().as_secs_f64() * 1e3);
    }
    times.sort_by(f64::total_cmp);
    let mid = times.len() / 2;
    Ok(if times.len() % 2 == 1 { times[mid] } else { (times[mid - 1] + times[mid]) / 2.0 })
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_command_is_timed_and_a_missing_one_is_an_error() {
        assert!(super::median_ms("true", &[], 3).unwrap() >= 0.0);
        assert!(super::median_ms("/nonexistent/cordata-bench-probe", &[], 1).is_err());
    }
}
