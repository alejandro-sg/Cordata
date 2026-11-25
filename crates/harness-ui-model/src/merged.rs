//! One attention queue over the laptop's own threads and runs and each box's runs (harness RFC R3; 07-ux).
//!
//! A box reports its runs with the time it reported them. The laptop keeps the box's state as reported and says how
//! old it is: a report older than `stale_after_s` is shown as "as of …", an unreachable box as "unreachable, as of …".
//! Nothing is dropped, and the laptop never infers a remote state of its own (a remote stall comes from the box). For
//! a run the box reports, the box's item wins over any local copy.

use harness_protocol::Place;

use crate::attention::{Item, Link, queue};

/// What one box last reported.
#[derive(Debug, Clone, PartialEq)]
pub struct RemoteSnapshot {
    pub host: String,
    /// When the box made the report (unix seconds).
    pub as_of: f64,
    /// Whether the box answered the last time the laptop asked.
    pub reachable: bool,
    pub items: Vec<Item>,
}

/// The merged queue, most urgent first.
pub fn merged(local: Vec<Item>, remote: &[RemoteSnapshot], now: f64, stale_after_s: f64) -> Vec<Item> {
    let mut out: Vec<Item> = Vec::new();
    for snapshot in remote {
        let link = if !snapshot.reachable {
            Link::Unreachable { last_seen: snapshot.as_of }
        } else if now - snapshot.as_of > stale_after_s {
            Link::Stale { last_seen: snapshot.as_of }
        } else {
            Link::Live
        };
        out.extend(snapshot.items.iter().cloned().map(|item| Item { place: Place::Remote { host: snapshot.host.clone() }, link: if item.link == Link::Archived { Link::Archived } else { link }, ..item }));
    }
    let reported: std::collections::BTreeSet<String> = out.iter().map(|r| r.id.clone()).collect();
    out.extend(local.into_iter().filter(|l| !reported.contains(&l.id)));
    queue(out)
}
