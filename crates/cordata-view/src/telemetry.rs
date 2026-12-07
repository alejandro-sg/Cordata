//! How the agent is performing, measured where the person sits: time to the first word, time to the whole answer,
//! tokens in and out, how full the context is. Fed by the reducer (`App::on_event`) from harness's events; nothing
//! here reads a clock except through the `Instant`s it is handed, so tests drive it with made-up times.

use std::collections::VecDeque;
use std::time::Instant;

use harness::TokenUsage;

/// Finished turns kept for the trend line.
pub const KEPT: usize = 48;

/// One finished turn.
#[derive(Debug, Clone, PartialEq)]
pub struct Turn {
    /// Seconds from sending the prompt to the first streamed text, thought or tool call.
    pub first: Option<f64>,
    /// Seconds from sending the prompt to the end of the turn (approvals included: that is what the person waited).
    pub total: f64,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub cached: u64,
    /// Model requests the turn made (one per tool round).
    pub requests: u32,
    pub tools: usize,
    pub ok: bool,
}

/// The turn in flight.
#[derive(Debug, Clone)]
struct Live {
    started: Instant,
    first: Option<Instant>,
    usage: TokenUsage,
    requests: u32,
}

#[derive(Debug, Clone, Default)]
pub struct Telemetry {
    pub turns: VecDeque<Turn>,
    live: Option<Live>,
    /// The prompt of the newest request plus its answer: what the next request starts from.
    pub context_used: u64,
    pub session_in: u64,
    pub session_out: u64,
    pub session_cached: u64,
    pub last_context: Option<harness::ContextBreakdown>,
}

impl Telemetry {
    pub fn begin(&mut self, at: Instant) {
        self.live = Some(Live { started: at, first: None, usage: TokenUsage::default(), requests: 0 });
    }

    /// Anything streamed back: text, a thought, a tool call. Only the first one counts.
    pub fn output(&mut self, at: Instant) {
        if let Some(live) = &mut self.live
            && live.first.is_none()
        {
            live.first = Some(at);
        }
    }

    pub fn usage(&mut self, usage: TokenUsage) {
        self.context_used = usage.input + usage.output;
        self.session_in += usage.input;
        self.session_out += usage.output;
        self.session_cached += usage.cached;
        if let Some(live) = &mut self.live {
            live.usage.input += usage.input;
            live.usage.output += usage.output;
            live.usage.cached += usage.cached;
            live.requests += 1;
        }
    }

    pub fn end(&mut self, at: Instant, tools: usize, ok: bool) -> Option<&Turn> {
        let live = self.live.take()?;
        let secs = |i: Instant| i.saturating_duration_since(live.started).as_secs_f64();
        if self.turns.len() == KEPT {
            self.turns.pop_front();
        }
        self.turns.push_back(Turn {
            first: live.first.map(secs),
            total: secs(at),
            tokens_in: live.usage.input,
            tokens_out: live.usage.output,
            cached: live.usage.cached,
            requests: live.requests,
            tools,
            ok,
        });
        self.turns.back()
    }
}

/// `950`, `12.4k`, `1.20M`.
pub fn tokens(value: u64) -> String {
    match value {
        0..1_000 => value.to_string(),
        1_000..1_000_000 => trim_zeros(format!("{:.1}", value as f64 / 1e3)) + "k",
        _ => trim_zeros(format!("{:.2}", value as f64 / 1e6)) + "M",
    }
}

/// `200.0` reads as `200`, `1.50` as `1.5`: a trailing zero says nothing.
fn trim_zeros(number: String) -> String {
    number.trim_end_matches('0').trim_end_matches('.').to_owned()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn a_turn_records_first_word_total_and_tokens() {
        let t0 = Instant::now();
        let mut tm = Telemetry::default();
        tm.begin(t0);
        tm.output(t0 + Duration::from_millis(1500));
        tm.output(t0 + Duration::from_millis(1900));
        tm.usage(TokenUsage { input: 10_000, output: 200, cached: 8_000 });
        tm.usage(TokenUsage { input: 10_400, output: 300, cached: 10_000 });
        let turn = tm.end(t0 + Duration::from_secs(6), 2, true).unwrap().clone();
        assert_eq!(turn.first, Some(1.5), "the first output counts, not the last");
        assert_eq!((turn.total, turn.tokens_in, turn.tokens_out, turn.requests), (6.0, 20_400, 500, 2));
        assert_eq!(tm.context_used, 10_700, "the newest request is the context");
    }

    #[test]
    fn the_kept_window() {
        let t0 = Instant::now();
        let mut tm = Telemetry::default();
        for n in 1..=(KEPT as u64 + 2) {
            tm.begin(t0);
            tm.output(t0 + Duration::from_secs(1));
            tm.end(t0 + Duration::from_secs(n), 0, true);
        }
        assert_eq!(tm.turns.len(), KEPT);
        assert!(tm.end(t0, 0, true).is_none(), "no turn in flight, nothing recorded");
    }

    #[test]
    fn numbers_read_short() {
        assert_eq!((tokens(950), tokens(12_400), tokens(1_200_000)), ("950".into(), "12.4k".into(), "1.2M".into()));
        assert_eq!((tokens(200_000), tokens(1_050_000), tokens(2_000_000)), ("200k".into(), "1.05M".into(), "2M".into()));
    }
}
