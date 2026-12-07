//! A worker run's Seatbelt profile, put together: the step's scope ([`crate::scope`]), its own temporary folder, its
//! CLI's own state, the project it was cloned from, and its network route.
//!
//! * **Its own `TMPDIR`.** Each run gets a private `0700` folder under `/private/tmp`, removed when the run ends
//!   ([`run_tmp`]). Sockets in it are reachable (a test's own server), while the shared temporary folders' sockets
//!   stay shut. The folders Cordata makes in the shared temporary roots (other steps' clones, other runs' `TMPDIR`s,
//!   shunt spools) are unwritable but for this run's own ([`sandbox_seatbelt::worker::private_temp_lines`]).
//! * **Its CLI's state, and no other's.** Claude Code's state folders, `~/.claude.json` and the Keychain files are
//!   Claude's workers' alone (`Dialect::state_rules`); agy reopens only its own folder under `~/.gemini`
//!   (`Dialect::home_rules`).
//! * **The project, read-only, from a clone** ([`ClonedFrom`], audit R3).
//! * **The route out**, when the egress enforces one ([`crate::vault::Egress::profile_lines`]).

use std::path::{Path, PathBuf};

use harness_orchestra::worker::{ClonedFrom, TaskPacket};
use sandbox_seatbelt::chat::PrivateTmp;

use crate::cli::Dialect;
use crate::vault::Egress;

/// In a task's extensions: this run's private temporary folder, the worker's `TMPDIR`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunTmp(pub PathBuf);

/// Makes the run's private `TMPDIR` and records it in `task`; the folder is removed when the returned value drops.
/// `None` when it could not be made: the worker then runs with no temporary folder of its own (and no temp sockets).
pub fn run_tmp(task: &mut TaskPacket) -> Option<PrivateTmp> {
    let tmp = PrivateTmp::new()?;
    task.extensions.insert(RunTmp(tmp.path().to_path_buf()));
    Some(tmp)
}

fn real(path: &Path) -> String {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()).to_string_lossy().into_owned()
}

/// The environment that points the CLI and what it runs at the run's folder (`CLAUDE_CODE_TMPDIR` too: Claude Code
/// otherwise keeps its own files in a fixed `/tmp/claude…` that every run would share).
pub fn tmp_env(task: &TaskPacket) -> Vec<(String, String)> {
    let Some(RunTmp(dir)) = task.extensions.get::<RunTmp>() else { return Vec::new() };
    let dir = dir.display().to_string();
    vec![("TMPDIR".into(), dir.clone()), ("CLAUDE_CODE_TMPDIR".into(), dir)]
}

/// The worker's whole profile. `root` is where it runs (the project, or its clone), `writable` the step's scope,
/// `home` the resolved home folder.
pub fn profile(task: &TaskPacket, root: &str, writable: &[String], home: &str, dialect: &dyn Dialect, egress: &dyn Egress) -> String {
    let bus = task.extensions.get::<peer_bus::BusGrant>().map(|b| b.socket.display().to_string());
    let tmp = task.extensions.get::<RunTmp>().map(|t| real(&t.0));
    let cloned = task.extensions.get::<ClonedFrom>();
    // Before the profile's denials, in this order: the temporary folders, the CLI's state, then the scope (which opens
    // the step's files inside its own clone, under a shared temporary root).
    let mut rules = Vec::new();
    if let Some(tmp) = &tmp {
        let mut shared = vec![real(&std::env::temp_dir())];
        shared.extend(cloned.and(Path::new(root).parent()).map(real));
        rules.extend(sandbox_seatbelt::worker::private_temp_lines(tmp, &shared));
    }
    rules.extend(dialect.state_rules(home));
    rules.extend(crate::scope::seatbelt_rules(root, writable));
    let mut profile = sandbox_seatbelt::worker::profile(home, root, &rules, bus.as_deref());
    // Appended last, so they win: the CLI's own reopened state, the route out, the project a clone came from, and the
    // sockets of the run's own temporary folder.
    let route = egress.profile_lines();
    let sockets = if route.is_empty() { Vec::new() } else { sandbox_seatbelt::worker::egress_socket_lines(root, bus.as_deref()) };
    let source = cloned.map(|c| sandbox_seatbelt::worker::source_lines(&c.0.to_string_lossy())).unwrap_or_default();
    let tmp_sockets = tmp.map(|t| sandbox_seatbelt::chat::socket_dir_rule(Path::new(&t)));
    for rule in dialect.home_rules(home).into_iter().chain(route).chain(sockets).chain(source).chain(tmp_sockets) {
        profile.push_str(&rule);
        profile.push('\n');
    }
    profile
}
