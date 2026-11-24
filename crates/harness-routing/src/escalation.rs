//! Confirmed escalation (Switchyard's streak and latch, adapted; the cap is the latch, there is no time cooldown): a
//! step moves to a stronger worker only when its score is over the threshold twice in a row on fresh evidence, at
//! most once per step and stage. A confirmation past the cap asks the person.

use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq)]
pub struct EscalationConfig {
    /// A score at or above this counts toward escalation.
    pub up: f64,
    /// Below this the streak resets (hysteresis: between `down` and `up` it holds).
    pub down: f64,
    /// How many over-threshold scores in a row confirm it.
    pub streak: u32,
    /// Escalations allowed per step and stage.
    pub cap: u32,
}

impl Default for EscalationConfig {
    fn default() -> Self {
        Self { up: 0.6, down: 0.3, streak: 2, cap: 1 }
    }
}

impl EscalationConfig {
    /// `Err` for a config that would escalate on noise: no streak, or thresholds outside `0 <= down <= up <= 1`.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.streak == 0 {
            return Err("escalation streak must be at least 1");
        }
        if !(0.0..=1.0).contains(&self.down) || !(0.0..=1.0).contains(&self.up) || self.down > self.up {
            return Err("escalation thresholds need 0 <= down <= up <= 1");
        }
        Ok(())
    }
}

/// What one scored attempt means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Hold,
    Escalate,
    /// It would escalate, but the cap is spent: the person decides.
    Capped,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Escalation {
    config: EscalationConfig,
    streak: u32,
    used: u32,
    seen: BTreeSet<String>,
}

impl Escalation {
    pub fn new(config: EscalationConfig) -> Self {
        Self { config, streak: 0, used: 0, seen: BTreeSet::new() }
    }

    /// Records one scored attempt. Evidence already seen (any earlier one, not only the last) confirms nothing; a
    /// score that is not a number changes nothing either way.
    pub fn observe(&mut self, score: f64, evidence: &str) -> Verdict {
        if !self.seen.insert(evidence.to_owned()) || !score.is_finite() {
            return Verdict::Hold;
        }
        if score < self.config.down {
            self.streak = 0;
            return Verdict::Hold;
        }
        if score >= self.config.up {
            self.streak += 1;
        }
        if self.streak < self.config.streak {
            return Verdict::Hold;
        }
        self.streak = 0;
        if self.used < self.config.cap {
            self.used += 1;
            Verdict::Escalate
        } else {
            Verdict::Capped
        }
    }

    pub fn used(&self) -> u32 {
        self.used
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_fresh_failures_confirm_once_and_noise_does_not() {
        let mut e = Escalation::new(EscalationConfig::default());
        assert_eq!(e.observe(0.9, "t1"), Verdict::Hold);
        assert_eq!(e.observe(0.9, "t1"), Verdict::Hold, "the same tape again is not fresh evidence");
        assert_eq!(e.observe(0.9, "t2"), Verdict::Escalate, "second fresh failure confirms");
        assert_eq!(e.observe(0.9, "t1"), Verdict::Hold, "an older tape again is not fresh either");
        assert_eq!((e.observe(0.9, "t3"), e.observe(0.9, "t4")), (Verdict::Hold, Verdict::Capped), "past the cap the person decides");
        let mut flap = Escalation::new(EscalationConfig::default());
        assert_eq!([flap.observe(0.9, "a"), flap.observe(0.1, "b"), flap.observe(0.9, "c")], [Verdict::Hold; 3], "a good attempt resets the streak");
        let mut hold = Escalation::new(EscalationConfig::default());
        assert_eq!([hold.observe(0.9, "a"), hold.observe(0.45, "b"), hold.observe(0.9, "c")], [Verdict::Hold, Verdict::Hold, Verdict::Escalate], "between down and up the streak holds");
        let mut nan = Escalation::new(EscalationConfig::default());
        assert_eq!([nan.observe(0.9, "a"), nan.observe(f64::NAN, "b"), nan.observe(0.9, "c")], [Verdict::Hold, Verdict::Hold, Verdict::Escalate], "NaN neither resets nor counts");
    }

    #[test]
    fn configs_that_escalate_on_noise_are_refused() {
        assert!(EscalationConfig::default().validate().is_ok());
        assert!(EscalationConfig { streak: 0, ..EscalationConfig::default() }.validate().is_err());
        assert!(EscalationConfig { down: 0.8, up: 0.5, ..EscalationConfig::default() }.validate().is_err());
    }
}
