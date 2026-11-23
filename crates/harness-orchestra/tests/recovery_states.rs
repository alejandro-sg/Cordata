//! M6b integration test: full recovery state machine from `06-self-healing.md`, legacy state mapping,
//! retries, strongest-worker recoveries, confirmed escalation & cap, run replan cap, and ensure-pattern steps.

use std::sync::atomic::{AtomicUsize, Ordering};

use harness_orchestra::{
    EnsureError, EnsureOutcome, LegacyMapping, RecoveryEvent, RecoveryLimits, RecoveryState, RunReplanGate,
    RunRecord, RunState, StageObservation, StepRecovery, StepStatus, TransitionError, VerifyFailure, ensure_async,
    ensure_recovery_edge, ensure_sync, fast_forward_steps, load_run, reconcile_crashed_on_resume, save_run,
};
use harness_store::{EventLog, JsonStore, StoreError};
use serde_json::json;

#[test]
fn pins_legacy_state_mapping_from_self_healing_doc() {
    let cases = [
        (RecoveryState::Pending, true, StepStatus::Pending, false, StepStatus::Pending, RunState::Execute, false, None),
        (RecoveryState::Running, true, StepStatus::Running, false, StepStatus::Running, RunState::Execute, false, None),
        (RecoveryState::Verifying, true, StepStatus::Running, false, StepStatus::Running, RunState::Execute, false, None),
        (RecoveryState::Escalating, true, StepStatus::Running, false, StepStatus::Running, RunState::Execute, false, None),
        (RecoveryState::Recovering, true, StepStatus::Running, false, StepStatus::Running, RunState::Execute, false, None),
        (RecoveryState::Crashed, true, StepStatus::Running, false, StepStatus::Running, RunState::Execute, false, None),
        (RecoveryState::Reverted, true, StepStatus::Running, false, StepStatus::Running, RunState::Execute, false, None),
        (RecoveryState::AttemptFailed, true, StepStatus::Running, false, StepStatus::Running, RunState::Execute, false, None),
        (RecoveryState::AttemptFailed, false, StepStatus::Running, false, StepStatus::Failed, RunState::Failed, false, None),
        (RecoveryState::Parked, true, StepStatus::Running, false, StepStatus::Blocked, RunState::Execute, true, None),
        (RecoveryState::Paused, true, StepStatus::Running, false, StepStatus::Running, RunState::Paused, false, None),
        (RecoveryState::RolledBack, true, StepStatus::Running, false, StepStatus::Pending, RunState::Paused, false, Some("usage_low")),
        (RecoveryState::Done, true, StepStatus::Running, false, StepStatus::Completed, RunState::Execute, false, None),
        (RecoveryState::Done, true, StepStatus::Running, true, StepStatus::Completed, RunState::Audit, false, None),
        (RecoveryState::NeedsReplan, false, StepStatus::Running, false, StepStatus::Failed, RunState::Failed, false, None),
        (RecoveryState::Cancelled, true, StepStatus::Blocked, false, StepStatus::Blocked, RunState::Cancelled, false, None),
        (RecoveryState::BudgetExhausted, true, StepStatus::Pending, false, StepStatus::Pending, RunState::BudgetExhausted, false, None),
    ];

    for (state, retries_left, last_status, is_last, want_step, want_run, want_needs_you, want_reason) in cases {
        let LegacyMapping {
            step_status,
            run_state,
            emits_needs_you,
            pause_reason,
        } = state.legacy_mapping(retries_left, last_status, is_last);
        assert_eq!(step_status, want_step, "state={state} retries_left={retries_left}");
        assert_eq!(run_state, want_run, "state={state} is_last={is_last}");
        assert_eq!(emits_needs_you, want_needs_you, "state={state}");
        assert_eq!(pause_reason, want_reason, "state={state}");
    }
}

#[test]
fn happy_path_and_terminal_guards() {
    let mut step = StepRecovery::new("s1");
    assert_eq!(step.state, RecoveryState::Pending);

    // Preconditions guard Pending -> Running.
    assert!(matches!(
        step.apply(RecoveryEvent::Dispatch {
            deps_done: false,
            scope_disjoint: true,
            pool_hard: false,
            budget_spent: false,
            worker: "w1".into(),
            epoch: 1,
        }),
        Err(TransitionError::PreconditionFailed(_))
    ));
    assert!(matches!(
        step.apply(RecoveryEvent::Dispatch {
            deps_done: true,
            scope_disjoint: false,
            pool_hard: false,
            budget_spent: false,
            worker: "w1".into(),
            epoch: 1,
        }),
        Err(TransitionError::PreconditionFailed(_))
    ));

    assert_eq!(
        step.apply(RecoveryEvent::Dispatch {
            deps_done: true,
            scope_disjoint: true,
            pool_hard: false,
            budget_spent: false,
            worker: "w1".into(),
            epoch: 1,
        })
        .unwrap(),
        RecoveryState::Running
    );
    assert_eq!(step.apply(RecoveryEvent::WorkerDone { epoch: 1 }).unwrap(), RecoveryState::Verifying);
    assert_eq!(
        step.apply(RecoveryEvent::Verify {
            criteria_exit_zero: true,
            scope_clean: true,
            harvest_ok: true,
            base_diverged: false,
        })
        .unwrap(),
        RecoveryState::Done
    );
    assert!(step.state.is_terminal());
    assert!(matches!(step.apply(RecoveryEvent::Pause), Err(TransitionError::TerminalState(RecoveryState::Done))));
}

#[test]
fn retries_recoveries_and_run_replan_cap() {
    let mut step = StepRecovery::new("s1");
    let mut next_epoch = 0u32;
    let mut bump = || {
        next_epoch += 1;
        next_epoch
    };

    // Attempts 1, 2, 3 fail verification -> rotate worker on 1 and 2, enter Recovering on 3rd.
    for attempt in 1..=3 {
        let ep = bump();
        assert_eq!(
            step.apply(RecoveryEvent::Dispatch {
                deps_done: true,
                scope_disjoint: true,
                pool_hard: false,
                budget_spent: false,
                worker: format!("w{attempt}"),
                epoch: ep,
            })
            .unwrap(),
            RecoveryState::Running
        );
        assert_eq!(step.apply(RecoveryEvent::WorkerDone { epoch: ep }).unwrap(), RecoveryState::Verifying);
        let fail = match attempt {
            1 => VerifyFailure::CriteriaFailed("cargo test exit 1".into()),
            2 => VerifyFailure::OutOfScopeWrite(vec!["other.rs".into()]),
            _ => VerifyFailure::BaseDiverged("HEAD moved".into()),
        };
        assert_eq!(step.apply(RecoveryEvent::VerifyFailed(fail)).unwrap(), RecoveryState::AttemptFailed);
        assert_eq!(step.attempts, attempt);

        let next = step
            .apply(RecoveryEvent::AdvanceAttemptFailed {
                next_worker: Some(format!("w{}", attempt + 1)),
            })
            .unwrap();
        if attempt < 3 {
            assert_eq!(next, RecoveryState::Pending);
        } else {
            assert_eq!(next, RecoveryState::Recovering);
        }
    }

    // 2 strongest-worker recoveries allowed (recoveries < 2).
    for rec in 1..=2 {
        let ep = bump();
        assert_eq!(
            step.apply(RecoveryEvent::ResolveRecovery {
                strongest_worker: Some(format!("strong-{rec}")),
                epoch: ep,
            })
            .unwrap(),
            RecoveryState::Running
        );
        assert_eq!(step.recoveries, rec);
        assert_eq!(step.apply(RecoveryEvent::WorkerDone { epoch: ep }).unwrap(), RecoveryState::Verifying);
        assert_eq!(
            step.apply(RecoveryEvent::Verify {
                criteria_exit_zero: false,
                scope_clean: true,
                harvest_ok: true,
                base_diverged: false,
            })
            .unwrap(),
            RecoveryState::AttemptFailed
        );
        assert_eq!(
            step.apply(RecoveryEvent::AdvanceAttemptFailed { next_worker: None }).unwrap(),
            RecoveryState::Recovering
        );
    }

    // 3rd recovery cannot run: recoveries exhausted -> NeedsReplan.
    let ep = bump();
    assert_eq!(
        step.apply(RecoveryEvent::ResolveRecovery {
            strongest_worker: Some("strong-3".into()),
            epoch: ep,
        })
        .unwrap(),
        RecoveryState::NeedsReplan
    );
    assert!(step.state.is_terminal());
    assert_eq!(step.legacy_mapping(false).step_status, StepStatus::Failed);

    // Run level replans at most once per run.
    let mut gate = RunReplanGate::default();
    assert_eq!(gate.request_replan().unwrap(), 1);
    assert!(!gate.can_replan());
    assert!(matches!(gate.request_replan(), Err(TransitionError::PreconditionFailed(_))));
}

#[test]
fn crash_revert_park_pause_rollback_and_budget_exhausted_edges() {
    // 1. Crash -> Reverted -> AttemptFailed -> Pending, then Parked -> Running (in window) -> RolledBack -> Pending.
    let mut step = StepRecovery::new("s-edges");
    assert_eq!(
        step.apply(RecoveryEvent::Dispatch {
            deps_done: true,
            scope_disjoint: true,
            pool_hard: false,
            budget_spent: false,
            worker: "w1".into(),
            epoch: 1,
        })
        .unwrap(),
        RecoveryState::Running
    );
    assert_eq!(step.apply(RecoveryEvent::Crash { reason: "lease expired".into() }).unwrap(), RecoveryState::Crashed);
    assert_eq!(step.apply(RecoveryEvent::RestoreCheckpoint).unwrap(), RecoveryState::Reverted);
    assert_eq!(step.apply(RecoveryEvent::RevertComplete).unwrap(), RecoveryState::AttemptFailed);
    assert_eq!(step.attempts, 1);
    assert_eq!(step.apply(RecoveryEvent::AdvanceAttemptFailed { next_worker: Some("w2".into()) }).unwrap(), RecoveryState::Pending);

    // Dispatch epoch 2 -> Park -> Answer arrives in window -> Running (epoch 3).
    assert_eq!(
        step.apply(RecoveryEvent::Dispatch {
            deps_done: true,
            scope_disjoint: true,
            pool_hard: false,
            budget_spent: false,
            worker: "w2".into(),
            epoch: 2,
        })
        .unwrap(),
        RecoveryState::Running
    );
    assert_eq!(step.apply(RecoveryEvent::Park { reason: "needs you".into() }).unwrap(), RecoveryState::Parked);
    assert_eq!(
        step.apply(RecoveryEvent::AnswerArrived {
            answer: "use sqlite".into(),
            within_wait_window: true,
            epoch: 3,
        })
        .unwrap(),
        RecoveryState::Running
    );

    // Pause -> Resume -> RateLimited (must write handoff) -> RolledBack -> PoolRecovered -> Pending.
    assert_eq!(step.apply(RecoveryEvent::Pause).unwrap(), RecoveryState::Paused);
    assert_eq!(step.apply(RecoveryEvent::Resume { epoch: 4 }).unwrap(), RecoveryState::Running);
    assert!(matches!(
        step.apply(RecoveryEvent::RateLimited {
            handoff_written: false,
            reason: "429".into(),
        }),
        Err(TransitionError::PreconditionFailed(_))
    ));
    assert_eq!(
        step.apply(RecoveryEvent::RateLimited {
            handoff_written: true,
            reason: "429".into(),
        })
        .unwrap(),
        RecoveryState::RolledBack
    );
    assert_eq!(step.apply(RecoveryEvent::PoolRecovered).unwrap(), RecoveryState::Pending);

    // Dispatch epoch 5 -> Park -> Wait window elapsed -> AttemptFailed.
    assert_eq!(
        step.apply(RecoveryEvent::Dispatch {
            deps_done: true,
            scope_disjoint: true,
            pool_hard: false,
            budget_spent: false,
            worker: "w2".into(),
            epoch: 5,
        })
        .unwrap(),
        RecoveryState::Running
    );
    assert_eq!(step.apply(RecoveryEvent::Park { reason: "refused".into() }).unwrap(), RecoveryState::Parked);
    assert_eq!(step.apply(RecoveryEvent::WaitWindowElapsed).unwrap(), RecoveryState::AttemptFailed);
    assert_eq!(step.attempts, 2);

    // 2. Paused -> Cancelled preserves last legacy status.
    let mut paused_cancel = StepRecovery::new("s-cancel");
    paused_cancel
        .apply(RecoveryEvent::Dispatch {
            deps_done: true,
            scope_disjoint: true,
            pool_hard: false,
            budget_spent: false,
            worker: "w1".into(),
            epoch: 1,
        })
        .unwrap();
    paused_cancel.apply(RecoveryEvent::Pause).unwrap();
    assert_eq!(paused_cancel.apply(RecoveryEvent::Cancel).unwrap(), RecoveryState::Cancelled);
    assert_eq!(paused_cancel.legacy_mapping(false).step_status, StepStatus::Running);
    assert_eq!(paused_cancel.legacy_mapping(false).run_state, RunState::Cancelled);

    // 3. Pending -> BudgetExhausted when pool hard or budget spent.
    let mut budget = StepRecovery::new("s-budget");
    assert_eq!(
        budget
            .apply(RecoveryEvent::Dispatch {
                deps_done: true,
                scope_disjoint: true,
                pool_hard: true,
                budget_spent: false,
                worker: "w1".into(),
                epoch: 1,
            })
            .unwrap(),
        RecoveryState::BudgetExhausted
    );
    assert_eq!(budget.legacy_mapping(false).run_state, RunState::BudgetExhausted);
}

#[test]
fn confirmed_escalation_requires_two_same_category_fresh_observations_and_enforces_cap_1() {
    let mut step = StepRecovery::with_limits("s-esc", RecoveryLimits::default());
    step.apply(RecoveryEvent::Dispatch {
        deps_done: true,
        scope_disjoint: true,
        pool_hard: false,
        budget_spent: false,
        worker: "weak".into(),
        epoch: 1,
    })
    .unwrap();

    // First over-threshold observation: stays Running (streak = 1).
    assert_eq!(
        step.apply(RecoveryEvent::ObserveStageScore(StageObservation {
            category: "compile_loop".into(),
            score: 0.9,
            threshold: 0.7,
            evidence_id: "ev-1".into(),
        }))
        .unwrap(),
        RecoveryState::Running
    );

    // Duplicate evidence does NOT advance streak!
    assert_eq!(
        step.apply(RecoveryEvent::ObserveStageScore(StageObservation {
            category: "compile_loop".into(),
            score: 0.95,
            threshold: 0.7,
            evidence_id: "ev-1".into(),
        }))
        .unwrap(),
        RecoveryState::Running
    );

    // Different category resets streak to 1.
    assert_eq!(
        step.apply(RecoveryEvent::ObserveStageScore(StageObservation {
            category: "scope_drift".into(),
            score: 0.9,
            threshold: 0.7,
            evidence_id: "ev-2".into(),
        }))
        .unwrap(),
        RecoveryState::Running
    );

    // Same category + fresh evidence -> streak = 2 -> Escalating!
    assert_eq!(
        step.apply(RecoveryEvent::ObserveStageScore(StageObservation {
            category: "scope_drift".into(),
            score: 0.85,
            threshold: 0.7,
            evidence_id: "ev-3".into(),
        }))
        .unwrap(),
        RecoveryState::Escalating
    );

    // First escalation to stronger worker succeeds (escalations becomes 1, cap = 1).
    assert_eq!(
        step.apply(RecoveryEvent::ResolveEscalation {
            stronger_worker: Some("strong".into()),
            epoch: 2,
        })
        .unwrap(),
        RecoveryState::Running
    );
    assert_eq!(step.escalations, 1);
    assert!(!step.can_escalate_to_worker());

    // Trigger confirmed escalation a second time on the same step.
    step.apply(RecoveryEvent::ObserveStageScore(StageObservation {
        category: "scope_drift".into(),
        score: 0.9,
        threshold: 0.7,
        evidence_id: "ev-4".into(),
    }))
    .unwrap();
    assert_eq!(
        step.apply(RecoveryEvent::ObserveStageScore(StageObservation {
            category: "scope_drift".into(),
            score: 0.9,
            threshold: 0.7,
            evidence_id: "ev-5".into(),
        }))
        .unwrap(),
        RecoveryState::Escalating
    );

    // Explicit escalate_to_worker refuses due to EscalationCapReached.
    assert!(matches!(
        step.escalate_to_worker("strongest", 3),
        Err(TransitionError::EscalationCapReached { step_id, cap: 1 }) if step_id == "s-esc"
    ));

    // State machine resolves cap-exhausted escalation by parking to ask the person (never Running).
    assert_eq!(
        step.apply(RecoveryEvent::ResolveEscalation {
            stronger_worker: Some("strongest".into()),
            epoch: 3,
        })
        .unwrap(),
        RecoveryState::Parked
    );
    assert_eq!(step.escalations, 1);

    // Also when no stronger worker is available on first escalation, Escalating -> Parked.
    let mut no_stronger = StepRecovery::new("s-esc-none");
    no_stronger
        .apply(RecoveryEvent::Dispatch {
            deps_done: true,
            scope_disjoint: true,
            pool_hard: false,
            budget_spent: false,
            worker: "only".into(),
            epoch: 1,
        })
        .unwrap();
    for ev in ["e1", "e2"] {
        no_stronger
            .apply(RecoveryEvent::ObserveStageScore(StageObservation {
                category: "stalled".into(),
                score: 1.0,
                threshold: 0.5,
                evidence_id: ev.into(),
            }))
            .unwrap();
    }
    assert_eq!(no_stronger.state, RecoveryState::Escalating);
    assert_eq!(
        no_stronger
            .apply(RecoveryEvent::ResolveEscalation {
                stronger_worker: None,
                epoch: 2,
            })
            .unwrap(),
        RecoveryState::Parked
    );
}

#[tokio::test]
async fn ensure_steps_are_idempotent_verify_postconditions_enforce_versions_and_fast_forward() {
    let dir = tempfile::tempdir().unwrap();
    let store = JsonStore::new(dir.path().join("store"));
    let mut record = RunRecord::new("run-ensure-1", "test ensure", "/tmp/proj", "code", None);
    record.plan = Some(json!({
        "plan_id": "p1",
        "steps": [
            {"step_id": "s1", "status": "pending"},
            {"step_id": "s2", "status": "pending"},
            {"step_id": "s3", "status": "pending"},
        ]
    }));
    let v1 = save_run(&store, &record, None).unwrap();
    assert_eq!(v1, 1);

    // 1. Precondition failure aborts without touching RunStore.
    let err = ensure_sync(
        &store,
        Some(&store),
        "run-ensure-1",
        "s1",
        None,
        |r| r.step_recovery.get("s1").is_some_and(|s| s.state == RecoveryState::Done),
        |_| Err("missing input".into()),
        |_| Ok(()),
    )
    .unwrap_err();
    assert!(matches!(err, EnsureError::PreconditionFailed { .. }));
    assert_eq!(load_run(&store, "run-ensure-1").unwrap().unwrap().1, 1);

    // 2. Postcondition failure after execution aborts without committing.
    let err = ensure_sync(
        &store,
        Some(&store),
        "run-ensure-1",
        "s1",
        None,
        |r| r.step_recovery.get("s1").is_some_and(|s| s.state == RecoveryState::Done),
        |_| Ok(()),
        |_| Ok(()), // does not actually transition s1 to Done
    )
    .unwrap_err();
    assert!(matches!(err, EnsureError::PostconditionFailed { .. }));
    assert_eq!(load_run(&store, "run-ensure-1").unwrap().unwrap().1, 1);

    // 3. Valid ensure_async execution runs action once, verifies postcondition, and commits v2.
    let calls = AtomicUsize::new(0);
    let out = ensure_async(
        &store,
        Some(&store),
        "run-ensure-1",
        "s1",
        None,
        |r| r.step_recovery.get("s1").is_some_and(|s| s.state == RecoveryState::Done),
        |_| Ok(()),
        |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            async {
                Ok((
                    "done-s1",
                    |rec: &mut RunRecord| {
                        let ep = rec.epochs.issue("s1");
                        let s = rec.step_recovery.entry("s1".into()).or_insert_with(|| StepRecovery::new("s1"));
                        s.apply(RecoveryEvent::Dispatch {
                            deps_done: true,
                            scope_disjoint: true,
                            pool_hard: false,
                            budget_spent: false,
                            worker: "w1".into(),
                            epoch: ep,
                        })
                        .map_err(|e| e.to_string())?;
                        s.apply(RecoveryEvent::WorkerDone { epoch: ep }).map_err(|e| e.to_string())?;
                        s.apply(RecoveryEvent::Verify {
                            criteria_exit_zero: true,
                            scope_clean: true,
                            harvest_ok: true,
                            base_diverged: false,
                        })
                        .map_err(|e| e.to_string())?;
                        rec.epochs.retire("s1");
                        harness_orchestra::sync_plan_step_status(rec, "s1");
                        Ok(())
                    },
                ))
            }
        },
    )
    .await
    .unwrap();
    assert_eq!(
        out,
        EnsureOutcome::Applied {
            step_id: "s1".into(),
            version: 2,
            value: "done-s1"
        }
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // 4. Re-running the same ensure step skips idempotently (calls stays 1, version stays 2) and logs "skipped".
    let skipped = ensure_async(
        &store,
        Some(&store),
        "run-ensure-1",
        "s1",
        None,
        |r| r.step_recovery.get("s1").is_some_and(|s| s.state == RecoveryState::Done),
        |_| Ok(()),
        |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            async { Ok(("should-not-run", |_: &mut RunRecord| Ok(()))) }
        },
    )
    .await
    .unwrap();
    assert_eq!(
        skipped,
        EnsureOutcome::Skipped {
            step_id: "s1".into(),
            version: 2
        }
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let logged = store.read("orchestrator_event", 0).unwrap();
    assert!(logged.iter().any(|e| e["step_id"] == "s1" && e["ensure"] == "skipped"));

    // 5. Version precondition conflict: simulate concurrent update during ensure_async.
    let err = ensure_async(
        &store,
        None,
        "run-ensure-1",
        "s2",
        None,
        |r| r.step_recovery.get("s2").is_some_and(|s| s.state == RecoveryState::Running),
        |_| Ok(()),
        |_| {
            // Concurrent writer bumps version from 2 to 3 before action returns.
            let (mut concurrent, ver) = load_run(&store, "run-ensure-1").unwrap().unwrap();
            concurrent.reason = "concurrent write".into();
            save_run(&store, &concurrent, Some(ver)).unwrap();
            async {
                Ok((
                    (),
                    |rec: &mut RunRecord| {
                        let ep = rec.epochs.issue("s2");
                        let s = rec.step_recovery.entry("s2".into()).or_insert_with(|| StepRecovery::new("s2"));
                        s.apply(RecoveryEvent::Dispatch {
                            deps_done: true,
                            scope_disjoint: true,
                            pool_hard: false,
                            budget_spent: false,
                            worker: "w1".into(),
                            epoch: ep,
                        })
                        .map_err(|e| e.to_string())?;
                        Ok(())
                    },
                ))
            }
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(err, EnsureError::Store(StoreError::Conflict(_))));

    // 6. Drive s2 to Running via ensure_recovery_edge, then simulate process crash & resume reconciliation.
    let (mut cur, ver) = load_run(&store, "run-ensure-1").unwrap().unwrap();
    let ep2 = cur.epochs.issue("s2");
    save_run(&store, &cur, Some(ver)).unwrap();

    let applied = ensure_recovery_edge(
        &store,
        Some(&store),
        "run-ensure-1",
        "s2",
        RecoveryState::Running,
        RecoveryEvent::Dispatch {
            deps_done: true,
            scope_disjoint: true,
            pool_hard: false,
            budget_spent: false,
            worker: "w1".into(),
            epoch: ep2,
        },
    )
    .unwrap();
    assert!(applied.is_applied());

    // Re-running the same edge returns Skipped.
    let again = ensure_recovery_edge(
        &store,
        Some(&store),
        "run-ensure-1",
        "s2",
        RecoveryState::Running,
        RecoveryEvent::Dispatch {
            deps_done: true,
            scope_disjoint: true,
            pool_hard: false,
            budget_spent: false,
            worker: "w1".into(),
            epoch: ep2,
        },
    )
    .unwrap();
    assert!(again.is_skipped());

    // Simulate process restart/resume: s1 is fast-forwarded, s2 (Running) is crashed/reverted/pending with epoch retired.
    let reconciled = reconcile_crashed_on_resume(&store, Some(&store), "run-ensure-1").unwrap();
    assert_eq!(reconciled, vec!["s2".to_owned()]);
    let (resumed, _) = load_run(&store, "run-ensure-1").unwrap().unwrap();
    assert_eq!(resumed.step_recovery["s2"].state, RecoveryState::Pending);
    assert_eq!(resumed.step_recovery["s2"].attempts, 1);
    assert!(resumed.epochs.active_epoch("s2").is_none());

    let ff = fast_forward_steps(&resumed);
    assert_eq!(ff.skipped, vec!["s1".to_owned()]);
    assert_eq!(ff.next.as_deref(), Some("s2"));
}
