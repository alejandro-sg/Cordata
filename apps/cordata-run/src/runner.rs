//! A run's runner: the lock that makes one process drive a run ([`RunnerMarker`]) and the probe that says whether a
//! run's runner is alive ([`runner_alive`]), for `status`, `board`, `review` and `reject`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use harness_protocol::RunState;

/// States in which a run is working.
pub const EXECUTING: [&str; 7] = ["research", "plan", "execute", "synthesize", "harden", "audit", "conformance"];
/// States that have not ended but where nothing runs: a runner that settles here removes its `runner.pid`.
pub const IDLE_STATES: [&str; 3] = ["paused", "to_review", "awaiting_secrets"];

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn write_atomic_0600(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    let parent = path.parent().ok_or_else(|| std::io::Error::other("missing parent directory"))?;
    std::fs::create_dir_all(parent)?;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("marker");
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{name}.{}.{seq}.tmp", std::process::id()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true).mode(0o600);
    let res = (|| {
        let mut f = opts.open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_data()?;
        drop(f);
        std::fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// Signal 0: is there such a process (ours)?
fn alive_pid(pid: Option<i32>) -> bool {
    // SAFETY: signal 0 checks for the process and sends nothing.
    pid.is_some_and(|p| p > 0 && unsafe { libc::kill(p, 0) } == 0)
}

/// A run's runner, for as long as it runs: an exclusive `flock` on `<run folder>/runner.lock`, held by the open file
/// for the life of the process (the kernel drops it when the process dies, however it dies, so a recycled pid can never
/// look like a live runner), and `<run folder>/runner.pid` for people. Only [`Self::finish`] removes `runner.pid`, once
/// the run settles into a terminal or idle state; a runner that died otherwise leaves it, so the crash stays visible.
pub struct RunnerMarker {
    pid: Option<PathBuf>,
    _lock: Option<std::fs::File>,
}

/// Why [`RunnerMarker::acquire`] refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotRunner {
    /// Another process holds the run's lock.
    AlreadyRunning,
    /// The lock file cannot be opened or locked (a symlink, no permission): refused rather than run unlocked.
    Unusable(String),
}

fn open_lock(path: &Path, create: bool) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    if create {
        opts.write(true).create(true).truncate(false).mode(0o600);
    }
    opts.open(path)
}

/// Try a non-blocking `flock` (`LOCK_EX` to take ownership, `LOCK_SH` to probe): `Ok(true)` taken, `Ok(false)` held.
fn try_lock(file: &std::fs::File, op: libc::c_int) -> std::io::Result<bool> {
    use std::os::fd::AsRawFd as _;
    // SAFETY: flock on a descriptor this function borrows; it changes only the lock.
    if unsafe { libc::flock(file.as_raw_fd(), op | libc::LOCK_NB) } == 0 {
        return Ok(true);
    }
    let e = std::io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::EWOULDBLOCK) { Ok(false) } else { Err(e) }
}

impl RunnerMarker {
    /// Become `run_id`'s runner, or refuse when another live process is. A probe ([`runner_alive`]) holds a shared lock
    /// for an instant, so a few short retries ride over it.
    pub fn acquire(home: &Path, run_id: &str) -> Result<Self, NotRunner> {
        let dir = cordata_orchestrator::machine::artifacts_dir(home, run_id);
        let _ = std::fs::create_dir_all(&dir);
        let unusable = |e: std::io::Error| NotRunner::Unusable(format!("{}: {e}", dir.join("runner.lock").display()));
        let file = open_lock(&dir.join("runner.lock"), true).map_err(unusable)?;
        let mut held = None;
        for attempt in 0..5 {
            match try_lock(&file, libc::LOCK_EX) {
                Ok(true) => {
                    held = Some(true);
                    break;
                }
                Ok(false) if attempt < 4 => std::thread::sleep(std::time::Duration::from_millis(50)),
                Ok(false) => held = Some(false),
                // A filesystem without locks: fall back to the pid record alone.
                Err(e) if matches!(e.raw_os_error(), Some(libc::ENOLCK | libc::EOPNOTSUPP)) => break,
                Err(e) => return Err(unusable(e)),
            }
        }
        let lock = match held {
            Some(false) => return Err(NotRunner::AlreadyRunning),
            Some(true) => Some(file),
            None => None,
        };
        let path = dir.join("runner.pid");
        let made = write_atomic_0600(&path, std::process::id().to_string().as_bytes());
        Ok(Self { pid: made.ok().map(|()| path), _lock: lock })
    }

    /// Like [`Self::acquire`] for a new run (its id is fresh, so nobody else holds it); returns an empty marker if the
    /// lock file cannot be acquired.
    pub fn new(home: &Path, run_id: &str) -> Self {
        Self::acquire(home, run_id).unwrap_or_else(|_| Self { pid: None, _lock: None })
    }

    /// Remove `runner.pid` only when the run settled into a terminal or idle state.
    pub fn finish(&mut self, state: &str) {
        if (RunState::is_terminal_str(state) || IDLE_STATES.contains(&state))
            && let Some(path) = self.pid.take()
        {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Is `run_id`'s runner alive? `None` when it left no record (it settled, or an older run, or one started elsewhere).
/// With a `runner.lock`, a shared probe decides without contending with other probes; only an older run without one
/// falls back to its pid.
pub fn runner_alive(home: &Path, run_id: &str) -> Option<bool> {
    let dir = cordata_orchestrator::machine::artifacts_dir(home, run_id);
    let has_pid = dir.join("runner.pid").exists();
    if let Ok(file) = open_lock(&dir.join("runner.lock"), false) {
        match try_lock(&file, libc::LOCK_SH) {
            Ok(false) => return Some(true),
            // Free: nobody holds the exclusive lock. Dropping `file` releases the probe's shared lock at once.
            Ok(true) => return has_pid.then_some(false),
            Err(_) => {}
        }
    }
    legacy_pid_alive(&dir)
}

fn legacy_pid_alive(dir: &Path) -> Option<bool> {
    let text = std::fs::read_to_string(dir.join("runner.pid")).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let pid: i32 = trimmed.parse().ok()?;
    if pid <= 0 || pid == std::process::id() as i32 {
        // Our own pid is a record left by an earlier process that had it, never a live runner.
        return Some(false);
    }
    if !alive_pid(Some(pid)) {
        return Some(false);
    }
    #[cfg(target_os = "linux")]
    if let Ok(comm) = std::fs::read_to_string(format!("/proc/{pid}/comm"))
        && !comm.trim().starts_with("cordata")
    {
        return Some(false);
    }
    Some(true)
}
