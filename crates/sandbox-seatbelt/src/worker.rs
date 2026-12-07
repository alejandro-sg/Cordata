//! An orchestrator worker's profile (moved from `cordata-orchestrator/src/scope.rs`, harness RFC M2b). The scope rules
//! come from the orchestrator, which owns what a scope entry means; the denials are the chat profile's own.

use crate::chat::{DENY_HOME, GIT_DIR_DENY, GIT_EXEC_DENY, ere, quote};
use crate::{DOTENV_DENY, DOTENV_TEMPLATES_ALLOW};

/// `(allow default)` and then deny: the denials are the secrets.
pub fn base_profile(home: &str) -> Vec<String> {
    let mut lines = vec![
        "(version 1)".to_owned(),
        "(allow default)".to_owned(),
        DOTENV_DENY.to_owned(),
        DOTENV_TEMPLATES_ALLOW.to_owned(),
        GIT_EXEC_DENY.to_owned(),
        GIT_DIR_DENY.to_owned(),
    ];
    lines.extend(DENY_HOME.iter().map(|rel| format!("(deny file-read* file-write* (subpath {}))", quote(&format!("{home}/{rel}")))));
    lines
}

/// Everything every worker may write outside its project, as the lines that follow `(allow default)`: every write
/// refused, then the temporary folders, devices and package caches ([`tool_writes`]). A coding CLI's own state is its
/// dialect's to add (`worker-cli`'s `Dialect::state_rules`: [`claude_home_rules`] for Claude Code only). The project's
/// scope rules come after these, so inside the project only the step's scope is writable. A worker cannot write the
/// person's shell start-up files, launch agents, `~/.local/bin` or `~/.cargo/bin`, nor the primary checkout when it
/// runs in a copy-on-write clone ([`source_lines`]).
pub fn write_baseline(home: &str) -> Vec<String> {
    tool_writes(home)
}

/// Every write refused, then the temporary folders, devices and package caches (and Cargo's locks) allowed, `npx`'s
/// cache kept read-only: what a confined build or test needs outside its project. The acceptance sandbox
/// (`pipeline-coding`'s audit) uses it as is; a worker adds its CLI's state ([`write_baseline`]).
pub fn tool_writes(home: &str) -> Vec<String> {
    let mut roots: Vec<String> = ["/private/tmp", "/private/var/folders", "/dev"].iter().map(|r| (*r).to_owned()).collect();
    roots.extend(crate::chat::WRITABLE_HOME.iter().map(|relative| format!("{home}/{relative}")));
    let read_only = crate::chat::READ_ONLY_HOME.iter().map(|r| format!("(subpath {})", quote(&format!("{home}/{r}"))));
    vec![
        "(deny file-write*)".to_owned(),
        format!("(allow file-write* {} {})", roots.iter().map(|r| format!("(subpath {})", quote(r))).collect::<Vec<_>>().join(" "), crate::chat::cargo_locks(home)),
        format!("(deny file-write* {})", read_only.collect::<Vec<_>>().join(" ")),
    ]
}

/// What the Claude Code CLI writes for itself: its state folder (`~/.claude`: transcripts for `--resume`, todos, shell
/// snapshots), `~/.claude.json` and its siblings, the version locks under `~/.local/state/claude`, and the login
/// Keychain (an OAuth refresh). What a later, unsandboxed `claude` runs stays unwritable: settings (hooks, status
/// line), `CLAUDE.md`, commands, agents, skills, plugins, output styles, its own binaries, and scripts beside the
/// settings.
///
/// Only Claude Code's workers get these (`worker-cli`'s `ClaudeDialect::state_rules`), placed with the scope rules,
/// before the profile's denials, so the credential and `.git` denials still win inside `~/.claude`. Known gap: `~/.claude.json` can name MCP servers a later `claude` starts, and Claude rewrites that file on every run.
pub fn claude_home_rules(home: &str) -> Vec<String> {
    let claude = format!("{home}/.claude");
    let state = [claude.clone(), format!("{home}/.local/state/claude"), format!("{home}/Library/Keychains")];
    let mut allow: Vec<String> = state.iter().map(|p| format!("(subpath {})", quote(p))).collect();
    allow.push(format!("(regex #\"^{}[.]json([.][^/]*)?$\")", ere(&claude)));
    let shut = ["hooks", "commands", "agents", "skills", "plugins", "output-styles", "local", "bin", "downloads", "CLAUDE.md"];
    let mut deny: Vec<String> = shut.iter().map(|d| format!("(subpath {})", quote(&format!("{claude}/{d}")))).collect();
    deny.push(format!("(regex #\"^{}/settings[^/]*$\")", ere(&claude)));
    deny.push(format!("(regex #\"^{}/[^/]+[.](sh|bash|zsh|fish|py|js|mjs|cjs|ts|rb|pl)$\")", ere(&claude)));
    vec![format!("(allow file-write* {})", allow.join(" ")), format!("(deny file-write* {})", deny.join(" "))]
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

/// The folders Cordata makes in the shared temporary roots (`/private/tmp`, the orchestrator's `$TMPDIR`, a clone's
/// parent): other steps' copy-on-write clones (`cordata-sandbox-*`), other workers' and commands' private `TMPDIR`s,
/// shunt spools. A worker writes none of them except `own_tmp`, its own private `TMPDIR`; its own clone is opened by
/// its scope rules, which follow these lines. Other temporary files stay writable (for tools that ignore `TMPDIR`).
pub fn private_temp_lines(own_tmp: &str, shared_roots: &[String]) -> Vec<String> {
    let mut roots = vec!["/private/tmp".to_owned()];
    for root in shared_roots {
        let root = root.trim_end_matches('/');
        if !root.is_empty() && !roots.iter().any(|r| r == root) {
            roots.push(root.to_owned());
        }
    }
    let made = roots.iter().map(|r| format!("(regex #\"^{}/cordata-\")", ere(r))).collect::<Vec<_>>().join(" ");
    vec![format!("(deny file-write* {made})"), format!("(allow file-write* (subpath {}))", quote(own_tmp))]
}

/// An isolated step's worker runs in a clone of `source`: the project itself is read-only to it, by absolute path or
/// through a link the clone kept (audit R3). Appended last, so nothing earlier reopens it.
pub fn source_lines(source: &str) -> Vec<String> {
    let real = std::fs::canonicalize(source).map_or_else(|_| source.to_owned(), |p| p.to_string_lossy().into_owned());
    vec![format!("(deny file-write* (subpath {}))", quote(&real))]
}

/// Unix sockets lead to local daemons that act outside the sandbox (herdr, tmux and other multiplexers start
/// programs, Docker runs containers, ssh-agent signs, an IDE's IPC opens files). A worker reaches only sockets in its
/// project, plus mDNSResponder's for name resolution; the shared temporary folders (tmux's default server, IDE
/// sockets, launchd's per-login sockets) stay shut. A run that gives its worker a private `TMPDIR` reopens that one
/// folder with [`crate::chat::socket_dir_rule`].
pub fn socket_rules(root: &str) -> Vec<String> {
    let real = std::fs::canonicalize(root).map_or_else(|_| root.to_owned(), |p| p.to_string_lossy().into_owned());
    // One rule per place: Seatbelt does not OR several filters inside one `(remote unix-socket …)`; a combined rule
    // matched nothing, which shut DNS and left every confined worker unable to reach its provider.
    let mut rules = vec!["(deny network-outbound (remote unix-socket))".to_owned()];
    rules.extend([format!("(subpath {})", quote(&real)), format!("(path-literal {})", quote(crate::chat::MDNS_SOCKET))].iter().map(|f| format!("(allow network-outbound (remote unix-socket {f}))")));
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
/// proxy never sees. The project's own sockets and this run's bus stay reachable. ([`socket_rules`] now shuts the
/// temporary folders for every worker; these lines stay so an egress profile keeps its shape.)
pub fn egress_socket_lines(root: &str, bus_socket: Option<&str>) -> Vec<String> {
    let real = std::fs::canonicalize(root).map_or_else(|_| root.to_owned(), |p| p.to_string_lossy().into_owned());
    let mut lines: Vec<String> = ["/private/tmp", "/private/var/folders"].iter().map(|d| format!("(deny network-outbound (remote unix-socket (subpath {})))", quote(d))).collect();
    lines.push(format!("(allow network-outbound (remote unix-socket (subpath {})))", quote(&real)));
    if let Some(socket) = bus_socket {
        lines.push(format!("(allow network-outbound (remote unix-socket (path-literal {})))", quote(socket)));
    }
    lines
}

/// A worker's whole profile: the base, with the [`write_baseline`] and then `scope_rules` (what the worker may write in
/// `root`) right after `(allow default)`, then the socket rules and a connect allowance for this run's bus socket. The
/// bus socket lives under `~/.cordata`, which stays unreadable and unwritable: the worker can talk to its own bus but
/// not replace it.
pub fn profile(home: &str, root: &str, scope_rules: &[String], bus_socket: Option<&str>) -> String {
    let base = base_profile(home);
    let (head, tail) = base.split_at(2);
    let baseline = write_baseline(home);
    let mut sockets = socket_rules(root);
    if let Some(socket) = bus_socket {
        sockets.push(format!("(allow network-outbound (remote unix-socket (path-literal {})))", quote(socket)));
    }
    // A relocated Cordata home (`CORDATA_HOME`) is denied like `~/.cordata`: empty for the default home.
    let relocated = crate::chat::relocated_home_rules();
    // The caches' own `.git` markers, after the base's `.git` denial so they win (see `chat::git_dir_cache_allow`).
    let caches = [crate::chat::git_dir_cache_allow(home)];
    head.iter().chain(baseline.iter()).chain(scope_rules.iter()).chain(tail.iter()).chain(caches.iter()).chain(relocated.iter()).chain(sockets.iter()).cloned().collect::<Vec<_>>().join("\n") + "\n"
}
