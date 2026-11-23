//! Seatbelt profile builders for scoped CLI workers (moved from `cordata-orchestrator/src/scope.rs`, harness RFC M6d).

use harness_orchestra::scope::{
    ere, has_glob, is_dir_entry, literal_prefix, lockfile_follows_scope, normalize, valid,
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
