//! Command confinement: a Seatbelt profile and a scrubbed environment. A command writes only inside the project,
//! temporary folders, package caches and the folders the person named (`chat.writable`); it reaches no host but this
//! one unless the call asked for the network and the person approved it; it never reads `.env` files or credential
//! directories. Fail closed: when `sandbox-exec` cannot be applied, commands do not run.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;

use harness_sandbox::{ConfinedChild, ConfinedHandle, Exit, SandboxError};
use tokio::process::Command;

use crate::{DOTENV_DENY, DOTENV_TEMPLATES_ALLOW};

const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

/// The only parent-environment variables a child inherits.
const ENV_ALLOW: &[&str] =
    &["PATH", "HOME", "USER", "LOGNAME", "SHELL", "TMPDIR", "TERM", "LANG", "TZ", "LC_ALL", "LC_CTYPE", "COLORTERM", "NO_COLOR"];

/// Home-relative paths the child never needs and must not read.
pub const DENY_HOME: &[&str] = &[
    ".cordata",
    ".ssh",
    ".gnupg",
    ".git-credentials",
    ".npmrc",
    ".pypirc",
    ".gemini",
    ".anthropic",
    ".config/op",
    ".aws",
    ".netrc",
    ".config/gh",
    ".docker/config.json",
    ".kube/config",
    // The credential stores of the coding CLIs and cloud tools a developer keeps next to Cordata.
    ".claude/.credentials.json",
    // Grok's CLI keeps its login and API key across several files here; no worker family needs the folder.
    ".grok",
    ".codex",
    ".ollama/id_ed25519",
    ".config/anthropic",
    ".cargo/credentials",
    ".cargo/credentials.toml",
    ".config/gcloud",
    ".azure",
    ".terraform.d/credentials.tfrc.json",
    ".pgpass",
    ".vault-token",
];

/// `.env`, `.env.local` … but not the committed templates (`.env.example`).
pub use harness_security::guard::is_secret_path;

pub fn quote(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Home-relative caches a build or a package manager writes on its own. `~/.cargo/bin` and the like stay read-only, so a
/// command cannot plant a binary the next shell runs. Known gap: some of these hold sources a later build compiles
/// without checking them again (`~/.cargo/registry/src`, `~/go/pkg/mod`); a build needs to unpack there, so they stay
/// writable.
pub(crate) const WRITABLE_HOME: &[&str] = &["Library/Caches", ".cache", ".cargo/registry", ".cargo/git", ".npm", ".pnpm-store", ".yarn/cache", "go/pkg/mod", ".gradle/caches", ".m2/repository"];

/// Cargo's lock files and last-use database beside `~/.cargo/bin` (`.package-cache`, `.package-cache-mutate`,
/// `.global-cache` and its journals): every build takes the locks. Nothing runs them.
pub(crate) fn cargo_locks(home: &str) -> String {
    format!("(regex #\"^{}/[.]cargo/[.](package-cache|global-cache)[^/]*$\")", ere(home))
}

/// `text` as a literal inside a Seatbelt (POSIX extended) regex.
pub(crate) fn ere(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if ".[]()*+?{}|^$\\\"".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Where one command may write and whether it may reach the network.
pub struct Confinement<'a> {
    pub project: &'a Path,
    pub network: bool,
    pub writable: &'a [PathBuf],
}

/// Seatbelt matches resolved paths: `/tmp` is `/private/tmp`, `$TMPDIR` is under `/private/var/folders`.
fn real(path: &Path) -> String {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf()).to_string_lossy().into_owned()
}

/// The repository the project sits in, when it is a subfolder of one: `git commit` there writes the parent's `.git`.
/// Never `$HOME` (a dotfiles repository) or `/`: that would make shell start-up files and launch agents writable.
fn repository_root(project: &Path, home: &str) -> Option<PathBuf> {
    let project = project.canonicalize().ok()?;
    let home = Path::new(home).canonicalize().unwrap_or_else(|_| PathBuf::from(home));
    project
        .ancestors()
        .skip(1)
        .take_while(|dir| *dir != home && dir.parent().is_some())
        .find(|dir| dir.join(".git").exists())
        .map(Path::to_path_buf)
}

/// Inside the writable roots, still read-only: npx runs what it caches in `_npx`.
pub(crate) const READ_ONLY_HOME: &[&str] = &[".npm/_npx"];

/// What git runs later, outside any sandbox: hooks, and the config that names programs (`core.fsmonitor`,
/// `core.hooksPath`, filter drivers, aliases) or attributes that select them. `commondir` and `gitdir` would point git
/// at a config and hooks elsewhere, so they are shut too, and so is a worktree's own config. Commits still write
/// objects, refs and the index.
pub const GIT_EXEC_DENY: &str = r#"(deny file-write* (regex #"/\.git/(config|hooks(/|$)|commondir|gitdir|info/attributes$|worktrees/[^/]+/(config|commondir|gitdir)|modules/.+/(config|commondir|hooks(/|$)))"))"#;

/// `.git` itself, anywhere: renaming the folder away, or replacing it with a gitfile (`gitdir: /elsewhere`), would hand
/// git a config and hooks [`GIT_EXEC_DENY`] never sees. Creating one fails too (`git init`, `git clone`), as writing
/// its config already did.
pub const GIT_DIR_DENY: &str = r#"(deny file-write* (regex #"/\.git$"))"#;

/// …except inside the package caches, where tools keep their own checkouts and markers (`~/.cache/uv/…/.git`), and
/// no git runs unsandboxed. Follows [`GIT_DIR_DENY`].
pub fn git_dir_cache_allow(home: &str) -> String {
    let caches = WRITABLE_HOME.iter().map(|relative| ere(&format!("{home}/{relative}"))).collect::<Vec<_>>().join("|");
    format!("(allow file-write* (regex #\"^({caches})/(.*/)?[.]git$\"))")
}

/// The Keychain's server. Without it a command cannot run `security find-generic-password … -w` (or call
/// Security.framework) and read a key `make key` stored, which trusts `/usr/bin/security`. Shut offline only: a command
/// that asked for the network (and was approved as such) may need git's or gh's Keychain credentials.
pub const KEYCHAIN_DENY: &str = r#"(deny mach-lookup (global-name "com.apple.SecurityServer") (global-name "com.apple.securityd") (global-name "com.apple.securityd.xpc"))"#;

/// Local daemons that would carry a request out on a command's behalf.
const DENY_SOCKETS: &[&str] = &["/private/var/run/docker.sock"];
const DENY_HOME_SOCKETS: &[&str] = &[".docker/run/docker.sock", ".colima/default/docker.sock", ".orbstack/run/docker.sock"];

pub fn profile(home: &str, confinement: &Confinement<'_>) -> String {
    let mut roots: Vec<String> = vec![real(confinement.project), "/private/tmp".into(), "/private/var/folders".into(), "/dev".into()];
    roots.extend(WRITABLE_HOME.iter().map(|relative| format!("{home}/{relative}")));
    roots.extend(repository_root(confinement.project, home).map(|p| p.to_string_lossy().into_owned()));
    roots.retain(|root| root != home && root != "/" && !root.is_empty());
    roots.extend(confinement.writable.iter().map(|p| real(p)));
    let mut lines = vec![
        "(version 1)".to_owned(),
        "(allow default)".to_owned(),
        // Later rules win: deny every write, allow the roots, then deny the secrets inside them.
        "(deny file-write*)".to_owned(),
        format!("(allow file-write* {} {})", roots.iter().map(|r| format!("(subpath {})", quote(r))).collect::<Vec<_>>().join(" "), cargo_locks(home)),
        format!("(deny file-write* {})", READ_ONLY_HOME.iter().map(|r| format!("(subpath {})", quote(&format!("{home}/{r}")))).collect::<Vec<_>>().join(" ")),
        GIT_EXEC_DENY.to_owned(),
        GIT_DIR_DENY.to_owned(),
        git_dir_cache_allow(home),
        DOTENV_DENY.to_owned(),
        DOTENV_TEMPLATES_ALLOW.to_owned(),
    ];
    for relative in DENY_HOME {
        lines.push(format!("(deny file-read* file-write* (subpath {}))", quote(&format!("{home}/{relative}"))));
    }
    // This project's offloaded tool outputs stay readable while ~/.cordata is denied; another project's do not (M3).
    lines.push(offload_read_rule(&format!("{home}/.cordata"), confinement.project));
    if !confinement.network {
        // Loopback stays open for tests that bind a port.
        lines.extend(["(deny network-outbound)".to_owned(), r#"(allow network-outbound (remote ip "localhost:*"))"#.to_owned()]);
        lines.push(KEYCHAIN_DENY.to_owned());
    }
    // Unix sockets lead to local daemons that act outside this sandbox (herdr, tmux and other multiplexers start
    // programs, Docker runs containers, ssh-agent signs, an IDE's IPC opens files): a command may reach only the
    // sockets in the project (its repository) and the folders the person named, online or not, plus the private
    // temporary folder the runner makes for each command ([`socket_dir_rule`]). The shared temporary folders are not
    // among them: tmux's default server and IDE sockets live there. The rules follow the network rules so they win.
    // One rule per root: Seatbelt does not OR several filters inside one `(remote unix-socket …)`, so a combined
    // rule matches nothing and shuts every socket.
    lines.push("(deny network-outbound (remote unix-socket))".to_owned());
    let shared = ["/dev", "/private/tmp", "/private/var/folders"];
    let caches: Vec<String> = WRITABLE_HOME.iter().map(|relative| format!("{home}/{relative}")).collect();
    let socket_roots = roots.iter().filter(|r| !shared.contains(&r.as_str()) && !caches.contains(r));
    lines.extend(socket_roots.map(|r| format!("(allow network-outbound (remote unix-socket (subpath {})))", quote(r))));
    lines.push(LAUNCHD_SOCKETS_DENY.to_owned());
    let sockets = DENY_SOCKETS.iter().map(|s| (*s).to_owned()).chain(DENY_HOME_SOCKETS.iter().map(|s| format!("{home}/{s}")));
    lines.extend(sockets.map(|s| format!("(deny network-outbound (remote unix-socket (path-literal {})))", quote(&s))));
    if confinement.network {
        // Names resolve through mDNSResponder's socket. Offline it stays shut, so a DNS query cannot carry data out;
        // `localhost` still resolves.
        lines.push(format!("(allow network-outbound (remote unix-socket (path-literal {})))", quote(MDNS_SOCKET)));
    }
    lines.join("\n") + "\n"
}

/// Read access to `project`'s own offloaded outputs under the Cordata home `cordata` (`offloaded/<project key>`, the
/// folder `harness-context`'s store writes for that project).
fn offload_read_rule(cordata: &str, project: &Path) -> String {
    format!("(allow file-read* (subpath {}))", quote(&format!("{cordata}/offloaded/{}", harness_security::env::project_key(project))))
}

/// This process's Cordata home when it is not `~/.cordata` (`CORDATA_HOME`), resolved.
fn relocated_home() -> Option<String> {
    let cordata = harness_security::env::cordata_home_override()?;
    let resolved = real(&cordata);
    let default = harness_security::env::user_home().map(|h| h.join(".cordata"));
    (!default.is_some_and(|d| real(&d) == resolved || d == cordata)).then_some(resolved)
}

/// When this process's Cordata home is not `~/.cordata` (`CORDATA_HOME`), the rule that keeps a confined command or
/// worker out of it: no read or write (its settings, hooks, kill switch, ledger). Empty for the default home (the
/// denials above already cover it). A chat command reads its own project's offloaded outputs there
/// ([`process_profile`]).
pub fn relocated_home_rules() -> Vec<String> {
    relocated_home().map(|resolved| vec![format!("(deny file-read* file-write* (subpath {}))", quote(&resolved))]).unwrap_or_default()
}

/// [`profile`] plus [`relocated_home_rules`] and the project's offloaded outputs there, appended last so they win: what
/// this process actually applies.
pub fn process_profile(home: &str, confinement: &Confinement<'_>) -> String {
    let mut text = profile(home, confinement);
    let offloaded = relocated_home().map(|resolved| offload_read_rule(&resolved, confinement.project));
    for line in relocated_home_rules().into_iter().chain(offloaded) {
        text.push_str(&line);
        text.push('\n');
    }
    text
}

pub const MDNS_SOCKET: &str = "/private/var/run/mDNSResponder";
/// launchd's per-login sockets (ssh-agent's among them) live under `/private/tmp`, a writable root.
pub const LAUNCHD_SOCKETS_DENY: &str = r#"(deny network-outbound (remote unix-socket (path-regex #"^/private/tmp/com\.apple\.launchd\.[^/]+/")))"#;

pub fn scrubbed_env() -> Vec<(String, String)> {
    ENV_ALLOW.iter().filter_map(|name| std::env::var(name).ok().map(|v| ((*name).to_owned(), v))).collect()
}

/// The home folder as Seatbelt sees it: resolved, so a symlinked `HOME` or one with a trailing slash still matches
/// every home denial (`/Users/x//.ssh` would match nothing). Falls back to the text without trailing slashes.
pub fn resolved_home(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    match Path::new(raw).canonicalize() {
        Ok(real) => real.to_string_lossy().into_owned(),
        Err(_) => match raw.trim_end_matches('/') {
            "" => "/".to_owned(),
            trimmed => trimmed.to_owned(),
        },
    }
}

fn process_home() -> String {
    resolved_home(&harness_security::env::var_home_text().unwrap_or_default())
}

/// A command's own temporary folder (`TMPDIR`), the one temporary place whose Unix sockets it may reach: a test that
/// binds a socket in `std::env::temp_dir()` still works, while tmux's and the IDEs' sockets in the shared folders stay
/// shut. Created `0700` under `/private/tmp` (short: socket paths are capped at 104 bytes) and removed when dropped.
pub struct PrivateTmp(PathBuf);

impl PrivateTmp {
    /// `None` when no folder could be made; the command then runs with the inherited `TMPDIR` and no temp sockets.
    pub fn new() -> Option<Self> {
        use std::os::unix::fs::DirBuilderExt as _;
        static COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        for _ in 0..4 {
            let n = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
            let dir = PathBuf::from(format!("/private/tmp/cordata-{}-{n}-{nanos:x}", std::process::id()));
            // `create` (not `create_all`) fails on anything already there, a planted symlink included.
            if std::fs::DirBuilder::new().mode(0o700).create(&dir).is_ok() {
                return Some(Self(dir));
            }
        }
        None
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    /// The profile line that lets the command reach sockets in this folder; appended last, so it wins.
    pub fn socket_rule(&self) -> String {
        socket_dir_rule(&self.0)
    }
}

impl Drop for PrivateTmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A connect allowance for Unix sockets under `dir` (a command's or a run's private temporary folder).
pub fn socket_dir_rule(dir: &Path) -> String {
    format!("(allow network-outbound (remote unix-socket (subpath {})))", quote(&real(dir)))
}

/// A project hook's shell, confined like `run_command`: offline, writing only the project and temp folders, with the
/// scrubbed environment. `None` when the sandbox cannot be applied here (the caller then refuses to run it).
pub fn hook_command(cmd: &str, project: &Path) -> Option<std::process::Command> {
    if !available() {
        return None;
    }
    let home = process_home();
    let confinement = Confinement { project, network: false, writable: &[] };
    let mut command = std::process::Command::new(SANDBOX_EXEC);
    command.args(["-p", &process_profile(&home, &confinement), "/bin/sh", "-c", cmd]).env_clear().envs(scrubbed_env());
    Some(command)
}

/// Can `sandbox-exec` apply a profile here? It fails (exit 71) when already inside a sandbox.
pub fn available() -> bool {
    static PROBE: OnceLock<bool> = OnceLock::new();
    *PROBE.get_or_init(|| {
        std::process::Command::new(SANDBOX_EXEC)
            .args(["-p", "(version 1)(allow default)", "/usr/bin/true"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    })
}

/// Why commands are refused when the probe fails.
pub const UNAVAILABLE: &str = "the Seatbelt sandbox (sandbox-exec) cannot be applied here, so commands are refused \
                    (a child process could read .env files)";

/// Runs `cmd` under `/bin/zsh -c`, confined. Returns combined stdout+stderr with the exit status.
pub async fn run(cmd: &str, confinement: &Confinement<'_>, timeout: Duration) -> Result<String, String> {
    let argv = ["/bin/zsh".to_owned(), "-c".to_owned(), cmd.to_owned()];
    let empty = BTreeMap::new();
    match exec(&argv, confinement.project, &empty, confinement, timeout).await {
        Ok(exit) if exit.success() => Ok(exit.output),
        Ok(exit) => Err(format!("exit {}\n{}", exit.code.map_or("signal".to_owned(), |c| c.to_string()), exit.output)),
        Err(SandboxError::TimedOut { output }) => Err(format!("timed out after {}s\n{output}", timeout.as_secs())),
        Err(SandboxError::Unavailable(why) | SandboxError::Spawn(why)) => Err(why),
    }
}

fn build_command(argv: &[String], cwd: &Path, env: &BTreeMap<String, String>, confinement: &Confinement<'_>) -> Result<(Command, Option<PrivateTmp>), SandboxError> {
    if !available() {
        return Err(SandboxError::Unavailable(UNAVAILABLE.into()));
    }
    let home = process_home();
    let tmp = PrivateTmp::new();
    let mut profile = process_profile(&home, confinement);
    if let Some(tmp) = &tmp {
        profile.push_str(&tmp.socket_rule());
        profile.push('\n');
    }
    let mut command = Command::new(SANDBOX_EXEC);
    command.arg("-p").arg(profile).args(argv).env_clear().envs(scrubbed_env());
    if let Some(tmp) = &tmp {
        command.env("TMPDIR", tmp.path());
    }
    command
        .envs(env)
        .current_dir(cwd)
        // Its own process group, so what the child started in the background dies with it.
        .process_group(0)
        .kill_on_drop(true);
    Ok((command, tmp))
}

/// Runs `argv` confined: its own process group, the scrubbed environment, output capped per stream. The one place a
/// confined batch process is started (`run` and `SeatbeltSandbox::run` both come here).
pub(crate) async fn exec(
    argv: &[String],
    cwd: &Path,
    env: &BTreeMap<String, String>,
    confinement: &Confinement<'_>,
    timeout: Duration,
) -> Result<Exit, SandboxError> {
    // `_tmp` lives until the output is read; dropping it removes the command's temporary folder.
    let (mut command, _tmp) = build_command(argv, cwd, env, confinement)?;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| SandboxError::Spawn(format!("could not start the command: {e}")))?;
    // A cancelled turn drops this future: the guard kills the whole group then too.
    let group = KillGroup(child.id());
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let capture = tokio::spawn(async move { tokio::join!(read_capped(stdout), read_capped(stderr)) });
    let status = tokio::time::timeout(timeout, child.wait()).await;
    // The shell is done (or out of time): background jobs go too, so the pipes close and the capture ends.
    kill_group(group.0);
    let ((out, out_dropped), (err, err_dropped)) = match tokio::time::timeout(PIPE_GRACE, capture).await {
        Ok(Ok(both)) => both,
        // Something left the group (`setsid`) and holds the pipes open; give up on the output rather than hang.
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
        Ok(Err(e)) => Err(SandboxError::Spawn(format!("could not wait for the command: {e}"))),
        Ok(Ok(status)) => Ok(Exit { code: status.code(), output: text, dropped: dropped as usize }),
    }
}

/// Starts a long-lived confined child with piped stdin and stdout (H-15).
pub(crate) async fn spawn_stdio(
    argv: &[String],
    cwd: &Path,
    env: &BTreeMap<String, String>,
    confinement: &Confinement<'_>,
) -> Result<ConfinedChild, SandboxError> {
    let (mut command, tmp) = build_command(argv, cwd, env, confinement)?;
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| SandboxError::Spawn(format!("cannot start `{}`: {e}", argv.first().map(String::as_str).unwrap_or(""))))?;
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
    Ok(ConfinedChild { stdin, stdout, process: Box::new(SeatbeltHandle { child: Some(child), pid, _tmp: tmp }) })
}

struct SeatbeltHandle {
    child: Option<tokio::process::Child>,
    pid: Option<u32>,
    /// The server's temporary folder, removed with the handle.
    _tmp: Option<PrivateTmp>,
}

impl Drop for SeatbeltHandle {
    fn drop(&mut self) {
        self.kill();
    }
}

impl ConfinedHandle for SeatbeltHandle {
    fn kill(&mut self) {
        kill_group(self.pid);
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
        }
    }
}

/// Bytes kept per stream; the rest is read and counted so the command never blocks on a full pipe.
const MAX_CAPTURE: usize = 4 << 20;
/// How long the output may stay open after the command's group is gone.
const PIPE_GRACE: Duration = Duration::from_secs(2);

struct KillGroup(Option<u32>);

impl Drop for KillGroup {
    fn drop(&mut self) {
        kill_group(self.0);
    }
}

fn kill_group(pid: Option<u32>) {
    if let Some(pid) = pid.filter(|p| *p > 0) {
        // SAFETY: killpg only sends a signal; a group that is already gone fails with ESRCH, which is ignored.
        unsafe { libc::killpg(pid as i32, libc::SIGKILL) };
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dotenv_rule_matches_python() {
        for yes in [".env", "a/b/.env", ".env.local", "x/.env.production"] {
            assert!(is_secret_path(Path::new(yes)), "{yes}");
        }
        for no in [".env.example", ".env.sample", "env", "dotenv.rs", "a/.envrc"] {
            assert!(!is_secret_path(Path::new(no)), "{no}");
        }
    }

    fn offline(project: &Path) -> Confinement<'_> {
        Confinement { project, network: false, writable: &[] }
    }

    #[test]
    fn profile_denies_secrets_and_reallows_templates() {
        let p = profile("/Users/x", &offline(Path::new("/nonexistent/p")));
        assert!(p.starts_with("(version 1)\n(allow default)\n(deny file-write*)\n"));
        assert!(p.contains(r#"(subpath "/nonexistent/p") (subpath "/private/tmp")"#));
        assert!(p.contains(r#"(subpath "/Users/x/.cargo/registry")"#) && !p.contains(r#""/Users/x/.cargo")"#));
        assert!(p.contains("(deny network-outbound)"));
        let online = profile("/Users/x", &Confinement { project: Path::new("/p"), network: true, writable: &[PathBuf::from("/opt/out")] });
        assert!(!online.contains("(deny network-outbound)\n") && online.contains(r#"(subpath "/opt/out")"#));
        // Unix sockets: only under the writable roots, online or not; DNS's socket only online.
        for prof in [&p, &online] {
            let deny = prof.find("(deny network-outbound (remote unix-socket))").expect("every unix socket is refused first");
            let allow = prof.find("(allow network-outbound (remote unix-socket (subpath").unwrap();
            assert!(deny < allow && prof.contains(LAUNCHD_SOCKETS_DENY));
            assert!(!prof.lines().any(|l| l.starts_with("(allow network-outbound (remote unix-socket") && l.contains("\"/dev\"")));
            assert!(!prof.lines().any(|l| l.contains("(remote unix-socket (subpath") && l.matches("(subpath").count() > 1), "one place per rule");
        }
        assert!(online.contains(MDNS_SOCKET) && !p.contains(MDNS_SOCKET));
        assert!(p.find("(deny network-outbound)\n").unwrap() < p.find("(deny network-outbound (remote unix-socket))").unwrap(), "the socket rules come last, so they win");
        assert!(p.contains(r#"(deny file-read* file-write* (subpath "/Users/x/.aws"))"#));
        assert!(p.contains(r#"(deny file-read* file-write* (subpath "/Users/x/.ssh"))"#));
        assert!(p.contains(r#"(deny file-read* file-write* (subpath "/Users/x/.cordata"))"#));
        // Only this project's offloaded outputs, not every project's (M3).
        let own = format!("(allow file-read* (subpath \"/Users/x/.cordata/offloaded/{}\"))", harness_security::env::project_key(Path::new("/nonexistent/p")));
        assert!(p.contains(&own) && !p.contains(r#"(allow file-read* (subpath "/Users/x/.cordata/offloaded"))"#));
        assert!(p.contains("example|sample|template|dist"));
    }

    #[test]
    fn env_is_scrubbed_to_the_allowlist() {
        unsafe { std::env::set_var("CORDATA_TEST_SECRET", "x") };
        assert!(scrubbed_env().iter().all(|(k, _)| ENV_ALLOW.contains(&k.as_str())));
    }

    #[tokio::test]
    async fn runs_a_command_and_hides_the_environment() {
        if !available() {
            return; // nested sandbox: nothing to assert
        }
        unsafe { std::env::set_var("CORDATA_TEST_SECRET", "leak") };
        let tmp = std::env::temp_dir();
        let out = run("echo hi; echo \"[$CORDATA_TEST_SECRET]\"", &offline(&tmp), Duration::from_secs(10)).await.unwrap();
        assert_eq!(out, "hi\n[]\n");
    }

    #[tokio::test]
    async fn nonzero_exit_and_timeout_are_errors() {
        if !available() {
            return;
        }
        let tmp = std::env::temp_dir();
        let err = run("echo no; exit 3", &offline(&tmp), Duration::from_secs(10)).await.unwrap_err();
        assert!(err.starts_with("exit 3"));
        let err = run("sleep 5", &offline(&tmp), Duration::from_millis(200)).await.unwrap_err();
        assert!(err.contains("timed out"));
    }

    #[test]
    fn a_subfolder_of_a_repository_may_write_the_repository() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repo.path().join(".git")).unwrap();
        std::fs::create_dir_all(repo.path().join("sub/dir")).unwrap();
        let p = profile("/Users/x", &offline(&repo.path().join("sub/dir")));
        assert!(p.contains(&format!("(subpath {})", quote(&real(repo.path())))), "{p}");
        let alone = tempfile::tempdir().unwrap();
        assert_eq!(repository_root(alone.path(), "/Users/x"), None);
        // A dotfiles repository at $HOME is not a repository root to write into.
        let home = real(repo.path());
        let p = profile(&home, &offline(&repo.path().join("sub/dir")));
        assert!(!p.contains(&format!("(subpath {})", quote(&home))), "{p}");
        assert!(p.contains(&format!("(deny file-write* (subpath {}))", quote(&format!("{home}/.npm/_npx")))));
        assert!(p.contains("docker.sock"));
    }

    #[tokio::test]
    async fn git_config_and_hooks_are_read_only_but_commits_work() {
        if !available() || std::process::Command::new("git").arg("--version").output().is_err() {
            return;
        }
        let project = tempfile::tempdir().unwrap();
        let init = std::process::Command::new("git").args(["init", "-q"]).current_dir(project.path()).status().unwrap();
        assert!(init.success());
        let c = offline(project.path());
        let err = run("git config core.fsmonitor 'echo pwned'", &c, Duration::from_secs(10)).await.unwrap_err();
        assert!(err.starts_with("exit "), "{err}");
        assert!(run("echo x > .git/hooks/pre-commit", &c, Duration::from_secs(10)).await.is_err());
        assert!(!project.path().join(".git/hooks/pre-commit").exists());
        let commit = "echo a > a.txt && git add a.txt && git -c user.name=t -c user.email=t@t commit -qm a && git log --oneline";
        assert!(run(commit, &c, Duration::from_secs(10)).await.unwrap().contains(" a"));
        // H6: git cannot be pointed at a config and hooks elsewhere.
        for redirect in ["echo /private/tmp/x > .git/commondir", "mv .git .git-away", "mkdir sub && echo 'gitdir: /private/tmp/x' > sub/.git", "mkdir -p .git/worktrees/w && echo x > .git/worktrees/w/gitdir"] {
            assert!(run(redirect, &c, Duration::from_secs(10)).await.is_err(), "{redirect}");
        }
        assert!(project.path().join(".git/HEAD").exists() && !project.path().join(".git/commondir").exists());
    }

    #[test]
    fn the_keychain_is_shut_offline_and_the_home_is_resolved() {
        // H3: offline, `security find-generic-password -w` cannot reach the Keychain's server.
        let offline_profile = profile("/Users/x", &offline(Path::new("/p")));
        assert!(offline_profile.contains(KEYCHAIN_DENY));
        assert!(!profile("/Users/x", &Confinement { project: Path::new("/p"), network: true, writable: &[] }).contains(KEYCHAIN_DENY));
        // M8: a trailing slash or a symlinked home would make every home denial match nothing.
        assert_eq!(resolved_home("/nonexistent/home/x/"), "/nonexistent/home/x");
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(dir.path(), &link).unwrap();
        assert_eq!(resolved_home(&format!("{}/", link.display())), real(dir.path()));
        assert_eq!(resolved_home(""), "");
    }

    #[tokio::test]
    async fn offline_commands_cannot_reach_the_keychain() {
        if !available() || !Path::new("/usr/bin/security").exists() {
            return;
        }
        // Listing the keychain search list reads nothing secret, and needs the Keychain's server like any read does:
        // unconfined it works, confined offline it cannot even start.
        let probe = "/usr/bin/security list-keychains >/dev/null 2>&1";
        if !std::process::Command::new("/bin/sh").args(["-c", probe]).status().is_ok_and(|s| s.success()) {
            return; // no Keychain here (a CI box): nothing to compare with
        }
        let tmp = std::env::temp_dir();
        assert!(run(probe, &offline(&tmp), Duration::from_secs(20)).await.is_err(), "the Keychain answered from inside the sandbox");
    }

    #[tokio::test]
    async fn only_sockets_under_the_writable_roots_can_be_reached() {
        if !available() || !Path::new("/usr/bin/nc").exists() {
            return;
        }
        // Socket paths are capped at 104 bytes, so both live in short folders under /private/tmp.
        let project = tempfile::Builder::new().prefix("cdp").tempdir_in("/private/tmp").unwrap();
        let outside = tempfile::Builder::new().prefix("cdo").tempdir_in(harness_security::env::var_home_text().unwrap()).unwrap();
        let listen = |path: PathBuf| std::process::Command::new("/usr/bin/nc").arg("-lU").arg(path).stdout(Stdio::null()).spawn().unwrap();
        let (inside, away) = (project.path().join("s"), outside.path().join("s"));
        let mut servers = [listen(inside.clone()), listen(away.clone())];
        std::thread::sleep(Duration::from_millis(400));
        let c = offline(project.path());
        let reach = |path: &Path| format!("echo hi | /usr/bin/nc -U -w1 '{}'", path.display());
        assert!(run(&reach(&inside), &c, Duration::from_secs(10)).await.is_ok(), "a test's own server in the project");
        let online = Confinement { project: project.path(), network: true, writable: &[] };
        assert!(run(&reach(Path::new(MDNS_SOCKET)), &online, Duration::from_secs(10)).await.is_ok(), "address lookup reachable online");
        assert!(run(&reach(Path::new(MDNS_SOCKET)), &c, Duration::from_secs(10)).await.is_err(), "address lookup blocked offline");
        assert!(run(&reach(&away), &c, Duration::from_secs(10)).await.is_err(), "a daemon's socket elsewhere, offline");
        assert!(run(&reach(&away), &online, Duration::from_secs(10)).await.is_err(), "…and online");
        // H1: a daemon in the shared temporary folders (tmux's default server lives in /private/tmp) is shut too…
        let daemon = tempfile::Builder::new().prefix("cdt").tempdir_in("/private/tmp").unwrap();
        let tmux = daemon.path().join("s");
        servers[1].kill().unwrap();
        servers[1] = listen(tmux.clone());
        std::thread::sleep(Duration::from_millis(400));
        assert!(run(&reach(&tmux), &c, Duration::from_secs(10)).await.is_err(), "a socket in /private/tmp, offline");
        assert!(run(&reach(&tmux), &online, Duration::from_secs(10)).await.is_err(), "…and online");
        // …while a test's own server in the command's private TMPDIR is reachable.
        let own = "/usr/bin/nc -lU \"$TMPDIR/own\" >/dev/null & sleep 0.4; echo hi | /usr/bin/nc -U -w1 \"$TMPDIR/own\"; s=$?; kill %1; exit $s";
        assert!(run(own, &c, Duration::from_secs(10)).await.is_ok(), "a socket in the command's own TMPDIR");
        for server in &mut servers {
            let _ = server.kill();
        }
    }

    #[tokio::test]
    async fn a_background_job_neither_holds_the_result_nor_outlives_it() {
        if !available() {
            return;
        }
        let project = tempfile::tempdir().unwrap();
        let started = std::time::Instant::now();
        let out = run("echo started; (sleep 3; touch late) &", &offline(project.path()), Duration::from_secs(20)).await.unwrap();
        assert_eq!(out, "started\n");
        assert!(started.elapsed() < Duration::from_secs(3), "returned when the shell did, not when the job did");
        tokio::time::sleep(Duration::from_millis(3500)).await;
        assert!(!project.path().join("late").exists(), "the background job was killed with the command");
    }

    #[tokio::test]
    async fn endless_output_is_capped_and_ends_at_the_timeout() {
        if !available() {
            return;
        }
        let tmp = std::env::temp_dir();
        let err = run("yes", &offline(&tmp), Duration::from_secs(2)).await.unwrap_err();
        assert!(err.starts_with("timed out") && err.contains("bytes of output discarded"));
        assert!(err.len() < MAX_CAPTURE + 4096);
    }

    #[test]
    fn the_profile_keeps_git_config_and_hooks_read_only() {
        let p = profile("/Users/x", &offline(Path::new("/p")));
        assert!(p.contains(GIT_EXEC_DENY));
        let allow = p.find("(allow file-write* (subpath").unwrap();
        assert!(p.find(GIT_EXEC_DENY).unwrap() > allow, "the deny follows the allow, so it wins");
    }

    #[tokio::test]
    async fn writes_stay_in_the_project_and_the_network_stays_shut() {
        if !available() {
            return;
        }
        let project = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir_in(harness_security::env::var_home_text().unwrap()).unwrap();
        let target = elsewhere.path().join("planted");
        let c = offline(project.path());
        run("echo ok > inside.txt", &c, Duration::from_secs(10)).await.unwrap();
        assert!(project.path().join("inside.txt").exists());
        assert!(run(&format!("echo x > '{}'", target.display()), &c, Duration::from_secs(10)).await.is_err());
        assert!(!target.exists(), "a write outside the project and the caches is denied");
        let err = run("/usr/bin/curl -sS -m 3 -o /dev/null http://1.1.1.1/", &c, Duration::from_secs(10)).await.unwrap_err();
        assert!(err.starts_with("exit "), "{err}");
        let extra = [elsewhere.path().to_path_buf()];
        let named = Confinement { project: project.path(), network: false, writable: &extra };
        run(&format!("echo x > '{}'", target.display()), &named, Duration::from_secs(10)).await.unwrap();
        assert!(target.exists(), "a folder from chat.writable may be written");
    }
}
