//! R3 gate: local and remote items in one queue, ranked by attention then age; a stale or unreachable box keeps its
//! last reported state and says how old it is; the box's report wins over a local copy of the same run; the laptop
//! adds no state of its own.

use harness_protocol::{Attention, Place};
use harness_ui_model::attention::{Item, Link, freshness};
use harness_ui_model::merged::{RemoteSnapshot, merged};

const NOW: f64 = 1_700_001_000.0;

fn item(id: &str, attention: Attention, since: f64) -> Item {
    Item { id: id.into(), title: id.into(), attention, place: Place::Local, link: Link::Live, since }
}

fn snapshot(as_of: f64, reachable: bool, items: Vec<Item>) -> RemoteSnapshot {
    RemoteSnapshot { host: "box".into(), as_of, reachable, items }
}

#[test]
fn one_queue_ranked_by_attention_then_age() {
    let local = vec![item("t1", Attention::Working, 10.0), item("t2", Attention::NeedsApproval, 50.0)];
    let remote = [snapshot(NOW - 30.0, true, vec![item("r-1", Attention::Blocked, 20.0), item("r-2", Attention::NeedsApproval, 40.0)])];
    let q = merged(local, &remote, NOW, 300.0);
    let order: Vec<&str> = q.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(order, ["r-2", "t2", "r-1", "t1"], "approval first (older first), then blocked, then working");
    assert_eq!(q[0].place, Place::Remote { host: "box".into() });
    assert_eq!(q[0].link, Link::Live, "a fresh report is live");
    assert_eq!(q[1].place, Place::Local);
}

#[test]
fn a_stale_or_unreachable_box_keeps_its_state_and_says_how_old_it_is() {
    let stale = merged(vec![], &[snapshot(NOW - 720.0, true, vec![item("r-1", Attention::Blocked, 1.0)])], NOW, 300.0);
    assert_eq!((stale.len(), stale[0].attention), (1, Attention::Blocked), "kept, never dropped, state as reported");
    assert_eq!(freshness(stale[0].link, NOW), "as of 12m ago");
    let gone = merged(vec![], &[snapshot(NOW - 60.0, false, vec![item("r-1", Attention::Working, 1.0)])], NOW, 300.0);
    assert_eq!(gone[0].attention, Attention::Working, "the laptop does not turn a quiet box into a stall");
    assert_eq!(freshness(gone[0].link, NOW), "unreachable, as of 1m ago");
}

#[test]
fn the_boxs_report_wins_over_a_local_copy() {
    let local = vec![item("r-1", Attention::Working, 1.0), item("t1", Attention::Idle, 2.0)];
    let remote = [snapshot(NOW, true, vec![item("r-1", Attention::Blocked, 5.0)])];
    let q = merged(local, &remote, NOW, 300.0);
    assert_eq!(q.iter().filter(|i| i.id == "r-1").count(), 1);
    let r1 = q.iter().find(|i| i.id == "r-1").unwrap();
    assert_eq!((r1.attention, &r1.place), (Attention::Blocked, &Place::Remote { host: "box".into() }));
    assert_eq!(q.len(), 2);
}
