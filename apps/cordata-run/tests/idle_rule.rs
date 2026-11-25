//! R4 gate: the idle decision as a pure function of run states, attached clients and time. An executing run always
//! keeps the box up; a parked run does for 30 minutes; then 15 idle minutes stop it.

use cordata_run::idle::{EXECUTING, Idle, IdleConfig, MAX_UNREPORTED_BUSY_S, RunView, decide, fresh_since_boot, run_view};

const NOW: f64 = 1_700_010_000.0;
const MIN: f64 = 60.0;

fn run(state: &str, parked_since: Option<f64>) -> RunView {
    RunView { run_id: format!("r-{state}"), state: state.into(), parked_since, runner_alive: None, updated_at: Some(NOW) }
}

fn cfg() -> IdleConfig {
    IdleConfig::default()
}

#[test]
fn an_executing_run_or_an_attached_client_keeps_the_box_up_at_any_age() {
    for state in EXECUTING {
        assert!(matches!(decide(&[run(state, None)], 0, Some(NOW - 1000.0 * MIN), NOW, cfg()), Idle::Busy(_)), "{state}");
    }
    assert!(matches!(decide(&[], 1, Some(NOW - 1000.0 * MIN), NOW, cfg()), Idle::Busy(why) if why.contains("attached")));
}

#[test]
fn fifteen_idle_minutes_stop_the_box() {
    let ended = [run("done", None), run("failed", None), run("paused", None), run("to_review", None), run("awaiting_secrets", None)];
    assert!(matches!(decide(&ended, 0, Some(NOW - 14.0 * MIN), NOW, cfg()), Idle::Waiting { stop_in_s, .. } if (stop_in_s - MIN).abs() < 1e-6));
    assert_eq!(decide(&ended, 0, Some(NOW - 15.0 * MIN), NOW, cfg()), Idle::Stop);
    assert!(matches!(decide(&[], 0, None, NOW, cfg()), Idle::Waiting { since, .. } if since == NOW), "the first check starts the clock");
}

#[test]
fn a_parked_run_counts_for_thirty_minutes_then_as_idle() {
    let parked = |mins: f64| [run("execute", Some(NOW - mins * MIN))];
    assert!(matches!(decide(&parked(29.0), 0, Some(NOW - 100.0 * MIN), NOW, cfg()), Idle::Busy(why) if why.contains("parked")));
    // Parked 40 min: idle since its grace ran out 10 min ago; 5 more to go.
    assert!(matches!(decide(&parked(40.0), 0, Some(NOW - 100.0 * MIN), NOW, cfg()), Idle::Waiting { stop_in_s, .. } if (stop_in_s - 5.0 * MIN).abs() < 1e-6));
    assert_eq!(decide(&parked(45.0), 0, Some(NOW - 100.0 * MIN), NOW, cfg()), Idle::Stop);
    // A parked run next to a working one: the working one wins.
    assert!(matches!(decide(&[parked(45.0)[0].clone(), run("execute", None)], 0, None, NOW, cfg()), Idle::Busy(_)));
}

#[test]
fn a_run_record_gives_its_state_and_when_it_parked() {
    let record = serde_json::json!({"run_id": "r-1", "state": "execute", "updated": 5.0, "plan": {"steps": [
        {"step_id": "s1", "status": "completed", "last_event_at": 1.0},
        {"step_id": "s2", "status": "blocked", "last_event_at": 3.0},
        {"step_id": "s3", "status": "blocked"}
    ]}});
    assert_eq!(
        run_view(&record),
        RunView { run_id: "r-1".into(), state: "execute".into(), parked_since: Some(5.0), runner_alive: None, updated_at: Some(5.0) },
        "the newest park counts"
    );
    // A step that asked, beside a sibling still working: nothing is parked.
    let sibling = serde_json::json!({"run_id": "r-3", "state": "execute", "plan": {"steps": [
        {"step_id": "s1", "status": "blocked", "last_event_at": 1.0}, {"step_id": "s2", "status": "running"}
    ]}});
    assert_eq!(run_view(&sibling).parked_since, None);
    let working = serde_json::json!({"run_id": "r-2", "state": "execute", "plan": {"steps": [{"step_id": "s1", "status": "running"}]}});
    assert_eq!(run_view(&working).parked_since, None);
}

/// First boot writes the units; the root timer powers off only when the rule, run as uid cordata, says so.
#[test]
fn install_box_writes_the_units() {
    let dir = tempfile::tempdir().unwrap();
    let (system, user) = (dir.path().join("system"), dir.path().join("user"));
    assert_eq!(cordata_run::idle::install_box_cmd(15, &system, &user, "/usr/local/bin/cordata-run"), 0);
    let service = std::fs::read_to_string(system.join("cordata-idle.service")).unwrap();
    assert!(service.contains("runuser -u cordata -- /usr/local/bin/cordata-run idle-check --idle-min 15 --decide-only && systemctl poweroff"), "{service}");
    assert!(std::fs::read_to_string(system.join("cordata-idle.timer")).unwrap().contains("OnUnitActiveSec=1min"));
    let unit = std::fs::read_to_string(user.join("cordata-run@.service")).unwrap();
    assert!(unit.contains("resume %i --foreground"));
    // RuntimeMaxSec counts as a failure, so Restart=on-failure would restart the run every time: never a cap.
    assert!(!unit.contains("RuntimeMaxSec"), "{unit}");
    assert!(user.join("cordata-remote.target").exists());
}

/// Fail closed: a state the rule does not know keeps the box up; a last-busy time from before this boot is ignored.
#[test]
fn unknown_states_keep_the_box_up_and_old_times_are_forgotten() {
    for state in ["", "verify", "some_new_state"] {
        assert!(matches!(decide(&[run(state, None)], 0, Some(NOW - 1000.0 * MIN), NOW, cfg()), Idle::Busy(_)), "{state:?}");
    }
    assert_eq!(fresh_since_boot(Some(100.0), Some(200.0)), None, "busy before this boot: the clock starts again");
    assert_eq!(fresh_since_boot(Some(300.0), Some(200.0)), Some(300.0));
    assert_eq!(fresh_since_boot(Some(100.0), None), Some(100.0));
}

/// Cost rule: a run whose runner crashed is idle (it resumes on the next wake); a run with no runner record stays busy
/// until `MAX_UNREPORTED_BUSY_S`. Dropping `RunnerMarker` without `finish` keeps `runner.pid` so crashes stay visible.
#[test]
fn a_crashed_runner_does_not_keep_the_box_up() {
    let crashed = RunView { runner_alive: Some(false), ..run("execute", None) };
    assert_eq!(decide(&[crashed], 0, Some(NOW - 15.0 * MIN), NOW, cfg()), Idle::Stop);
    let alive = RunView { runner_alive: Some(true), ..run("execute", None) };
    assert!(matches!(decide(&[alive], 0, Some(NOW - 15.0 * MIN), NOW, cfg()), Idle::Busy(_)));
    assert!(matches!(decide(&[run("execute", None)], 0, Some(NOW - 15.0 * MIN), NOW, cfg()), Idle::Busy(_)), "no record: fail closed");

    let stale = RunView { updated_at: Some(NOW - MAX_UNREPORTED_BUSY_S), ..run("execute", None) };
    assert_eq!(decide(std::slice::from_ref(&stale), 0, Some(NOW - 15.0 * MIN), NOW, cfg()), Idle::Stop, "stale run without runner record stops billing");
    let hung = RunView { runner_alive: Some(true), ..stale };
    assert_eq!(decide(&[hung], 0, Some(NOW - 15.0 * MIN), NOW, cfg()), Idle::Stop, "a live runner with no progress for 4 h stops billing too");
    let timeless = RunView { updated_at: None, runner_alive: Some(true), ..run("execute", None) };
    assert_eq!(decide(&[timeless], 0, Some(NOW - 15.0 * MIN), NOW, cfg()), Idle::Stop, "no recorded time counts as no progress");

    let dir = tempfile::tempdir().unwrap();
    assert_eq!(cordata_run::idle::runner_alive(dir.path(), "r-1"), None);
    {
        let mut runner = cordata_run::idle::RunnerMarker::new(dir.path(), "r-1");
        assert_eq!(cordata_run::idle::runner_alive(dir.path(), "r-1"), Some(true));
        runner.finish("execute");
        assert_eq!(cordata_run::idle::runner_alive(dir.path(), "r-1"), Some(true), "non-settled finish must not drop marker");
        runner.finish("done");
    }
    assert_eq!(cordata_run::idle::runner_alive(dir.path(), "r-1"), None, "a settled finish removes the record");

    {
        let _crashed = cordata_run::idle::RunnerMarker::new(dir.path(), "r-panic");
    }
    assert!(dir.path().join("orchestrator/r-panic/runner.pid").exists(), "dropping without finish preserves runner.pid");
    assert_eq!(cordata_run::idle::runner_alive(dir.path(), "r-panic"), Some(false), "its lock died with it: crashed, not running");

    let run_dir = dir.path().join("orchestrator/r-2");
    std::fs::create_dir_all(&run_dir).unwrap();
    std::fs::write(run_dir.join("runner.pid"), i32::MAX.to_string()).unwrap();
    assert_eq!(cordata_run::idle::runner_alive(dir.path(), "r-2"), Some(false), "a crash leaves a dead pid");
    std::fs::write(run_dir.join("runner.pid"), std::process::id().to_string()).unwrap();
    assert_eq!(cordata_run::idle::runner_alive(dir.path(), "r-2"), Some(false), "a record with our own pid was left by an earlier process");
    for invalid in ["0", "-1"] {
        std::fs::write(run_dir.join("runner.pid"), invalid).unwrap();
        assert_eq!(cordata_run::idle::runner_alive(dir.path(), "r-2"), Some(false), "non-positive pid {invalid} is not alive");
    }
}

/// Cost rule: an attached client keeps the box up only while it was active recently.
#[test]
fn an_idle_attach_stops_keeping_the_box_up() {
    let dir = tempfile::tempdir().unwrap();
    let marker = cordata_run::idle::AttachMarker::new(dir.path());
    assert_eq!(cordata_run::idle::attached_active(dir.path(), 60.0), 1);
    let path = marker.path().unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    std::fs::OpenOptions::new().write(true).open(&path).unwrap().set_modified(old).unwrap();
    assert_eq!(cordata_run::idle::attached_active(dir.path(), 60.0), 0, "an hour without input no longer counts");
    cordata_run::idle::touch(&path);
    assert_eq!(cordata_run::idle::attached_active(dir.path(), 60.0), 1);
}

/// One runner per run: the lock refuses a second runner while the first lives, and frees itself when it goes, so a
/// recycled pid never counts as a runner.
#[test]
fn a_run_has_one_runner_and_its_lock_dies_with_it() {
    use cordata_run::idle::{NotRunner, RunnerMarker, runner_alive};
    let dir = tempfile::tempdir().unwrap();
    let first = RunnerMarker::acquire(dir.path(), "r-1").expect("first runner");
    assert_eq!(RunnerMarker::acquire(dir.path(), "r-1").err(), Some(NotRunner::AlreadyRunning), "a second resume is refused");
    assert_eq!(runner_alive(dir.path(), "r-1"), Some(true));
    assert_eq!(runner_alive(dir.path(), "r-1"), Some(true), "a probe does not take the lock away");
    drop(first);
    assert_eq!(runner_alive(dir.path(), "r-1"), Some(false), "gone without settling: crashed");
    let mut again = RunnerMarker::acquire(dir.path(), "r-1").expect("the next runner takes over");
    again.finish("paused");
    drop(again);
    assert_eq!(runner_alive(dir.path(), "r-1"), None, "settled: no record");
}

/// A lock that cannot be used (here a planted symlink) refuses the runner instead of letting it run unlocked.
#[test]
fn an_unusable_lock_refuses_rather_than_running_unlocked() {
    use cordata_run::idle::{NotRunner, RunnerMarker};
    let dir = tempfile::tempdir().unwrap();
    let run_dir = cordata_orchestrator::machine::artifacts_dir(dir.path(), "r-2");
    std::fs::create_dir_all(&run_dir).unwrap();
    std::os::unix::fs::symlink(dir.path().join("elsewhere"), run_dir.join("runner.lock")).unwrap();
    assert!(matches!(RunnerMarker::acquire(dir.path(), "r-2"), Err(NotRunner::Unusable(_))));
}

/// Progress is the newest of the record's update and a step's last event.
#[test]
fn a_step_event_counts_as_progress() {
    let record = serde_json::json!({"run_id": "r-1", "state": "execute", "updated": 5.0, "plan": {"steps": [{"step_id": "s1", "status": "running", "last_event_at": 9.0}]}});
    assert_eq!(run_view(&record).updated_at, Some(9.0));
}
