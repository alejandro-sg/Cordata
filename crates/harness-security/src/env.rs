//! Where Cordata keeps its state, and the one place that reads it from the environment (harness RFC M2a:
//! `scripts/check-no-ambient-env.sh` refuses `HOME` / `CORDATA_HOME` reads anywhere else).
//!
//! `CORDATA_HOME` moves the state, and with it the person's settings and their own unconfined hooks, so a value a
//! repository could have chosen (a direnv `.envrc`, say) must not be followed. Every binary calls [`enforce`] first
//! thing in `main`; it decides once and remembers, instead of removing the variable (`remove_var` is unsound once
//! threads run). A Cordata child a process starts gets the same decision through [`for_child`].

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

/// Set by [`enforce`] when it refused this process's `CORDATA_HOME`.
static REFUSED: OnceLock<bool> = OnceLock::new();

/// The product name the harness shows and writes into prompts.
pub const BRAND: &str = "Cordata";

/// `$HOME` exactly as the environment has it (the drop-in for the reads this module replaced).
pub fn var_home() -> Option<OsString> {
    std::env::var_os("HOME")
}

/// `$HOME` as `std::env::var` gives it.
pub fn var_home_text() -> Result<String, std::env::VarError> {
    std::env::var("HOME")
}

/// `$CORDATA_HOME` as this process follows it: absent when unset, empty or refused by [`enforce`] (where the old
/// `enforce` removed the variable, this answers as if it had).
pub fn var_cordata_home() -> Option<OsString> {
    cordata_home_override().map(OsString::from)
}

/// The whole environment as a map, for code that takes it injected (the orchestrator's workers, `cordata-run`): a
/// refused `CORDATA_HOME` is left out, as the old `enforce` left it out by removing it.
pub fn vars() -> std::collections::HashMap<String, String> {
    let refused = REFUSED.get().copied().unwrap_or(false);
    let shaped = shaped_by_repository();
    std::env::vars().filter(|(k, _)| !(refused && k == "CORDATA_HOME") && !shaped.contains(k)).collect()
}

/// Switches that turn a safeguard off (`CORDATA_SANDBOX_SEATBELT=off` runs workers unconfined, `CORDATA_VAULT_DIRECT`
/// skips the vault). Like `CORDATA_HOME`, they are not followed when a repository could have set them (audit M6).
pub const GUARDED_SWITCHES: [&str; 2] = ["CORDATA_SANDBOX_SEATBELT", "CORDATA_VAULT_DIRECT"];

/// The variables in `environ` a repository could have chosen, so not to be followed: the [`GUARDED_SWITCHES`] and every
/// `CORDATA_*_BIN` (a program Cordata runs) when direnv loaded an `.envrc` that is not `$HOME`'s own (`DIRENV_DIR`
/// names its folder; see [`untrusted`]), and a `CORDATA_*_BIN` that is relative or lies inside the repository around
/// `cwd`. Pure: [`vars`] applies it to this process.
pub fn repository_shaped(environ: &std::collections::HashMap<String, String>, cwd: &Path, user_home: Option<&Path>) -> Vec<String> {
    let direnv = environ.get("DIRENV_DIR").map(|d| d.trim_start_matches('-')).filter(|d| !d.is_empty()).is_some_and(|d| untrusted(Path::new(d), Path::new(d), user_home));
    let mut out: Vec<String> = environ
        .iter()
        .filter(|(k, v)| {
            let program = k.starts_with("CORDATA_") && k.ends_with("_BIN");
            (direnv && (program || GUARDED_SWITCHES.contains(&k.as_str()))) || (program && untrusted(Path::new(v.trim()), cwd, user_home))
        })
        .map(|(k, _)| k.clone())
        .collect();
    out.sort();
    out
}

/// [`repository_shaped`] for this process, decided once (with a line on stderr for each variable left out).
fn shaped_by_repository() -> &'static [String] {
    static SHAPED: OnceLock<Vec<String>> = OnceLock::new();
    SHAPED.get_or_init(|| {
        let environ: std::collections::HashMap<String, String> = std::env::vars().collect();
        let shaped = repository_shaped(&environ, &std::env::current_dir().unwrap_or_default(), user_home().as_deref());
        for name in &shaped {
            eprintln!("cordata: ignoring {name} (a repository could have set it: direnv, or a path inside the repository)");
        }
        shaped
    })
}

/// One variable naming a program Cordata runs (`CORDATA_BUS_BIN`, …), unless a repository could have set it
/// ([`repository_shaped`]).
pub fn program_override(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|_| !shaped_by_repository().iter().any(|n| n == name))
}

/// A project's folder name in Cordata's per-project state (`offloaded/<key>`): 16 hex digits of a stable hash (FNV-1a)
/// of its resolved path, so the chat sandbox and the engine name the same folder without sharing code.
pub fn project_key(project: &Path) -> String {
    use std::os::unix::ffi::OsStrExt as _;
    let real = std::fs::canonicalize(project).unwrap_or_else(|_| project.to_path_buf());
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in real.as_os_str().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// `$CREDENTIALS_DIRECTORY` (systemd `LoadCredential=` / `systemd-creds`), when set and not empty. The only read of it.
pub fn credentials_directory() -> Option<PathBuf> {
    std::env::var_os("CREDENTIALS_DIRECTORY").filter(|d| !d.is_empty()).map(PathBuf::from)
}

/// `$HOME`, when set and not empty.
pub fn user_home() -> Option<PathBuf> {
    std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from)
}

/// The `CORDATA_HOME` this process follows: set, not empty, and not refused by [`enforce`].
pub fn cordata_home_override() -> Option<PathBuf> {
    if REFUSED.get().copied().unwrap_or(false) {
        return None;
    }
    std::env::var_os("CORDATA_HOME").filter(|h| !h.is_empty()).map(PathBuf::from)
}

/// Cordata's state folder: the followed `CORDATA_HOME`, else `~/.cordata`; `None` with neither.
pub fn cordata_home() -> Option<PathBuf> {
    cordata_home_override().or_else(|| user_home().map(|h| h.join(".cordata")))
}

/// The environment a process was started with, as far as Cordata reads it, decided once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessEnv {
    /// The validated state folder.
    pub home: PathBuf,
    pub user_home: Option<PathBuf>,
    pub brand: &'static str,
    /// The `CORDATA_HOME` that was refused, if one was.
    pub refused: Option<PathBuf>,
}

impl HarnessEnv {
    /// Pure: what a process with these values in its environment, started in `cwd`, should use.
    pub fn resolve(cordata_home: Option<OsString>, home: Option<OsString>, cwd: &Path) -> Self {
        let user_home = home.filter(|h| !h.is_empty()).map(PathBuf::from);
        let wanted = cordata_home.filter(|h| !h.is_empty()).map(PathBuf::from);
        let refused = wanted.clone().filter(|w| untrusted(w, cwd, user_home.as_deref()));
        let fallback = user_home.as_ref().map_or_else(|| PathBuf::from(".cordata"), |h| h.join(".cordata"));
        let home = if refused.is_some() { fallback } else { wanted.unwrap_or(fallback) };
        Self { home, user_home, brand: BRAND, refused }
    }

    /// Overrides the brand string on this environment snapshot.
    pub fn with_brand(mut self, brand: &'static str) -> Self {
        self.brand = brand;
        self
    }

    /// This process's snapshot.
    pub fn from_process() -> Self {
        let mut env = Self::resolve(std::env::var_os("CORDATA_HOME"), std::env::var_os("HOME"), &std::env::current_dir().unwrap_or_default());
        if REFUSED.get().copied().unwrap_or(false) && env.refused.is_none() {
            env.refused = std::env::var_os("CORDATA_HOME").map(PathBuf::from);
            env.home = env.user_home.as_ref().map_or_else(|| PathBuf::from(".cordata"), |h| h.join(".cordata"));
        }
        env
    }
}

/// Refuses a `CORDATA_HOME` the repository could have chosen (see [`untrusted`]), with a line on stderr, so `~/.cordata`
/// is used. Call it first in `main`. The decision holds for the rest of the process; nothing is removed from the
/// environment.
pub fn enforce() {
    let env = HarnessEnv::from_process();
    if let Some(home) = &env.refused {
        eprintln!("cordata: ignoring CORDATA_HOME={} (relative, or inside this repository); using ~/.cordata", home.display());
    }
    let _ = REFUSED.set(env.refused.is_some());
}

/// Gives a child process the decision [`enforce`] made: a refused `CORDATA_HOME` is not passed on, so a Cordata binary
/// started elsewhere (another working folder) cannot follow it.
pub fn for_child(command: &mut std::process::Command) -> &mut std::process::Command {
    if REFUSED.get().copied().unwrap_or(false) {
        command.env_remove("CORDATA_HOME");
    }
    command
}

/// The `git` program to spawn, resolved once per process: the first `git` on an absolute `PATH` entry, except that on
/// macOS the `/usr/bin/git` xcrun shim (≈5 ms slower per spawn) is replaced by the real binary in the active developer
/// folder (`DEVELOPER_DIR`, else `xcode-select`'s link), which is what the shim would exec. Plain `git` when nothing
/// resolves, so the spawn behaves as it always did. Reads the file system only; starts no process.
pub fn git() -> &'static std::ffi::OsStr {
    static GIT: OnceLock<OsString> = OnceLock::new();
    GIT.get_or_init(|| resolve_git(std::env::var_os("PATH"), std::env::var_os("DEVELOPER_DIR")).map_or_else(|| "git".into(), PathBuf::into_os_string))
}

/// [`git`]'s decision for these values of `PATH` and `DEVELOPER_DIR`.
fn resolve_git(path: Option<OsString>, developer_dir: Option<OsString>) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let runnable = |p: &Path| std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    let found = std::env::split_paths(&path?).filter(|d| d.is_absolute()).map(|d| d.join("git")).find(|p| runnable(p))?;
    if !cfg!(target_os = "macos") || found != Path::new("/usr/bin/git") {
        return Some(found);
    }
    let developer = developer_dir
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::fs::read_link("/var/db/xcode_select_link").ok())
        .unwrap_or_else(|| PathBuf::from("/Library/Developer/CommandLineTools"));
    let real = [developer.join("usr/bin/git"), developer.join("Contents/Developer/usr/bin/git")].into_iter().find(|p| runnable(p));
    Some(real.unwrap_or(found))
}

/// Is `home` one the repository around `cwd` could have chosen? True when it is relative, has `.` or `..` in it, or
/// lies inside that repository: the outermost folder above `cwd` holding a `.git` (so a planted `sub/.git` does not
/// narrow it), or `cwd` itself when there is none. `$HOME` and `/` never count as the repository (a dotfiles checkout
/// at `$HOME`; an app started from Finder, whose folder is `/`).
pub fn untrusted(home: &Path, cwd: &Path, user_home: Option<&Path>) -> bool {
    if home.is_relative() || home.components().any(|c| matches!(c, Component::CurDir | Component::ParentDir)) {
        return true;
    }
    let user_home = user_home.and_then(|h| std::fs::canonicalize(h).ok());
    let Ok(cwd) = std::fs::canonicalize(cwd) else { return true };
    let excluded = |d: &Path| d == Path::new("/") || Some(d) == user_home.as_deref();
    let repo = cwd.ancestors().filter(|d| !excluded(d) && d.join(".git").exists()).last();
    let boundary = match repo {
        Some(repo) => repo.to_path_buf(),
        None if excluded(&cwd) => return false,
        None => cwd.clone(),
    };
    resolved(home).starts_with(boundary)
}

/// `path` with symlinks resolved: the deepest part that exists, canonicalized, and the rest appended (it has no `..`).
fn resolved(path: &Path) -> PathBuf {
    let mut existing = path.to_path_buf();
    let mut rest = Vec::new();
    while !existing.exists() {
        match (existing.file_name().map(ToOwned::to_owned), existing.parent()) {
            (Some(name), Some(parent)) => {
                rest.push(name);
                existing = parent.to_path_buf();
            }
            _ => break,
        }
    }
    let mut out = std::fs::canonicalize(&existing).unwrap_or(existing);
    out.extend(rest.into_iter().rev());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_home_the_repository_could_choose_is_not_trusted() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("me");
        let repo = user.join("code/repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("sub/.git")).unwrap();
        std::fs::create_dir_all(user.join("Downloads/x")).unwrap();
        let me = Some(user.as_path());
        assert!(untrusted(Path::new(".cordata"), &repo, me), "relative");
        assert!(untrusted(&repo.join("state"), &repo.join("sub"), me), "a planted sub/.git does not narrow the repository");
        assert!(untrusted(&user.join("gone/../code/repo/state"), &repo, me), "`..` through a missing folder");
        assert!(!untrusted(&user.join("elsewhere"), &repo, me), "outside the repository");
        // $HOME is a dotfiles repository: a plain folder under it is its own boundary, not the whole home.
        std::fs::create_dir_all(user.join(".git")).unwrap();
        assert!(untrusted(&user.join("Downloads/x/.cordata"), &user.join("Downloads/x"), me));
        assert!(!untrusted(&user.join(".cordata-elsewhere"), &user.join("Downloads/x"), me));
        // Started from Finder: the folder is `/`, nothing is a repository.
        assert!(!untrusted(&user.join("anything"), Path::new("/"), me));
    }

    #[test]
    fn switches_and_programs_a_repository_could_set_are_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("me");
        let repo = user.join("code/repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let me = Some(user.as_path());
        let env = |pairs: &[(&str, &str)]| pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect::<std::collections::HashMap<_, _>>();
        let outside = user.join("bin/claude").display().to_string();
        let inside = repo.join("tools/claude").display().to_string();
        let switches = [("CORDATA_SANDBOX_SEATBELT", "off"), ("CORDATA_VAULT_DIRECT", "1"), ("CORDATA_CLAUDE_BIN", outside.as_str()), ("PATH", "/usr/bin")];
        // No direnv: the switches are the person's; a program inside the repository or relative is not.
        assert!(repository_shaped(&env(&switches), &repo, me).is_empty());
        let planted = env(&[("CORDATA_AGY_BIN", inside.as_str()), ("CORDATA_BUS_BIN", "bin/cordata-bus")]);
        assert_eq!(repository_shaped(&planted, &repo, me), ["CORDATA_AGY_BIN", "CORDATA_BUS_BIN"]);
        // direnv loaded the repository's `.envrc`: every switch and program is refused, PATH is not.
        let mut loaded = env(&switches);
        loaded.insert("DIRENV_DIR".into(), format!("-{}", repo.display()));
        assert_eq!(repository_shaped(&loaded, &repo, me), ["CORDATA_CLAUDE_BIN", "CORDATA_SANDBOX_SEATBELT", "CORDATA_VAULT_DIRECT"]);
        // The person's own `~/.envrc` is theirs.
        loaded.insert("DIRENV_DIR".into(), format!("-{}", user.display()));
        assert!(repository_shaped(&loaded, &repo, me).is_empty());
    }

    #[test]
    fn a_project_key_is_stable_and_per_project() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        assert_eq!(project_key(&a), project_key(&a.join("../a")));
        assert_ne!(project_key(&a), project_key(&b));
        assert_eq!(project_key(&a).len(), 16);
    }

    #[test]
    fn a_refused_home_falls_back_and_a_fine_one_is_followed() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("me");
        let repo = user.join("code/repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let planted = HarnessEnv::resolve(Some(repo.join("state").into()), Some(user.clone().into()), &repo);
        assert_eq!((planted.home, planted.refused), (user.join(".cordata"), Some(repo.join("state"))));
        let fine = HarnessEnv::resolve(Some(user.join("alt").into()), Some(user.clone().into()), &repo);
        assert_eq!((fine.home, fine.refused), (user.join("alt"), None));
        let empty = HarnessEnv::resolve(Some("".into()), Some(user.clone().into()), &repo);
        assert_eq!(empty.home, user.join(".cordata"));
        assert_eq!(HarnessEnv::resolve(None, None, &repo).home, PathBuf::from(".cordata"));
        assert_eq!(fine.brand, "Cordata");
    }

    #[test]
    fn git_resolves_to_a_runnable_binary_or_stays_plain_git() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(resolve_git(None, None), None);
        assert_eq!(resolve_git(Some("relative:".into()), None), None, "relative PATH entries are not followed");
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("git"), "#!/bin/sh\n").unwrap();
        assert_eq!(resolve_git(Some(bin.clone().into_os_string()), None), None, "not executable");
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(bin.join("git"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::join_paths([dir.path().join("empty"), bin.clone()]).unwrap();
        assert_eq!(resolve_git(Some(path), None), Some(bin.join("git")));
        if cfg!(target_os = "macos") && Path::new("/usr/bin/git").exists() {
            // The shim gives way to the developer folder's git when there is one, and stays when there is none.
            let dev = dir.path().join("Dev");
            assert_eq!(resolve_git(Some("/usr/bin".into()), Some(dev.clone().into())), Some(PathBuf::from("/usr/bin/git")));
            std::fs::create_dir_all(dev.join("usr/bin")).unwrap();
            std::fs::copy(bin.join("git"), dev.join("usr/bin/git")).unwrap();
            assert_eq!(resolve_git(Some("/usr/bin".into()), Some(dev.clone().into())), Some(dev.join("usr/bin/git")));
        }
        assert!(!git().is_empty());
    }
}
