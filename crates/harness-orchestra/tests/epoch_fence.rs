//! M6b integration test: H-11 epoch fencing (monotonically increasing epochs per run/step, stale worker
//! results and stale writes rejected, current-epoch succeeds).

use harness_orchestra::{
    EpochError, EpochFence, FencedWriteError, RecoveryEvent, RecoveryState, Role, RunRecord, StepRecovery,
    TaskPacket, WorkerResult, fenced_commit_result, fenced_save_run, load_run, save_run,
};
use harness_store::{JsonStore, StoreError};

#[test]
fn epochs_increase_monotonically_across_steps_retries_and_persisted_restarts() {
    let mut fence = EpochFence::new();
    assert_eq!(fence.run_epoch(), 0);
    assert_eq!(fence.step_epoch("s1"), 0);

    let mut p1 = TaskPacket::new("r:s1:1", Role::Execute, "step 1", "/tmp/p");
    let e1 = fence.issue_for_packet("s1", &mut p1);
    let e2 = fence.issue("s2");
    let e3 = fence.issue("s1");

    assert_eq!((e1, e2, e3), (1, 2, 3));
    assert_eq!(p1.epoch, 1);
    assert_eq!(fence.run_epoch(), 3);
    assert_eq!(fence.step_epoch("s1"), 3);
    assert_eq!(fence.step_epoch("s2"), 2);

    // Parallel step s2 is still active at epoch 2, while s1's epoch 1 was superseded by epoch 3.
    assert!(fence.verify("s2", 2).is_ok());
    assert_eq!(
        fence.verify("s1", 1),
        Err(EpochError::StaleEpoch {
            step_id: "s1".into(),
            got: 1,
            expected: 3,
        })
    );
    assert!(fence.verify("s1", 3).is_ok());

    // Survives RunRecord JSON round-trip (pause/resume across processes) without resetting epoch counter.
    let mut rec = RunRecord::new("run-mono", "goal", "/tmp/p", "code", None);
    rec.epochs = fence;
    let json = rec.to_json();
    let mut reloaded = RunRecord::from_json(&json).unwrap();
    let e4 = reloaded.epochs.issue("s1");
    assert_eq!(e4, 4);
    assert_eq!(
        reloaded.epochs.verify("s1", 3),
        Err(EpochError::StaleEpoch {
            step_id: "s1".into(),
            got: 3,
            expected: 4,
        })
    );
}

#[test]
fn stale_retired_zero_and_future_worker_results_are_rejected() {
    let mut fence = EpochFence::new();
    let e1 = fence.issue("s1");
    let e2 = fence.issue("s1");

    let mut stale = WorkerResult::new("w1", "completed");
    stale.epoch = e1;
    assert_eq!(
        fence.verify_strict_result("s1", &stale),
        Err(EpochError::StaleEpoch {
            step_id: "s1".into(),
            got: e1,
            expected: e2,
        })
    );

    let unfenced = WorkerResult::new("w1", "completed"); // epoch == 0
    assert_eq!(
        fence.verify_strict_result("s1", &unfenced),
        Err(EpochError::StaleEpoch {
            step_id: "s1".into(),
            got: 0,
            expected: e2,
        })
    );

    let mut future = WorkerResult::new("w1", "completed");
    future.epoch = e2 + 5;
    assert_eq!(
        fence.verify_strict_result("s1", &future),
        Err(EpochError::FutureEpoch {
            step_id: "s1".into(),
            got: e2 + 5,
            current: e2,
        })
    );

    // Current epoch succeeds once, and verify_and_retire blocks replay of the same epoch.
    let mut current = WorkerResult::new("w2", "completed");
    current.epoch = e2;
    assert_eq!(fence.verify_strict_result("s1", &current), Ok(e2));
    assert!(fence.verify_and_retire("s1", e2).is_ok());
    assert_eq!(
        fence.verify_strict_result("s1", &current),
        Err(EpochError::NoActiveEpoch {
            step_id: "s1".into(),
            got: e2,
        })
    );

    // StepRecovery::apply(WorkerDone) also rejects stale epochs.
    let mut step = StepRecovery::new("s1");
    step.apply(RecoveryEvent::Dispatch {
        deps_done: true,
        scope_disjoint: true,
        pool_hard: false,
        budget_spent: false,
        worker: "w2".into(),
        epoch: e2,
    })
    .unwrap();
    assert!(matches!(
        step.apply(RecoveryEvent::WorkerDone { epoch: e1 }),
        Err(harness_orchestra::TransitionError::StaleEpoch { got: 1, expected: 2 })
    ));
    assert_eq!(
        step.apply(RecoveryEvent::WorkerDone { epoch: e2 }).unwrap(),
        RecoveryState::Verifying
    );
}

#[test]
fn fenced_store_writes_reject_stale_epochs_and_accept_current_epoch() {
    let dir = tempfile::tempdir().unwrap();
    let store = JsonStore::new(dir.path().join("store"));

    let mut record = RunRecord::new("run-fence-1", "test epoch fence", "/tmp/p", "code", None);
    let epoch1 = record.epochs.issue("s1");
    let v1 = save_run(&store, &record, None).unwrap();
    assert_eq!(v1, 1);

    // Progress write at current epoch1 succeeds and advances RunStore version to 2.
    let (rec_after_write, v2) = fenced_save_run(&store, "run-fence-1", "s1", epoch1, |r| {
        r.reason = "epoch 1 progress".into();
        Ok(())
    })
    .unwrap();
    assert_eq!(v2, 2);
    assert_eq!(rec_after_write.reason, "epoch 1 progress");

    // Step crashes/retries: retire epoch1 and issue epoch2.
    let mut bumped = rec_after_write;
    bumped.epochs.retire("s1");
    let epoch2 = bumped.epochs.issue("s1");
    assert_eq!(epoch2, 2);
    let v3 = save_run(&store, &bumped, Some(v2)).unwrap();
    assert_eq!(v3, 3);

    // Zombie worker from epoch1 tries to write progress: rejected before mutation or save!
    let stale_write = fenced_save_run(&store, "run-fence-1", "s1", epoch1, |r| {
        r.reason = "zombie overwrite".into();
        Ok(())
    });
    assert!(matches!(
        stale_write,
        Err(FencedWriteError::Epoch(EpochError::StaleEpoch { got: 1, expected: 2, .. }))
    ));
    let (loaded, ver_now) = load_run(&store, "run-fence-1").unwrap().unwrap();
    assert_eq!(ver_now, 3);
    assert_eq!(loaded.reason, "epoch 1 progress");

    // Zombie worker from epoch1 tries to commit its WorkerResult: rejected!
    let mut zombie_result = WorkerResult::new("w1", "completed");
    zombie_result.epoch = epoch1;
    zombie_result.files_changed = vec!["src/a.rs".into()];
    let stale_commit = fenced_commit_result(&store, "run-fence-1", "s1", &zombie_result, |r, _| {
        r.reason = "zombie committed".into();
        Ok(())
    });
    assert!(matches!(
        stale_commit,
        Err(FencedWriteError::Epoch(EpochError::StaleEpoch { got: 1, expected: 2, .. }))
    ));
    assert_eq!(load_run(&store, "run-fence-1").unwrap().unwrap().1, 3);

    // Current-epoch worker (epoch2) commits cleanly and retires epoch2.
    let mut valid_result = WorkerResult::new("w2", "completed");
    valid_result.epoch = epoch2;
    valid_result.files_changed = vec!["src/a.rs".into()];
    let (committed, v4) = fenced_commit_result(&store, "run-fence-1", "s1", &valid_result, |r, res| {
        r.reason = format!("committed {} file(s)", res.files_changed.len());
        Ok(())
    })
    .unwrap();
    assert_eq!(v4, 4);
    assert_eq!(committed.reason, "committed 1 file(s)");
    assert!(committed.epochs.active_epoch("s1").is_none());

    // Replaying the exact same epoch2 result a second time is also rejected (lease retired).
    let replay = fenced_commit_result(&store, "run-fence-1", "s1", &valid_result, |_, _| Ok(()));
    assert!(matches!(
        replay,
        Err(FencedWriteError::Epoch(EpochError::NoActiveEpoch { got: 2, .. }))
    ));

    // Stale RunStore version check also blocks outdated writers directly.
    assert!(matches!(save_run(&store, &committed, Some(v3)), Err(StoreError::Conflict(_))));
}
