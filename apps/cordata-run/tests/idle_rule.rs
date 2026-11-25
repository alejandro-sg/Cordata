//! R4 gate: the idle decision as a pure function of run states, attached clients and time. An executing run always
//! keeps the box up; a parked run does for 30 minutes; then 15 idle minutes stop it.

use cordata_run::idle::{EXECUTING, Idle, IdleConfig, RunView, decide, fresh_since_boot, run_view};

const NOW: f64 = 1_700_010_000.0;
const MIN: f64 = 60.0;

fn run(state: &str, parked_since: Option<f64>) -> RunView {
    RunView { run_id: format!("r-{state}"), state: state.into(), parked_since }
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
    assert_eq!(run_view(&record), RunView { run_id: "r-1".into(), state: "execute".into(), parked_since: Some(5.0) }, "the newest park counts");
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
    assert!(std::fs::read_to_string(user.join("cordata-run@.service")).unwrap().contains("resume %i --foreground"));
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
