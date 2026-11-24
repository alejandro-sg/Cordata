//! Launcher pipeline (`cgroup -> uid -> bwrap -> Landlock -> seccomp -> exec`) and [`LinuxSandbox`].
//!
//! Invariants:
//! * H-01 / R-06: fail closed. If the host is not Linux, `bwrap` is unavailable, `seccomp` cannot be applied, or a
//!   required cgroup/uid precondition fails, every command is refused (`SandboxError::Unavailable`).
//! * R-06: no stage is skipped silently. Every launch records an explicit [`StageRecord`] in strict order; only
//!   `Landlock` may record [`StageOutcome::BestEffort`], with its [`LandlockStatus`] preserved in [`LaunchReport`].
//! * No `noop` sandbox exists outside `cfg(test)`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use harness_sandbox::{
    BoxFuture, Capabilities, ConfinedChild, Confinement, ExecPlan, Exit, Sandbox, SandboxError, Unavailable,
};

use crate::bwrap::{self, BwrapSpec};
use crate::landlock::{self, LandlockConfig, LandlockStatus};
use crate::netns::NetnsBridgeConfig;
use crate::seccomp::{self, SeccompArch, SeccompPolicy};
use crate::systemd;

/// The six stages of the Linux sandbox launcher, in strict execution order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LauncherStage {
    Cgroup,
    Uid,
    Bwrap,
    Landlock,
    Seccomp,
    Exec,
}

impl LauncherStage {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cgroup => "cgroup",
            Self::Uid => "uid",
            Self::Bwrap => "bwrap",
            Self::Landlock => "landlock",
            Self::Seccomp => "seccomp",
            Self::Exec => "exec",
        }
    }
}

/// Outcome of a single launcher stage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StageOutcome {
    /// Mandatory stage verified or applied.
    Applied { detail: String },
    /// Best-effort stage (`Landlock` only) attempted with explicit diagnostic status recorded.
    BestEffort { status: LandlockStatus },
    /// Stage failed; aborts launch immediately (R-06).
    Failed { reason: String },
}

/// Recorded stage entry in a [`LaunchReport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageRecord {
    pub stage: LauncherStage,
    pub outcome: StageOutcome,
}

/// Ordered audit trail of every stage executed for a probe or launch.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LaunchReport {
    pub stages: Vec<StageRecord>,
}

impl LaunchReport {
    pub fn push(&mut self, stage: LauncherStage, outcome: StageOutcome) {
        self.stages.push(StageRecord { stage, outcome });
    }

    pub fn landlock_status(&self) -> Option<&LandlockStatus> {
        self.stages.iter().find_map(|r| match (&r.stage, &r.outcome) {
            (LauncherStage::Landlock, StageOutcome::BestEffort { status }) => Some(status),
            _ => None,
        })
    }
}

/// Configuration for [`LinuxSandbox`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxSandboxConfig {
    /// Path or binary name for bubblewrap (`"bwrap"`).
    pub bwrap_bin: PathBuf,
    /// If `Some`, require the process to be running inside a verified cgroup v2 directory with `memory.swap.max == 0`.
    pub required_cgroup_dir: Option<PathBuf>,
    /// If `Some`, require the current effective UID to match this unprivileged worker UID.
    pub required_uid: Option<u32>,
    /// Optional Unix-socket bridge used when `Confinement::network == true` inside `--unshare-net`.
    pub netns_bridge: Option<NetnsBridgeConfig>,
    /// Optional seccomp policy override (defaults to `SeccompPolicy::strict(arch)`).
    pub seccomp: Option<SeccompPolicy>,
    /// The egress proxy's uid (`cordata-egress`): a worker never runs as it, since that uid holds the pushed
    /// credentials (R-03, R-09; R0b review).
    pub proxy_uid: Option<u32>,
}

impl Default for LinuxSandboxConfig {
    fn default() -> Self {
        Self {
            bwrap_bin: PathBuf::from("bwrap"),
            required_cgroup_dir: None,
            required_uid: None,
            netns_bridge: None,
            seccomp: None,
            proxy_uid: None,
        }
    }
}

/// The Linux `harness_sandbox::Sandbox` backend (`cgroup -> uid -> bwrap -> Landlock -> seccomp -> exec`).
#[derive(Debug, Clone, Default)]
pub struct LinuxSandbox {
    pub config: LinuxSandboxConfig,
}

impl LinuxSandbox {
    pub fn new(config: LinuxSandboxConfig) -> Self {
        Self { config }
    }

    /// Runs the full fail-closed stage probe and returns an explicit [`LaunchReport`] on success or failure.
    pub fn probe_stages(&self) -> Result<(Capabilities, LaunchReport), (Unavailable, LaunchReport)> {
        let mut report = LaunchReport::default();

        // Stage 1: cgroup
        if let Some(dir) = &self.config.required_cgroup_dir {
            match systemd::verify_cgroup_v2_dir(dir) {
                Ok((mem, swap)) => report.push(
                    LauncherStage::Cgroup,
                    StageOutcome::Applied { detail: format!("memory.max={mem} memory.swap.max={swap}") },
                ),
                Err(reason) => {
                    report.push(LauncherStage::Cgroup, StageOutcome::Failed { reason: reason.clone() });
                    return Err((Unavailable(format!("cgroup stage failed: {reason}")), report));
                }
            }
        } else {
            // R-06: no cgroup means no memory or swap limit; that is a failed stage, not an applied one.
            let reason = "no cgroup directory configured (required_cgroup_dir): workers would run without a memory limit".to_owned();
            report.push(LauncherStage::Cgroup, StageOutcome::Failed { reason: reason.clone() });
            return Err((Unavailable(format!("cgroup stage failed: {reason}")), report));
        }

        // Stage 2: uid
        match check_uid(self.config.required_uid).and_then(|detail| not_the_proxy(detail, self.config.required_uid, self.config.proxy_uid)) {
            Ok(detail) => report.push(LauncherStage::Uid, StageOutcome::Applied { detail }),
            Err(reason) => {
                report.push(LauncherStage::Uid, StageOutcome::Failed { reason: reason.clone() });
                return Err((Unavailable(format!("uid stage failed: {reason}")), report));
            }
        }

        // Stage 3: bwrap
        match probe_bwrap(&self.config.bwrap_bin) {
            Ok(detail) => report.push(LauncherStage::Bwrap, StageOutcome::Applied { detail }),
            Err(reason) => {
                report.push(LauncherStage::Bwrap, StageOutcome::Failed { reason: reason.clone() });
                return Err((Unavailable(format!("bwrap stage failed: {reason}")), report));
            }
        }

        // Stage 4: Landlock (best-effort, always recorded explicitly — never silent). The launcher does not apply a
        // ruleset yet (`apply_best_effort` has no caller on the exec path), so the report says so instead of
        // claiming `Enforced`: an available ABI is not a restriction (R-06).
        let ll_status = landlock::launcher_status();
        report.push(LauncherStage::Landlock, StageOutcome::BestEffort { status: ll_status });

        // Stage 5: seccomp
        if let Err(reason) = seccomp::probe_seccomp() {
            report.push(LauncherStage::Seccomp, StageOutcome::Failed { reason: reason.clone() });
            return Err((Unavailable(format!("seccomp stage failed: {reason}")), report));
        }
        let policy = match self.seccomp_policy() {
            Ok(p) => p,
            Err(reason) => {
                report.push(LauncherStage::Seccomp, StageOutcome::Failed { reason: reason.clone() });
                return Err((Unavailable(reason), report));
            }
        };
        report.push(
            LauncherStage::Seccomp,
            StageOutcome::Applied { detail: format!("arch={} rules={}", policy.arch.name(), seccomp::syscall_table(&policy).len()) },
        );

        let caps = Capabilities {
            backend: "bwrap",
            egress_rules: self.config.netns_bridge.is_some(),
        };
        Ok((caps, report))
    }

    fn seccomp_policy(&self) -> Result<SeccompPolicy, String> {
        if let Some(policy) = &self.config.seccomp {
            return Ok(policy.clone());
        }
        let arch = SeccompArch::current()
            .ok_or_else(|| "unsupported CPU architecture for seccomp BPF filter".to_owned())?;
        Ok(SeccompPolicy::strict(arch))
    }

    /// Builds the [`BwrapSpec`] for `plan` and `confinement` (pure preparation step).
    pub fn build_bwrap_spec(&self, plan: &ExecPlan, confinement: &Confinement, seccomp_fd: Option<i32>) -> BwrapSpec {
        let mut env = bwrap::scrubbed_env();
        if confinement.network
            && let Some(bridge) = &self.config.netns_bridge
        {
            env.extend(bridge.worker_env());
        }
        env.extend(plan.env.iter().map(|(k, v)| (k.clone(), v.clone())));

        let command = match (&self.config.netns_bridge, confinement.network) {
            (Some(bridge), true) => bridge.wrap_command(&plan.argv),
            _ => plan.argv.clone(),
        };

        let home = harness_security::env::user_home();
        let cordata_home = harness_security::env::cordata_home();
        // When `netns_bridge` is used, stay inside `--unshare-net` even when `confinement.network` is true!
        let unshare_net = !confinement.network || self.config.netns_bridge.is_some();

        let mut spec = BwrapSpec::from_confinement(
            real(&confinement.project),
            confinement.write_roots.iter().map(|p| real(p)).collect(),
            real(&plan.cwd),
            unshare_net,
            env,
            command,
        )
        .with_hidden_homes(home.map(|h| real(&h)), cordata_home.map(|c| real(&c)));
        spec.populate_existing_git_ro_binds();
        if confinement.network
            && let Some(bridge) = &self.config.netns_bridge
        {
            spec.socket_mounts.push(bridge.socket_mount());
        }
        spec.seccomp_fd = seccomp_fd;
        spec
    }
}

impl Sandbox for LinuxSandbox {
    fn probe(&self) -> Result<Capabilities, Unavailable> {
        self.probe_stages().map(|(caps, _)| caps).map_err(|(err, _)| err)
    }

    fn run<'a>(&'a self, plan: ExecPlan, confinement: &'a Confinement) -> BoxFuture<'a, Result<Exit, SandboxError>> {
        Box::pin(async move {
            validate_plan(&plan, confinement)?;
            self.network_reachable(confinement)?;
            self.probe().map_err(|u| SandboxError::Unavailable(u.0))?;
            let timeout = plan.timeout.map_or(confinement.timeout, |t| t.min(confinement.timeout));
            exec_linux(self, &plan, confinement, timeout).await
        })
    }

    fn spawn_stdio<'a>(
        &'a self,
        plan: ExecPlan,
        confinement: &'a Confinement,
    ) -> BoxFuture<'a, Result<ConfinedChild, SandboxError>> {
        Box::pin(async move {
            validate_plan(&plan, confinement)?;
            self.network_reachable(confinement)?;
            self.probe().map_err(|u| SandboxError::Unavailable(u.0))?;
            spawn_stdio_linux(self, &plan, confinement).await
        })
    }
}

impl LinuxSandbox {
    /// A command that may use the network reaches it only through the egress bridge (H-09, R-03). Without one it is
    /// refused: falling back to the host network would bypass the proxy's allowlist.
    fn network_reachable(&self, confinement: &Confinement) -> Result<(), SandboxError> {
        if confinement.network && self.config.netns_bridge.is_none() {
            return Err(SandboxError::Unavailable("network needs the egress bridge (netns_bridge), which is not configured; refused rather than using the host network".into()));
        }
        Ok(())
    }
}

fn validate_plan(plan: &ExecPlan, confinement: &Confinement) -> Result<(), SandboxError> {
    if plan.argv.is_empty() {
        return Err(SandboxError::Spawn("nothing to run".into()));
    }
    if let Some(why) = harness_sandbox::refused_env(plan) {
        return Err(SandboxError::Spawn(why));
    }
    let inside = |root: &Path| plan.cwd.starts_with(root) || real(&plan.cwd).starts_with(real(root));
    if !inside(&confinement.project) && !confinement.write_roots.iter().any(|r| inside(r)) {
        return Err(SandboxError::Spawn(format!(
            "refused: {} is outside the confinement's writable folders",
            plan.cwd.display()
        )));
    }
    Ok(())
}

fn real(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(target_os = "linux")]
fn check_uid(required_uid: Option<u32>) -> Result<String, String> {
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    // R-06: a worker runs as its own unprivileged uid. Unconfigured, or root, is a failed stage.
    let Some(expected) = required_uid else { return Err(format!("no worker uid configured (required_uid); running as {euid}")) };
    if expected == 0 || euid == 0 {
        return Err("a worker never runs as root".into());
    }
    if euid != expected {
        return Err(format!("expected uid {expected}, running as {euid}"));
    }
    Ok(format!("euid={euid}"))
}

#[cfg(not(target_os = "linux"))]
fn check_uid(_required_uid: Option<u32>) -> Result<String, String> {
    Err("sandbox-linux requires Linux".into())
}

/// Refuses a launch as the egress proxy's uid: configured that way, or running that way.
fn not_the_proxy(detail: String, required_uid: Option<u32>, proxy_uid: Option<u32>) -> Result<String, String> {
    let Some(proxy) = proxy_uid else { return Ok(detail) };
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    if required_uid == Some(proxy) || euid == proxy {
        return Err(format!("a worker never runs as the egress proxy's uid {proxy}: it holds the pushed credentials"));
    }
    Ok(detail)
}

#[cfg(target_os = "linux")]
fn probe_bwrap(bwrap_bin: &Path) -> Result<String, String> {
    let status = std::process::Command::new(bwrap_bin)
        .args([
            "--unshare-user",
            "--unshare-pid",
            "--unshare-net",
            "--unshare-ipc",
            "--die-with-parent",
            "--ro-bind",
            "/",
            "/",
            "--proc",
            "/proc",
            "--dev",
            "/dev",
            "--",
            "/bin/true",
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .output()
        .map_err(|e| format!("cannot execute {}: {e}", bwrap_bin.display()))?;
    if status.status.success() {
        Ok(format!("{} namespace probe ok", bwrap_bin.display()))
    } else {
        let stderr = String::from_utf8_lossy(&status.stderr);
        Err(format!("{} probe exited {}: {}", bwrap_bin.display(), status.status, stderr.trim()))
    }
}

#[cfg(not(target_os = "linux"))]
fn probe_bwrap(_bwrap_bin: &Path) -> Result<String, String> {
    Err("bubblewrap is only available on Linux".into())
}

/// Applies stages 4 and 5 (`Landlock` best-effort -> `seccomp`) in-process before `exec`ing a worker.
pub fn apply_landlock_and_seccomp(
    landlock_cfg: &LandlockConfig,
    seccomp_policy: &SeccompPolicy,
) -> Result<LandlockStatus, String> {
    let ll_status = landlock::apply_best_effort(landlock_cfg);
    #[cfg(target_os = "linux")]
    {
        seccomp::apply_seccomp(seccomp_policy)?;
        Ok(ll_status)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = seccomp_policy;
        let _ = ll_status;
        Err("seccomp cannot be applied outside Linux".into())
    }
}

#[cfg(not(target_os = "linux"))]
async fn exec_linux(
    _sandbox: &LinuxSandbox,
    _plan: &ExecPlan,
    _confinement: &Confinement,
    _timeout: Duration,
) -> Result<Exit, SandboxError> {
    Err(SandboxError::Unavailable("sandbox-linux requires Linux".into()))
}

#[cfg(not(target_os = "linux"))]
async fn spawn_stdio_linux(
    _sandbox: &LinuxSandbox,
    _plan: &ExecPlan,
    _confinement: &Confinement,
) -> Result<ConfinedChild, SandboxError> {
    Err(SandboxError::Unavailable("sandbox-linux requires Linux".into()))
}

#[cfg(target_os = "linux")]
mod linux_exec {
    use super::*;
    use std::io::Write;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::process::Stdio;
    use harness_sandbox::ConfinedHandle;
    use tokio::process::Command;

    const MAX_CAPTURE: usize = 4 << 20;
    const PIPE_GRACE: Duration = Duration::from_secs(2);

    struct KillGroup(Option<u32>);

    impl Drop for KillGroup {
        fn drop(&mut self) {
            kill_group(self.0);
        }
    }

    fn kill_group(pid: Option<u32>) {
        if let Some(pid) = pid.filter(|p| *p > 0) {
            // SAFETY: killpg only sends SIGKILL to the command's process group.
            unsafe { libc::killpg(pid as i32, libc::SIGKILL) };
        }
    }

    struct LinuxHandle {
        child: Option<tokio::process::Child>,
        pid: Option<u32>,
    }

    impl Drop for LinuxHandle {
        fn drop(&mut self) {
            self.kill();
        }
    }

    impl ConfinedHandle for LinuxHandle {
        fn kill(&mut self) {
            kill_group(self.pid);
            if let Some(mut child) = self.child.take() {
                let _ = child.start_kill();
            }
        }
    }

    fn create_seccomp_pipe(policy: &SeccompPolicy) -> Result<OwnedFd, SandboxError> {
        let mut fds = [0i32; 2];
        // SAFETY: pipe2 initializes `fds` with two valid descriptors.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return Err(SandboxError::Spawn(format!("seccomp pipe2 failed: {}", std::io::Error::last_os_error())));
        }
        // SAFETY: both fds are newly created open descriptors.
        let (read_fd, mut write_file) = unsafe { (OwnedFd::from_raw_fd(fds[0]), std::fs::File::from_raw_fd(fds[1])) };
        let bytes = seccomp::bpf_bytes(&seccomp::build_bpf(policy));
        write_file
            .write_all(&bytes)
            .map_err(|e| SandboxError::Spawn(format!("write seccomp BPF: {e}")))?;
        drop(write_file);
        Ok(read_fd)
    }

    fn build_bwrap_command(
        sandbox: &LinuxSandbox,
        plan: &ExecPlan,
        confinement: &Confinement,
    ) -> Result<(Command, OwnedFd), SandboxError> {
        let policy = sandbox.seccomp_policy().map_err(SandboxError::Unavailable)?;
        let seccomp_read_fd = create_seccomp_pipe(&policy)?;
        let raw_fd = seccomp_read_fd.as_raw_fd();
        let spec = sandbox.build_bwrap_spec(plan, confinement, Some(raw_fd));
        let argv = bwrap::build_argv(&spec);

        let mut command = Command::new(&sandbox.config.bwrap_bin);
        command
            .args(&argv)
            .env_clear()
            .envs(&spec.env)
            .current_dir(&spec.cwd)
            .process_group(0)
            .kill_on_drop(true);

        // Clear FD_CLOEXEC on `raw_fd` inside the forked child so `bwrap --seccomp <fd>` can read it.
        // SAFETY: `fcntl(F_SETFD, 0)` is async-signal-safe and runs between fork and exec.
        unsafe {
            command.pre_exec(move || {
                if libc::fcntl(raw_fd, libc::F_SETFD, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Ok((command, seccomp_read_fd))
    }

    async fn read_capped(pipe: Option<impl tokio::io::AsyncRead + Unpin>) -> (Vec<u8>, u64) {
        use tokio::io::AsyncReadExt as _;
        let (mut kept, mut dropped) = (Vec::new(), 0u64);
        let Some(mut pipe) = pipe else { return (kept, dropped) };
        let mut buf = [0u8; 8192];
        while let Ok(n @ 1..) = pipe.read(&mut buf).await {
            let take = n.min(MAX_CAPTURE.saturating_sub(kept.len()));
            kept.extend_from_slice(&buf[..take]);
            dropped += (n - take) as u64;
        }
        (kept, dropped)
    }

    pub async fn exec_linux(
        sandbox: &LinuxSandbox,
        plan: &ExecPlan,
        confinement: &Confinement,
        timeout: Duration,
    ) -> Result<Exit, SandboxError> {
        let (mut command, _seccomp_fd) = build_bwrap_command(sandbox, plan, confinement)?;
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| SandboxError::Spawn(format!("could not start bwrap: {e}")))?;
        drop(_seccomp_fd);
        let group = KillGroup(child.id());
        let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
        let capture = tokio::spawn(async move { tokio::join!(read_capped(stdout), read_capped(stderr)) });
        let status = tokio::time::timeout(timeout, child.wait()).await;
        kill_group(group.0);
        let ((out, out_dropped), (err, err_dropped)) = match tokio::time::timeout(PIPE_GRACE, capture).await {
            Ok(Ok(both)) => both,
            _ => ((Vec::new(), 0), (b"(output lost: a process outside the command's group kept it open)\n".to_vec(), 0)),
        };
        let mut text = String::from_utf8_lossy(&out).into_owned();
        text.push_str(&String::from_utf8_lossy(&err));
        let dropped = out_dropped + err_dropped;
        if dropped > 0 {
            text.push_str(&format!("\n…[{dropped} more bytes of output discarded]"));
        }
        match status {
            Err(_) => Err(SandboxError::TimedOut { output: text }),
            Ok(Err(e)) => Err(SandboxError::Spawn(format!("could not wait for bwrap: {e}"))),
            Ok(Ok(status)) => Ok(Exit { code: status.code(), output: text, dropped: dropped as usize }),
        }
    }

    pub async fn spawn_stdio_linux(
        sandbox: &LinuxSandbox,
        plan: &ExecPlan,
        confinement: &Confinement,
    ) -> Result<ConfinedChild, SandboxError> {
        let (mut command, _seccomp_fd) = build_bwrap_command(sandbox, plan, confinement)?;
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| SandboxError::Spawn(format!("cannot start bwrap: {e}")))?;
        drop(_seccomp_fd);
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| SandboxError::Spawn("no stdin".into()))?
            .into_owned_fd()
            .map_err(|e| SandboxError::Spawn(format!("stdin fd: {e}")))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| SandboxError::Spawn("no stdout".into()))?
            .into_owned_fd()
            .map_err(|e| SandboxError::Spawn(format!("stdout fd: {e}")))?;
        let pid = child.id();
        Ok(ConfinedChild { stdin, stdout, process: Box::new(LinuxHandle { child: Some(child), pid }) })
    }
}

#[cfg(target_os = "linux")]
use linux_exec::{exec_linux, spawn_stdio_linux};

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fails_closed_when_probe_fails() {
        let sandbox = LinuxSandbox::new(LinuxSandboxConfig {
            bwrap_bin: PathBuf::from("/nonexistent/bwrap-missing"),
            ..LinuxSandboxConfig::default()
        });
        let dir = tempfile::tempdir().unwrap();
        let confinement = Confinement {
            project: dir.path().to_path_buf(),
            write_roots: vec![],
            network: false,
            timeout: Duration::from_secs(5),
        };
        let plan = ExecPlan::new(dir.path(), ["/bin/echo", "hi"]);
        assert!(sandbox.probe().is_err());
        assert!(matches!(sandbox.run(plan, &confinement).await, Err(SandboxError::Unavailable(_))));
    }

    #[test]
    fn cgroup_failure_aborts_stage_pipeline_without_silent_skip() {
        let sandbox = LinuxSandbox::new(LinuxSandboxConfig {
            required_cgroup_dir: Some(PathBuf::from("/nonexistent/cgroup-dir")),
            ..LinuxSandboxConfig::default()
        });
        let (err, report) = sandbox.probe_stages().unwrap_err();
        assert!(err.0.contains("cgroup stage failed"));
        assert_eq!(report.stages.len(), 1);
        assert_eq!(report.stages[0].stage, LauncherStage::Cgroup);
        assert!(matches!(report.stages[0].outcome, StageOutcome::Failed { .. }));
    }
}

#[cfg(test)]
mod unconfigured_stages {
    use super::*;

    /// R-06: a default config has no cgroup and no worker uid; the probe fails at the first, never reports it applied.
    #[test]
    fn an_unconfigured_cgroup_or_uid_fails_closed() {
        let (err, report) = LinuxSandbox::new(LinuxSandboxConfig::default()).probe_stages().unwrap_err();
        assert!(err.0.contains("cgroup stage failed"), "{}", err.0);
        assert!(matches!(report.stages[0].outcome, StageOutcome::Failed { .. }));
        assert!(check_uid(None).is_err() && check_uid(Some(0)).is_err());
    }
}

#[cfg(test)]
mod network_without_bridge {
    use super::*;

    /// H-09: without the egress bridge, a network command is refused before anything starts.
    #[tokio::test]
    async fn is_refused_not_given_the_host_network() {
        let sandbox = LinuxSandbox::new(LinuxSandboxConfig::default());
        let dir = tempfile::tempdir().unwrap();
        let confinement = Confinement { project: dir.path().to_path_buf(), write_roots: vec![], network: true, timeout: Duration::from_secs(5) };
        let refused = sandbox.run(ExecPlan::new(dir.path(), ["/usr/bin/curl", "https://example.com"]), &confinement).await;
        assert!(matches!(refused, Err(SandboxError::Unavailable(why)) if why.contains("egress bridge")));
    }
}

#[cfg(test)]
mod proxy_identity {
    use super::*;

    /// R0b review: a worker never runs as the egress proxy's uid, configured or actual, and never sees /run/credentials.
    #[test]
    fn the_proxy_uid_is_refused_and_credentials_are_hidden() {
        assert!(not_the_proxy("ok".into(), Some(990), Some(990)).is_err(), "configured as the proxy");
        // SAFETY: geteuid has no preconditions.
        let me = unsafe { libc::geteuid() };
        assert!(not_the_proxy("ok".into(), Some(1000), Some(me)).is_err(), "running as the proxy");
        assert_eq!(not_the_proxy("ok".into(), Some(me), Some(me.wrapping_add(1))), Ok("ok".to_owned()));
        assert_eq!(not_the_proxy("ok".into(), Some(me), None), Ok("ok".to_owned()));
        let spec = bwrap::BwrapSpec::from_confinement("/p", vec![], "/p", true, Default::default(), vec!["true".into()]);
        let hidden = spec.hide_dirs.iter().any(|d| d == std::path::Path::new(bwrap::CREDENTIALS_DIR));
        assert_eq!(hidden, std::path::Path::new(bwrap::CREDENTIALS_DIR).is_dir(), "hidden wherever it exists");
    }
}
