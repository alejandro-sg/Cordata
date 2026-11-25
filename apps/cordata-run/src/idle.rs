//! The box's idle stop (harness RFC R4). A root timer asks `cordata-run idle-check --decide-only` every minute (as uid
//! `cordata`) and powers the box off only when it exits 0; an EC2 stop, so the box bills its disk alone.
//!
//! The rule, a pure function of run states, attached clients and time ([`decide`]):
//! * a run that is executing keeps the box up, always;
//! * so does an attached client (`cordata attach`) that was active in the last [`ATTACH_ACTIVE_S`] (a terminal left
//!   open on a finished run does not keep the box billing);
//! * a run whose runner process is gone (it crashed and systemd gave up) is idle: it resumes on the next wake. A run
//!   with no runner record at all stays busy (fail closed);
//! * a run that recorded no progress for [`MAX_UNREPORTED_BUSY_S`] stops keeping the box up, whatever its runner (a
//!   hung worker behind a live runner must not bill forever); it resumes on the next wake;
//! * a run parked on a question counts as executing for its first `parked_min` minutes, then as idle;
//! * paused runs, runs to review and runs waiting for secrets are idle;
//! * once nothing keeps it up for `idle_min` minutes, the box stops.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use harness_protocol::RunState;

/// States in which a run is working.
pub const EXECUTING: [&str; 7] = ["research", "plan", "execute", "synthesize", "harden", "audit", "conformance"];
/// The only states that have not ended and are idle. Any other state (an unknown or newer one, or none) keeps the box
/// up: fail closed.
pub const IDLE_STATES: [&str; 3] = ["paused", "to_review", "awaiting_secrets"];
/// Step states in which nothing is running.
const QUIET_STEPS: [&str; 6] = ["completed", "skipped", "failed", "cancelled", "blocked", "pending"];
/// Standing cost limit: a non-idle run whose record shows no progress for 4 h (or no time at all) stops keeping the box
/// up, whether or not its runner is alive.
pub const MAX_UNREPORTED_BUSY_S: f64 = 4.0 * 3600.0;

#[derive(Debug, Clone, PartialEq)]
pub struct RunView {
    pub run_id: String,
    pub state: String,
    /// When a step began waiting on the person (unix seconds), if one does.
    pub parked_since: Option<f64>,
    /// Is the run's runner process alive? `None`: no runner record (then the run counts as busy until [`MAX_UNREPORTED_BUSY_S`]).
    pub runner_alive: Option<bool>,
    /// Its last recorded progress (unix seconds): the record's update or a step's last event, whichever is newer.
    pub updated_at: Option<f64>,
}

/// How long after its last input an attached client still keeps the box up.
pub const ATTACH_ACTIVE_S: f64 = 30.0 * 60.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct IdleConfig {
    pub idle_min: f64,
    pub parked_min: f64,
}

impl Default for IdleConfig {
    fn default() -> Self {
        Self { idle_min: 15.0, parked_min: 30.0 }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Idle {
    /// Something keeps the box up; why.
    Busy(String),
    /// Idle since `since`; it stops once `idle_min` has passed.
    Waiting { since: f64, stop_in_s: f64 },
    Stop,
}

/// The decision. `last_busy` is when the box was last seen busy (the check records it); `None` the first time.
pub fn decide(runs: &[RunView], attached: usize, last_busy: Option<f64>, now: f64, cfg: IdleConfig) -> Idle {
    let mut idle_since = last_busy.unwrap_or(now);
    for run in runs.iter().filter(|r| !RunState::is_terminal_str(&r.state)) {
        if IDLE_STATES.contains(&run.state.as_str()) {
            continue;
        }
        if run.runner_alive == Some(false) {
            // Crashed and not restarted: nothing is working; it resumes on the next wake.
            continue;
        }
        if run.updated_at.is_none_or(|u| now - u >= MAX_UNREPORTED_BUSY_S) {
            // No progress for 4 h (or none recorded): a bounded cost cap, even behind a live runner.
            continue;
        }
        match run.parked_since {
            None => return Idle::Busy(format!("{} is {}", run.run_id, run.state)),
            Some(since) if now - since < cfg.parked_min * 60.0 => return Idle::Busy(format!("{} is parked on a question for {:.0} min", run.run_id, (now - since) / 60.0)),
            // Parked long enough: idle from the moment the parked grace ran out.
            Some(since) => idle_since = idle_since.max(since + cfg.parked_min * 60.0),
        }
    }
    if attached > 0 {
        return Idle::Busy(format!("{attached} client(s) attached"));
    }
    let left = cfg.idle_min * 60.0 - (now - idle_since);
    if left <= 0.0 { Idle::Stop } else { Idle::Waiting { since: idle_since, stop_in_s: left } }
}

/// `<home>/remote`: the idle check's own state.
fn state_dir(home: &Path) -> PathBuf {
    home.join("remote")
}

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

/// An attached client, for as long as it lives: a marker file named by the attaching process's pid.
pub struct AttachMarker(Option<PathBuf>);

impl AttachMarker {
    pub fn new(home: &Path) -> Self {
        let dir = state_dir(home).join("attached");
        let path = dir.join(std::process::id().to_string());
        let made = write_atomic_0600(&path, b"");
        Self(made.ok().map(|()| path))
    }

    /// The marker's file, to [`touch`] when the client sends something.
    pub fn path(&self) -> Option<PathBuf> {
        self.0.clone()
    }
}

impl Drop for AttachMarker {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// The client did something: its marker's time moves to now.
pub fn touch(path: &Path) {
    use std::os::unix::fs::OpenOptionsExt as _;
    if let Ok(file) = std::fs::OpenOptions::new().write(true).custom_flags(libc::O_NOFOLLOW).open(path) {
        let _ = file.set_modified(std::time::SystemTime::now());
    }
}

/// Attached clients that keep the box up: their process still runs and they were active in the last `active_s`.
/// A dead client's marker is removed.
pub fn attached_active(home: &Path, active_s: f64) -> usize {
    let Ok(entries) = std::fs::read_dir(state_dir(home).join("attached")) else { return 0 };
    entries
        .flatten()
        .filter(|e| {
            if !alive_pid(e.file_name().to_str().and_then(|n| n.parse().ok())) {
                let _ = std::fs::remove_file(e.path());
                return false;
            }
            let age = e.metadata().and_then(|m| m.modified()).ok().and_then(|m| m.elapsed().ok()).map_or(0.0, |d| d.as_secs_f64());
            age < active_s
        })
        .count()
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

/// A run as the check sees it, from its stored record: its state and, when a step is parked on a question, when it
/// began waiting (the step's last event, else the record's last update).
pub fn run_view(record: &serde_json::Value) -> RunView {
    let record_at = record["updated_at"]
        .as_f64()
        .or_else(|| record["updated"].as_f64())
        .or_else(|| record["created_at"].as_f64())
        .or_else(|| record["created"].as_f64());
    let steps: Vec<&serde_json::Value> = record.pointer("/plan/steps").and_then(serde_json::Value::as_array).into_iter().flatten().collect();
    // Progress is the newest of the record's update and any step's last event.
    let updated_at = steps.iter().filter_map(|s| s["last_event_at"].as_f64()).chain(record_at).reduce(f64::max);
    // Parked only when nothing else runs: a step that asked, beside siblings still working, parks nothing.
    let something_runs = steps.iter().any(|s| !QUIET_STEPS.contains(&s["status"].as_str().unwrap_or("unknown")));
    let parked_since = if something_runs {
        None
    } else {
        // The newest park: the run is idle only once its latest question has waited its grace.
        steps.iter().filter(|s| s["status"] == "blocked").map(|s| s["last_event_at"].as_f64().or(record_at).unwrap_or(0.0)).reduce(f64::max)
    };
    RunView {
        run_id: record["run_id"].as_str().unwrap_or_default().to_owned(),
        state: record["state"].as_str().unwrap_or_default().to_owned(),
        parked_since,
        runner_alive: None,
        updated_at,
    }
}

/// `cordata-run idle-check [--idle-min N] [--parked-min N] [--decide-only]`: exit 0 when the box should stop.
pub fn idle_check_cmd(cfg: IdleConfig) -> i32 {
    let environ = harness_security::env::vars();
    let home = crate::cli::cordata_home(&environ);
    // Cannot see the runs: never stop on a guess.
    let Ok(ledger) = cordata_quota::Ledger::open_default(Vec::new()) else {
        eprintln!("idle: cannot read the runs; staying up");
        return 1;
    };
    // Every run, read strictly: a listing or a record that fails to read means stay up, never "no runs".
    let runs = match all_runs(ledger.store(), &home) {
        Ok(runs) => runs,
        Err(e) => {
            eprintln!("idle: {e}; staying up");
            return 1;
        }
    };
    let now = harness_checkpoints::now();
    let last_file = state_dir(&home).join("last-busy");
    // A time from before this boot means nothing: the clock starts again at the first check after a wake.
    let last_busy = fresh_since_boot(std::fs::read_to_string(&last_file).ok().and_then(|t| t.trim().parse::<f64>().ok()), boot_time());
    let decision = decide(&runs, attached_active(&home, ATTACH_ACTIVE_S), last_busy, now, cfg);
    let record = |at: f64| {
        let _ = write_atomic_0600(&last_file, format!("{at}\n").as_bytes());
    };
    match &decision {
        Idle::Busy(why) => {
            record(now);
            eprintln!("idle: busy ({why})");
            1
        }
        Idle::Waiting { since, stop_in_s } => {
            if last_busy.is_none() {
                record(*since);
            }
            eprintln!("idle: idle, stopping in {:.0} min", stop_in_s / 60.0);
            1
        }
        Idle::Stop => {
            eprintln!("idle: idle for {:.0} min; the box may stop", cfg.idle_min);
            0
        }
    }
}

/// `cordata-run install-box --idle-min N --system-dir DIR --user-dir DIR`: the units a box runs, written once at first
/// boot (as root, into the given folders; nothing is read from the environment).
pub fn install_box_cmd(idle_min: u32, system_dir: &Path, user_dir: &Path, cordata_run: &str) -> i32 {
    let files = [
        (user_dir.join("cordata-run@.service"), remote_ssh::units::run_unit(cordata_run)),
        (user_dir.join("cordata-remote.target"), remote_ssh::units::target()),
        (system_dir.join("cordata-idle.service"), remote_ssh::units::idle_service(cordata_run, idle_min)),
        (system_dir.join("cordata-idle.timer"), remote_ssh::units::idle_timer()),
    ];
    for (path, text) in files {
        if let Err(e) = path.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|()| std::fs::write(&path, text)) {
            eprintln!("{}: {e}", path.display());
            return 1;
        }
    }
    0
}

fn all_runs(store: &dyn harness_store::RunStore, home: &Path) -> Result<Vec<RunView>, String> {
    let ids = store.list_runs().map_err(|e| format!("cannot list runs: {e}"))?;
    ids.iter()
        .map(|id| {
            let v = store.load_run(id).map_err(|e| format!("cannot read run {id}: {e}"))?;
            let mut view = run_view(&v.record);
            // Skip filesystem lock probes for terminal and idle runs that `decide` ignores.
            if !RunState::is_terminal_str(&view.state) && !IDLE_STATES.contains(&view.state.as_str()) {
                view.runner_alive = runner_alive(home, id);
            }
            Ok(view)
        })
        .collect()
}

/// `last_busy`, unless it is from before `boot` (or there is no boot time: then it is kept).
pub fn fresh_since_boot(last_busy: Option<f64>, boot: Option<f64>) -> Option<f64> {
    last_busy.filter(|t| boot.is_none_or(|b| *t >= b))
}

/// When this machine booted (Linux `/proc/stat` `btime`), if known.
fn boot_time() -> Option<f64> {
    std::fs::read_to_string("/proc/stat").ok()?.lines().find_map(|l| l.strip_prefix("btime ")?.trim().parse().ok())
}
