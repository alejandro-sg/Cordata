//! H-06: an approval receipt is bound to one exact call, survives the process, and is redeemed once. A replay is
//! `Conflict` (harness RFC M3b guardrail).

use harness_security::policy::receipts::{issue, redeem};
use harness_store::{JsonStore, StoreError};
use serde_json::json;

#[test]
fn a_receipt_redeems_once_for_its_own_call_only() {
    let dir = tempfile::tempdir().unwrap();
    let store = JsonStore::new(dir.path());
    let args = json!({"path": "src/lib.rs", "old": "a", "new": "b"});
    issue(&store, "r-1", "edit_file", &args, b"after", "window", 1.0).unwrap();
    assert!(matches!(issue(&store, "r-1", "edit_file", &args, b"after", "window", 2.0), Err(StoreError::Conflict(_))), "an id is issued once");

    // Another call cannot spend it, and trying does not use it up.
    assert!(matches!(redeem(&store, "r-1", "run_command", &args, b"after"), Err(StoreError::Mismatch(_))));
    assert!(matches!(redeem(&store, "r-1", "edit_file", &json!({"path": "src/main.rs", "old": "a", "new": "b"}), b"after"), Err(StoreError::Mismatch(_))));
    assert!(matches!(redeem(&store, "r-1", "edit_file", &args, b"other content"), Err(StoreError::Mismatch(_))));

    // The same call, its keys in another order: the receipt is spent.
    let reordered = json!({"new": "b", "path": "src/lib.rs", "old": "a"});
    assert_eq!(redeem(&store, "r-1", "edit_file", &reordered, b"after").unwrap().by, "window");

    // A replay, here or from a fresh process reading the same folder, conflicts.
    assert!(matches!(redeem(&store, "r-1", "edit_file", &args, b"after"), Err(StoreError::Conflict(_))));
    let later = JsonStore::new(dir.path());
    assert!(matches!(redeem(&later, "r-1", "edit_file", &args, b"after"), Err(StoreError::Conflict(_))), "durable");
    assert!(matches!(issue(&later, "r-1", "edit_file", &args, b"after", "window", 3.0), Err(StoreError::Conflict(_))), "a used id cannot be issued again");
    assert!(matches!(redeem(&later, "never", "edit_file", &args, b"after"), Err(StoreError::NotFound(_))));
}

#[test]
fn racing_redeemers_get_exactly_one_success() {
    let dir = tempfile::tempdir().unwrap();
    let args = json!({"cmd": "cargo test"});
    issue(&JsonStore::new(dir.path()), "r-race", "run_command", &args, b"", "phone", 1.0).unwrap();
    let wins: usize = std::thread::scope(|s| {
        let handles: Vec<_> = (0..8).map(|_| s.spawn(|| redeem(&JsonStore::new(dir.path()), "r-race", "run_command", &args, b"").is_ok())).collect();
        handles.into_iter().map(|h| usize::from(h.join().unwrap())).sum()
    });
    assert_eq!(wins, 1);
}
