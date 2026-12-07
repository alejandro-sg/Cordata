//! The ready queue (audit H4): a step starts as soon as the steps it depends on are done and a slot is free, instead of
//! waiting for the slowest step of a wave.
//!
//! **What may start.** Open steps are taken in plan order, up to `max_parallel` running at once: a step whose
//! `depends_on` are all done (and, when the build check is on, checked), whose scope overlaps no earlier open step's
//! (two steps that could collide keep their plan order: a step never overtakes an earlier overlapping one) and no
//! running step's. Steps that start together are reported as one `wave_start`.
//!
//! **Who may join a running step.** Only an isolated one: with an [`super::Isolation`] every step that starts while
//! another runs gets a copy-on-write sandbox of its own and is harvested into the project when it is done. A step that
//! starts with nothing else running works in the project itself, and nothing joins it. Without isolation steps share
//! the tree, so they start together or not at all (the old waves).
//!
//! **One build check for steps that ran together.** An isolated step's check is not run in its sandbox: its work is
//! harvested and waits, with its sandbox kept, until the merged tree is checked once, when nothing else runs or a step
//! that depends on it is waiting. When the merged tree fails, each waiting step is checked alone in its sandbox: one that
//! fails there is taken back out of the project (its scope restored from its checkpoint) and runs again with the
//! compiler's words; when every one passes alone, the steps only fail together and the synthesis pass repairs that.
//! Steps that shared the tree are checked each in place, then the merged tree once, as before.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;

use futures::future::LocalBoxFuture;
use futures::stream::{FuturesUnordered, StreamExt};
use serde_json::json;

use super::{StepCtx, StepExecutor, downstream, scopes_overlap};
use crate::handoff::HandoffPacket;
use crate::plan::Step;
use crate::transport::SandboxHandle;

/// A finished step whose work is in the project but not yet checked in the merged tree.
pub(crate) struct Unverified {
    index: usize,
    step_id: String,
    worker: Option<String>,
    /// The tree it was built in (isolated steps): where it is checked alone when the merged tree fails.
    sandbox: Option<SandboxHandle>,
}

/// A step the merged-tree check sent back: it broke the build on its own.
struct Culprit {
    index: usize,
    step_id: String,
    worker: Option<String>,
    problem: String,
}

enum Done {
    Step(usize, Box<StepCtx>, &'static str),
    Verified(Vec<Culprit>),
}

struct Running {
    scope: Vec<String>,
    isolated: bool,
    /// The run-budget share it was given (dollars, tokens), reserved while it runs.
    share: (Option<f64>, Option<i64>),
}

/// How a pass ended early: the verdict, why, and the packets to resume from.
type Stop = (&'static str, String, Option<HandoffPacket>, Option<HandoffPacket>);

impl StepExecutor<'_> {
    pub(crate) async fn run_ready(&self) {
        let mut start_packet = self.packet.lock().unwrap().clone();
        // Steps that failed for good this pass, and why: what depends on them cannot run, the rest goes on.
        let mut given_up: Vec<(String, String)> = Vec::new();
        let mut running: HashMap<String, Running> = HashMap::new();
        let mut unverified: Vec<Unverified> = Vec::new();
        let mut verifying: HashSet<String> = HashSet::new();
        let mut verify_running = false;
        // Steps that came back `deferred` (their budget share ran out): they wait for another step to finish.
        let mut held: HashSet<String> = HashSet::new();
        let mut stop: Option<Stop> = None;
        let mut futs: FuturesUnordered<LocalBoxFuture<'_, Done>> = FuturesUnordered::new();
        let can_isolate = self.cfg.isolate && self.cfg.isolation.is_some();
        let index_of: HashMap<String, usize> = self.plan.lock().unwrap().steps.iter().enumerate().map(|(i, s)| (s.step_id.clone(), i)).collect();
        loop {
            let (done, open) = self.open_steps(&given_up);
            let checking: HashSet<&str> = unverified.iter().map(|u| u.step_id.as_str()).chain(verifying.iter().map(String::as_str)).collect();
            let exclusive = running.values().any(|r| !r.isolated);
            let idle = running.is_empty() && !verify_running;
            if stop.is_none() && self.requested().is_none() && !exclusive && (idle || can_isolate) {
                let room = self.cfg.max_parallel.saturating_sub(running.len());
                let mut batch: Vec<Step> = Vec::new();
                for (i, step) in open.iter().enumerate() {
                    if batch.len() >= room {
                        break;
                    }
                    let busy = running.contains_key(&step.step_id) || (held.contains(&step.step_id) && !idle);
                    let ready = step.depends_on.iter().all(|d| done.contains(d) && !checking.contains(d.as_str()));
                    let collides = open[..i].iter().any(|o| scopes_overlap(&step.file_scope, &o.file_scope)) || running.values().any(|r| scopes_overlap(&step.file_scope, &r.scope));
                    if !busy && ready && !collides {
                        batch.push(step.clone());
                    }
                }
                let left = self.envelope();
                if left.remaining_tokens.is_some_and(|t| t < (running.len() + batch.len()) as i64) {
                    batch.truncate(usize::from(running.is_empty()));
                }
                if !batch.is_empty() {
                    let together = running.len() + batch.len();
                    let alone = together == 1 && !verify_running;
                    // What the running steps were given is theirs: the newcomers split the rest.
                    let reserved_usd: f64 = running.values().filter_map(|r| r.share.0).sum();
                    let reserved_tokens: i64 = running.values().filter_map(|r| r.share.1).sum();
                    let n = batch.len();
                    let share = (left.remaining_usd.map(|r| ((r - reserved_usd) / n as f64).max(0.0)), left.remaining_tokens.map(|r| ((r - reserved_tokens) / n as i64).max(0)));
                    self.emit(harness_protocol::RunEventKind::WaveStart, json!({"steps": batch.iter().map(|s| s.step_id.clone()).collect::<Vec<_>>()}));
                    for step in &batch {
                        let siblings: Vec<String> = batch.iter().filter(|o| o.step_id != step.step_id).flat_map(|o| o.file_scope.clone()).chain(running.values().flat_map(|r| r.scope.clone())).collect();
                        let mut ctx = StepCtx::new(self.candidates.lock().unwrap().clone(), self.current.lock().unwrap().clone(), start_packet.take());
                        ctx.scoped = !alone;
                        ctx.wave = together;
                        if together > 1 {
                            ctx.share = share;
                        }
                        ctx.sibling_scope = siblings;
                        ctx.isolated = can_isolate && !alone;
                        running.insert(step.step_id.clone(), Running { scope: step.file_scope.clone(), isolated: ctx.isolated, share: ctx.share });
                        let index = index_of[&step.step_id];
                        futs.push(Box::pin(async move {
                            let mut ctx = ctx;
                            let verdict = self.run_step(index, &mut ctx).await;
                            Done::Step(index, Box::new(ctx), verdict)
                        }));
                    }
                }
            }
            // The merged tree is checked once nothing else runs, or as soon as a step that needs one of these waits.
            if !verify_running && !unverified.is_empty() && stop.is_none() {
                let waits = open.iter().any(|s| !running.contains_key(&s.step_id) && s.depends_on.iter().any(|d| unverified.iter().any(|u| &u.step_id == d)));
                if running.is_empty() || (waits && running.values().all(|r| r.isolated)) {
                    let batch = std::mem::take(&mut unverified);
                    verifying = batch.iter().map(|u| u.step_id.clone()).collect();
                    verify_running = true;
                    futs.push(Box::pin(async move { Done::Verified(self.verify_merged(batch).await) }));
                }
            }
            let Some(next) = futs.next().await else { break };
            match next {
                Done::Verified(culprits) => {
                    verify_running = false;
                    verifying.clear();
                    for c in culprits {
                        self.send_back(c, &mut given_up);
                    }
                }
                Done::Step(index, mut ctx, verdict) => {
                    let step_id = self.step(index).step_id;
                    running.remove(&step_id);
                    held.clear();
                    self.report_bus();
                    if let Some(last) = ctx.current.clone() {
                        *self.current.lock().unwrap() = Some(last);
                    }
                    *self.packet.lock().unwrap() = None;
                    match verdict {
                        "completed" if ctx.merged_check => unverified.push(Unverified { index, step_id, worker: ctx.current.as_ref().map(|c| c.key()), sandbox: ctx.sandbox.take() }),
                        "completed" => {}
                        "deferred" => {
                            held.insert(step_id);
                        }
                        "failed" => {
                            given_up.push((step_id, ctx.reason.clone()));
                            if ctx.last_packet.is_some() {
                                self.out(|o| o.last_packet = ctx.last_packet.clone());
                            }
                        }
                        other => {
                            if stop.is_none() {
                                stop = Some((other, ctx.reason.clone(), ctx.last_packet.clone(), ctx.packet.clone()));
                            }
                        }
                    }
                }
            }
        }
        // Stopped early: what still waited for its check goes unchecked here (the synthesis pass checks the tree).
        for u in unverified {
            if let Some(sandbox) = u.sandbox {
                self.discard_sandbox(sandbox).await;
            }
        }
        self.settle(stop, &given_up);
    }

    /// The steps already done, and the open ones (in plan order) that no failed step holds back.
    fn open_steps(&self, given_up: &[(String, String)]) -> (HashSet<String>, Vec<Step>) {
        let plan = self.plan.lock().unwrap();
        let done = plan.steps.iter().filter(|s| matches!(s.status.as_str(), "completed" | "skipped")).map(|s| s.step_id.clone()).collect();
        let lost = downstream(&plan.steps, given_up.iter().map(|(id, _)| id.as_str()));
        let open = plan.steps.iter().filter(|s| !matches!(s.status.as_str(), "completed" | "skipped") && !lost.contains(&s.step_id)).cloned().collect();
        (done, open)
    }

    /// How the pass ends once nothing runs.
    fn settle(&self, stop: Option<Stop>, given_up: &[(String, String)]) {
        if let Some((verdict, reason, last_packet, packet)) = stop {
            self.out(|o| {
                o.status = verdict.into();
                if !reason.is_empty() {
                    o.reason = reason;
                }
                if last_packet.is_some() {
                    o.last_packet = last_packet;
                }
            });
            *self.packet.lock().unwrap() = packet;
            return;
        }
        let (_, open) = self.open_steps(given_up);
        if !open.is_empty() {
            if let Some(asked) = self.requested() {
                let (status, reason) = if asked == "pause" { ("paused", "paused by the person") } else { ("cancelled", "cancelled by the person") };
                self.out(|o| (o.status, o.reason) = (status.into(), reason.into()));
                return;
            }
            let ids: Vec<&str> = open.iter().map(|s| s.step_id.as_str()).collect();
            self.out(|o| {
                o.status = "failed".into();
                o.reason = format!("dependency deadlock: no pending step has all of its depends_on completed ({})", ids.join(", "));
            });
            self.emit(harness_protocol::RunEventKind::Deadlock, json!({"pending": ids}));
            return;
        }
        if let Some((id, why)) = given_up.first() {
            let plan = self.plan.lock().unwrap().clone();
            let lost = downstream(&plan.steps, given_up.iter().map(|(g, _)| g.as_str()));
            let blocked: Vec<String> = plan.steps.iter().filter(|s| lost.contains(&s.step_id) && !given_up.iter().any(|(g, _)| *g == s.step_id) && s.status != "completed").map(|s| s.step_id.clone()).collect();
            self.out(|o| {
                o.status = "failed".into();
                o.reason = if blocked.is_empty() { why.clone() } else { format!("{why} (not run, they depend on step {id}: {}; every other step is done and kept)", blocked.join(", ")) };
            });
        }
    }

    /// One build check of the merged tree for the steps that waited on it; when it fails, each is checked alone in the
    /// tree it was built in, and the ones that fail there are taken back out of the project and returned.
    async fn verify_merged(&self, batch: Vec<Unverified>) -> Vec<Culprit> {
        let mut culprits = Vec::new();
        let check = self.cfg.step_check.clone().filter(|_| !self.tree_broken.load(Ordering::Relaxed));
        if let Some(check) = check {
            let ids: Vec<&str> = batch.iter().map(|u| u.step_id.as_str()).collect();
            let problem = {
                let _tree = self.tree_lock.read().await;
                check(self.project.clone()).await
            };
            self.emit(harness_protocol::RunEventKind::WaveCheck, json!({"steps": ids, "ok": problem.is_none(), "problem": problem.as_deref().map(|p| p.chars().take(600).collect::<String>())}));
            if problem.is_some() {
                for u in &batch {
                    let Some(sandbox) = &u.sandbox else { continue };
                    let own = check(sandbox.root.clone()).await;
                    self.emit(harness_protocol::RunEventKind::StepCheck, json!({"step_id": u.step_id, "worker": u.worker, "ok": own.is_none(), "alone": true, "problem": own.as_deref().map(|p| p.chars().take(600).collect::<String>())}));
                    if let Some(problem) = own {
                        let step = self.step(u.index);
                        let _tree = self.tree_lock.write().await;
                        self.rollback(&step, true).await;
                        culprits.push(Culprit { index: u.index, step_id: u.step_id.clone(), worker: u.worker.clone(), problem });
                    }
                }
                if culprits.is_empty() {
                    // Each builds alone, not together: no later step can be judged by a build until synthesis repairs it.
                    self.tree_broken.store(true, Ordering::Relaxed);
                }
            }
        }
        for u in batch {
            if let Some(sandbox) = u.sandbox {
                self.discard_sandbox(sandbox).await;
            }
        }
        culprits
    }

    /// A step whose work broke the merged tree on its own goes back to pending with the compiler's words for its next
    /// attempt, or fails for good once its attempts are spent.
    fn send_back(&self, c: Culprit, given_up: &mut Vec<(String, String)>) {
        let worker = c.worker.clone().unwrap_or_else(|| "?".into());
        let note = format!("{worker}: the change does not build; fix these errors, do not start over blindly:\n{}", c.problem);
        let attempts = self.step(c.index).attempts as usize;
        if attempts >= self.cfg.max_attempts {
            self.update_step(c.index, |s| s.status = "failed".into());
            self.persist_step(c.index);
            given_up.push((c.step_id.clone(), format!("step {} failed {attempts} times: {note}", c.step_id)));
            return;
        }
        {
            let mut carried = self.carried.lock().unwrap();
            let entry = carried.entry(c.step_id.clone()).or_default();
            entry.0.push(note);
            entry.1.extend(c.worker);
        }
        self.update_step(c.index, |s| s.status = "pending".into());
        self.persist_step(c.index);
    }
}
