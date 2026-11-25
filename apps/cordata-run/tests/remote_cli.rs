//! `cordata remote init | start | status | destroy` against fakes (harness RFC R1/R4): no AWS account, no box, no
//! network. `init` shows the cost and spends nothing without a yes (the Tailscale key is not even read); the box record
//! lives in the ledger; `destroy` asks, and refuses open runs unless forced; the SSH side reads the box's
//! `status --json` through a fake `ssh`.

use std::sync::Mutex;

use cordata_run::remote::{self, BoxEntry, SshBox, current, running_hours_today};
use remote_ec2::wake::BoxSession;
use remote_ec2::{AmiFilter, BoxFuture, BoxSpec, Ec2Api, Ec2Provisioner, Instance, InstanceState, LaunchRequest, TAG_KEY, TAG_VALUE};
use store_sqlite::SqliteStore;

const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const NOW: f64 = 1_700_050_000.0;

struct Ec2 {
    calls: Mutex<Vec<String>>,
    state: Mutex<Option<InstanceState>>,
}

impl Ec2 {
    fn new(state: Option<InstanceState>) -> Self {
        Self { calls: Mutex::default(), state: Mutex::new(state) }
    }
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
    fn note(&self, s: String) {
        self.calls.lock().unwrap().push(s);
    }
}

impl Ec2Api for Ec2 {
    fn find_image<'a>(&'a self, _: &'a AmiFilter) -> BoxFuture<'a, Result<Option<String>, String>> {
        Box::pin(async { Ok(Some("ami-1".to_owned())) })
    }
    fn run_instance<'a>(&'a self, request: &'a LaunchRequest) -> BoxFuture<'a, Result<String, String>> {
        self.note(format!("run {}", request.instance_type));
        *self.state.lock().unwrap() = Some(InstanceState::Running);
        Box::pin(async { Ok("i-1".to_owned()) })
    }
    fn describe<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<Option<Instance>, String>> {
        let state = *self.state.lock().unwrap();
        let i = state.map(|state| Instance { id: id.to_owned(), state, tags: vec![(TAG_KEY.into(), TAG_VALUE.into())], healthy: true });
        Box::pin(async move { Ok(i) })
    }
    fn start<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), String>> {
        self.note(format!("start {id}"));
        *self.state.lock().unwrap() = Some(InstanceState::Running);
        Box::pin(async { Ok(()) })
    }
    fn terminate<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), String>> {
        self.note(format!("terminate {id}"));
        *self.state.lock().unwrap() = Some(InstanceState::Terminated);
        Box::pin(async { Ok(()) })
    }
    fn disable_metadata<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), String>> {
        self.note(format!("metadata off {id}"));
        Box::pin(async { Ok(()) })
    }
}

struct Session {
    up: bool,
    open: Result<Vec<(String, bool)>, String>,
}

impl BoxSession for Session {
    fn reachable<'a>(&'a self) -> BoxFuture<'a, bool> {
        let up = self.up;
        Box::pin(async move { up })
    }
    fn push_secrets<'a>(&'a self) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
    fn open_runs<'a>(&'a self) -> BoxFuture<'a, Result<Vec<(String, bool)>, String>> {
        let open = self.open.clone();
        Box::pin(async move { open })
    }
    fn resume<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
}

fn provisioner(state: Option<InstanceState>) -> Ec2Provisioner<Ec2> {
    let mut p = Ec2Provisioner::new(Ec2::new(state));
    p.wait = Box::new(|| Box::pin(async {}));
    p.health_checks = 2;
    p
}

fn spec() -> BoxSpec {
    BoxSpec::new("box", "us-east-1", "sg-1", "https://example.test/cordata.tar.gz", SHA)
}

fn store(dir: &tempfile::TempDir) -> SqliteStore {
    SqliteStore::open(&dir.path().join("state.db")).unwrap()
}

async fn launched(p: &Ec2Provisioner<Ec2>, store: &SqliteStore) {
    let mut out = Vec::new();
    remote::init(p, store, &spec(), || Ok("tskey-auth-0123456789abcdef".into()), &mut |_| true, &mut out, NOW).await.expect("launches");
}

#[tokio::test(flavor = "current_thread")]
async fn init_shows_the_cost_and_spends_nothing_without_a_yes() {
    let dir = tempfile::tempdir().unwrap();
    let (p, store) = (provisioner(None), store(&dir));
    let mut out = Vec::new();
    let mut asked = Vec::new();
    let err = remote::init(&p, &store, &spec(), || panic!("the key is read only after a yes"), &mut |q| {
        asked.push(q.to_owned());
        false
    }, &mut out, NOW)
    .await
    .unwrap_err();
    assert!(err.contains("nothing was launched"), "{err}");
    let shown = String::from_utf8(out).unwrap();
    assert!(shown.contains("running ~$") && shown.contains("stopped ~$"), "the cost comes first: {shown}");
    assert_eq!(asked, ["continue? [y/N] "]);
    assert!(p.api().calls().is_empty(), "no EC2 call: {:?}", p.api().calls());
    assert_eq!(current(&store, "box"), None);
}

#[tokio::test(flavor = "current_thread")]
async fn init_launches_after_a_yes_and_keeps_the_box_in_the_ledger() {
    let dir = tempfile::tempdir().unwrap();
    let (p, store) = (provisioner(None), store(&dir));
    launched(&p, &store).await;
    assert_eq!(p.api().calls(), ["run t4g.medium", "metadata off i-1"]);
    let entry = current(&store, "box").expect("recorded");
    assert_eq!((entry.op.as_str(), entry.instance_id.as_str(), entry.region.as_str()), ("init", "i-1", "us-east-1"));
    assert!(entry.per_running_hour > 0.0 && entry.per_stopped_month > 0.0);

    let mut out = Vec::new();
    let again = remote::init(&p, &store, &spec(), || Ok("tskey-auth-0123456789abcdef".into()), &mut |_| true, &mut out, NOW).await.unwrap_err();
    assert!(again.contains("exists"), "one box per name: {again}");

    let missing_key = remote::init(&provisioner(None), &store, &BoxSpec { name: "other".into(), ..spec() }, || Err("no key".into()), &mut |_| true, &mut out, NOW).await;
    assert_eq!(missing_key.unwrap_err(), "no key");
}

#[tokio::test(flavor = "current_thread")]
async fn start_wakes_the_box_and_status_gives_the_days_cost() {
    let dir = tempfile::tempdir().unwrap();
    let (p, store) = (provisioner(None), store(&dir));
    assert!(remote::start(&p, &store, &Session { up: true, open: Ok(vec![]) }, "box", 2, NOW).await.unwrap_err().contains("no box called box"));
    launched(&p, &store).await;
    *p.api().state.lock().unwrap() = Some(InstanceState::Stopped);

    let stopped = remote::status(p.api(), &store, "box", NOW, NOW - 3600.0 * 5.0).await.unwrap();
    assert_eq!((stopped.state.as_str(), stopped.hours_today), ("stopped", 0.0));
    assert!(stopped.cost_line.starts_with("today ~$"), "{}", stopped.cost_line);

    let unreachable = remote::start(&p, &store, &Session { up: false, open: Ok(vec![]) }, "box", 2, NOW).await.unwrap_err();
    assert!(unreachable.contains("tailnet"), "{unreachable}");
    let resumed = remote::start(&p, &store, &Session { up: true, open: Ok(vec![("run-1".into(), false)]) }, "box", 2, NOW + 60.0).await.unwrap();
    assert!(resumed.is_empty(), "runs resume from their units, not over SSH");
    assert!(p.api().calls().contains(&"start i-1".to_owned()));

    let running = remote::status(p.api(), &store, "box", NOW + 60.0 + 7200.0, NOW - 3600.0).await.unwrap();
    assert_eq!(running.state, "running");
    assert!((running.hours_today - 2.0).abs() < 1e-9, "from the last start: {}", running.hours_today);
    assert!(running.cost_line.contains("2.0 h running"), "{}", running.cost_line);
}

#[tokio::test(flavor = "current_thread")]
async fn destroy_asks_and_refuses_open_runs_unless_forced() {
    let dir = tempfile::tempdir().unwrap();
    let (p, store) = (provisioner(None), store(&dir));
    launched(&p, &store).await;
    let busy = Session { up: true, open: Ok(vec![("run-1".into(), false)]) };

    let no = remote::destroy(&p, &store, &busy, "box", true, &mut |q| !q.contains("cannot be undone"), NOW).await.unwrap_err();
    assert!(no.contains("nothing was destroyed"), "{no}");
    let refused = remote::destroy(&p, &store, &busy, "box", false, &mut |_| true, NOW).await.unwrap_err();
    assert!(refused.contains("run-1"), "{refused}");
    let blind = remote::destroy(&p, &store, &Session { up: false, open: Err("no answer".into()) }, "box", false, &mut |_| true, NOW).await.unwrap_err();
    assert!(blind.contains("cannot tell"), "a box that cannot be asked is not taken as empty: {blind}");
    assert!(!p.api().calls().iter().any(|c| c.starts_with("terminate")));

    remote::destroy(&p, &store, &busy, "box", true, &mut |_| true, NOW).await.expect("forced");
    assert!(p.api().calls().contains(&"terminate i-1".to_owned()));
    assert_eq!(current(&store, "box"), None, "a destroyed box is gone from the ledger");
}

#[test]
fn hours_today_count_only_a_running_box_from_its_last_start_or_midnight() {
    let e = |op: &str, ts: f64| BoxEntry { op: op.into(), name: "box".into(), region: "r".into(), instance_id: "i".into(), per_running_hour: 0.04, per_stopped_month: 2.4, ts };
    let log = [e("start", 1000.0), e("init", 0.0)];
    assert_eq!(running_hours_today(&log, false, 9000.0, 0.0), 0.0);
    assert_eq!(running_hours_today(&log, true, 1000.0 + 3600.0, 0.0), 1.0);
    assert_eq!(running_hours_today(&log, true, 7200.0 + 3600.0, 7200.0), 1.0, "midnight bounds it");
    let recreated = [e("init", 2000.0), e("destroy", 1500.0), e("start", 5000.0)];
    assert_eq!(running_hours_today(&recreated, true, 2000.0 + 3600.0, 0.0), 1.0, "prior destroyed box events are ignored");
}

#[test]
fn init_arguments_make_the_spec() {
    use clap::Parser as _;
    #[derive(clap::Parser)]
    struct Cli {
        #[command(subcommand)]
        command: remote::RemoteCommand,
    }
    let cli = Cli::try_parse_from(["remote", "init", "--security-group", "sg-9", "--binaries-url", "https://x.test/c.tgz", "--binaries-sha256", SHA, "--disk-gb", "40", "--idle-min", "10"]).unwrap();
    let spec = remote::spec_from(&cli.command).unwrap();
    assert_eq!((spec.name.as_str(), spec.region.as_str(), spec.security_group_id.as_str(), spec.disk_gb, spec.idle_stop_min), ("box", "us-east-1", "sg-9", 40, 10));
    assert!(remote_ec2::plan(&spec).is_ok());
}

/// The SSH side: `status --json` through a fake `ssh` on the box's login-shell allowlist.
#[tokio::test(flavor = "current_thread")]
async fn the_box_is_asked_through_its_allowlist() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let fake = |name: &str, body: &str| {
        let path = dir.path().join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    };
    let args_log = dir.path().join("args");
    let ok = fake("ssh-ok", &format!("echo \"$@\" > '{}'\necho '{{\"runs\": [], \"open_runs\": [{{\"run_id\": \"run-7\", \"state\": \"paused\"}}]}}'", args_log.display()));
    let old = fake("ssh-old", "echo '{\"runs\": []}'");
    let down = fake("ssh-down", "echo 'ssh: connect to host box: Operation timed out' >&2; exit 255");
    let with = |program| SshBox { program, ..SshBox::new("box") };

    let session = with(ok);
    assert!(session.reachable().await);
    assert_eq!(session.open_runs().await.unwrap(), [("run-7".to_owned(), false)]);
    let args = std::fs::read_to_string(&args_log).unwrap();
    assert!(args.trim_end().ends_with("box -- status --json"), "{args}");
    assert!(args.contains("BatchMode=yes"), "{args}");
    session.push_secrets().await.expect("nothing to push");
    assert!(SshBox { secrets: vec!["ollama".into()], ..with(dir.path().join("ssh-ok")) }.push_secrets().await.is_err(), "no receiver yet: refused, not dropped");

    assert!(with(old).open_runs().await.unwrap_err().contains("open_runs"), "an older box cannot say none is open");
    let down = with(down);
    assert!(!down.reachable().await);
    assert!(down.open_runs().await.unwrap_err().contains("timed out"));
    assert!(SshBox::new("-oProxyCommand=x").open_runs().await.unwrap_err().contains("not a host"));
}
