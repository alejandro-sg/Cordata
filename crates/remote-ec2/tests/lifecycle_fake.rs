//! R4 gate: waking a stopped box starts it, waits for the tailnet, pushes secrets only to a box that answered and
//! resumes only the parked runs after that; destroy refuses while runs are open unless forced; the cost line and the
//! budget are what they say. All against fakes: no account, no box.

use std::sync::Mutex;

use remote_ec2::wake::{BoxSession, WakeError, budget, daily_cost_line, destroy_checked, wake};
use remote_ec2::{AmiFilter, BoxFuture, BoxRecord, Ec2Api, Ec2Provisioner, Instance, InstanceState, LaunchRequest, TAG_KEY, TAG_VALUE, plan, BoxSpec};

#[derive(Default)]
struct Log(Mutex<Vec<String>>);

impl Log {
    fn note(&self, s: impl Into<String>) {
        self.0.lock().unwrap().push(s.into());
    }
    fn all(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

/// A stopped, tagged instance.
struct Ec2<'l>(&'l Log);

impl Ec2Api for Ec2<'_> {
    fn find_image<'a>(&'a self, _: &'a AmiFilter) -> BoxFuture<'a, Result<Option<String>, String>> {
        Box::pin(async { Ok(None) })
    }
    fn run_instance<'a>(&'a self, _: &'a LaunchRequest) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async { Err("not in this test".to_owned()) })
    }
    fn describe<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<Option<Instance>, String>> {
        let i = Instance { id: id.to_owned(), state: InstanceState::Stopped, tags: vec![(TAG_KEY.into(), TAG_VALUE.into())], healthy: false };
        Box::pin(async move { Ok(Some(i)) })
    }
    fn start<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), String>> {
        self.0.note(format!("ec2 start {id}"));
        Box::pin(async { Ok(()) })
    }
    fn terminate<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), String>> {
        self.0.note(format!("ec2 terminate {id}"));
        Box::pin(async { Ok(()) })
    }
    fn disable_metadata<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
}

struct Session<'l> {
    log: &'l Log,
    /// The tailnet answers after this many tries (`None`: never).
    up_after: Option<usize>,
    tries: Mutex<usize>,
    runs: Vec<(String, bool)>,
    /// The box cannot be asked about its runs.
    unreachable_runs: bool,
}

impl BoxSession for Session<'_> {
    fn reachable<'a>(&'a self) -> BoxFuture<'a, bool> {
        let mut t = self.tries.lock().unwrap();
        *t += 1;
        let up = self.up_after.is_some_and(|n| *t > n);
        self.log.note(format!("tailnet {up}"));
        Box::pin(async move { up })
    }
    fn push_secrets<'a>(&'a self) -> BoxFuture<'a, Result<(), String>> {
        self.log.note("push secrets");
        Box::pin(async { Ok(()) })
    }
    fn open_runs<'a>(&'a self) -> BoxFuture<'a, Result<Vec<(String, bool)>, String>> {
        let runs = self.runs.clone();
        let fail = self.unreachable_runs;
        Box::pin(async move { if fail { Err("no answer".to_owned()) } else { Ok(runs) } })
    }
    fn resume<'a>(&'a self, run: &'a str) -> BoxFuture<'a, Result<(), String>> {
        self.log.note(format!("resume {run}"));
        Box::pin(async { Ok(()) })
    }
}

fn provisioner(log: &Log) -> Ec2Provisioner<Ec2<'_>> {
    let mut p = Ec2Provisioner::new(Ec2(log));
    p.wait = Box::new(|| Box::pin(async {}));
    p
}

fn record() -> BoxRecord {
    BoxRecord { name: "box".into(), region: "us-east-1".into(), instance_id: "i-0abc".into() }
}

#[tokio::test]
async fn wake_starts_waits_pushes_then_resumes_the_parked_runs() {
    let log = Log::default();
    let session = Session { log: &log, up_after: Some(2), tries: Mutex::new(0), unreachable_runs: false, runs: vec![("r-1".into(), true), ("r-2".into(), false), ("r-3".into(), true)] };
    let resumed = wake(&provisioner(&log), &record(), &session, 10).await.unwrap();
    assert_eq!(resumed, ["r-1", "r-3"], "only parked runs are resumed; a running one resumes itself");
    assert_eq!(log.all(), ["ec2 start i-0abc", "tailnet false", "tailnet false", "tailnet true", "push secrets", "resume r-1", "resume r-3"]);
}

#[tokio::test]
async fn a_box_that_never_answers_gets_no_secrets() {
    let log = Log::default();
    let session = Session { log: &log, up_after: None, tries: Mutex::new(0), unreachable_runs: false, runs: vec![("r-1".into(), true)] };
    assert_eq!(wake(&provisioner(&log), &record(), &session, 3).await, Err(WakeError::Unreachable));
    assert!(!log.all().iter().any(|l| l == "push secrets" || l.starts_with("resume")));
}

#[tokio::test]
async fn destroy_refuses_open_runs_unless_forced() {
    let log = Log::default();
    let busy = Session { log: &log, up_after: Some(0), tries: Mutex::new(0), unreachable_runs: false, runs: vec![("r-1".into(), true)] };
    assert_eq!(destroy_checked(&provisioner(&log), &record(), &busy, false).await, Err(WakeError::RunsOpen(vec!["r-1".into()])));
    assert!(!log.all().iter().any(|l| l.contains("terminate")));
    destroy_checked(&provisioner(&log), &record(), &busy, true).await.unwrap();
    assert!(log.all().contains(&"ec2 terminate i-0abc".to_owned()));
    let idle = Session { log: &log, up_after: Some(0), tries: Mutex::new(0), unreachable_runs: false, runs: vec![] };
    destroy_checked(&provisioner(&log), &record(), &idle, false).await.unwrap();
}

#[test]
fn the_daily_cost_line_and_the_budget() {
    let spec = BoxSpec::new("box", "us-east-1", "sg-0123456789abcdef0", "https://example.invalid/c.tar.gz", &"ab".repeat(32));
    let cost = plan(&spec).unwrap().cost;
    assert_eq!(daily_cost_line(&cost, 3.0), "today ~$0.20 (3.0 h running at $0.0386/h + disk $0.08/day)");
    assert_eq!(daily_cost_line(&cost, 99.0), daily_cost_line(&cost, 24.0), "a day has 24 hours");
    let b = budget(15.0, "person@example.invalid");
    assert_eq!(b["Budget"]["BudgetLimit"]["Amount"], "15.00");
    assert_eq!(b["Budget"]["CostFilters"]["TagKeyValue"][0], format!("user:{TAG_KEY}${TAG_VALUE}"));
    assert_eq!(b["NotificationsWithSubscribers"][0]["Notification"]["Threshold"], 100.0);
}

/// A box that cannot say whether runs are open is not destroyed without --force.
#[tokio::test]
async fn destroy_refuses_when_the_box_cannot_be_asked() {
    let log = Log::default();
    let silent = Session { log: &log, up_after: None, tries: Mutex::new(0), unreachable_runs: true, runs: vec![] };
    assert!(matches!(destroy_checked(&provisioner(&log), &record(), &silent, false).await, Err(WakeError::Runs(_))));
    assert!(!log.all().iter().any(|l| l.contains("terminate")));
}
