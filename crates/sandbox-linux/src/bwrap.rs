//! Pure-Rust `bwrap` (bubblewrap) argument builder.
//!
//! Mounts `/` read-only, binds writable roots on top, replaces `$HOME` and `/var/lib/cordata` with empty tmpfs mounts
//! (so orchestrator state and user credentials are invisible, R-03), and re-mounts `.git/hooks`, `.git/config`, and
//! `.git/info/attributes` read-only after the project bind so later mounts win.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The only parent-environment variables a confined child inherits (H-02).
pub const ENV_ALLOW: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TMPDIR",
    "TERM",
    "LANG",
    "TZ",
    "LC_ALL",
    "LC_CTYPE",
    "COLORTERM",
    "NO_COLOR",
];

/// Git repository paths inside a writable root that must remain read-only so a worker cannot plant hooks or config
/// executed later outside the sandbox.
pub const GIT_RO_SUFFIXES: &[&str] = &[".git/hooks", ".git/config", ".git/info/attributes"];

/// Default orchestrator state directory hidden from every confined worker (R-03).
pub const CORDATA_STATE_DIR: &str = "/var/lib/cordata";

/// A host Unix socket bind-mounted into the bubblewrap container (e.g., the netns egress bridge or run bus).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SocketMount {
    pub host_path: PathBuf,
    pub container_path: PathBuf,
}

/// Complete specification for building a `bwrap` command-line argument vector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BwrapSpec {
    /// Primary project / worktree path (bound read-write).
    pub project: PathBuf,
    /// Additional writable roots explicitly approved in `Confinement::write_roots`.
    pub write_roots: Vec<PathBuf>,
    /// Working directory inside the sandbox (`--chdir`).
    pub cwd: PathBuf,
    /// User home path covered by `--tmpfs` (never exposes real `~/.ssh`, `~/.aws`, `~/.cordata`, etc.).
    pub home: Option<PathBuf>,
    /// Extra state directory (e.g., `CORDATA_HOME` or `/var/lib/cordata`) covered by `--tmpfs`.
    pub hide_dirs: Vec<PathBuf>,
    /// Paths re-mounted `--ro-bind` after the writable binds (e.g., `.git/hooks`, `.git/config`).
    pub ro_binds: Vec<PathBuf>,
    /// Whether to unshare the network namespace (`--unshare-net`).
    pub unshare_net: bool,
    /// Optional Unix-socket mounts (e.g. egress bridge socket or peer-bus socket).
    pub socket_mounts: Vec<SocketMount>,
    /// Whether to pass `--clearenv` before setting `env`.
    pub clear_env: bool,
    /// Allowlisted + plan environment variables (`--setenv`).
    pub env: BTreeMap<String, String>,
    /// Optional seccomp BPF file descriptor passed via `--seccomp <fd>`.
    pub seccomp_fd: Option<i32>,
    /// Target command argv executed inside the container.
    pub command: Vec<String>,
}

impl BwrapSpec {
    /// Constructs a [`BwrapSpec`] from a [`harness_sandbox::Confinement`], command `argv`, working directory,
    /// allowlisted environment, and optional home / state paths.
    /// Hidden in every launch: the Cordata state folder, and systemd's credentials directory when this host has one, so
    /// no worker reads a credential pushed to the proxy or another unit, whatever uid it runs as (R0b review).
    pub fn from_confinement(
        project: impl Into<PathBuf>,
        write_roots: Vec<PathBuf>,
        cwd: impl Into<PathBuf>,
        unshare_net: bool,
        env: BTreeMap<String, String>,
        command: Vec<String>,
    ) -> Self {
        Self {
            project: project.into(),
            write_roots,
            cwd: cwd.into(),
            home: None,
            hide_dirs: default_hidden(),
            ro_binds: Vec::new(),
            unshare_net,
            socket_mounts: Vec::new(),
            clear_env: true,
            env,
            seccomp_fd: None,
            command,
        }
    }

    /// Sets the `$HOME` directory covered by `--tmpfs` and any extra `CORDATA_HOME` state directory to hide.
    pub fn with_hidden_homes(mut self, home: Option<PathBuf>, cordata_home: Option<PathBuf>) -> Self {
        self.home = home;
        if let Some(ch) = cordata_home
            && !self.hide_dirs.contains(&ch)
        {
            self.hide_dirs.push(ch);
        }
        self
    }

    /// Collects existing `.git/hooks`, `.git/config`, and `.git/info/attributes` under the writable roots into
    /// `ro_binds`. Safe when paths do not exist yet.
    pub fn populate_existing_git_ro_binds(&mut self) {
        let mut roots = vec![self.project.clone()];
        roots.extend(self.write_roots.iter().cloned());
        for root in roots {
            for suffix in GIT_RO_SUFFIXES {
                let candidate = root.join(suffix);
                if candidate.exists() && !self.ro_binds.contains(&candidate) {
                    self.ro_binds.push(candidate);
                }
            }
        }
    }
}

/// Builds the deterministic `bwrap` argument vector (excluding the `bwrap` binary name itself).
pub fn build_argv(spec: &BwrapSpec) -> Vec<String> {
    let mut argv = vec![
        "--unshare-user".to_owned(),
        "--unshare-pid".to_owned(),
    ];
    if spec.unshare_net {
        argv.push("--unshare-net".to_owned());
    }
    argv.extend([
        "--unshare-ipc".to_owned(),
        "--die-with-parent".to_owned(),
        "--new-session".to_owned(),
        "--ro-bind".to_owned(),
        "/".to_owned(),
        "/".to_owned(),
        "--proc".to_owned(),
        "/proc".to_owned(),
        "--dev".to_owned(),
        "/dev".to_owned(),
        "--tmpfs".to_owned(),
        "/tmp".to_owned(),
    ]);

    // Hide $HOME and orchestrator state directories before binding the project/writable roots on top,
    // so a worktree residing under $HOME remains accessible while ~/.ssh, ~/.aws, and ~/.cordata stay hidden.
    if let Some(home) = &spec.home {
        let h = path_str(home);
        if !h.is_empty() && h != "/" {
            argv.push("--tmpfs".to_owned());
            argv.push(h);
        }
    }
    for dir in &spec.hide_dirs {
        let d = path_str(dir);
        if !d.is_empty() && d != "/" {
            argv.push("--tmpfs".to_owned());
            argv.push(d);
        }
    }

    // Bind writable roots.
    push_bind(&mut argv, "--bind", &spec.project);
    for root in &spec.write_roots {
        if root != &spec.project {
            push_bind(&mut argv, "--bind", root);
        }
    }

    // Re-apply read-only binds on top of writable roots (later mounts win in bubblewrap).
    for ro in &spec.ro_binds {
        push_bind(&mut argv, "--ro-bind", ro);
    }

    // Bind-mount any approved Unix sockets (e.g., netns egress bridge or peer bus).
    for sock in &spec.socket_mounts {
        argv.push("--bind".to_owned());
        argv.push(path_str(&sock.host_path));
        argv.push(path_str(&sock.container_path));
    }

    argv.push("--chdir".to_owned());
    argv.push(path_str(&spec.cwd));

    if spec.clear_env {
        argv.push("--clearenv".to_owned());
    }
    for (k, v) in &spec.env {
        argv.push("--setenv".to_owned());
        argv.push(k.clone());
        argv.push(v.clone());
    }

    if let Some(fd) = spec.seccomp_fd {
        argv.push("--seccomp".to_owned());
        argv.push(fd.to_string());
    }

    argv.push("--".to_owned());
    argv.extend(spec.command.iter().cloned());
    argv
}

fn push_bind(argv: &mut Vec<String>, flag: &str, path: &Path) {
    let s = path_str(path);
    argv.push(flag.to_owned());
    argv.push(s.clone());
    argv.push(s);
}

fn path_str(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Scrubs the current process environment down to [`ENV_ALLOW`] (H-02).
pub fn scrubbed_env() -> BTreeMap<String, String> {
    ENV_ALLOW
        .iter()
        .filter_map(|name| std::env::var(name).ok().map(|v| ((*name).to_owned(), v)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writable_roots_follow_home_tmpfs_and_ro_binds_follow_project() {
        let mut spec = BwrapSpec::from_confinement(
            "/home/cordata-w/work/run-1",
            vec![PathBuf::from("/tmp/out")],
            "/home/cordata-w/work/run-1",
            true,
            BTreeMap::from([("PATH".into(), "/usr/bin".into())]),
            vec!["/bin/sh".into(), "-c".into(), "echo ok".into()],
        )
        .with_hidden_homes(Some(PathBuf::from("/home/cordata-w")), None);
        spec.ro_binds.push(PathBuf::from("/home/cordata-w/work/run-1/.git/hooks"));
        let argv = build_argv(&spec);
        let tmpfs_home = argv.windows(2).position(|w| w == ["--tmpfs", "/home/cordata-w"]).unwrap();
        let bind_proj = argv.windows(2).position(|w| w == ["--bind", "/home/cordata-w/work/run-1"]).unwrap();
        let ro_hooks = argv.windows(2).position(|w| w == ["--ro-bind", "/home/cordata-w/work/run-1/.git/hooks"]).unwrap();
        assert!(tmpfs_home < bind_proj);
        assert!(bind_proj < ro_hooks);
        assert!(argv.windows(2).any(|w| w == ["--tmpfs", CORDATA_STATE_DIR]));
        assert!(argv.contains(&"--unshare-net".to_owned()));
        assert!(argv.contains(&"--clearenv".to_owned()));
    }
}

/// systemd's per-unit credentials (`LoadCredential=`, `systemd-creds`): never visible inside a worker.
pub const CREDENTIALS_DIR: &str = "/run/credentials";

/// [`BwrapSpec::from_confinement`]'s hidden folders: a tmpfs needs an existing mount point under the read-only root, so
/// the credentials directory is hidden only where it exists.
fn default_hidden() -> Vec<PathBuf> {
    let mut dirs = vec![PathBuf::from(CORDATA_STATE_DIR)];
    if std::path::Path::new(CREDENTIALS_DIR).is_dir() {
        dirs.push(PathBuf::from(CREDENTIALS_DIR));
    }
    dirs
}
