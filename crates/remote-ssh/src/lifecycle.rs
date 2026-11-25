//! What a remote run does after its unit restarts (a crash, a reboot, a stopped box that was woken).
//!
//! Secrets on the box live in memory only, pushed from the laptop per session. A reboot loses them, so a run that
//! needs one waits in `AwaitingSecrets` until the laptop reconnects and pushes them; it never guesses or reads a file.

use harness_protocol::RunState;

/// What the restarted run does next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AfterRestart {
    /// Resume. A step whose attempt was in flight is an interrupted attempt: its sandbox is discarded and it does not
    /// count against the step's attempts.
    Resume,
    /// Wait for these secrets (by name) to be pushed.
    AwaitSecrets(Vec<String>),
    /// The run had ended; nothing to do.
    Ended,
}

/// From the run's stored state, the secret names it needs and those held in memory now.
pub fn after_restart(state: &str, needs: &[&str], held: &[&str]) -> AfterRestart {
    if RunState::is_terminal_str(state) {
        return AfterRestart::Ended;
    }
    let missing: Vec<String> = needs.iter().filter(|n| !held.contains(n)).map(|n| (*n).to_owned()).collect();
    if missing.is_empty() { AfterRestart::Resume } else { AfterRestart::AwaitSecrets(missing) }
}

/// The run state recorded while waiting.
pub const AWAITING: RunState = RunState::AwaitingSecrets;
