//! Cache-aligned prompt layout. Prompt caching needs a byte-identical prefix, so everything that
//! changes goes last:
//!
//! 1. static prefix (identity, guardrails; the tool list is sent by the provider right after it)
//! 2. session-stable micro-skills
//! 3. conversation history (append only; owned by the caller)
//! 4. ephemeral tail (clock, uncommitted changes, running tasks, repo-map slice)

use ahash::RandomState;
use harness_protocol::Msg;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    /// Slots 1 and 2, as the system prompt.
    pub system: String,
    /// Slot 4, to append to the final message of a request and never keep in history. Empty when there is none.
    pub tail: String,
}

/// Builds the layout. `volatile` lines (clock, git status, running tasks) go to the tail.
pub fn layout(static_prefix: &str, skills: &[String], volatile: &[String]) -> Layout {
    let mut system = static_prefix.trim_end().to_owned();
    if !skills.is_empty() {
        system.push_str("\n\nKnown facts about this repository (learned in earlier sessions):\n");
        system.push_str(&skills.join("\n"));
    }
    let tail = if volatile.is_empty() { String::new() } else { format!("<context>\n{}\n</context>", volatile.join("\n")) };
    Layout { system, tail }
}

/// Watches the prefix across requests and counts how often it changed.
#[derive(Debug, Clone)]
pub struct PrefixTracker {
    hasher: RandomState,
    last: Option<u64>,
    last_history: Vec<u64>,
    pub requests: usize,
    pub breaks: usize,
}

impl Default for PrefixTracker {
    fn default() -> Self {
        Self { hasher: RandomState::with_seeds(1, 2, 3, 4), last: None, last_history: Vec::new(), requests: 0, breaks: 0 }
    }
}

impl PrefixTracker {
    /// Records the prefix of one request (system prompt plus serialized tools). Returns whether it matched the previous one.
    pub fn observe(&mut self, system: &str, tools: &str) -> bool {
        let digest = self.hasher.hash_one((system, tools));
        self.requests += 1;
        let stable = self.last.is_none_or(|last| last == digest);
        if !stable {
            self.breaks += 1;
        }
        self.last = Some(digest);
        stable
    }

    /// Records the full cacheable prefix: system prompt, serialized tools, and append-only message history.
    /// Any mutation or truncation of previously sent messages counts as a prefix break.
    pub fn observe_messages(&mut self, system: &str, tools: &str, history: &[Msg]) -> bool {
        let digest = self.hasher.hash_one((system, tools));
        let msg_hashes: Vec<u64> = history.iter().map(|m| self.hash_msg(m)).collect();
        self.requests += 1;
        let sys_stable = self.last.is_none_or(|last| last == digest);
        let hist_stable = self.last.is_none()
            || (self.last_history.len() <= msg_hashes.len() && self.last_history.iter().zip(&msg_hashes).all(|(a, b)| a == b));
        let stable = sys_stable && hist_stable;
        if !stable {
            self.breaks += 1;
        }
        self.last = Some(digest);
        self.last_history = msg_hashes;
        stable
    }

    fn hash_msg(&self, msg: &Msg) -> u64 {
        match msg {
            Msg::User { text } => self.hasher.hash_one((0u8, text)),
            Msg::Assistant { text, calls } => {
                let call_sig: Vec<(&str, &str, String)> = calls.iter().map(|c| (c.id.as_str(), c.name.as_str(), c.args.to_string())).collect();
                self.hasher.hash_one((1u8, text, call_sig))
            }
            Msg::ToolResult { id, output } => self.hasher.hash_one((2u8, id, output)),
        }
    }

    /// Share of requests after the first that broke the prefix (`breaks / requests`).
    pub fn break_rate(&self) -> f64 {
        if self.requests == 0 { 0.0 } else { self.breaks as f64 / self.requests as f64 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volatile_data_goes_to_the_tail_and_the_system_prompt_is_stable() {
        let skills = vec!["- [Test] use make test".to_owned()];
        let a = layout("You are Cordata.", &skills, &["time: 10:00:01".into(), "git: 2 files changed".into()]);
        let b = layout("You are Cordata.", &skills, &["time: 10:05:44".into(), "git: 3 files changed".into()]);
        assert_eq!(a.system, b.system);
        assert_ne!(a.tail, b.tail);
        assert!(a.system.contains("use make test"));
        assert!(a.tail.starts_with("<context>"));
        assert_eq!(layout("p", &[], &[]).tail, "");
    }

    #[test]
    fn a_stable_prefix_scores_over_90_percent_and_a_jittery_one_does_not() {
        let mut stable = PrefixTracker::default();
        let mut jittery = PrefixTracker::default();
        for round in 0..20 {
            stable.observe("sys", "tools");
            jittery.observe(&format!("sys {round}"), "tools");
        }
        assert!(stable.breaks == 0 && jittery.breaks >= 19);
        assert_eq!(stable.break_rate(), 0.0);
        assert!(jittery.break_rate() > 0.9);
    }

    #[test]
    fn a_tool_list_change_counts_as_a_break() {
        let mut tracker = PrefixTracker::default();
        assert!(tracker.observe("s", "t1"));
        assert!(!tracker.observe("s", "t2"));
        assert_eq!(tracker.breaks, 1);
    }

    #[test]
    fn observe_messages_allows_append_only_and_catches_in_place_mutation() {
        let mut tracker = PrefixTracker::default();
        let mut history = vec![
            Msg::User { text: "turn 1".into() },
            Msg::ToolResult { id: "c1".into(), output: "full output".into() },
        ];
        assert!(tracker.observe_messages("s", "t", &history));
        history.push(Msg::User { text: "turn 2".into() });
        assert!(tracker.observe_messages("s", "t", &history));
        assert_eq!(tracker.breaks, 0);
        // Mutating an earlier message busts the prompt cache and must register as a break.
        history[1] = Msg::ToolResult { id: "c1".into(), output: "aged".into() };
        assert!(!tracker.observe_messages("s", "t", &history));
        assert_eq!(tracker.breaks, 1);
    }
}
