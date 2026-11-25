//! `cordata remote init | start | status | destroy` (harness RFC R1, R4): the laptop's side of a Cordata box on EC2.
//!
//! * `init` shows [`remote_ec2::ProvisionPlan::render`] (the cost first) and launches only after the person's yes; the
//!   one-time Tailscale key is read from the Keychain only after that yes.
//! * `start` wakes a stopped box ([`remote_ec2::wake::wake`]); `destroy` goes through
//!   [`remote_ec2::wake::destroy_checked`] (refused while a run on the box has not ended, unless `--force`) and asks
//!   first, since it deletes the disk.
//! * `status` prints the instance's state and today's cost line ([`remote_ec2::wake::daily_cost_line`]).
//! * The box record (name, region, instance id, cost rates) lives in the ledger as append-only `remote_box` events:
//!   the newest event for a name is the box; a `destroy` event ends it.
//! * AWS credentials come only from the Keychain or an SSO profile (`remote_ec2::sdk::Ec2Sdk`, feature `aws`); the
//!   box never gets one. Everything here is generic over [`Ec2Api`] and [`BoxSession`] so the tests drive fakes.
//!
//! What the box side cannot do yet: there is no receiver for pushed secrets (so a box whose runs need a pushed key is
//! refused at `start` rather than started half-way), and runs are resumed by their systemd units at boot, not over SSH.

use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::time::Duration;

use remote_ec2::wake::{self, BoxSession, WakeError};
use remote_ec2::{BoxFuture, BoxRecord, BoxSpec, Ec2Api, Ec2Provisioner, InstanceState};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use store_sqlite::SqliteStore;

/// The ledger event kind that holds box records.
pub const EVENT: &str = "remote_box";
/// Keychain service of the one-time, pre-authorised, tagged Tailscale auth key (`security add-generic-password -s …`).
pub const KEYCHAIN_TAILSCALE: &str = "cordata-tailscale-authkey";

/// One ledger entry for a box.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BoxEntry {
    /// `init`, `start` or `destroy`.
    pub op: String,
    pub name: String,
    pub region: String,
    pub instance_id: String,
    pub per_running_hour: f64,
    pub per_stopped_month: f64,
    pub ts: f64,
}

impl BoxEntry {
    pub fn record(&self) -> BoxRecord {
        BoxRecord { name: self.name.clone(), region: self.region.clone(), instance_id: self.instance_id.clone() }
    }
}

fn entries(store: &SqliteStore, name: &str) -> Vec<BoxEntry> {
    store.recent_events(EVENT, 10_000).into_iter().filter_map(|v| serde_json::from_value::<BoxEntry>(v).ok()).filter(|e| e.name == name).collect()
}

/// The box called `name`, unless there is none or it was destroyed.
pub fn current(store: &SqliteStore, name: &str) -> Option<BoxEntry> {
    entries(store, name).into_iter().next().filter(|e| e.op != "destroy")
}

fn append_entry(store: &SqliteStore, entry: &BoxEntry) -> Result<(), String> {
    store.append_event(EVENT, &serde_json::to_value(entry).expect("serializes"), None, Some("cordata-remote")).map_err(|e| format!("the ledger: {e}"))
}

fn note(store: &SqliteStore, base: &BoxEntry, op: &str, ts: f64) -> Result<(), String> {
    let entry = BoxEntry { op: op.to_owned(), ts, ..base.clone() };
    append_entry(store, &entry)
}

/// Hours the box ran today, as far as the laptop knows: from its last start (or launch) today, or from midnight, until
/// now, if it is running now. The box stops itself and does not report it, so a box that ran earlier and stopped counts
/// 0 here: a lower bound.
pub fn running_hours_today(entries: &[BoxEntry], running: bool, now: f64, midnight: f64) -> f64 {
    if !running {
        return 0.0;
    }
    // `entries` is newest-first; stop at any prior `destroy` so an earlier box with the same name cannot bleed in.
    let since = entries.iter().take_while(|e| e.op != "destroy").filter(|e| e.op == "start" || e.op == "init").map(|e| e.ts).fold(f64::MIN, f64::max).max(midnight);
    ((now - since) / 3600.0).clamp(0.0, 24.0)
}

/// `remote init`: plan, show the cost, ask, then launch and record. `tailscale_key` is called only after the yes.
pub async fn init<A: Ec2Api>(
    provisioner: &Ec2Provisioner<A>,
    store: &SqliteStore,
    spec: &BoxSpec,
    tailscale_key: impl FnOnce() -> Result<String, String>,
    ask: &mut dyn FnMut(&str) -> bool,
    out: &mut dyn Write,
    now: f64,
) -> Result<BoxRecord, String> {
    if let Some(existing) = current(store, &spec.name) {
        return Err(format!("a box called {} exists ({}); `cordata remote destroy --name {}` first", spec.name, existing.instance_id, spec.name));
    }
    let plan = remote_ec2::plan(spec).map_err(|e| e.to_string())?;
    let _ = write!(out, "{}", plan.render());
    if !ask("continue? [y/N] ") {
        return Err("nothing was launched".into());
    }
    let key = tailscale_key()?;
    let cost = plan.cost.clone();
    let record = provisioner.apply(&plan.confirm(), &key).await.map_err(|e| e.to_string())?;
    let entry = BoxEntry {
        op: "init".into(),
        name: record.name.clone(),
        region: record.region.clone(),
        instance_id: record.instance_id.clone(),
        per_running_hour: cost.per_running_hour,
        per_stopped_month: cost.per_stopped_month,
        ts: now,
    };
    append_entry(store, &entry)?;
    let _ = writeln!(out, "  ✓ {} launched and healthy · metadata endpoint disabled", record.instance_id);
    let _ = writeln!(out, "  next  approve {} in your Tailscale admin console if asked, then `ssh {} -- status`", record.name, record.name);
    let _ = writeln!(out, "        log claude in on the box yourself (Cordata never sees the token)");
    Ok(record)
}

/// `remote start`: wake the box, then record the start. Returns the runs it resumed.
pub async fn start<A: Ec2Api, S: BoxSession>(provisioner: &Ec2Provisioner<A>, store: &SqliteStore, session: &S, name: &str, checks: u32, now: f64) -> Result<Vec<String>, String> {
    let entry = current(store, name).ok_or_else(|| format!("no box called {name}; `cordata remote init --name {name}`"))?;
    let resumed = wake::wake(provisioner, &entry.record(), session, checks).await;
    // The instance was started even when the tailnet or the secrets failed after: its running hours count from now.
    if !matches!(resumed, Err(WakeError::Provision(_))) {
        note(store, &entry, "start", now)?;
    }
    resumed.map_err(|e| e.to_string())
}

/// What `remote status` reports.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Status {
    pub name: String,
    pub instance_id: String,
    pub region: String,
    pub state: String,
    pub hours_today: f64,
    pub cost_line: String,
}

/// `remote status`: the instance's state, and today's cost.
pub async fn status<A: Ec2Api>(api: &A, store: &SqliteStore, name: &str, now: f64, midnight: f64) -> Result<Status, String> {
    let history = entries(store, name);
    let entry = history.first().filter(|e| e.op != "destroy").ok_or_else(|| format!("no box called {name}"))?;
    let instance = api.describe(&entry.instance_id).await.map_err(|e| format!("EC2: {e}"))?;
    let state = match instance.as_ref().map(|i| i.state) {
        Some(InstanceState::Pending) => "pending",
        Some(InstanceState::Running) => "running",
        Some(InstanceState::Stopping) => "stopping",
        Some(InstanceState::Stopped) => "stopped",
        Some(InstanceState::Terminated) | None => "gone",
    };
    let running = matches!(state, "running" | "pending" | "stopping");
    let hours = running_hours_today(&history, running, now, midnight);
    let cost = remote_ec2::Cost { per_running_hour: entry.per_running_hour, per_stopped_month: entry.per_stopped_month, at_100_hours: 0.0 };
    Ok(Status { name: entry.name.clone(), instance_id: entry.instance_id.clone(), region: entry.region.clone(), state: state.into(), hours_today: hours, cost_line: wake::daily_cost_line(&cost, hours) })
}

/// `remote destroy`: refused while a run has not ended (unless `force`), asked about first, then recorded.
pub async fn destroy<A: Ec2Api, S: BoxSession>(
    provisioner: &Ec2Provisioner<A>,
    store: &SqliteStore,
    session: &S,
    name: &str,
    force: bool,
    ask: &mut dyn FnMut(&str) -> bool,
    now: f64,
) -> Result<(), String> {
    let entry = current(store, name).ok_or_else(|| format!("no box called {name}"))?;
    if !ask(&format!("destroy {name} ({}) and its disk? This cannot be undone. [y/N] ", entry.instance_id)) {
        return Err("nothing was destroyed".into());
    }
    wake::destroy_checked(provisioner, &entry.record(), session, force).await.map_err(|e| e.to_string())?;
    note(store, &entry, "destroy", now)
}

/// The box over SSH (Tailscale SSH to its login-shell allowlist, `serve-ssh`): only `status --json` is used.
pub struct SshBox {
    pub host: String,
    pub program: PathBuf,
    pub options: Vec<String>,
    /// Keys the box's runs need pushed into memory. None today: no box-side receiver exists yet, so any is refused.
    pub secrets: Vec<String>,
    pub timeout: Duration,
}

impl SshBox {
    pub fn new(host: &str) -> Self {
        let options = crate::remote_run::DEFAULT_SSH_OPTS.map(str::to_owned).to_vec();
        Self { host: host.to_owned(), program: "ssh".into(), options, secrets: Vec::new(), timeout: Duration::from_secs(30) }
    }

    async fn status_json(&self) -> Result<Value, String> {
        if !remote_ssh::valid_host(&self.host) {
            return Err(format!("not a host name: {:?}", self.host));
        }
        let mut cmd = tokio::process::Command::new(&self.program);
        cmd.args(&self.options).arg(&self.host).args(["--", "status", "--json"]).stdin(std::process::Stdio::null()).kill_on_drop(true);
        let out = tokio::time::timeout(self.timeout, cmd.output()).await.map_err(|_| "no answer".to_owned())?.map_err(|e| format!("{}: {e}", self.program.display()))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(err.lines().last().unwrap_or("ssh failed").trim().to_owned());
        }
        serde_json::from_slice(&out.stdout).map_err(|e| format!("status --json: {e}"))
    }
}

/// The runs that have not ended, from a box's `status --json` (`open_runs`). A box too old to list them all cannot say
/// that none is open: that is an error, never an empty list.
pub fn open_runs(status: &Value) -> Result<Vec<(String, bool)>, String> {
    let list = status.get("open_runs").and_then(Value::as_array).ok_or("the box's status has no open_runs (update the box's cordata)")?;
    // Runs come back at boot from their own units, so none is "parked" for wake to resume over SSH.
    Ok(list.iter().filter_map(|r| r.get("run_id").and_then(Value::as_str)).map(|id| (id.to_owned(), false)).collect())
}

impl BoxSession for SshBox {
    fn reachable<'a>(&'a self) -> BoxFuture<'a, bool> {
        Box::pin(async move { self.status_json().await.is_ok() })
    }

    fn push_secrets<'a>(&'a self) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            if self.secrets.is_empty() {
                Ok(())
            } else {
                Err(format!("the box cannot take pushed secrets yet ({}): no receiver on the box", self.secrets.join(", ")))
            }
        })
    }

    fn open_runs<'a>(&'a self) -> BoxFuture<'a, Result<Vec<(String, bool)>, String>> {
        Box::pin(async move { open_runs(&self.status_json().await?) })
    }

    fn resume<'a>(&'a self, run_id: &'a str) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move { Err(format!("{run_id}: runs resume from their systemd unit at boot; there is no resume over SSH")) })
    }
}

/// `[y/N]` on the terminal: only `y` or `yes` is a yes; end of input is a no.
pub fn ask_terminal(prompt: &str) -> bool {
    eprint!("{prompt}");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    if std::io::stdin().lock().read_line(&mut line).unwrap_or(0) == 0 {
        return false;
    }
    matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

/// Local midnight before `now` (unix seconds).
pub fn local_midnight(now: f64) -> f64 {
    let secs = now as libc::time_t;
    // SAFETY: `localtime_r` writes only into `tm`.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&secs, &mut tm).is_null() {
            return now - now.rem_euclid(86_400.0);
        }
        now - f64::from(tm.tm_hour * 3600 + tm.tm_min * 60 + tm.tm_sec)
    }
}

/// `status` as text or JSON.
pub fn render_status(status: &Status, as_json: bool) -> String {
    if as_json {
        return serde_json::to_string_pretty(&json!(status)).expect("serializes");
    }
    format!("{}  {} · {} · {}\n      {}", status.name, status.state, status.instance_id, status.region, status.cost_line)
}

/// `cordata remote …`.
#[derive(Debug, Clone, clap::Subcommand)]
pub enum RemoteCommand {
    /// plan a box, show what it costs, and launch it after your yes
    Init {
        #[arg(long, default_value = "box")]
        name: String,
        #[arg(long, default_value = "us-east-1")]
        region: String,
        /// the security group (sg-…) you created once with no inbound rules
        #[arg(long)]
        security_group: String,
        /// where the box fetches Cordata's musl binaries (https)
        #[arg(long)]
        binaries_url: String,
        /// their pinned SHA-256
        #[arg(long)]
        binaries_sha256: String,
        #[arg(long)]
        instance_type: Option<String>,
        #[arg(long)]
        disk_gb: Option<u32>,
        #[arg(long)]
        subnet: Option<String>,
        #[arg(long)]
        idle_min: Option<u32>,
        /// use this IAM Identity Center profile instead of the Keychain key pair
        #[arg(long)]
        sso_profile: Option<String>,
    },
    /// start a stopped box and wait for it on the tailnet; its runs resume from their units
    Start {
        #[arg(long, default_value = "box")]
        name: String,
        #[arg(long)]
        sso_profile: Option<String>,
    },
    /// the box's state and today's cost
    Status {
        #[arg(long, default_value = "box")]
        name: String,
        #[arg(long)]
        sso_profile: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// fetch a remote run's published result into the local branch cordata/RUN (in the current repository)
    Pull {
        run_id: String,
        #[arg(long, default_value = "box")]
        name: String,
    },
    /// terminate the box and its disk (refused while a run on it has not ended, unless --force)
    Destroy {
        #[arg(long, default_value = "box")]
        name: String,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        sso_profile: Option<String>,
    },
}

impl RemoteCommand {
    pub fn sso_profile(&self) -> Option<&str> {
        match self {
            Self::Init { sso_profile, .. } | Self::Start { sso_profile, .. } | Self::Status { sso_profile, .. } | Self::Destroy { sso_profile, .. } => sso_profile.as_deref(),
            Self::Pull { .. } => None,
        }
    }
}

/// The spec `init` plans, from its arguments.
pub fn spec_from(command: &RemoteCommand) -> Option<BoxSpec> {
    let RemoteCommand::Init { name, region, security_group, binaries_url, binaries_sha256, instance_type, disk_gb, subnet, idle_min, .. } = command else { return None };
    let mut spec = BoxSpec::new(name, region, security_group, binaries_url, binaries_sha256);
    if let Some(t) = instance_type {
        spec.instance_type.clone_from(t);
    }
    if let Some(d) = disk_gb {
        spec.disk_gb = *d;
    }
    spec.subnet_id.clone_from(subnet);
    if let Some(m) = idle_min {
        spec.idle_stop_min = *m;
    }
    Some(spec)
}

/// The command, against the real EC2 (feature `aws`).
pub async fn remote_cmd(command: RemoteCommand) -> i32 {
    // Pulling needs only SSH, never AWS.
    if let RemoteCommand::Pull { run_id, name } = &command {
        if !crate::serve_ssh::valid_run_id(run_id) {
            eprintln!("cordata remote pull: not a valid run id: {run_id:?}");
            return 2;
        }
        let repo = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        return match crate::remote_run::pull(&crate::remote_run::Ssh::default(), name, &repo, run_id) {
            Ok(commit) => {
                println!("cordata/{run_id} is {commit} (review it, then merge it yourself)");
                0
            }
            Err(e) => {
                eprintln!("cordata remote pull: {e}");
                1
            }
        };
    }
    match run_remote(command).await {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("cordata remote: {e}");
            1
        }
    }
}

#[cfg(not(feature = "aws"))]
async fn run_remote(_command: RemoteCommand) -> Result<(), String> {
    Err("this cordata-run was built without AWS support; `make tui-build` builds it with the `aws` feature".into())
}

#[cfg(feature = "aws")]
async fn run_remote(command: RemoteCommand) -> Result<(), String> {
    use harness_security::credentials::{CredentialSource as _, CredentialUri, ProcessCredentials};
    use remote_ec2::sdk::Ec2Sdk;

    let store = SqliteStore::open_default().map_err(|e| format!("cannot open the ledger: {e}"))?;
    let now = harness_checkpoints::now();
    let region = match &command {
        RemoteCommand::Init { region, .. } => region.clone(),
        RemoteCommand::Start { name, .. } | RemoteCommand::Status { name, .. } | RemoteCommand::Destroy { name, .. } | RemoteCommand::Pull { name, .. } => {
            current(&store, name).ok_or_else(|| format!("no box called {name}"))?.region
        }
    };
    let api = match command.sso_profile() {
        Some(profile) => Ec2Sdk::from_sso(&region, profile).await?,
        None => Ec2Sdk::from_keychain(&region)?,
    };
    let provisioner = Ec2Provisioner::new(api);
    let mut ask = ask_terminal;
    match &command {
        RemoteCommand::Init { .. } => {
            let spec = spec_from(&command).expect("init");
            let key = || {
                ProcessCredentials
                    .get(&CredentialUri::Keychain(KEYCHAIN_TAILSCALE))
                    .map(|s| s.expose().to_owned())
                    .map_err(|_| format!("no {KEYCHAIN_TAILSCALE} in the login Keychain: store a one-time, pre-authorised, tagged Tailscale key there"))
            };
            init(&provisioner, &store, &spec, key, &mut ask, &mut std::io::stdout(), now).await.map(|_| ())
        }
        RemoteCommand::Start { name, .. } => {
            // About ten minutes for the tailnet: a box boots in one or two.
            let resumed = start(&provisioner, &store, &SshBox::new(name), name, 60, now).await?;
            println!("{name} is up{}", if resumed.is_empty() { String::new() } else { format!("; resumed {}", resumed.join(", ")) });
            Ok(())
        }
        RemoteCommand::Status { name, json, .. } => {
            let report = status(provisioner.api(), &store, name, now, local_midnight(now)).await?;
            println!("{}", render_status(&report, *json));
            Ok(())
        }
        RemoteCommand::Pull { .. } => unreachable!("handled before AWS"),
        RemoteCommand::Destroy { name, force, .. } => {
            destroy(&provisioner, &store, &SshBox::new(name), name, *force, &mut ask, now).await?;
            println!("{name} destroyed");
            Ok(())
        }
    }
}
