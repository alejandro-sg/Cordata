//! A step's file scope: pure matching re-exported from `harness_orchestra::scope` (L2),
//! plus Seatbelt profile builders until `worker-cli` extraction (M6d).

pub use harness_orchestra::scope::{
    ere, has_glob, is_dir_entry, is_secret_path, literal_prefix, lockfile_follows_scope, matches, names,
    normalize, out_of_scope, py_repr, valid,
};

pub(crate) fn sb_string(value: &str) -> String {
    sandbox_seatbelt::chat::quote(value)
}

/// The profile lines that confine writes inside `root` to `scope`. An empty scope means read-only.
pub fn seatbelt_rules<S: AsRef<str>>(root: &str, scope: &[S]) -> Vec<String> {
    let real = std::fs::canonicalize(root).map_or_else(|_| root.to_owned(), |p| p.to_string_lossy().into_owned());
    let mut lines = vec![format!("(deny file-write* (subpath {}))", sb_string(&real))];
    let mut allows: Vec<String> = Vec::new();
    let mut ancestors = std::collections::BTreeSet::new();
    for raw in scope {
        let raw = raw.as_ref();
        if valid(raw).is_some() {
            continue;
        }
        let entry = normalize(raw);
        if entry.is_empty() {
            continue;
        }
        let rel_dir: String = if has_glob(&entry) {
            let prefix = literal_prefix(&entry);
            if prefix.is_empty() {
                continue; // a glob at the root cannot be widened without opening the whole project
            }
            allows.push(format!("(subpath {})", sb_string(&format!("{real}/{prefix}"))));
            prefix
        } else if is_dir_entry(&entry, &real) {
            let dir = entry.trim_end_matches('/').to_owned();
            allows.push(format!("(subpath {})", sb_string(&format!("{real}/{dir}"))));
            dir
        } else {
            let target = format!("{real}/{entry}");
            allows.push(format!("(literal {})", sb_string(&target)));
            allows.push(format!("(regex #\"^{}\\.[^/]*$\")", ere(&target)));
            entry.rsplit_once('/').map_or(String::new(), |(d, _)| d.to_owned())
        };
        let parts: Vec<&str> = rel_dir.split('/').filter(|p| !p.is_empty()).collect();
        for i in 1..=parts.len() {
            ancestors.insert(format!("{real}/{}", parts[..i].join("/")));
        }
    }
    allows.extend(ancestors.iter().map(|a| format!("(literal {})", sb_string(a))));
    if lockfile_follows_scope("Cargo.lock", scope) {
        allows.push(format!("(literal {})", sb_string(&format!("{real}/Cargo.lock"))));
        allows.push(format!("(regex #\"^{}\\.[^/]*$\")", ere(&format!("{real}/Cargo.lock"))));
    }
    if !allows.is_empty() {
        lines.push(format!("(allow file-write* {})", allows.join(" ")));
    }
    lines
}

// The denials and the profile around the scope rules are `sandbox-seatbelt`'s, one builder for chat commands and
// workers (harness RFC M2b). These keep their names for the orchestrator's callers.

/// `(allow default)` and then deny: the denials are the secrets.
pub fn base_profile(home: &str) -> Vec<String> {
    sandbox_seatbelt::worker::base_profile(home)
}

/// What the Antigravity CLI itself needs under the denied `~/.gemini` (see `sandbox_seatbelt::worker`).
pub fn agy_home_rules(home: &str) -> Vec<String> {
    sandbox_seatbelt::worker::agy_home_rules(home)
}

/// The scoped profile, plus a connect allowance for this run's bus socket. It lives under `~/.cordata`, which stays
/// unreadable and unwritable: the worker can talk to its own bus but not replace it or reach another run's.
pub fn scoped_profile_with_bus<S: AsRef<str>>(root: &str, scope: &[S], home: &str, bus_socket: Option<&str>) -> String {
    sandbox_seatbelt::worker::profile(home, root, &seatbelt_rules(root, scope), bus_socket)
}

/// Unix sockets a worker may reach (see `sandbox_seatbelt::worker::socket_rules`).
pub fn socket_rules(root: &str) -> Vec<String> {
    sandbox_seatbelt::worker::socket_rules(root)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Under real Seatbelt: no worker but agy reaches `~/.gemini`, and agy cannot write what it later runs unsandboxed.
    #[test]
    fn only_agy_reaches_its_state_and_never_its_binaries() {
        if !std::path::Path::new("/usr/bin/sandbox-exec").exists() || !crate::workers::cli::seatbelt_works() {
            eprintln!("skipped: no Seatbelt here");
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let home = std::fs::canonicalize(home.path()).unwrap();
        let h = home.to_string_lossy().into_owned();
        for d in [".gemini/antigravity-cli/bin", ".gemini/antigravity-cli/conversations", ".gemini/config"] {
            std::fs::create_dir_all(home.join(d)).unwrap();
        }
        std::fs::write(home.join(".gemini/config/config.json"), "{}").unwrap();
        let touch = |profile: &str, rel: &str| {
            std::process::Command::new("/usr/bin/sandbox-exec").args(["-p", profile, "/usr/bin/touch", &format!("{h}/{rel}")]).status().unwrap().success()
        };
        let cat = |profile: &str, rel: &str| {
            std::process::Command::new("/usr/bin/sandbox-exec").args(["-p", profile, "/bin/cat", &format!("{h}/{rel}")]).output().unwrap().status.success()
        };
        let other = base_profile(&h).join("\n");
        let agy = format!("{other}\n{}", agy_home_rules(&h).join("\n"));
        assert!(!touch(&other, ".gemini/antigravity-cli/conversations/x"), "another worker writes agy's state");
        assert!(!cat(&other, ".gemini/config/config.json"), "another worker reads agy's config");
        assert!(touch(&agy, ".gemini/antigravity-cli/conversations/x"), "agy keeps its own state");
        assert!(cat(&agy, ".gemini/config/config.json"), "agy reads its config");
        assert!(!touch(&agy, ".gemini/config/mcp_config.json"), "config is read-only");
        assert!(!touch(&agy, ".gemini/antigravity-cli/bin/agy"), "agy cannot replace its own binary");
        assert!(!touch(&agy, ".gemini/antigravity-cli/settings.json"), "nor its settings");
        std::fs::write(home.join(".gemini/antigravity-cli/bin/agy"), "orig").unwrap();
        let link = std::process::Command::new("/usr/bin/sandbox-exec")
            .args(["-p", &agy, "/bin/ln", &format!("{h}/.gemini/antigravity-cli/bin/agy"), &format!("{h}/.gemini/antigravity-cli/x")])
            .output()
            .unwrap();
        assert!(!link.status.success(), "a hard link into the writable state folder would let agy write its own binary");
    }

    #[test]
    fn normalize_cleans_and_keeps_directories() {
        assert_eq!(normalize("./src//a.py"), "src/a.py");
        assert_eq!(normalize("src/**"), "src/");
        assert_eq!(normalize(" src/ "), "src/");
        assert_eq!(normalize("./"), "");
    }

    #[test]
    fn valid_refuses_absolute_parent_and_secrets() {
        assert!(valid("src/a.py").is_none());
        assert!(valid("").unwrap().contains("empty"));
        assert!(valid("/etc/passwd").unwrap().contains("absolute"));
        assert!(valid("a/../b").unwrap().contains("leaves the project"));
        assert!(valid("cfg/.env.local").unwrap().contains("secrets file"));
        assert!(valid(".env.example").is_none());
    }

    #[test]
    fn matching_rules() {
        let root = "/nonexistent";
        assert!(matches("src/a.py", &["src/a.py"], root));
        assert!(matches("src/a.py.tmp", &["src/a.py"], root), "same-name sibling");
        assert!(!matches("src/a.py.d/x", &["src/a.py"], root));
        assert!(matches("src/deep/x.rs", &["src/"], root));
        assert!(!matches("srcx/a.rs", &["src/"], root));
        assert!(matches("src/a.py", &["src/*.py"], root));
        assert!(matches("src/sub/a.py", &["src/*.py"], root), "fnmatch's * crosses /");
        assert!(matches("deep/x.py", &["**/x.py"], root));
        assert!(!matches("a.rs", &["*.py"], root));
        assert!(matches("a1.py", &["a[0-9].py"], root));
        assert!(!matches("ab.py", &["a[!a-z].py"], root));
        assert_eq!(out_of_scope(&["b.py", "a.py", "src/z"], &["src/"], root), ["a.py", "b.py"]);
        // cargo rewrites the lockfile for a Rust step; a Python step has no business with it.
        assert!(out_of_scope(&["Cargo.lock"], &["crates/x/src/lib.rs"], root).is_empty());
        assert_eq!(out_of_scope(&["Cargo.lock"], &["calc/add.py"], root), ["Cargo.lock"]);
    }

    #[test]
    fn a_plain_entry_naming_a_directory_on_disk_is_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("lib")).unwrap();
        let root = dir.path().to_str().unwrap();
        assert!(matches("lib/x.rs", &["lib"], root));
        assert!(!matches("lib/x.rs", &["lib"], "/nonexistent"));
    }

    #[test]
    fn seatbelt_rules_allow_only_the_scope() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_str().unwrap();
        let real = std::fs::canonicalize(root).unwrap().to_string_lossy().into_owned();
        assert_eq!(seatbelt_rules(root, &[] as &[&str]), vec![format!("(deny file-write* (subpath \"{real}\"))")]);
        let rules = seatbelt_rules(root, &["calc/add.py", "docs/", "*.md", "/abs"]);
        assert_eq!(rules.len(), 2, "root glob and invalid entries add nothing: {rules:?}");
        let allow = &rules[1];
        assert!(allow.contains(&format!("(literal \"{real}/calc/add.py\")")));
        assert!(allow.contains(&format!("(subpath \"{real}/docs\")")));
        assert!(allow.contains(&format!("(literal \"{real}/calc\")")), "ancestors are writable for renames");
        assert!(allow.contains(r"add\.py\.[^/]*$"), "editor temp siblings: {allow}");
    }

    /// The profile as Seatbelt reads it, not as text: a worker reaches a socket in its project and the DNS resolver,
    /// and not one elsewhere. (A combined allow rule once matched nothing and passed every text check.)
    #[test]
    fn under_sandbox_exec_the_project_socket_and_dns_are_reachable_and_others_are_not() {
        if !crate::workers::cli::seatbelt_works() || !std::path::Path::new("/usr/bin/nc").exists() {
            return;
        }
        let project = tempfile::Builder::new().prefix("sb").tempdir_in("/tmp").unwrap();
        let outside = tempfile::Builder::new().prefix("so").tempdir_in(harness_security::env::var_home_text().unwrap()).unwrap();
        let inside_sock = project.path().join("s.sock");
        let outside_sock = outside.path().join("s.sock");
        let _a = std::os::unix::net::UnixListener::bind(&inside_sock).unwrap();
        let _b = std::os::unix::net::UnixListener::bind(&outside_sock).unwrap();
        let root = project.path().to_str().unwrap();
        let profile = scoped_profile_with_bus(root, &["a.txt"], "/Users/nobody", None);
        let reach = |path: &std::path::Path| {
            std::process::Command::new("/usr/bin/sandbox-exec")
                .args(["-p", &profile, "/usr/bin/nc", "-U", "-w", "1", &path.to_string_lossy()])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap()
                .success()
        };
        assert!(reach(&inside_sock), "a socket in the project");
        assert!(reach(std::path::Path::new("/private/var/run/mDNSResponder")), "DNS, or no provider is reachable");
        assert!(!reach(&outside_sock), "a socket elsewhere in the home folder");
    }

    #[test]
    fn workers_reach_only_their_own_unix_sockets_and_git_stays_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_str().unwrap();
        let real = std::fs::canonicalize(root).unwrap().to_string_lossy().into_owned();
        let profile = scoped_profile_with_bus(root, &["src/"], "/Users/x", None);
        let deny = profile.find("(deny network-outbound (remote unix-socket))").expect("sockets are refused first");
        let allow = profile.find(&format!("(allow network-outbound (remote unix-socket (subpath \"{real}\")))")).unwrap();
        assert!(profile.contains("(allow network-outbound (remote unix-socket (path-literal \"/private/var/run/mDNSResponder\")))"), "DNS has its own rule");
        assert!(deny < allow && profile.contains("mDNSResponder") && profile.contains("com\\.apple\\.launchd"));
        assert!(profile.trim_end().ends_with("[^/]+/\")))"), "the socket rules are last, so they win");
        assert!(profile.contains(r"/\.git/(config|hooks"));
        let with_bus = scoped_profile_with_bus(root, &["src/"], "/Users/x", Some("/Users/x/.cordata/bus/ab/bus.sock"));
        let bus = with_bus.find("(allow network-outbound (remote unix-socket (path-literal \"/Users/x/.cordata/bus/ab/bus.sock\")))").expect("the bus is allowed");
        assert!(bus > with_bus.find("(deny network-outbound (remote unix-socket))").unwrap(), "after the blanket refusal, so it wins");
        assert!(with_bus.contains("(deny file-read* file-write* (subpath \"/Users/x/.cordata\"))"), "the folder stays shut");
    }
}

/// Harness RFC M2b: the worker profiles this crate composes (scope rules plus `sandbox-seatbelt`'s denials) keep
/// the bytes the old builder produced; `sandbox-seatbelt`'s `seatbelt_profile_golden` reads the same files.
/// `UPDATE_GOLDEN=1` re-records.
#[cfg(test)]
mod seatbelt_golden {
    use super::*;

    fn check(name: &str, text: &str) {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../sandbox-seatbelt/tests/golden").join(name);
        if std::env::var_os("UPDATE_GOLDEN").is_some() {
            std::fs::write(&path, text).unwrap();
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text, "{name}");
    }

    #[test]
    fn worker_profiles_keep_their_bytes() {
        let scope = ["src/lib.rs", "docs/", "tests/*.rs", "Cargo.toml"];
        let root = "/nonexistent/golden/project";
        check("worker-bus.sb", &scoped_profile_with_bus(root, &scope, "/Users/golden", Some("/Users/golden/.cordata/bus/run-1.sock")));
        check("worker-readonly.sb", &scoped_profile_with_bus(root, &[] as &[&str], "/Users/golden", None));
        check("worker-agy.sb", &(agy_home_rules("/Users/golden").join("\n") + "\n"));
    }
}
