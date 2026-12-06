//! An orchestrator worker's profile (moved from `cordata-orchestrator/src/scope.rs`, harness RFC M2b). The scope rules
//! come from the orchestrator, which owns what a scope entry means; the denials are the chat profile's own.

use crate::chat::{DENY_HOME, GIT_EXEC_DENY, quote};
use crate::{DOTENV_DENY, DOTENV_TEMPLATES_ALLOW};

/// `(allow default)` and then deny: the denials are the secrets.
pub fn base_profile(home: &str) -> Vec<String> {
    let mut lines = vec!["(version 1)".to_owned(), "(allow default)".to_owned(), DOTENV_DENY.to_owned(), DOTENV_TEMPLATES_ALLOW.to_owned(), GIT_EXEC_DENY.to_owned()];
    lines.extend(DENY_HOME.iter().map(|rel| format!("(deny file-read* file-write* (subpath {}))", quote(&format!("{home}/{rel}")))));
    lines
}

/// What the Antigravity CLI itself needs under the denied `~/.gemini`, appended to *its* profile only (the last
/// matching rule wins): its state folder read-write, its config read-only. What it later runs outside any sandbox stays
/// shut — its binaries, updater, MCP and settings files — so a confined worker cannot plant code or a server there.
///
/// `~/.gemini` itself answers `lstat` and nothing more: SQLite 3.4x resolves a database path one folder at a time, and
/// a refused `lstat` on the parent made every conversation store fail to open, so no headless run could be resumed.
pub fn agy_home_rules(home: &str) -> Vec<String> {
    let cli = format!("{home}/.gemini/antigravity-cli");
    let mut lines = vec![
        format!("(allow file-read-metadata (literal {}))", quote(&format!("{home}/.gemini"))),
        format!("(allow file-read* file-write* (subpath {}))", quote(&cli)),
        format!("(allow file-read* (subpath {}))", quote(&format!("{home}/.gemini/config"))),
    ];
    let shut = ["bin", "builtin", "updater", "mcp"].iter().map(|d| format!("(subpath {})", quote(&format!("{cli}/{d}"))));
    let files = ["settings.json"].iter().map(|f| format!("(literal {})", quote(&format!("{cli}/{f}"))));
    lines.push(format!("(deny file-write* {})", shut.chain(files).collect::<Vec<_>>().join(" ")));
    lines
}

/// Unix sockets lead to local daemons that act outside the sandbox (herdr and other multiplexers start programs,
/// Docker runs containers, ssh-agent signs). A worker reaches only sockets in its project and temporary folders, plus
/// mDNSResponder's for name resolution; launchd's per-login sockets under `/private/tmp` stay shut.
pub fn socket_rules(root: &str) -> Vec<String> {
    let real = std::fs::canonicalize(root).map_or_else(|_| root.to_owned(), |p| p.to_string_lossy().into_owned());
    // One rule per place: Seatbelt does not OR several filters inside one `(remote unix-socket …)`; a combined rule
    // matched nothing, which shut DNS and left every confined worker unable to reach its provider.
    let mut rules = vec!["(deny network-outbound (remote unix-socket))".to_owned()];
    rules.extend([format!("(subpath {})", quote(&real)), "(subpath \"/private/tmp\")".into(), "(subpath \"/private/var/folders\")".into(), format!("(path-literal {})", quote(crate::chat::MDNS_SOCKET))].iter().map(|f| format!("(allow network-outbound (remote unix-socket {f}))")));
    rules.push(crate::chat::LAUNCHD_SOCKETS_DENY.to_owned());
    rules
}

/// A worker's network under an egress rule set (H-09, harness RFC M9c): no outbound IP at all, DNS shut (the proxy
/// resolves names itself), then the one route to the proxy ([`crate::egress::EgressRules::lines`]). Appended after
/// the profile, so these win; an empty rule set leaves no route at all.
pub fn egress_lines(rules: &crate::egress::EgressRules) -> Vec<String> {
    let mut lines = vec![r#"(deny network-outbound (remote ip "*:*"))"#.to_owned(), format!("(deny network-outbound (remote unix-socket (path-literal {})))", quote(crate::chat::MDNS_SOCKET))];
    lines.extend(rules.lines());
    lines
}

/// Under egress rules, the temporary folders' sockets shut too (appended after [`egress_lines`]): a daemon listening
/// there (tmux's default server, an IDE's IPC) would run what the worker asks outside its sandbox, a route out the
/// proxy never sees. The project's own sockets and this run's bus stay reachable.
pub fn egress_socket_lines(root: &str, bus_socket: Option<&str>) -> Vec<String> {
    let real = std::fs::canonicalize(root).map_or_else(|_| root.to_owned(), |p| p.to_string_lossy().into_owned());
    let mut lines: Vec<String> = ["/private/tmp", "/private/var/folders"].iter().map(|d| format!("(deny network-outbound (remote unix-socket (subpath {})))", quote(d))).collect();
    lines.push(format!("(allow network-outbound (remote unix-socket (subpath {})))", quote(&real)));
    if let Some(socket) = bus_socket {
        lines.push(format!("(allow network-outbound (remote unix-socket (path-literal {})))", quote(socket)));
    }
    lines
}

/// A worker's whole profile: the base, with `scope_rules` (what the worker may write in `root`) right after
/// `(allow default)`, then the socket rules and a connect allowance for this run's bus socket. The bus socket lives
/// under `~/.cordata`, which stays unreadable and unwritable: the worker can talk to its own bus but not replace it.
pub fn profile(home: &str, root: &str, scope_rules: &[String], bus_socket: Option<&str>) -> String {
    let base = base_profile(home);
    let (head, tail) = base.split_at(2);
    let mut sockets = socket_rules(root);
    if let Some(socket) = bus_socket {
        sockets.push(format!("(allow network-outbound (remote unix-socket (path-literal {})))", quote(socket)));
    }
    // A relocated Cordata home (`CORDATA_HOME`) is denied like `~/.cordata`: empty for the default home.
    let relocated = crate::chat::relocated_home_rules();
    head.iter().chain(scope_rules.iter()).chain(tail.iter()).chain(relocated.iter()).chain(sockets.iter()).cloned().collect::<Vec<_>>().join("\n") + "\n"
}
