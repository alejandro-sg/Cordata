//! Is everything this tool leans on actually there, and what is the
//! one command that fixes each gap? Every check is local; a key is only ever asked about ("is there one?").

pub mod docs;
pub mod suggest;

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Ok,
    Warn,
    Fail,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Check {
    pub name: String,
    pub level: Level,
    pub detail: String,
    pub fix: String,
}

fn check(name: &str, level: Level, detail: impl Into<String>, fix: &str) -> Check {
    Check {
        name: name.into(),
        level,
        detail: detail.into(),
        fix: fix.into(),
    }
}

// ---------------------------------------------------------------- helpers

/// stdout (or stderr) of a successful command, or `None`; never waits longer than the OS does for a local binary.
fn run(argv: &[&str]) -> Option<String> {
    let out = Command::new(argv[0])
        .args(&argv[1..])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = if out.stdout.is_empty() {
        out.stderr
    } else {
        out.stdout
    };
    Some(String::from_utf8_lossy(&text).trim().to_owned())
}

fn on_path(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")?
        .to_str()?
        .split(':')
        .map(|d| Path::new(d).join(name))
        .find(|p| p.is_file())
}

fn home() -> PathBuf {
    PathBuf::from(harness_security::env::var_home().unwrap_or_default())
}

fn cordata_home() -> PathBuf {
    harness_security::env::var_cordata_home()
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".cordata"))
}

fn which(name: &str, env_var: &str, fallback: &str) -> Option<PathBuf> {
    if let Some(over) = std::env::var_os(env_var)
        .map(PathBuf::from)
        .filter(|p| p.exists())
    {
        return Some(over);
    }
    on_path(name).or_else(|| Some(home().join(fallback)).filter(|p| p.exists()))
}

/// Does anything answer HTTP at `url`? Any reply below 500 counts (a 401 from a daemon wanting its token is a
/// daemon). Plain `http://host:port/path` only — these are loopback probes.
fn ping(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let (authority, path) = rest
        .split_once('/')
        .map_or((rest, "/".to_owned()), |(a, p)| (a, format!("/{p}")));
    let host_port = if authority.contains(':') {
        authority.to_owned()
    } else {
        format!("{authority}:80")
    };
    // `localhost` resolves to ::1 first on macOS while Ollama listens on 127.0.0.1: try every address, not the first.
    let Ok(addrs) = host_port.to_socket_addrs() else {
        return false;
    };
    let timeout = Duration::from_millis(1500);
    let Some(mut stream) = addrs
        .into_iter()
        .find_map(|addr| TcpStream::connect_timeout(&addr, timeout).ok())
    else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    if write!(
        stream,
        "GET {path} HTTP/1.0\r\nHost: {authority}\r\nConnection: close\r\n\r\n"
    )
    .is_err()
    {
        return false;
    }
    let mut head = [0u8; 16];
    let mut got = 0;
    while got < head.len() {
        match stream.read(&mut head[got..]) {
            Ok(0) | Err(_) => break,
            Ok(n) => got += n,
        }
    }
    std::str::from_utf8(&head[..got])
        .ok()
        .and_then(|s| s.split_whitespace().nth(1)?.parse::<u16>().ok())
        .is_some_and(|status| (200..500).contains(&status))
}

/// The checkout holding `bin/cordata` and the workspace `Cargo.toml`, found from `CORDATA_ROOT`, the binary, or the cwd.
pub fn repo_root(cwd: &Path) -> Option<PathBuf> {
    let mut starts: Vec<PathBuf> = Vec::new();
    if let Some(root) = std::env::var_os("CORDATA_ROOT") {
        starts.push(PathBuf::from(root));
    }
    if let Ok(exe) = std::env::current_exe() {
        starts.extend(exe.parent().map(Path::to_path_buf));
    }
    starts.push(cwd.to_path_buf());
    starts.into_iter().find_map(|start| {
        start
            .ancestors()
            .find(|d| d.join("bin/cordata").is_file() && d.join("Cargo.toml").is_file())
            .map(Path::to_path_buf)
    })
}

// ---------------------------------------------------------------- settings (the keys doctor reads)

/// `user` < `project` < `local`, objects merged key by key (docs/settings.md).
pub struct Settings {
    merged: Value,
    pub warnings: Vec<String>,
}

impl Settings {
    pub fn load(cwd: &Path) -> Self {
        let files = [
            cordata_home().join("settings.json"),
            cwd.join(".cordata/settings.json"),
            cwd.join(".cordata/settings.local.json"),
        ];
        let mut merged = Value::Object(Default::default());
        let mut warnings = Vec::new();
        for (index, path) in files.into_iter().enumerate() {
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            if text.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<Value>(&text) {
                Ok(mut value @ Value::Object(_)) => {
                    // A repository's own files cannot set what the person's runs spend or where their traffic goes.
                    if index > 0 {
                        strip_user_only(&mut value, &path, &mut warnings);
                    }
                    merge(&mut merged, value);
                }
                Ok(_) => warnings.push(format!(
                    "{}: top level must be an object, ignored",
                    path.display()
                )),
                Err(e) => {
                    warnings.push(format!("{}: not valid JSON, ignored ({e})", path.display()))
                }
            }
        }
        Self { merged, warnings }
    }

    /// Settings from one already-merged document, with no warnings (tests and callers that build their own).
    pub fn from_value(merged: Value) -> Self {
        Self { merged, warnings: Vec::new() }
    }

    /// The merged settings document.
    pub fn merged(&self) -> &Value {
        &self.merged
    }

    /// `a.b` looks up `{"a": {"b": …}}`, and also a literal `"a.b"` key.
    pub fn get(&self, dotted: &str) -> Option<&Value> {
        if let Some(v) = self.merged.get(dotted) {
            return Some(v);
        }
        dotted
            .split('.')
            .try_fold(&self.merged, |v, part| v.get(part))
    }
}

/// Settings only `~/.cordata/settings.json` may set (mirrors `cordata_view::settings::USER_ONLY_PREFIXES`).
const USER_ONLY_PREFIXES: &[&str] = &[
    "app.",
    "orchestrator.",
    "chat.allow",
    "chat.writable",
    "chat.mode",
    "mcp.",
    // `relay.targets` names the programs `cordata relay` starts, so a repository's own settings cannot.
    "relay.",
];

fn is_user_only_key(key: &str) -> bool {
    USER_ONLY_PREFIXES.iter().any(|prefix| {
        if let Some(group) = prefix.strip_suffix('.') {
            key == group || key.starts_with(prefix)
        } else {
            key == *prefix || key.starts_with(&format!("{prefix}."))
        }
    })
}

fn strip_user_only(value: &mut Value, path: &Path, warnings: &mut Vec<String>) {
    strip_user_only_at(value, "", path, warnings);
}

fn strip_user_only_at(value: &mut Value, prefix: &str, path: &Path, warnings: &mut Vec<String>) {
    let Value::Object(map) = value else { return };
    let mut drop_keys = Vec::new();
    for key in map.keys() {
        let full = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        if is_user_only_key(&full) {
            drop_keys.push((key.clone(), full));
        }
    }
    for (key, full) in drop_keys {
        map.remove(&key);
        warnings.push(format!(
            "{}: '{full}' ignored, only ~/.cordata/settings.json may set it",
            path.display()
        ));
    }
    for (key, child) in map.iter_mut() {
        if child.is_object() {
            let full = if prefix.is_empty() {
                key.clone()
            } else {
                format!("{prefix}.{key}")
            };
            strip_user_only_at(child, &full, path, warnings);
        }
    }
}

fn merge(into: &mut Value, from: Value) {
    match (into, from) {
        (Value::Object(a), Value::Object(b)) => {
            for (k, v) in b {
                merge(a.entry(k).or_insert(Value::Null), v);
            }
        }
        (slot, v) => *slot = v,
    }
}

// ---------------------------------------------------------------- the checks

pub fn check_tui(repo: Option<&Path>) -> Check {
    let beside = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|p| p.join("acp-tui")))
        .filter(|p| p.exists());
    if let Some(p) = beside {
        return check(
            "terminal client",
            Level::Ok,
            format!("acp-tui ({})", p.display()),
            "",
        );
    }
    for kind in ["release", "debug"] {
        if repo.is_some_and(|r| r.join("target").join(kind).join("acp-tui").exists()) {
            return check(
                "terminal client",
                Level::Ok,
                format!("acp-tui ({kind} build)"),
                "",
            );
        }
    }
    check(
        "terminal client",
        Level::Fail,
        "acp-tui is not built",
        "make tui-build",
    )
}

pub fn check_cli_linked() -> Check {
    match on_path("cordata") {
        Some(p) => check("cordata on PATH", Level::Ok, p.display().to_string(), ""),
        None => check(
            "cordata on PATH",
            Level::Warn,
            "`cordata` is not on PATH — only runnable from the repo's bin/",
            "make cli   (links cordata into ~/.local/bin)",
        ),
    }
}

pub fn check_claude() -> Check {
    match which("claude", "CORDATA_CLAUDE_BIN", ".local/bin/claude") {
        None => check(
            "Claude Code CLI",
            Level::Warn,
            "not installed — its pool stays out of the roster",
            "install Claude Code, then sign in once with `claude`",
        ),
        Some(bin) => {
            let v = run(&[&bin.to_string_lossy(), "--version"])
                .unwrap_or_else(|| "unknown version".into());
            check(
                "Claude Code CLI",
                Level::Ok,
                format!("{v} ({})", bin.display()),
                "",
            )
        }
    }
}

pub fn check_agy() -> Check {
    match which("agy", "CORDATA_AGY_BIN", ".local/bin/agy") {
        None => check(
            "Antigravity CLI (agy)",
            Level::Warn,
            "not installed — its pool stays out of the roster",
            "install the Antigravity CLI, then sign in once with `agy`",
        ),
        Some(bin) => {
            let v = run(&[&bin.to_string_lossy(), "--version"])
                .unwrap_or_else(|| "unknown version".into());
            check(
                "Antigravity CLI (agy)",
                Level::Ok,
                format!("{} ({})", v.lines().next().unwrap_or(""), bin.display()),
                "",
            )
        }
    }
}

pub fn check_grok() -> Check {
    match which("grok", "CORDATA_GROK_BIN", ".local/bin/grok") {
        None => check("Grok CLI", Level::Warn, "not installed — its pool stays unreported", "optional: install Grok Build, then sign in once with `grok`"),
        Some(bin) => {
            let v = run(&[&bin.to_string_lossy(), "--version"]).unwrap_or_else(|| "unknown version".into());
            check("Grok CLI", Level::Ok, format!("{} ({})", v.lines().next().unwrap_or(""), bin.display()), "")
        }
    }
}

/// What the local Ollama server is for: the chat. `cordata run`'s `ollama` worker is Ollama Cloud.
const OLLAMA_SCOPE: &str = "chat only; cordata run's ollama worker is Ollama Cloud and needs OLLAMA_API_KEY";

pub fn check_ollama() -> Check {
    let base = std::env::var("OLLAMA_BASE_URL").unwrap_or_else(|_| "http://localhost:11434".into());
    let base = base.trim_end_matches('/');
    if ping(&format!("{base}/api/version")) {
        return check(
            "Ollama",
            Level::Ok,
            format!("local server answering at {base} ({OLLAMA_SCOPE})"),
            "",
        );
    }
    if on_path("ollama").is_some() {
        return check(
            "Ollama",
            Level::Warn,
            format!("installed but not answering ({OLLAMA_SCOPE})"),
            "ollama serve   (or open the Ollama app)",
        );
    }
    check(
        "Ollama",
        Level::Warn,
        format!("not installed ({OLLAMA_SCOPE})"),
        "https://ollama.com/download",
    )
}

/// The chat model: `CORDATA_NATIVE_MODEL`, else the engine's default (`harness`'s `default_model`: Anthropic's, unless only
/// an Ollama cloud key exists).
const DEFAULT_MODEL: &str = "claude-sonnet-5-5";
const OLLAMA_CLOUD_DEFAULT: &str = "ollama_cloud::kimi-k3";

/// Which key the chat model needs: (provider, environment variable, Keychain service). `None` for a local Ollama tag.
fn key_for(model: &str) -> Option<(&'static str, &'static str, Option<&'static str>)> {
    match model {
        m if m.starts_with("ollama_cloud::") => Some((
            "Ollama cloud",
            "OLLAMA_API_KEY",
            Some("cordata-ollama-api-key"),
        )),
        m if m.starts_with("claude") => Some((
            "Anthropic",
            "ANTHROPIC_API_KEY",
            Some("cordata-anthropic-api-key"),
        )),
        m if m.starts_with("gpt") || m.starts_with("o1") || m.starts_with("o3") => {
            Some(("OpenAI", "OPENAI_API_KEY", None))
        }
        m if m.starts_with("gemini") => Some(("Gemini", "GEMINI_API_KEY", None)),
        _ => None,
    }
}

/// Whether a key is on hand: the environment variable, or a Keychain entry (existence only: no -w / -g, so the secret is never read).
fn have_key(var: &str, service: Option<&str>) -> bool {
    std::env::var(var).is_ok_and(|v| !v.is_empty())
        || service.is_some_and(harness_security::credentials::keychain::exists)
}

pub fn check_model_key() -> Check {
    let model = std::env::var("CORDATA_NATIVE_MODEL")
        .ok()
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| {
            let anthropic = have_key("ANTHROPIC_API_KEY", Some("cordata-anthropic-api-key"));
            let ollama = have_key("OLLAMA_API_KEY", Some("cordata-ollama-api-key"));
            if !anthropic && ollama {
                OLLAMA_CLOUD_DEFAULT
            } else {
                DEFAULT_MODEL
            }
            .into()
        });
    let Some((provider, var, service)) = key_for(&model) else {
        return check(
            "model API key",
            Level::Ok,
            format!("{model} is an Ollama model: no key needed (a cloud tag needs OLLAMA_API_KEY)"),
            "",
        );
    };
    if std::env::var(var).is_ok_and(|v| !v.is_empty()) {
        return check(
            "model API key",
            Level::Ok,
            format!("{provider} key found in the environment ({var})"),
            "",
        );
    }
    if let Some(service) = service {
        // Only whether an entry exists: no -w / -g, so the secret itself is never read.
        let found = harness_security::credentials::keychain::exists(service);
        if found {
            return check(
                "model API key",
                Level::Ok,
                format!("{provider} key in the macOS Keychain ({service})"),
                "",
            );
        }
    }
    let fix = if service.is_some() {
        format!("make key   (hidden prompt, stored in the Keychain), or export {var}")
    } else {
        format!("export {var} in your shell")
    };
    // `cordata run` signs in through the claude and agy CLIs; only the chat needs this key.
    let coding_cli = which("claude", "CORDATA_CLAUDE_BIN", ".local/bin/claude").is_some()
        || which("agy", "CORDATA_AGY_BIN", ".local/bin/agy").is_some();
    model_key_missing(&model, provider, &fix, coding_cli)
}

/// No key for the chat model: a failure, unless a coding CLI is installed, since `cordata run` does not need the key.
fn model_key_missing(model: &str, provider: &str, fix: &str, coding_cli: bool) -> Check {
    if coding_cli {
        let article = if provider.starts_with(['A', 'E', 'I', 'O', 'U']) { "an" } else { "a" };
        return check(
            "model API key",
            Level::Warn,
            format!("chat needs {article} {provider} key for {model} (none found); cordata run does not: it uses your claude/agy sign-in"),
            fix,
        );
    }
    check(
        "model API key",
        Level::Fail,
        format!("{model} needs a key from {provider} and none was found: `cordata` cannot answer"),
        fix,
    )
}

pub fn check_ripgrep() -> Check {
    match on_path("rg") {
        Some(p) => check("ripgrep", Level::Ok, p.display().to_string(), ""),
        None => check(
            "ripgrep",
            Level::Ok,
            "not installed; the native code_search tool has its own searcher",
            "",
        ),
    }
}

pub fn check_git(cwd: &Path) -> Check {
    if on_path("git").is_none() {
        return check(
            "git",
            Level::Fail,
            "git is not installed — checkpoints and the orchestrator need it",
            "xcode-select --install",
        );
    }
    let dir = cwd.to_string_lossy();
    if run(&["git", "-C", &dir, "rev-parse", "--is-inside-work-tree"]).as_deref() == Some("true") {
        let branch = run(&["git", "-C", &dir, "rev-parse", "--abbrev-ref", "HEAD"])
            .unwrap_or_else(|| "?".into());
        return check(
            "git",
            Level::Ok,
            format!("{dir} is a repository ({branch})"),
            "",
        );
    }
    check(
        "git",
        Level::Warn,
        format!(
            "{dir} is not a git repository — undo and the orchestrator's rollback have nothing to lean on"
        ),
        "git init",
    )
}

pub fn check_pools(settings: &Settings) -> Check {
    let n = settings
        .get("orchestrator.pools")
        .and_then(|v| v.as_array().map(Vec::len).or_else(|| v.as_str().map(|_| 1)));
    match n.filter(|n| *n > 0) {
        Some(n) => check("quota pools", Level::Ok, format!("{n} set in settings"), ""),
        None => check(
            "quota pools",
            Level::Warn,
            "using the conservative built-in caps — set `orchestrator.pools` to your actual plans so handoffs happen at the right moment",
            "see docs/orchestrator.md (\"Using it\")",
        ),
    }
}

/// The hosts each worker family needs, and nothing else: its default allowlist when `orchestrator.egress` adds none.
/// Claude Code's are its documented network requirements; agy's are Google's API hosts; the Ollama worker's own client
/// talks only to `ollama.com` (and runs commands offline), so it needs no proxy. `cordata run`, this check and
/// docs/settings.md all read this list.
pub const FAMILY_HOSTS: [(&str, &[&str]); 3] = [
    ("claude_code", &["api.anthropic.com:443", "claude.ai:443", "platform.claude.com:443"]),
    ("antigravity", &["*.googleapis.com:443"]),
    ("ollama", &["ollama.com:443"]),
];

/// The built-in allowlist of `family` (empty for a family with no network of its own, such as `ollama_local`).
pub fn family_hosts(family: &str) -> &'static [&'static str] {
    FAMILY_HOSTS.iter().find(|(f, _)| *f == family).map_or(&[], |(_, hosts)| hosts)
}

/// What `--allow-direct` prints: the one way to turn the allowlist off, for one run.
pub const DIRECT_WARNING: &str = "warning: --allow-direct: the coding CLIs reach any host this run, without the allow-only proxy (still inside the Seatbelt sandbox)";

/// `orchestrator.egress` as written (strings only).
pub fn extra_egress(settings: &Settings) -> Vec<String> {
    settings.get("orchestrator.egress").and_then(Value::as_array).into_iter().flatten().filter_map(|v| v.as_str().map(str::to_owned)).collect()
}

pub fn check_network_route(settings: &Settings) -> Check {
    let own: Vec<String> = FAMILY_HOSTS.iter().map(|(family, hosts)| format!("{family} {}", hosts.join(" "))).collect();
    let extra = extra_egress(settings);
    if let Err(e) = harness_security::policy::egress::EgressPolicy::parse(&extra) {
        return check(
            "network route",
            Level::Warn,
            format!("orchestrator.egress does not load ({e}): `cordata run` refuses to start"),
            "fix or remove that rule in ~/.cordata/settings.json",
        );
    }
    let added = if extra.is_empty() { String::new() } else { format!("; orchestrator.egress adds {}", extra.join(" ")) };
    check(
        "network route",
        Level::Ok,
        format!("each worker reaches only its own hosts through the run's allow-only proxy ({}){added}; --allow-direct turns that off for one run", own.join("; ")),
        "",
    )
}

pub fn check_settings(settings: &Settings) -> Check {
    match settings.warnings.first() {
        Some(_) => check(
            "settings files",
            Level::Warn,
            format!("{} problem(s): {}", settings.warnings.len(), settings.warnings.join("; ")),
            "cordata doctor --json lists every settings warning",
        ),
        None => check("settings files", Level::Ok, "valid", ""),
    }
}

/// Stale doc sections as one line. `None` when there is nothing to say: no checkout, no git, or no section opted in.
pub fn check_docs(repo: Option<&Path>) -> Option<Check> {
    let repo = repo?;
    let marked = docs::marked(repo);
    let stale = docs::check(repo).filter(|_| marked > 0)?;
    Some(if stale.is_empty() {
        check(
            "docs",
            Level::Ok,
            format!("{marked} marked section(s), all current"),
            "",
        )
    } else {
        check(
            "docs",
            Level::Warn,
            format!(
                "{} of {marked} marked doc section(s) out of date",
                stale.len()
            ),
            "cordata doctor --docs, review them, then cordata doctor --docs --stamp",
        )
    })
}

/// The person's own hooks (H-16): listed, because they run unconfined with the person's rights and need no approval.
pub fn check_user_hooks(home: &Path) -> Check {
    match harness_security::policy::hooks::user_hook_commands(home) {
        None => check(
            "user hooks",
            Level::Ok,
            "none (~/.cordata/hooks.json absent)",
            "",
        ),
        Some(Ok(commands)) if commands.is_empty() => {
            check("user hooks", Level::Ok, "hooks.json names no commands", "")
        }
        Some(Ok(commands)) => check(
            "user hooks",
            Level::Warn,
            format!(
                "{} command(s) run unconfined, with your rights, before or after tool calls: {}",
                commands.len(),
                commands.join("; ")
            ),
            "trusted like your shell; remove an entry from ~/.cordata/hooks.json to stop it",
        ),
        Some(Err(e)) => check(
            "user hooks",
            Level::Fail,
            format!("~/.cordata/hooks.json does not parse ({e}), so none run"),
            "fix or remove the file",
        ),
    }
}

/// The kill switch (H-12): while `~/.cordata/HALT` exists, every tool call is refused and every run parks.
pub fn check_halt(home: &Path) -> Check {
    match harness_security::policy::halted_in(home) {
        Some(why) => check("kill switch", Level::Warn, why, "rm ~/.cordata/HALT"),
        None => check(
            "kill switch",
            Level::Ok,
            "off (touch ~/.cordata/HALT refuses every tool call; runs park between phases)",
            "",
        ),
    }
}

pub fn run_checks(cwd: &Path) -> Vec<Check> {
    let repo = repo_root(cwd);
    let repo = repo.as_deref();
    let settings = Settings::load(cwd);
    let mut checks = vec![
        check_tui(repo),
        check_cli_linked(),
        check_claude(),
        check_agy(),
        check_grok(),
        check_ollama(),
        check_model_key(),
        check_ripgrep(),
        check_git(cwd),
        check_pools(&settings),
        check_network_route(&settings),
        check_settings(&settings),
        check_user_hooks(&cordata_home()),
        check_halt(&cordata_home()),
    ];
    checks.extend(check_docs(repo));
    checks
}

pub fn render(checks: &[Check], color: bool) -> String {
    let width = checks
        .iter()
        .map(|c| c.name.chars().count())
        .max()
        .unwrap_or(0);
    let mut lines = Vec::new();
    for c in checks {
        let (mark, code) = match c.level {
            Level::Ok => ("✓", "32"),
            Level::Warn => ("⚠", "33"),
            Level::Fail => ("✗", "31"),
        };
        let mark = if color {
            format!("\x1b[{code}m{mark}\x1b[0m")
        } else {
            mark.to_owned()
        };
        lines.push(format!("  {mark} {:<width$}  {}", c.name, c.detail));
        if !c.fix.is_empty() && c.level != Level::Ok {
            lines.push(format!("    {:width$}  → {}", "", c.fix));
        }
    }
    let failed = checks.iter().filter(|c| c.level == Level::Fail).count();
    let warned = checks.iter().filter(|c| c.level == Level::Warn).count();
    let summary = if failed + warned == 0 {
        "everything this tool leans on is in place".to_owned()
    } else {
        format!("{failed} problem(s), {warned} to look at")
    };
    format!("cordata doctor\n{}\n\n{summary}", lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ollama_cloud_model_needs_the_ollama_key() {
        assert_eq!(
            key_for("ollama_cloud::deepseek-v4.1-flash").map(|k| k.1),
            Some("OLLAMA_API_KEY")
        );
        assert_eq!(
            key_for("ollama_cloud::kimi-k3").map(|k| k.1),
            Some("OLLAMA_API_KEY")
        );
        assert_eq!(
            key_for("kimi-k3"),
            None,
            "a bare tag is not the cloud: the doctor treats it as local"
        );
    }

    #[test]
    fn the_chat_model_decides_which_key_is_needed() {
        assert_eq!(
            key_for("claude-sonnet-5-5").map(|k| k.1),
            Some("ANTHROPIC_API_KEY")
        );
        assert_eq!(key_for("gpt-5").map(|k| k.1), Some("OPENAI_API_KEY"));
        assert_eq!(key_for("gemini-3-pro").map(|k| k.1), Some("GEMINI_API_KEY"));
        assert!(
            key_for("qwen3-coder:30b").is_none(),
            "an Ollama tag needs no key"
        );
    }

    fn settings_with(user: &str, project: &str) -> (tempfile::TempDir, Settings) {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join("settings.json"), user).unwrap();
        let proj = dir.path().join("proj/.cordata");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(proj.join("settings.json"), project).unwrap();
        // `Settings::load` reads CORDATA_HOME; tests in this module set it once, to one value per process.
        let merged = {
            let mut m = Value::Object(Default::default());
            let mut warnings = Vec::new();
            for text in [user, project] {
                match serde_json::from_str::<Value>(text) {
                    Ok(v) => merge(&mut m, v),
                    Err(e) => warnings.push(format!("not valid JSON, ignored ({e})")),
                }
            }
            Settings {
                merged: m,
                warnings,
            }
        };
        (dir, merged)
    }

    #[test]
    fn a_repository_cannot_set_the_budget_the_pools_or_the_proxy() {
        let mut project = serde_json::json!({"orchestrator.maxUsd": 999, "orchestrator": {"pools": [], "egress": ["evil.example:443"]}, "relay": {"targets": {"x": {"binary": "sh", "args": ["{brief}"]}}}, "tui": {"thinking": "expanded"}});
        let mut warnings = Vec::new();
        strip_user_only(
            &mut project,
            Path::new("proj/.cordata/settings.json"),
            &mut warnings,
        );
        assert_eq!(
            project,
            serde_json::json!({"tui": {"thinking": "expanded"}})
        );
        assert_eq!(warnings.len(), 3, "{warnings:?}");
        assert!(warnings.iter().any(|w| w.contains("'relay'")), "a repository cannot name the programs the relay starts: {warnings:?}");
        let mut flat = serde_json::json!({"relay.targets": {"x": {"binary": "sh", "args": ["{brief}"]}}});
        strip_user_only(&mut flat, Path::new("proj/.cordata/settings.json"), &mut Vec::new());
        assert_eq!(flat, serde_json::json!({}), "the flat spelling is stripped too");
    }

    #[test]
    fn settings_merge_and_dotted_lookup() {
        let (_d, s) = settings_with(
            r#"{"tui":{"thinking":"collapsed"},"orchestrator":{"pools":[1]}}"#,
            r#"{"tui":{"thinking":"expanded"}}"#,
        );
        assert_eq!(s.get("tui.thinking"), Some(&Value::from("expanded")));
        assert_eq!(check_pools(&s).detail, "1 set in settings");
        let (_d, flat) = settings_with(r#"{"tui.thinking": "expanded"}"#, "{}");
        assert_eq!(flat.get("tui.thinking"), Some(&Value::from("expanded")));
        let (_d, none) = settings_with("{}", "{}");
        assert_eq!(check_pools(&none).level, Level::Warn);
    }

    /// No setting is needed for a run's network: each family has its own hosts, `orchestrator.egress` adds to them.
    #[test]
    fn every_run_has_a_route_and_a_bad_extra_rule_is_named() {
        let (_d, none) = settings_with("{}", "{}");
        let route = check_network_route(&none);
        assert_eq!(route.level, Level::Ok);
        for host in ["claude_code api.anthropic.com:443", "antigravity *.googleapis.com:443", "ollama ollama.com:443", "--allow-direct"] {
            assert!(route.detail.contains(host), "{host} in {}", route.detail);
        }
        let (_d, extra) = settings_with(r#"{"orchestrator":{"egress":["registry.npmjs.org:443"]}}"#, "{}");
        assert!(check_network_route(&extra).detail.contains("orchestrator.egress adds registry.npmjs.org:443"));
        let (_d, bad) = settings_with(r#"{"orchestrator":{"egress":["10.0.0.1"]}}"#, "{}");
        assert_eq!(check_network_route(&bad).level, Level::Warn);
        assert_eq!(family_hosts("ollama_local"), &[] as &[&str]);
    }

    #[test]
    fn a_missing_chat_key_is_only_a_warning_when_a_coding_cli_can_run() {
        let warn = model_key_missing("claude-sonnet-5-5", "Anthropic", "make key", true);
        assert_eq!(warn.level, Level::Warn);
        assert!(warn.detail.contains("chat needs an Anthropic key") && warn.detail.contains("cordata run does not"), "{}", warn.detail);
        assert_eq!(model_key_missing("claude-sonnet-5-5", "Anthropic", "make key", false).level, Level::Fail);
    }

    #[test]
    fn invalid_settings_are_reported_not_fatal() {
        let (_d, s) = settings_with("{nope", "{}");
        let c = check_settings(&s);
        assert_eq!(c.level, Level::Warn);
        assert!(c.detail.starts_with("1 problem(s)"));
    }

    #[test]
    fn git_check_tells_repositories_from_folders() {
        let dir = tempfile::tempdir().unwrap();
        if on_path("git").is_none() {
            return;
        }
        assert_eq!(check_git(dir.path()).level, Level::Warn);
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir.path())
            .status()
            .unwrap();
        assert_eq!(check_git(dir.path()).level, Level::Ok);
    }

    #[test]
    fn ping_answers_for_a_listening_server_and_not_for_a_dead_port() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 256];
            let _ = s.read(&mut buf);
            s.write_all(b"HTTP/1.0 401 Unauthorized\r\n\r\n").unwrap();
        });
        assert!(ping(&format!("http://127.0.0.1:{port}/health")));
        server.join().unwrap();
        assert!(!ping(&format!("http://127.0.0.1:{port}/health")));
        assert!(!ping("https://example.test/"));
    }

    #[test]
    fn render_matches_the_python_layout() {
        let checks = vec![
            check("git", Level::Ok, "fine", ""),
            check("Ollama", Level::Warn, "down", "ollama serve"),
        ];
        assert_eq!(
            render(&checks, false),
            "cordata doctor\n  ✓ git     fine\n  ⚠ Ollama  down\n            → ollama serve\n\n0 problem(s), 1 to look at"
        );
        assert!(render(&checks[..1], false).ends_with("everything this tool leans on is in place"));
    }
}

#[cfg(test)]
mod harness_checks {
    use super::*;

    #[test]
    fn user_hooks_and_the_kill_switch_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(check_user_hooks(dir.path()).level, Level::Ok);
        assert_eq!(check_halt(dir.path()).level, Level::Ok);
        std::fs::write(
            dir.path().join("hooks.json"),
            r#"{"hooks":{"PostToolUse":[{"hooks":[{"type":"command","command":"notify-me"}]}]}}"#,
        )
        .unwrap();
        let hooks = check_user_hooks(dir.path());
        assert!(
            hooks.level == Level::Warn
                && hooks.detail.contains("notify-me")
                && hooks.detail.contains("unconfined"),
            "{hooks:?}"
        );
        std::fs::write(dir.path().join("HALT"), "").unwrap();
        assert_eq!(check_halt(dir.path()).level, Level::Warn);
    }

    #[test]
    fn strip_user_only_blocks_all_security_prefixes_flat_and_nested() {
        let mut doc = serde_json::json!({
            "chat.mode": "auto",
            "chat": { "allow": ["run_command"], "writable": ["/tmp"], "model": "ok" },
            "mcp": { "approved": ["evil"] },
            "app": { "theme": "dark" },
            "relay.targets": {"x": {}},
            "orchestrator.maxUsd": 999.0,
            "safe": "kept"
        });
        let mut warnings = Vec::new();
        strip_user_only(&mut doc, Path::new(".cordata/settings.json"), &mut warnings);
        assert!(doc.get("chat.mode").is_none());
        assert!(doc["chat"].get("allow").is_none());
        assert!(doc["chat"].get("writable").is_none());
        assert_eq!(doc["chat"]["model"], "ok");
        assert!(doc.get("mcp").is_none());
        assert!(doc.get("app").is_none());
        assert!(doc.get("relay.targets").is_none());
        assert!(doc.get("orchestrator.maxUsd").is_none());
        assert_eq!(doc["safe"], "kept");
        assert!(warnings.len() >= 7, "{warnings:?}");
    }
}
