//! Chat session history shim over [`harness_core::history`], using Cordata's resolved home directory.

use std::path::Path;

pub use harness_core::history::{KEEP, Summary, fork_in, list_in};

/// Whether `id` names a saved session of this project: a shape check, then one `stat` (nothing is read or parsed).
pub fn exists(cwd: &Path, id: &str) -> bool {
    crate::policy::cordata_home().is_some_and(|home| harness_core::history::exists_in(&home, cwd, id))
}

/// This project's saved sessions, newest first.
pub fn list(cwd: &Path) -> Vec<Summary> {
    crate::policy::cordata_home().map(|home| list_in(&home, cwd)).unwrap_or_default()
}

/// Deletes every saved session of the project at `cwd`. A running session keeps writing unless it was told to
/// forget too (`SessionHandle::forget`), which is what `/forget` does.
pub fn forget(cwd: &Path) -> std::io::Result<usize> {
    let home = crate::policy::cordata_home().ok_or_else(|| std::io::Error::other("no home folder"))?;
    harness_core::history::forget_in(&home, cwd)
}

/// Forks a saved session (`source_id`) at `keep_prompts` completed user turns (1-indexed), writing a new saved
/// conversation file and returning its new session ID. The source conversation is left untouched.
pub fn fork(cwd: &Path, source_id: &str, keep_prompts: usize) -> Result<String, String> {
    let home = crate::policy::cordata_home().ok_or_else(|| "no home folder".to_owned())?;
    fork_in(&home, cwd, source_id, keep_prompts)
}

/// `cargo test --release -p acp-core bench_ -- --ignored --nocapture` (scripts/bench.sh).
#[cfg(test)]
mod bench {
    use super::*;
    use harness_protocol::Msg;

    #[test]
    #[ignore]
    fn bench_save_and_list() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let body = "let token_count = request.auth_header.len(); // key lookup\n".repeat(40);
        let mut messages = Vec::new();
        let mut per_turn = Vec::new();
        for turn in 0..100 {
            messages.push(Msg::User { text: format!("prompt {turn}\n{body}") });
            messages.push(Msg::ToolResult { id: format!("c{turn}"), output: body.clone() });
            let start = std::time::Instant::now();
            harness_core::history::save_in(home.path(), cwd.path(), "abc-000001", "m", &messages).unwrap();
            per_turn.push(start.elapsed().as_secs_f64() * 1e3);
        }
        for i in 2..=50 {
            harness_core::history::save_in(home.path(), cwd.path(), &format!("abc-{i:06}"), "m", &messages[..20]).unwrap();
        }
        let start = std::time::Instant::now();
        let listed = list_in(home.path(), cwd.path());
        let list_ms = start.elapsed().as_secs_f64() * 1e3;
        println!(
            "BENCH history save: turn 1 {:.2}ms, turn 100 ({} msgs, {}KB) {:.2}ms | list {} sessions {:.2}ms",
            per_turn[0],
            messages.len(),
            messages.len() * body.len() / 1024,
            per_turn[99],
            listed.len(),
            list_ms
        );
    }
}
