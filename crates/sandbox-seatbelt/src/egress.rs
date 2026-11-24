//! H-09 on macOS (harness RFC M9c): the R0b egress rule grammar compiled into Seatbelt network rules.
//!
//! Seatbelt cannot match a hostname: a `(remote ip …)` host must be `*` or `localhost` (sandbox-exec refuses anything
//! else at load). So the hostname rules cannot be Seatbelt rules themselves. They compile to the one route that keeps
//! them true: the offline profile (no outbound network, DNS shut) with its open loopback taken away, plus one route to
//! the egress proxy, which applies the rules per connection with the same matcher. With a TCP proxy the only loopback
//! port left is the proxy's; with a Unix proxy no loopback port is left. Unix sockets under the writable roots stay
//! reachable, as offline. The rules are written into the profile as comments, so the profile says what it allows.
//!
//! Loading is where ties are rejected: [`EgressRules::load`] parses with
//! [`harness_security::policy::egress::EgressPolicy`], the grammar the box proxy (`harness-egress`) loads on Linux,
//! so a rule set that ties fails on both platforms before anything runs. An empty rule set allows nothing and adds no
//! route.

use std::path::{Path, PathBuf};

use harness_security::policy::egress::{EgressPolicy, EgressRuleError};

use crate::chat::{Confinement, MDNS_SOCKET, profile, quote};

/// The offline profile's loopback allow, which an egress profile replaces.
const LOOPBACK_ALLOW: &str = r#"(allow network-outbound (remote ip "localhost:*"))"#;

/// Where the egress proxy listens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProxyEndpoint {
    /// `localhost:port` (CONNECT for `claude` and `agy`).
    Tcp(u16),
    /// A Unix socket (plain HTTP for native workers, the credential swap path).
    Unix(PathBuf),
}

/// Why a rule set or proxy endpoint does not compile. Nothing is granted when it does not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EgressCompileError {
    Rule(EgressRuleError),
    Proxy(String),
}

impl std::fmt::Display for EgressCompileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rule(e) => write!(f, "{e}"),
            Self::Proxy(e) => write!(f, "egress proxy endpoint: {e}"),
        }
    }
}

impl std::error::Error for EgressCompileError {}

/// A loaded rule set and the proxy that enforces it.
#[derive(Debug, Clone)]
pub struct EgressRules {
    rules: Vec<String>,
    proxy: ProxyEndpoint,
}

impl EgressRules {
    /// Parse every rule or none (a bad rule or a tie is the error) and check the endpoint. A port is not 0. A socket
    /// path is absolute and printable, its folder exists and is resolved (Seatbelt matches resolved paths), and it is
    /// none of the sockets every profile shuts (DNS, Docker, launchd's per-login sockets): the route comes last and
    /// would win over their denial.
    pub fn load<S: AsRef<str>>(rules: &[S], proxy: ProxyEndpoint) -> Result<Self, EgressCompileError> {
        EgressPolicy::parse(rules).map_err(EgressCompileError::Rule)?;
        let proxy = match proxy {
            ProxyEndpoint::Tcp(0) => return Err(EgressCompileError::Proxy("port 0".into())),
            ProxyEndpoint::Tcp(port) => ProxyEndpoint::Tcp(port),
            ProxyEndpoint::Unix(path) => ProxyEndpoint::Unix(socket_path(&path)?),
        };
        Ok(Self { rules: rules.iter().map(|r| r.as_ref().trim().to_ascii_lowercase()).collect(), proxy })
    }

    /// The resolved endpoint the route names.
    pub fn proxy(&self) -> &ProxyEndpoint {
        &self.proxy
    }

    /// The lines appended after the profile, last so they win.
    pub fn lines(&self) -> Vec<String> {
        let mut lines = vec![format!("; egress (H-09): {} allow rule(s), decided by the proxy", self.rules.len())];
        lines.extend(self.rules.iter().map(|r| format!("; allow {r}")));
        if self.rules.is_empty() {
            return lines;
        }
        lines.push(match &self.proxy {
            ProxyEndpoint::Tcp(port) => format!(r#"(allow network-outbound (remote ip "localhost:{port}"))"#),
            ProxyEndpoint::Unix(path) => format!("(allow network-outbound (remote unix-socket (path-literal {})))", quote(&path.to_string_lossy())),
        });
        lines
    }
}

fn socket_path(path: &Path) -> Result<PathBuf, EgressCompileError> {
    let refuse = |why: String| Err(EgressCompileError::Proxy(why));
    if !path.is_absolute() {
        return refuse(format!("{} is not absolute", path.display()));
    }
    if path.to_str().is_none_or(|p| p.chars().any(char::is_control)) {
        return refuse("a socket path is printable UTF-8".into());
    }
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else { return refuse(format!("{} names no socket", path.display())) };
    let Ok(dir) = dir.canonicalize() else { return refuse(format!("{} does not exist", dir.display())) };
    let resolved = dir.join(name);
    let text = resolved.to_string_lossy();
    if text == MDNS_SOCKET || name == "docker.sock" || text.starts_with("/private/tmp/com.apple.launchd.") {
        return refuse(format!("{text} is a socket every profile shuts"));
    }
    if text.chars().any(char::is_control) {
        return refuse("a socket path is printable UTF-8".into());
    }
    Ok(resolved)
}

/// A command's profile under an egress rule set: [`profile`] offline without its open loopback, then
/// [`EgressRules::lines`].
pub fn egress_profile(home: &str, project: &Path, writable: &[PathBuf], rules: &EgressRules) -> String {
    let offline = profile(home, &Confinement { project, network: false, writable });
    let mut text: String = offline.lines().filter(|l| *l != LOOPBACK_ALLOW).flat_map(|l| [l, "\n"]).collect();
    for line in rules.lines() {
        text.push_str(&line);
        text.push('\n');
    }
    text
}
