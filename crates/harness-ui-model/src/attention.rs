//! The attention queue: one order for every thread and run, local or remote (07-ux, "The attention queue").
//!
//! Rank first (`Attention`'s own order: NeedsApproval, Blocked, PlanAwaits, Escalated, DoneUnseen, Working, Idle), then
//! age, oldest first. A remote item whose link went stale is never dropped: it keeps its last reported state and says
//! how old that is. [`on_change`] is the one rule for when to notify (how is `harness-notify`'s). The hosts still word
//! their own notifications today; moving them onto [`on_change`] is the next step of M8a's follow-up.

use harness_protocol::{Attention, Place};

/// How fresh an item's state is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Link {
    Live,
    /// Not heard from since `last_seen` (unix seconds), but expected back.
    Stale { last_seen: f64 },
    /// Finished and filed away.
    Archived,
    /// The place cannot be reached; `last_seen` is when it last answered.
    Unreachable { last_seen: f64 },
}

/// One thread or run in the queue.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    /// A thread number or a run id.
    pub id: String,
    pub title: String,
    pub attention: Attention,
    pub place: Place,
    pub link: Link,
    /// When it entered its current state (unix seconds): older first within a rank.
    pub since: f64,
}

/// The sort key: rank, then age (older first), then id for a stable order.
pub fn rank_key(item: &Item) -> (Attention, i64, &str) {
    (item.attention, (item.since * 1000.0) as i64, item.id.as_str())
}

/// The queue, most urgent first. Nothing is dropped, stale or not.
pub fn queue(mut items: Vec<Item>) -> Vec<Item> {
    items.sort_by(|a, b| rank_key(a).cmp(&rank_key(b)));
    items
}

/// Whether an item in this state wants the person at all.
pub fn wants_person(attention: Attention) -> bool {
    attention <= Attention::DoneUnseen
}

/// What a host is asked to do; it alone touches the screen, the speaker or the network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    Notify(Notification),
    /// Bring this item to the front (the attention jump: Cmd+J in the app, Ctrl+G in the terminal).
    Focus { id: String },
}

/// A notification's text. It names the item and its state only, never its content, since it may leave the machine
/// (R-05).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notification {
    pub title: String,
    pub body: String,
}

/// The effects of `item` moving from `before` to its current state: a notification when it starts needing the person
/// (every time for an ask, once for a finish), nothing for work in progress or a state it was already in.
pub fn on_change(before: Option<Attention>, item: &Item) -> Vec<Effect> {
    if before == Some(item.attention) || !wants_person(item.attention) {
        return Vec::new();
    }
    let what = match item.attention {
        Attention::NeedsApproval => "needs approval",
        Attention::Blocked => "is waiting for an answer",
        Attention::PlanAwaits => "has a plan for you to approve",
        Attention::Escalated => "needs a decision",
        _ => "finished",
    };
    let place = match &item.place {
        Place::Local => String::new(),
        Place::Remote { host } => format!(" on {host}"),
    };
    vec![Effect::Notify(Notification { title: "Cordata".into(), body: format!("{}{place} {what}", item.id) })]
}

/// How an item's freshness reads next to it: empty while live, else its age ("37m ago, unreachable").
pub fn freshness(link: Link, now: f64) -> String {
    let age = |last: f64| {
        let secs = (now - last).max(0.0) as u64;
        if secs < 60 { format!("{secs}s ago") } else if secs < 3600 { format!("{}m ago", secs / 60) } else { format!("{}h{:02}m ago", secs / 3600, secs % 3600 / 60) }
    };
    match link {
        Link::Live => String::new(),
        Link::Archived => "archived".into(),
        Link::Stale { last_seen } => format!("as of {}", age(last_seen)),
        Link::Unreachable { last_seen } => format!("unreachable, as of {}", age(last_seen)),
    }
}

/// A run's attention from what its record says (`state`, and whether a step is parked on a question).
pub fn of_run(state: &str, parked_on_question: bool, plan_review: bool, unseen: bool) -> Attention {
    match state {
        _ if parked_on_question => Attention::Blocked,
        "paused" if plan_review => Attention::PlanAwaits,
        // Held for quota or for a secret: nothing moves until the person acts, so it is not working.
        "paused" | "to_review" | "usage_low" | "awaiting_secrets" => Attention::Escalated,
        s if harness_protocol::RunState::is_terminal_str(s) && unseen => Attention::DoneUnseen,
        s if harness_protocol::RunState::is_terminal_str(s) => Attention::Idle,
        _ => Attention::Working,
    }
}

/// A chat thread's attention.
pub fn of_thread(pending_approval: bool, working: bool, done_unseen: bool) -> Attention {
    if pending_approval {
        Attention::NeedsApproval
    } else if done_unseen {
        Attention::DoneUnseen
    } else if working {
        Attention::Working
    } else {
        Attention::Idle
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, attention: Attention, place: Place, link: Link, since: f64) -> Item {
        Item { id: id.into(), title: id.into(), attention, place, link, since }
    }

    #[test]
    fn one_order_for_threads_and_runs_local_or_remote_and_nothing_stale_is_dropped() {
        let remote = Place::Remote { host: "box".into() };
        let items = vec![
            item("e4c2", Attention::Working, Place::Local, Link::Live, 10.0),
            item("9a07", Attention::Working, remote.clone(), Link::Unreachable { last_seen: 5.0 }, 5.0),
            item("c91e", Attention::NeedsApproval, Place::Local, Link::Live, 30.0),
            item("7f3a", Attention::Blocked, remote.clone(), Link::Stale { last_seen: 1.0 }, 1.0),
            item("52bd", Attention::DoneUnseen, remote, Link::Live, 2.0),
        ];
        let order: Vec<_> = queue(items).into_iter().map(|i| i.id).collect();
        assert_eq!(order, ["c91e", "7f3a", "52bd", "9a07", "e4c2"], "rank, then oldest first; the unreachable run stays");
        assert_eq!(freshness(Link::Unreachable { last_seen: 0.0 }, 2220.0), "unreachable, as of 37m ago");
        assert_eq!(freshness(Link::Live, 9.0), "");
    }

    #[test]
    fn notifications_fire_on_entering_a_state_that_wants_the_person() {
        let blocked = item("7f3a", Attention::Blocked, Place::Remote { host: "box".into() }, Link::Live, 0.0);
        let fx = on_change(Some(Attention::Working), &blocked);
        assert_eq!(fx, [Effect::Notify(Notification { title: "Cordata".into(), body: "7f3a on box is waiting for an answer".into() })]);
        assert!(on_change(Some(Attention::Blocked), &blocked).is_empty(), "already there");
        let working = item("e4c2", Attention::Working, Place::Local, Link::Live, 0.0);
        assert!(on_change(Some(Attention::Idle), &working).is_empty(), "work in progress is not news");
    }

    #[test]
    fn runs_and_threads_map_onto_the_one_scale() {
        assert_eq!(of_run("execute", true, false, false), Attention::Blocked);
        assert_eq!(of_run("paused", false, true, false), Attention::PlanAwaits);
        assert_eq!(of_run("done", false, false, true), Attention::DoneUnseen);
        assert_eq!(of_run("failed", false, false, false), Attention::Idle);
        assert_eq!(of_run("execute", false, false, false), Attention::Working);
        assert_eq!(of_run("usage_low", false, false, false), Attention::Escalated);
        assert_eq!(of_run("awaiting_secrets", false, false, false), Attention::Escalated);
        assert_eq!(of_thread(true, true, false), Attention::NeedsApproval);
        assert_eq!(of_thread(false, false, true), Attention::DoneUnseen);
    }
}
