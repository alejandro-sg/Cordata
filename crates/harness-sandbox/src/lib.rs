//! `harness-sandbox`: the platform seams of the Cordata harness (harness RFC M2b). Traits and plain types only, so
//! the core never names a platform: `sandbox-seatbelt` is the macOS backend, a Linux one follows (R0a).
//!
//! * [`Sandbox`]   runs an [`ExecPlan`] inside a [`Confinement`]; a failed [`Sandbox::probe`] refuses every command
//!   (fail closed, H-01).
//! * [`CowCopy`]   copies a tree cheaply (clonefile, FICLONE, git worktree, plain copy).
//! * [`PeerAuth`]  says who is on the other end of a local socket.

use std::collections::BTreeMap;
use std::future::Future;
use std::os::fd::{BorrowedFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::Duration;

/// A boxed, sendable future (what a dyn-compatible async trait method returns).
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Where one command may write and what it may reach.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Confinement {
    /// The working folder; writable.
    pub project: PathBuf,
    /// More folders the person named as writable.
    pub write_roots: Vec<PathBuf>,
    /// Whether the command may reach hosts other than this one. Off unless the person approved it.
    pub network: bool,
    /// How long the command may run.
    pub timeout: Duration,
}

/// What to run: an argument vector, working folder, optional extra environment variables, and optional timeout.
/// A tool or MCP launcher returns one; the pipeline or sandbox runner executes it (H-01, H-15).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecPlan {
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    pub timeout: Option<Duration>,
}

/// Variables a plan may never set: the scrubbed allowlist's identity and search paths, and shell start-up hooks. A
/// plan that could set `PATH`, `HOME` or `BASH_ENV` would choose what a confined command runs or reads (R0b review).
pub const PROTECTED_ENV: &[&str] = &["PATH", "HOME", "USER", "LOGNAME", "SHELL", "TMPDIR", "CORDATA_HOME", "BASH_ENV", "ENV", "ZDOTDIR", "IFS"];

/// `Some(reason)` when `plan` sets a protected or dynamic-loader variable; every backend refuses such a plan.
pub fn refused_env(plan: &ExecPlan) -> Option<String> {
    let bad: Vec<&str> = plan
        .env
        .keys()
        .map(String::as_str)
        .filter(|k| PROTECTED_ENV.iter().any(|p| k.eq_ignore_ascii_case(p)) || k.starts_with("DYLD_") || k.starts_with("LD_"))
        .collect();
    (!bad.is_empty()).then(|| format!("refused: the plan sets protected environment variables ({})", bad.join(", ")))
}

impl ExecPlan {
    /// `program` with `args`, in `cwd`.
    pub fn new(cwd: impl Into<PathBuf>, argv: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self { argv: argv.into_iter().map(Into::into).collect(), cwd: cwd.into(), env: BTreeMap::new(), timeout: None }
    }

    /// Adds explicit environment variables, on top of the sandbox's scrubbed allowlist. A plan may not set any of
    /// [`PROTECTED_ENV`] or a `DYLD_`/`LD_` loader variable: backends refuse it ([`refused_env`]).
    pub fn with_env(mut self, env: impl IntoIterator<Item = (String, String)>) -> Self {
        self.env.extend(env);
        self
    }

    /// Requests a specific execution timeout (bounded by [`Confinement::timeout`]).
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }
}

/// Lifecycle control for a long-lived confined child process (such as an MCP server, H-15).
pub trait ConfinedHandle: Send + Sync {
    /// Terminates the confined child and its process group.
    fn kill(&mut self);
}

/// A long-lived confined child process with piped stdin/stdout.
pub struct ConfinedChild {
    pub stdin: OwnedFd,
    pub stdout: OwnedFd,
    pub process: Box<dyn ConfinedHandle>,
}

/// How a confined command ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exit {
    /// `None` when a signal ended it.
    pub code: Option<i32>,
    /// stdout then stderr, as text.
    pub output: String,
    /// Bytes of output read and not kept.
    pub dropped: usize,
}

impl Exit {
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SandboxError {
    /// No backend can be applied here: nothing runs.
    Unavailable(String),
    /// The confined process could not start or be waited for.
    Spawn(String),
    /// Over the confinement's timeout; what it printed so far.
    TimedOut { output: String },
}

/// What a working backend can enforce.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capabilities {
    /// `seatbelt`, `bwrap`, …
    pub backend: &'static str,
    /// It can tell hosts apart (an allowlist), not only network on or off.
    pub egress_rules: bool,
}

/// Why no backend applies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unavailable(pub String);

pub trait Sandbox: Send + Sync {
    /// `Err` means every command is refused (fail closed).
    fn probe(&self) -> Result<Capabilities, Unavailable>;
    fn run<'a>(&'a self, plan: ExecPlan, confinement: &'a Confinement) -> BoxFuture<'a, Result<Exit, SandboxError>>;
    /// Starts a long-lived confined child with piped stdin/stdout (H-15). Fails closed if [`Sandbox::probe`] fails.
    fn spawn_stdio<'a>(&'a self, plan: ExecPlan, confinement: &'a Confinement) -> BoxFuture<'a, Result<ConfinedChild, SandboxError>>;
}

/// How [`CowCopy`] copies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CowBackend {
    /// APFS `clonefile`.
    Clonefile,
    /// Linux `ioctl(FICLONE)` (XFS, btrfs).
    Ficlone,
    /// `git worktree add` for tracked files, plain copies for the rest.
    GitWorktree,
    /// Byte copies.
    Copy,
}

pub trait CowCopy: Send + Sync {
    fn backend(&self) -> CowBackend;
    fn clone_tree(&self, src: &Path, dst: &Path) -> std::io::Result<()>;
}

/// The process on the other end of a local socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerId {
    pub uid: u32,
    /// Its pid, where the platform says.
    pub pid: Option<u32>,
}

pub trait PeerAuth: Send + Sync {
    fn peer(&self, socket: BorrowedFd<'_>) -> std::io::Result<PeerId>;
}

/// A sandbox that runs nothing and confines nothing: for tests of code that takes a [`Sandbox`], and only there.
#[cfg(test)]
pub mod noop {
    use super::*;

    /// Answers every plan with exit 0 and the argv it was given, without starting anything.
    pub struct NoopSandbox;

    impl Sandbox for NoopSandbox {
        fn probe(&self) -> Result<Capabilities, Unavailable> {
            Ok(Capabilities { backend: "noop", egress_rules: false })
        }

        fn run<'a>(&'a self, plan: ExecPlan, _confinement: &'a Confinement) -> BoxFuture<'a, Result<Exit, SandboxError>> {
            Box::pin(async move { Ok(Exit { code: Some(0), output: plan.argv.join(" "), dropped: 0 }) })
        }

        fn spawn_stdio<'a>(&'a self, _plan: ExecPlan, _confinement: &'a Confinement) -> BoxFuture<'a, Result<ConfinedChild, SandboxError>> {
            Box::pin(async move { Err(SandboxError::Unavailable("noop sandbox does not spawn stdio processes".into())) })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::noop::NoopSandbox;
    use super::*;

    #[tokio::test]
    async fn a_sandbox_is_usable_through_the_trait_object() {
        let sandbox: Box<dyn Sandbox> = Box::new(NoopSandbox);
        assert_eq!(sandbox.probe().unwrap().backend, "noop");
        let confinement = Confinement { project: "/p".into(), write_roots: vec![], network: false, timeout: Duration::from_secs(1) };
        let exit = sandbox.run(ExecPlan::new("/p", ["echo", "hi"]), &confinement).await.unwrap();
        assert!(exit.success() && exit.output == "echo hi");
        assert!(!Exit { code: None, output: String::new(), dropped: 0 }.success());
    }
}
