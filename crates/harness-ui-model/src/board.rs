//! The run board (harness RFC M8c): one pure reducer folds a run's events into lanes, members, posts, "waits on"
//! edges and stalls. No I/O, no clock of its own (`now` is passed in), no model: every state comes from a typed event.
//!
//! * Lanes come from the plan DAG: each weakly connected group of `depends_on` is one lane. A step's `lane` label
//!   names its lane, never regroups it.
//! * Posts come from `bus_messages`; their kind is typed ([`PostKind`]) and their text never changes a state.
//! * Done comes only from `step_result`. A `worker_done` post is shown to the person and nothing more.
//! * Fail closed: an unknown post kind is a read error; a missing input (no `ts`, no runner report) is
//!   [`Shown::Unknown`], never "moving".

use std::collections::{BTreeMap, BTreeSet};

use harness_protocol::{Attention, PostKind, RunEvent, RunEventKind, TERMINAL};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::stall::{self, Stall};

/// One step of the plan, as the board needs it (deserializes from the plan's step objects; other fields ignored).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStep {
    pub step_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub lane: Option<String>,
    #[serde(default)]
    pub file_scope: Vec<String>,
}

/// What the events say a step is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Pending,
    Running,
    NeedsYou,
    Paused,
    Done,
    Failed,
    Cancelled,
    /// A `step_result` status the board does not know.
    Unknown,
}

/// What a step or a lane is shown as, in the board's fixed order (most urgent first).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Shown {
    NeedsYou,
    Stalled,
    /// Failed or cancelled: ranked with the stalls (it holds its lane up) but not a stall rule.
    Failed,
    WaitingOn,
    Moving,
    NotStarted,
    Done,
    Unknown,
}

/// The newest sign of life: which event, when, and what it was.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Sign {
    pub seq: u64,
    pub ts: Option<f64>,
    pub what: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StepRow {
    pub step_id: String,
    pub name: String,
    pub lane: usize,
    pub status: Status,
    pub shown: Shown,
    /// The seq that put the step in its status.
    pub since_seq: Option<u64>,
    pub worker: Option<String>,
    pub attempts: u32,
    pub tokens_in: i64,
    pub tokens_out: i64,
    pub cost_usd: f64,
    pub last_sign: Option<Sign>,
    pub question: Option<String>,
    pub file_scope: Vec<String>,
    pub depends_on: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Lane {
    pub name: String,
    pub steps: Vec<String>,
    pub state: Shown,
    pub done: usize,
    pub total: usize,
    /// The lane's newest post.
    pub now: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Post {
    /// The bus's own seq.
    pub seq: u64,
    /// The event that carried it to the record: replay at N shows only posts with `event_seq <= N`.
    pub event_seq: u64,
    pub ts: Option<f64>,
    pub step: String,
    pub worker: String,
    pub kind: PostKind,
    pub topic: String,
    /// First line only, at most 200 characters: a post's text is shown, never acted on.
    pub line: String,
    pub to: Option<String>,
    pub reply_to: Option<u64>,
    /// `blocked` and `worker_done` go one way, to the person; the board shows them to the person, never to peers.
    pub to_person: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "id")]
pub enum WaitsOn {
    Step(String),
    Person,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Wait {
    pub from: String,
    pub on: WaitsOn,
    /// The event or post that proves it, if any (`depends_on` edges come from the plan).
    pub seq: Option<u64>,
}

/// Is the run's process alive? Reported by the host; the board never guesses.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum Runner {
    Alive,
    Gone,
    Unknown { since: Option<f64> },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AttentionItem {
    pub step_id: Option<String>,
    pub attention: Attention,
    pub text: String,
    pub seq: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum BoardError {
    UnknownPostKind { seq: u64, kind: String },
    BadPost { seq: u64, why: String },
}

impl std::fmt::Display for BoardError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownPostKind { seq, kind } => write!(f, "event #{seq}: unknown post kind {kind:?}"),
            Self::BadPost { seq, why } => write!(f, "event #{seq}: {why}"),
        }
    }
}

impl std::error::Error for BoardError {}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Board {
    pub run_id: String,
    pub quiet_after_s: f64,
    /// The newest event folded in, and its time.
    pub head_seq: u64,
    pub head_ts: Option<f64>,
    pub run_state: Option<String>,
    pub runner: Runner,
    pub steps: Vec<StepRow>,
    pub lanes: Vec<Lane>,
    pub posts: Vec<Post>,
    pub waits: Vec<Wait>,
    pub stalls: Vec<Stall>,
    pub attention: Vec<AttentionItem>,
    #[serde(skip)]
    runner_reported: Option<bool>,
}

fn text(ev: &RunEvent, key: &str) -> Option<String> {
    ev.fields.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn first_line(body: &str) -> String {
    body.lines().find(|l| !l.trim().is_empty()).unwrap_or_default().trim().chars().take(200).collect()
}

/// Weakly connected groups of `depends_on`, in plan order of their first step.
fn lanes_of(plan: &[PlanStep]) -> Vec<Vec<usize>> {
    let index: BTreeMap<&str, usize> = plan.iter().enumerate().map(|(i, s)| (s.step_id.as_str(), i)).collect();
    let mut root: Vec<usize> = (0..plan.len()).collect();
    fn find(root: &mut [usize], i: usize) -> usize {
        let mut i = i;
        while root[i] != i {
            root[i] = root[root[i]];
            i = root[i];
        }
        i
    }
    for (i, step) in plan.iter().enumerate() {
        for dep in &step.depends_on {
            if let Some(&j) = index.get(dep.as_str()) {
                let (a, b) = (find(&mut root, i), find(&mut root, j));
                root[a.max(b)] = a.min(b);
            }
        }
    }
    let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for i in 0..plan.len() {
        let r = find(&mut root, i);
        groups.entry(r).or_default().push(i);
    }
    groups.into_values().collect()
}

impl Board {
    pub fn new(run_id: impl Into<String>, plan: &[PlanStep], quiet_after_s: f64) -> Self {
        let groups = lanes_of(plan);
        let mut lane_of = vec![0; plan.len()];
        let mut lanes = Vec::new();
        for (n, group) in groups.iter().enumerate() {
            for &i in group {
                lane_of[i] = n;
            }
            let name = group.iter().find_map(|&i| plan[i].lane.clone().filter(|l| !l.trim().is_empty())).unwrap_or_else(|| format!("lane {}", n + 1));
            let steps = group.iter().map(|&i| plan[i].step_id.clone()).collect();
            lanes.push(Lane { name, steps, state: Shown::NotStarted, done: 0, total: group.len(), now: None });
        }
        let steps = plan
            .iter()
            .enumerate()
            .map(|(i, s)| StepRow {
                step_id: s.step_id.clone(),
                name: s.name.clone(),
                lane: lane_of[i],
                status: Status::Pending,
                shown: Shown::NotStarted,
                since_seq: None,
                worker: None,
                attempts: 0,
                tokens_in: 0,
                tokens_out: 0,
                cost_usd: 0.0,
                last_sign: None,
                question: None,
                file_scope: s.file_scope.clone(),
                depends_on: s.depends_on.clone(),
            })
            .collect();
        let mut board = Self {
            run_id: run_id.into(),
            quiet_after_s,
            head_seq: 0,
            head_ts: None,
            run_state: None,
            runner: Runner::Unknown { since: None },
            steps,
            lanes,
            posts: Vec::new(),
            waits: Vec::new(),
            stalls: Vec::new(),
            attention: Vec::new(),
            runner_reported: None,
        };
        board.derive(None);
        board
    }

    pub fn step(&self, id: &str) -> Option<&StepRow> {
        self.steps.iter().find(|s| s.step_id == id)
    }

    /// The host's report on the run's process: `Some(true)` alive, `Some(false)` gone, `None` not known.
    pub fn report_runner(&mut self, alive: Option<bool>, now: Option<f64>) {
        self.runner_reported = alive;
        self.derive(now);
    }

    pub fn terminal(&self) -> bool {
        self.run_state.as_deref().is_some_and(|s| TERMINAL.contains(&s))
    }

    fn row(&mut self, id: &str) -> Option<&mut StepRow> {
        self.steps.iter_mut().find(|s| s.step_id == id)
    }

    fn sign(&mut self, id: &str, seq: u64, ts: Option<f64>, what: String) {
        // A late bus flush carries older post times: a sign of life never moves backwards.
        if let Some(row) = self.row(id)
            && row.last_sign.as_ref().and_then(|s| s.ts).is_none_or(|old| ts.is_some_and(|new| new >= old))
        {
            row.last_sign = Some(Sign { seq, ts, what });
        }
    }

    fn set(&mut self, id: &str, seq: u64, status: Status) {
        if let Some(row) = self.row(id) {
            row.status = status;
            row.since_seq = Some(seq);
        }
    }

    /// Fold one event in. Its seq is the next one (the event's position in the log); its time is its `ts` field.
    pub fn reduce(&mut self, event: &RunEvent, now: Option<f64>) -> Result<(), BoardError> {
        let seq = self.head_seq + 1;
        let ts = event.fields.get("ts").and_then(Value::as_f64).filter(|t| t.is_finite());
        let step = text(event, "step_id");
        let what = event.kind.as_str().to_owned();
        match event.kind {
            RunEventKind::StepDispatch => {
                if let Some(id) = &step {
                    self.set(id, seq, Status::Running);
                    let worker = text(event, "worker");
                    if let Some(row) = self.row(id) {
                        row.attempts += 1;
                        row.worker = worker.or(row.worker.take());
                        row.question = None;
                    }
                }
            }
            RunEventKind::StepStart | RunEventKind::Answered => {
                if let Some(id) = &step
                    && self.step(id).is_some_and(|r| matches!(r.status, Status::Pending | Status::NeedsYou | Status::Paused))
                {
                    self.set(id, seq, Status::Running);
                    if let Some(row) = self.row(id) {
                        row.question = None;
                    }
                }
            }
            RunEventKind::StepResult => {
                if let Some(id) = &step {
                    let status = match text(event, "status").as_deref() {
                        Some("completed" | "done" | "skipped") => Status::Done,
                        Some("failed") => Status::Failed,
                        Some("cancelled") => Status::Cancelled,
                        _ => Status::Unknown,
                    };
                    self.set(id, seq, status);
                    let num = |k: &str| event.fields.get(k).and_then(Value::as_f64).unwrap_or(0.0);
                    if let Some(row) = self.row(id) {
                        row.tokens_in += num("tokens_in") as i64;
                        row.tokens_out += num("tokens_out") as i64;
                        row.cost_usd = ((row.cost_usd + num("cost_usd")) * 1e4).round() / 1e4;
                    }
                }
            }
            RunEventKind::NeedsYou => {
                if let Some(id) = &step {
                    self.set(id, seq, Status::NeedsYou);
                    let q = text(event, "question").map(|q| first_line(&q));
                    if let Some(row) = self.row(id) {
                        row.question = q;
                    }
                }
            }
            RunEventKind::Paused => {
                if let Some(id) = &step {
                    self.set(id, seq, Status::Paused);
                }
            }
            RunEventKind::State => self.run_state = text(event, "state"),
            RunEventKind::BusMessages => self.posts_from(event, seq, ts)?,
            _ => {}
        }
        if let Some(id) = &step {
            self.sign(id, seq, ts, what);
        }
        self.head_seq = seq;
        if ts.is_some() {
            self.head_ts = ts;
        }
        self.derive(now);
        Ok(())
    }

    fn posts_from(&mut self, event: &RunEvent, seq: u64, ts: Option<f64>) -> Result<(), BoardError> {
        let Some(messages) = event.fields.get("messages").and_then(Value::as_array) else {
            return Err(BoardError::BadPost { seq, why: "bus_messages without messages".into() });
        };
        for m in messages {
            let field = |k: &str| m.get(k).and_then(Value::as_str).map(str::to_owned);
            let kind_text = field("kind").unwrap_or_default();
            let Some(kind) = PostKind::parse(&kind_text) else { return Err(BoardError::UnknownPostKind { seq, kind: kind_text }) };
            let (Some(from), Some(bus_seq)) = (field("from_step"), m.get("seq").and_then(Value::as_u64)) else {
                return Err(BoardError::BadPost { seq, why: "a post without from_step or seq".into() });
            };
            let post_ts = m.get("ts").and_then(Value::as_f64).filter(|t| t.is_finite()).or(ts);
            self.posts.push(Post {
                seq: bus_seq,
                event_seq: seq,
                ts: post_ts,
                step: from.clone(),
                worker: field("from_worker").unwrap_or_default(),
                kind,
                topic: field("topic").unwrap_or_default(),
                line: first_line(&field("body").unwrap_or_default()),
                to: field("to"),
                reply_to: m.get("reply_to").and_then(Value::as_u64),
                to_person: kind.is_return(),
            });
            self.sign(&from, seq, post_ts, format!("post {}", kind.as_str()));
        }
        Ok(())
    }

    /// Recompute everything derived: shown states, lanes, waits, stalls, attention.
    fn derive(&mut self, now: Option<f64>) {
        let terminal = self.terminal();
        self.runner = match (terminal, self.runner_reported) {
            (_, Some(true)) => Runner::Alive,
            (_, Some(false)) => Runner::Gone,
            (true, None) => Runner::Alive,
            (false, None) => Runner::Unknown { since: self.head_ts },
        };
        let status: BTreeMap<String, Status> = self.steps.iter().map(|s| (s.step_id.clone(), s.status)).collect();
        self.stalls = stall::evaluate(self, now);
        let stalled: BTreeSet<&str> = self.stalls.iter().filter_map(|s| s.step_id.as_deref()).collect();
        let runner_known = !matches!(self.runner, Runner::Unknown { .. });
        let mut shown = Vec::with_capacity(self.steps.len());
        for s in &self.steps {
            let deps_done = s.depends_on.iter().all(|d| status.get(d).is_none_or(|st| *st == Status::Done));
            shown.push(match s.status {
                Status::NeedsYou => Shown::NeedsYou,
                _ if stalled.contains(s.step_id.as_str()) => Shown::Stalled,
                Status::Failed | Status::Cancelled => Shown::Failed,
                Status::Done => Shown::Done,
                Status::Paused => Shown::WaitingOn,
                Status::Running if !runner_known && !terminal => Shown::Unknown,
                Status::Running if s.last_sign.as_ref().and_then(|x| x.ts).is_none() && !terminal => Shown::Unknown,
                Status::Running => Shown::Moving,
                Status::Pending if !deps_done => Shown::WaitingOn,
                Status::Pending => Shown::NotStarted,
                Status::Unknown => Shown::Unknown,
            });
        }
        for (row, shown) in self.steps.iter_mut().zip(shown) {
            row.shown = shown;
        }
        for (n, lane) in self.lanes.iter_mut().enumerate() {
            let members: Vec<&StepRow> = self.steps.iter().filter(|s| s.lane == n).collect();
            lane.state = members.iter().map(|s| s.shown).min().unwrap_or(Shown::Unknown);
            lane.done = members.iter().filter(|s| s.status == Status::Done).count();
            lane.now = self.posts.iter().filter(|p| members.iter().any(|m| m.step_id == p.step)).map(|p| p.seq).max();
        }
        self.waits = self.waits_on();
        self.attention = self.attention_items();
    }

    fn waits_on(&self) -> Vec<Wait> {
        let done = |id: &str| self.step(id).is_some_and(|s| s.status == Status::Done);
        let mut out = Vec::new();
        for s in self.steps.iter().filter(|s| s.status != Status::Done) {
            out.extend(s.depends_on.iter().filter(|d| !done(d)).map(|d| Wait { from: s.step_id.clone(), on: WaitsOn::Step(d.clone()), seq: None }));
            if s.status == Status::NeedsYou {
                out.push(Wait { from: s.step_id.clone(), on: WaitsOn::Person, seq: s.since_seq });
            }
        }
        for q in self.posts.iter().filter(|p| p.kind == PostKind::Question) {
            let Some(to) = &q.to else { continue };
            let answered = self.posts.iter().any(|a| a.kind == PostKind::Answer && (a.reply_to == Some(q.seq) || (a.step == *to && a.to.as_deref() == Some(&q.step) && a.seq > q.seq)));
            if !answered && !done(&q.step) && self.step(to).is_some() {
                out.push(Wait { from: q.step.clone(), on: WaitsOn::Step(to.clone()), seq: Some(q.seq) });
            }
        }
        out
    }

    fn attention_items(&self) -> Vec<AttentionItem> {
        let mut out: Vec<AttentionItem> = self
            .steps
            .iter()
            .filter(|s| s.status == Status::NeedsYou)
            .map(|s| AttentionItem { step_id: Some(s.step_id.clone()), attention: Attention::Blocked, text: format!("{} asks: {}", s.step_id, s.question.clone().unwrap_or_default()), seq: s.since_seq })
            .collect();
        out.extend(self.stalls.iter().map(|st| AttentionItem { step_id: st.step_id.clone(), attention: Attention::Escalated, text: st.reason.clone(), seq: st.evidence.last().copied() }));
        out.sort_by_key(|a| a.attention);
        out
    }

    /// Counts for a header line.
    pub fn summary(&self) -> (usize, usize, usize, usize) {
        let done = self.steps.iter().filter(|s| s.status == Status::Done).count();
        let needs = self.steps.iter().filter(|s| s.status == Status::NeedsYou).count();
        (done, self.steps.len(), needs, self.stalls.len())
    }
}
