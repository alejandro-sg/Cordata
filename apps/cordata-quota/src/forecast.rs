//! Time to a provider window's limit (relay, shunt plan S13): a least-squares line through the current window's
//! readings. Pure: the caller passes the readings (`Ledger::signal_history`) and the time.
//!
//! Only the current window counts: the newest reading's `resets_at`, and nothing before a drop in utilization (a
//! reset the reading did not name). Readings older than [`HORIZON`] are left out, so a burst an hour ago does not
//! hide a quiet session now. Fewer than two readings, or less than [`MIN_SPAN`] between the first and the last, is
//! [`Forecast::Unknown`]: a guess is not drawn.

use serde_json::{Value, json};

/// How far back the line looks.
pub const HORIZON: f64 = 3600.0;
/// How far an older reading must sit above a newer one to count as an unnamed reset (backtest on real readings,
/// 2026-12-06: a 0.01 wobble cut 22 of 45 fits short).
const DROP: f64 = 0.05;
/// A limit closer than this is shown whatever the utilization.
pub const NEAR: f64 = 6.0 * 3600.0;
/// The shortest stretch of readings a line is fitted through.
pub const MIN_SPAN: f64 = 120.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Forecast {
    /// Too few readings, or none in the current window.
    Unknown,
    /// Not rising: no limit in sight at this pace.
    Steady,
    /// The limit at this pace, in seconds from now.
    Limit { seconds: f64 },
    /// The window resets before the pace reaches the limit.
    ResetsFirst { resets_in: f64 },
}

impl Forecast {
    /// The floor's and the status line's short form: `~38m`, `~2h05m`, `resets first`, or `` for unknown.
    pub fn label(self) -> String {
        match self {
            Forecast::Unknown => String::new(),
            Forecast::Steady => "steady".into(),
            Forecast::Limit { seconds } => format!("~{}", duration(seconds)),
            Forecast::ResetsFirst { .. } => "resets first".into(),
        }
    }

    /// [`Forecast::label`] when it is worth a person's attention: the window is at least half used, or the limit is
    /// under [`NEAR`] away. A pace read off a few low readings is noise, so it stays quiet.
    pub fn shown(self, utilization: f64) -> String {
        let near = matches!(self, Forecast::Limit { seconds } if seconds < NEAR);
        if utilization >= 0.5 || near { self.label() } else { String::new() }
    }

    pub fn to_json(self) -> Value {
        match self {
            Forecast::Unknown => json!({"kind": "unknown"}),
            Forecast::Steady => json!({"kind": "steady"}),
            Forecast::Limit { seconds } => json!({"kind": "limit", "seconds": seconds.round()}),
            Forecast::ResetsFirst { resets_in } => json!({"kind": "resets_first", "resets_in": resets_in.round()}),
        }
    }
}

/// `38m`, `2h05m`, `<1m`.
pub fn duration(seconds: f64) -> String {
    let minutes = (seconds / 60.0).floor().max(0.0) as i64;
    match minutes {
        0 => "<1m".into(),
        m if m < 60 => format!("{m}m"),
        m => format!("{}h{:02}m", m / 60, m % 60),
    }
}

/// Time to `limit` (utilization 0–1, normally 1.0) for one window's readings `(ts, utilization, resets_at)`, oldest
/// first.
pub fn forecast(readings: &[(f64, f64, Option<f64>)], now: f64, limit: f64) -> Forecast {
    let Some(&(_, latest, resets_at)) = readings.last() else {
        return Forecast::Unknown;
    };
    if latest >= limit {
        return Forecast::Limit { seconds: 0.0 };
    }
    // The current window: same reset as the newest reading, no drop since, inside the horizon.
    let mut window: Vec<(f64, f64)> = Vec::new();
    for &(ts, u, reset) in readings.iter().rev() {
        let same_reset = match (reset, resets_at) {
            (Some(a), Some(b)) => (a - b).abs() < 60.0,
            (None, None) => true,
            _ => false,
        };
        // A reset the reading did not name shows as a real fall; providers round, so a 1-2 point wobble is not one.
        let dropped = window.last().is_some_and(|&(_, later)| u > later + DROP);
        if !same_reset || dropped || ts < now - HORIZON {
            break;
        }
        window.push((ts, u));
    }
    window.reverse();
    let (Some(first), Some(last)) = (window.first(), window.last()) else {
        return Forecast::Unknown;
    };
    if window.len() < 2 || last.0 - first.0 < MIN_SPAN {
        return Forecast::Unknown;
    }
    let n = window.len() as f64;
    let mean_t = window.iter().map(|r| r.0).sum::<f64>() / n;
    let mean_u = window.iter().map(|r| r.1).sum::<f64>() / n;
    let (mut num, mut den) = (0.0, 0.0);
    for &(t, u) in &window {
        num += (t - mean_t) * (u - mean_u);
        den += (t - mean_t) * (t - mean_t);
    }
    let slope = if den > 0.0 { num / den } else { 0.0 };
    if slope <= 0.0 {
        return Forecast::Steady;
    }
    // From the newest reading, not the fitted intercept: the meter is exact, the pace is the estimate.
    let seconds = ((limit - latest) / slope - (now - last.0)).max(0.0);
    match resets_at {
        Some(reset) if reset > now && now + seconds > reset => Forecast::ResetsFirst { resets_in: reset - now },
        _ => Forecast::Limit { seconds },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const R: Option<f64> = Some(20_000.0);

    #[test]
    fn a_steady_climb_reaches_the_limit_at_its_pace() {
        // 1 % a minute from 50 %: 50 minutes to go.
        let readings: Vec<_> = (0..6).map(|i| (1000.0 + 60.0 * i as f64, 0.45 + 0.01 * i as f64, R)).collect();
        let Forecast::Limit { seconds } = forecast(&readings, 1300.0, 1.0) else { panic!() };
        assert!((seconds - 3000.0).abs() < 1.0, "{seconds}");
        assert_eq!(forecast(&readings, 1300.0, 1.0).label(), "~50m");
    }

    #[test]
    fn a_rounding_wobble_is_not_a_reset_but_a_real_fall_is() {
        // 1 % a minute from 45 %, with one reading a point low: still the whole climb, ~50 minutes from 50 %.
        let mut readings: Vec<_> = (0..6).map(|i| (1000.0 + 60.0 * i as f64, 0.45 + 0.01 * i as f64, R)).collect();
        readings[3].1 -= 0.02;
        let Forecast::Limit { seconds } = forecast(&readings, 1300.0, 1.0) else { panic!() };
        assert!((seconds - 3000.0).abs() < 300.0, "{seconds}");
        // An unnamed reset: 60 % then 5 % - only the readings after the fall count, too few to say.
        let fell = vec![(1000.0, 0.6, R), (1100.0, 0.05, R), (1150.0, 0.06, R)];
        assert_eq!(forecast(&fell, 1150.0, 1.0), Forecast::Unknown);
    }

    #[test]
    fn too_few_or_too_close_readings_are_unknown() {
        assert_eq!(forecast(&[], 0.0, 1.0), Forecast::Unknown);
        assert_eq!(forecast(&[(0.0, 0.5, R)], 0.0, 1.0), Forecast::Unknown);
        assert_eq!(forecast(&[(0.0, 0.5, R), (60.0, 0.6, R)], 60.0, 1.0), Forecast::Unknown, "under two minutes");
        assert_eq!(Forecast::Unknown.label(), "");
    }

    #[test]
    fn only_the_current_window_counts() {
        // A previous window (another reset) climbed fast; this one is flat.
        let old = Some(5_000.0);
        let readings = vec![(0.0, 0.2, old), (300.0, 0.9, old), (400.0, 0.1, R), (700.0, 0.1, R)];
        assert_eq!(forecast(&readings, 700.0, 1.0), Forecast::Steady);
        // A drop with no named reset starts a new window too.
        let readings = vec![(0.0, 0.2, None), (300.0, 0.9, None), (400.0, 0.1, None), (450.0, 0.11, None)];
        assert_eq!(forecast(&readings, 450.0, 1.0), Forecast::Unknown);
    }

    #[test]
    fn a_reset_before_the_limit_says_so() {
        let reset = Some(2000.0);
        let readings = vec![(1000.0, 0.10, reset), (1300.0, 0.11, reset)];
        assert_eq!(forecast(&readings, 1300.0, 1.0), Forecast::ResetsFirst { resets_in: 700.0 });
    }

    #[test]
    fn at_or_past_the_limit_is_now() {
        assert_eq!(forecast(&[(0.0, 1.0, R)], 10.0, 1.0), Forecast::Limit { seconds: 0.0 });
        assert_eq!(duration(7500.0), "2h05m");
        assert_eq!(duration(20.0), "<1m");
    }

    #[test]
    fn a_far_forecast_at_low_use_stays_quiet() {
        let far = Forecast::Limit { seconds: 7_000_000.0 };
        assert_eq!(far.shown(0.01), "");
        assert_eq!(far.shown(0.6), "~1944h26m");
        assert_eq!(Forecast::Limit { seconds: 1800.0 }.shown(0.2), "~30m");
        assert_eq!(Forecast::ResetsFirst { resets_in: 10.0 }.shown(0.04), "");
    }
}
