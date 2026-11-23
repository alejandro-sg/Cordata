//! `sandbox-linux`: the Linux backend of `harness_sandbox::Sandbox` (harness RFC R0a, L3).
//!
//! Launch order (every failed mandatory stage aborts the launch, R-06; no stage is skipped silently):
//! 1. `cgroup`   (systemd system unit: `MemoryMax`, `MemorySwapMax=0`, `TasksMax`, `CPUQuota`, `OOMPolicy=kill`)
//! 2. `uid`      (dedicated unprivileged uid such as `cordata-w` / `cordata-claude`)
//! 3. `bwrap`    (bubblewrap user/pid/net/ipc namespaces, read-only `/` with writable roots, `.git` hooks/config ro)
//! 4. `Landlock` (best effort: require ABI v4 TCP network rules where supported; explicit status always recorded)
//! 5. `seccomp`  (`PR_SET_NO_NEW_PRIVS` + BPF filter denying `io_uring`, `AF_VSOCK`, new `AF_UNIX`, `ptrace`, `mount`, `bpf`, `keyctl`)
//! 6. `exec`     (worker runs confined; restricted network reaches `harness-egress` only through a Unix-socket bridge)
//!
//! Pure-Rust builders (`bwrap`, `seccomp`, `nftables`, `systemd`, `netns`) run and are golden-tested on macOS as well
//! as Linux. No `noop` sandbox exists outside `cfg(test)`.

pub mod bwrap;
pub mod landlock;
pub mod netns;
pub mod nftables;
pub mod pipeline;
pub mod seccomp;
pub mod systemd;

pub use landlock::LandlockStatus;
pub use pipeline::{
    LaunchReport, LauncherStage, LinuxSandbox, LinuxSandboxConfig, StageOutcome, StageRecord,
};
