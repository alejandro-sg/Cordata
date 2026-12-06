//! `cordata relay statusline`: Claude Code's `statusLine` command (decision 14).
//!
//! Claude runs it once a session starts and after each assistant message (debounced 300 ms; a newer update cancels a
//! running one), with a JSON document on stdin. This reads `rate_limits` and the session fields only, records the
//! windows as `claude_code` signals, notifies at 80 % and 95 % (decision 13), runs the chained command with the same
//! stdin, and prints its output followed by one segment: `5h 72% ~38m · 7d 41%`. No auth, no model, no network.

use std::collections::BTreeMap;
use std::io::Read as _;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use cordata_quota::Ledger;
use cordata_quota::forecast::{self, Forecast};
use harness_ui_model::Notification;
use serde_json::{Value, json};

use super::{Session, relay_dir};

/// The pool the status line meters.
pub const POOL: &str = "claude_code";
/// Utilization levels that notify, once per window and reset.
pub const LEVELS: [f64; 2] = [0.80, 0.95];
/// A reading equal to the last one is not stored again within this many seconds.
const SAME_READING: f64 = 300.0;
const CHAIN_TIMEOUT: Duration = Duration::from_secs(3);
/// `git rev-parse HEAD` on a session's first update: a stalled folder must not stall the status line.
const GIT_TIMEOUT: Duration = Duration::from_secs(1);
/// The most of a chained command's output the line keeps.
const CHAIN_MAX_BYTES: u64 = 64 << 10;
const MAX_INPUT: u64 = 1 << 20;

/// One window as the segment and the notifications see it.
#[derive(Debug, Clone, PartialEq)]
pub struct Window {
    pub name: String,
    pub utilization: f64,
    pub resets_at: Option<f64>,
    pub forecast: Forecast,
}

fn short(name: &str) -> &str {
    match name {
        "five_hour" => "5h",
        "seven_day" => "7d",
        other => other,
    }
}

/// `5h 72% ~38m · 7d 41%`. Colored at the soft and hard lines.
pub fn segment(windows: &[Window], color: bool) -> String {
    windows
        .iter()
        .map(|w| {
            let pct = (w.utilization * 100.0).round();
            let label = w.forecast.shown(w.utilization);
            let text = if label.is_empty() || label == "steady" { format!("{} {pct}%", short(&w.name)) } else { format!("{} {pct}% {label}", short(&w.name)) };
            let code = if w.utilization >= LEVELS[1] { "31" } else if w.utilization >= LEVELS[0] { "33" } else { "" };
            if color && !code.is_empty() { format!("\x1b[{code}m{text}\x1b[0m") } else { text }
        })
        .collect::<Vec<_>>()
        .join(" · ")
}

/// The notifications still owed: a level a window crossed that `sent` (keyed `window@resets_at`) has not seen.
/// Updates `sent`.
pub fn owed(windows: &[Window], sent: &mut BTreeMap<String, f64>) -> Vec<Notification> {
    let mut out = Vec::new();
    for w in windows {
        let Some(level) = LEVELS.iter().rev().copied().find(|l| w.utilization >= *l) else { continue };
        let key = format!("{}@{}", w.name, w.resets_at.map_or("none".into(), |r| format!("{r:.0}")));
        if sent.get(&key).is_some_and(|s| *s >= level) {
            continue;
        }
        sent.insert(key, level);
        let pct = (w.utilization * 100.0).round();
        let eta = match w.forecast {
            Forecast::Limit { seconds } => format!(", about {} to the limit", forecast::duration(seconds)),
            _ => String::new(),
        };
        let gist = if level >= LEVELS[1] { "Claude is almost out" } else { "Claude is running low" };
        out.push(Notification {
            title: "Cordata".into(),
            body: format!("{gist}: {} window at {pct}%{eta}. `cordata relay` continues this session in agy or grok.", short(&w.name)),
        });
    }
    out
}

fn windows(ledger: &Ledger, quota: &Value, now: f64) -> Vec<Window> {
    let mut out = Vec::new();
    for (name, w) in quota.get("windows").and_then(Value::as_object).into_iter().flatten() {
        let Some(utilization) = w.get("utilization").and_then(Value::as_f64) else { continue };
        let history = ledger.signal_history(POOL, name, now - forecast::HORIZON);
        out.push(Window {
            name: name.clone(),
            utilization,
            resets_at: w.get("resets_at").and_then(Value::as_f64),
            forecast: forecast::forecast(&history, now, 1.0),
        });
    }
    out
}

/// Store the reading unless it repeats the last one (same utilization and reset) within [`SAME_READING`].
fn record(ledger: &Ledger, quota: &Value, now: f64) {
    let fresh = quota.get("windows").and_then(Value::as_object).into_iter().flatten().any(|(name, w)| {
        let last = ledger.signal_history(POOL, name, now - SAME_READING).pop();
        last.is_none_or(|(_, u, r)| Some(u) != w.get("utilization").and_then(Value::as_f64) || r != w.get("resets_at").and_then(Value::as_f64))
    });
    if fresh {
        let _ = ledger.record_signal(POOL, quota);
    }
}

fn touch_session(home: &Path, doc: &Value, now: f64) {
    let Some(id) = doc.get("session_id").and_then(Value::as_str).and_then(super::safe_id) else { return };
    let text = |p: &str| doc.pointer(p).and_then(Value::as_str).unwrap_or("").to_owned();
    let cwd = Some(text("/workspace/current_dir")).filter(|c| !c.is_empty()).unwrap_or_else(|| text("/cwd"));
    let known = super::load_session(home, id);
    if known.is_none() {
        super::prune_sessions(home, super::SESSION_KEEP);
    }
    let mut session = known.unwrap_or_else(|| Session {
        session_id: id.to_owned(),
        first_seen: now,
        base_head: super::git(Path::new(&cwd), &["rev-parse", "HEAD"], GIT_TIMEOUT).map(|h| h.trim().to_owned()),
        ..Default::default()
    });
    session.cwd = cwd;
    session.project_dir = text("/workspace/project_dir");
    session.transcript_path = text("/transcript_path");
    session.model = text("/model/id");
    session.last_seen = now;
    let _ = super::save_session(home, &session);
}

fn load_sent(home: &Path) -> BTreeMap<String, f64> {
    std::fs::read_to_string(relay_dir(home).join("notified.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

/// Forget notifications whose window has reset (`window@resets_at`, `resets_at` before `now`). True if any went.
fn prune_sent(sent: &mut BTreeMap<String, f64>, now: f64) -> bool {
    let before = sent.len();
    sent.retain(|k, _| k.rsplit_once('@').and_then(|(_, r)| r.parse::<f64>().ok()).is_none_or(|r| r >= now));
    sent.len() != before
}

/// An advisory lock on `relay/notified.lock`, held while the guard lives. Tries for at most ~100 ms and then gives
/// up (`None`): the status line never waits on another session.
#[allow(dead_code, reason = "held for its Drop: closing the file releases the lock")]
struct NotifyLock(std::fs::File);

impl NotifyLock {
    fn take(home: &Path) -> Option<Self> {
        use std::os::fd::AsRawFd as _;
        let _ = std::fs::create_dir_all(relay_dir(home));
        let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(relay_dir(home).join("notified.lock")).ok()?;
        for _ in 0..10 {
            // SAFETY: `flock` on a descriptor this `File` owns.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Some(Self(file));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        None
    }
}

/// Read, decide, notify and write `notified.json` under the lock, so two sessions never both notify.
fn notify_owed(home: &Path, windows: &[Window], notifier: &dyn harness_notify::Notifier, now: f64) {
    let Some(_lock) = NotifyLock::take(home) else { return };
    let mut sent = load_sent(home);
    let pruned = prune_sent(&mut sent, now);
    // A reading whose reset is already past (a stale snapshot) owes nothing, and would otherwise be re-notified
    // after every prune.
    let live: Vec<Window> = windows.iter().filter(|w| w.resets_at.is_none_or(|r| r >= now)).cloned().collect();
    let notes = owed(&live, &mut sent);
    for n in &notes {
        notifier.notify(n);
    }
    if pruned || !notes.is_empty() {
        let _ = super::write_atomic(&relay_dir(home).join("notified.json"), &serde_json::to_vec(&json!(sent)).expect("serializes"));
    }
}

/// The chained status-line command `install` kept (`chain.json`), if any.
pub fn chain_command(home: &Path) -> Option<String> {
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(relay_dir(home).join("chain.json")).ok()?).ok()?;
    doc.get("command").and_then(Value::as_str).filter(|c| !c.trim().is_empty()).map(str::to_owned)
}

/// Run the chained command with the same stdin; its stdout, or "" on failure or after [`CHAIN_TIMEOUT`]. Bounded by
/// `proc::run`: its own process group, stdin written apart, a grandchild holding the pipe cannot hold the line.
fn run_chain(command: &str, input: &str) -> String {
    crate::proc::run(Command::new("/bin/sh").args(["-c", command]), Some(input.as_bytes().to_vec()), CHAIN_TIMEOUT, CHAIN_MAX_BYTES).unwrap_or_default()
}

/// Everything the status line does for one stdin document. Returns what to print.
pub fn render(input: &str, home: &Path, ledger: Option<&Ledger>, notifier: &dyn harness_notify::Notifier, color: bool) -> String {
    let chained = chain_command(home).map(|c| run_chain(&c, input)).unwrap_or_default();
    let chained = chained.trim_end();
    let Ok(doc) = serde_json::from_str::<Value>(input) else { return chained.to_owned() };
    let now = ledger.map_or_else(harness_checkpoints::now, Ledger::now);
    touch_session(home, &doc, now);
    let Some((ledger, quota)) = ledger.zip(cordata_quota::signals::claude_statusline(&doc)) else { return chained.to_owned() };
    record(ledger, &quota, now);
    let windows = windows(ledger, &quota, now);
    notify_owed(home, &windows, notifier, now);
    let ours = segment(&windows, color);
    match (chained.is_empty(), ours.is_empty()) {
        (true, _) => ours,
        (false, true) => chained.to_owned(),
        (false, false) => format!("{chained}  {ours}"),
    }
}

/// The command's entry: stdin in, one status line out. Never fails: a status line that errors goes blank.
pub fn main(home: &Path) -> i32 {
    let mut input = String::new();
    let _ = std::io::stdin().take(MAX_INPUT).read_to_string(&mut input);
    let ledger = Ledger::open_default(Vec::new()).ok();
    let text = render(&input, home, ledger.as_ref(), &harness_notify::Auto, true);
    if !text.is_empty() {
        println!("{text}");
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Caught(Mutex<Vec<Notification>>);
    impl harness_notify::Notifier for Caught {
        fn notify(&self, n: &Notification) -> harness_notify::Outcome {
            self.0.lock().unwrap().push(n.clone());
            harness_notify::Outcome::Posted
        }
    }

    fn doc(pct: f64, session: &str, cwd: &str) -> String {
        json!({"session_id": session, "transcript_path": "/nowhere.jsonl", "model": {"id": "claude-opus-5-5"},
               "workspace": {"current_dir": cwd, "project_dir": cwd},
               "rate_limits": {"five_hour": {"used_percentage": pct, "resets_at": 1_000_000.0}}})
        .to_string()
    }

    #[test]
    fn records_forecasts_and_notifies_once_per_level() {
        let home = tempfile::tempdir().unwrap();
        let db = tempfile::tempdir().unwrap();
        let clock = std::sync::Arc::new(Mutex::new(900_000.0));
        let c = clock.clone();
        let ledger = Ledger::open(&db.path().join("q.db"), Vec::new()).unwrap().with_clock(move || *c.lock().unwrap());
        let caught = Caught::default();
        let cwd = home.path().to_string_lossy().into_owned();
        let mut last = String::new();
        // 1 % a minute from 70 % to 85 %.
        for i in 0..16 {
            *clock.lock().unwrap() = 900_000.0 + 60.0 * i as f64;
            last = render(&doc(70.0 + i as f64, "s1", &cwd), home.path(), Some(&ledger), &caught, false);
        }
        assert_eq!(last, "5h 85% ~15m");
        let notes = caught.0.lock().unwrap().clone();
        assert_eq!(notes.len(), 1, "80 % once, not on every update");
        assert!(notes[0].body.contains("cordata relay"), "{}", notes[0].body);
        // 95 % notifies again; a repeat does not.
        render(&doc(96.0, "s1", &cwd), home.path(), Some(&ledger), &caught, false);
        render(&doc(96.0, "s1", &cwd), home.path(), Some(&ledger), &caught, false);
        assert_eq!(caught.0.lock().unwrap().len(), 2);
        let session = super::super::load_session(home.path(), "s1").unwrap();
        assert_eq!((session.cwd.as_str(), session.model.as_str()), (cwd.as_str(), "claude-opus-5-5"));
        assert_eq!(session.first_seen, 900_000.0);
    }

    #[test]
    fn reset_windows_are_forgotten() {
        let mut sent = BTreeMap::from([("five_hour@100".to_owned(), 0.8), ("five_hour@900".to_owned(), 0.8), ("seven_day@none".to_owned(), 0.8)]);
        assert!(prune_sent(&mut sent, 500.0));
        assert_eq!(sent.keys().map(String::as_str).collect::<Vec<_>>(), ["five_hour@900", "seven_day@none"]);
        assert!(!prune_sent(&mut sent, 500.0));
    }

    #[test]
    fn a_stale_reading_past_its_reset_is_not_renotified_every_update() {
        let home = tempfile::tempdir().unwrap();
        let w = [Window { name: "five_hour".into(), utilization: 0.9, resets_at: Some(100.0), forecast: Forecast::Steady }];
        let caught = Caught::default();
        for _ in 0..3 {
            notify_owed(home.path(), &w, &caught, 500.0);
        }
        assert!(caught.0.lock().unwrap().is_empty(), "a window that already reset owes nothing");
    }

    #[test]
    fn a_held_lock_skips_the_notification_without_blocking() {
        let home = tempfile::tempdir().unwrap();
        let w = [Window { name: "five_hour".into(), utilization: 0.9, resets_at: Some(1e6), forecast: Forecast::Steady }];
        let held = NotifyLock::take(home.path()).expect("free lock");
        assert!(NotifyLock::take(home.path()).is_none(), "second taker gives up");
        let caught = Caught::default();
        let start = std::time::Instant::now();
        notify_owed(home.path(), &w, &caught, 0.0);
        assert!(start.elapsed() < Duration::from_secs(1));
        assert!(caught.0.lock().unwrap().is_empty());
        drop(held);
        notify_owed(home.path(), &w, &caught, 0.0);
        notify_owed(home.path(), &w, &caught, 0.0);
        assert_eq!(caught.0.lock().unwrap().len(), 1, "once the lock is free, one notice, then none");
    }

    #[test]
    fn no_rate_limits_means_no_segment_and_no_reading() {
        let home = tempfile::tempdir().unwrap();
        let db = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(&db.path().join("q.db"), Vec::new()).unwrap();
        let out = render(&json!({"session_id": "s2"}).to_string(), home.path(), Some(&ledger), &harness_notify::Silent, false);
        assert_eq!(out, "");
        assert!(ledger.signal_history(POOL, "five_hour", 0.0).is_empty());
        assert_eq!(render("not json", home.path(), Some(&ledger), &harness_notify::Silent, false), "");
    }

    #[test]
    fn the_chained_command_runs_first_with_the_same_stdin() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(relay_dir(home.path())).unwrap();
        std::fs::write(relay_dir(home.path()).join("chain.json"), json!({"command": "printf '[badge] '; wc -c | tr -d ' '"}).to_string()).unwrap();
        let input = json!({"session_id": "s3"}).to_string();
        let out = render(&input, home.path(), None, &harness_notify::Silent, false);
        assert_eq!(out, format!("[badge] {}", input.len()));
    }

    #[test]
    fn a_chain_that_backgrounds_a_child_cannot_hang_the_line() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(relay_dir(home.path())).unwrap();
        std::fs::write(relay_dir(home.path()).join("chain.json"), json!({"command": "sleep 30 & printf badge"}).to_string()).unwrap();
        let started = std::time::Instant::now();
        let out = render(&json!({"session_id": "s4"}).to_string(), home.path(), None, &harness_notify::Silent, false);
        assert_eq!(out, "");
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    }

    #[test]
    fn the_segment_colors_at_the_lines() {
        let w = |u: f64| Window { name: "five_hour".into(), utilization: u, resets_at: None, forecast: Forecast::Unknown };
        assert_eq!(segment(&[w(0.5)], true), "5h 50%");
        assert_eq!(segment(&[w(0.85)], true), "\x1b[33m5h 85%\x1b[0m");
        assert_eq!(segment(&[w(0.97)], true), "\x1b[31m5h 97%\x1b[0m");
    }
}
