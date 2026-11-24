//! Confirmed escalation (Switchyard's streak, latch and cooldown, adapted): a step moves to a stronger worker only when
//! its score is over the threshold twice in a row on fresh evidence, at most once per step.

#[derive(Debug, Clone, PartialEq)]
pub struct EscalationConfig {
    /// A score at or above this counts toward escalation.
    pub up: f64,
    /// Below this the streak resets (hysteresis: between `down` and `up` it holds).
    pub down: f64,
    /// How many over-threshold scores in a row confirm it.
    pub streak: u32,
    /// Escalations allowed per step.
    pub cap: u32,
}

impl Default for EscalationConfig {
    fn default() -> Self {
        Self { up: 0.6, down: 0.3, streak: 2, cap: 1 }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Escalation {
    config: EscalationConfig,
    streak: u32,
    used: u32,
    last_evidence: Option<String>,
}

impl Escalation {
    pub fn new(config: EscalationConfig) -> Self {
        Self { config, streak: 0, used: 0, last_evidence: None }
    }

    /// Records one scored attempt; true when this observation confirms an escalation (which then counts against the cap).
    pub fn observe(&mut self, score: f64, evidence: &str) -> bool {
        if self.last_evidence.as_deref() == Some(evidence) {
            return false; // the same evidence again confirms nothing
        }
        self.last_evidence = Some(evidence.to_owned());
        if !score.is_finite() || score < self.config.down {
            self.streak = 0;
            return false;
        }
        if score >= self.config.up {
            self.streak += 1;
        }
        if self.streak >= self.config.streak && self.used < self.config.cap {
            self.used += 1;
            self.streak = 0;
            return true;
        }
        false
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
        assert!(!e.observe(0.9, "t1"));
        assert!(!e.observe(0.9, "t1"), "the same tape again is not fresh evidence");
        assert!(e.observe(0.9, "t2"), "second fresh failure confirms");
        assert!(!e.observe(0.9, "t3") && !e.observe(0.9, "t4"), "capped at one per step");
        let mut flap = Escalation::new(EscalationConfig::default());
        assert!(!flap.observe(0.9, "a") && !flap.observe(0.1, "b") && !flap.observe(0.9, "c"), "a good attempt in between resets the streak");
        let mut hold = Escalation::new(EscalationConfig::default());
        assert!(!hold.observe(0.9, "a") && !hold.observe(0.45, "b"), "between down and up the streak holds");
        assert!(hold.observe(0.9, "c"));
        assert!(!Escalation::new(EscalationConfig::default()).observe(f64::NAN, "x"));
    }
}
