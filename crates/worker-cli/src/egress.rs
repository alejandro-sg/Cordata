//! Egress for the coding CLIs: through the run's own allow-only proxy (harness RFC M9c, H-09), or, when the person
//! passed `--allow-direct` for one run, directly. A CLI never holds a provider key. Fail closed.

/// The environment a subprocess needs to reach the network through the proxy at `addr` (no credentials: a coding CLI
/// holds none).
pub fn proxy_env(addr: &str) -> Vec<(String, String)> {
    let target = addr.trim_end_matches('/').to_owned();
    let no_proxy = "127.0.0.1,localhost,::1".to_owned();
    let mut out: Vec<(String, String)> = ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"].iter().map(|k| ((*k).to_owned(), target.clone())).collect();
    out.extend([("NO_PROXY".into(), no_proxy.clone()), ("no_proxy".into(), no_proxy), ("NODE_USE_ENV_PROXY".into(), "1".into())]);
    out
}

/// What a worker may do about the network: the extra environment to give the child, or why it must not run.
pub trait Egress: Send + Sync {
    fn env(&self) -> Result<Vec<(String, String)>, String>;
    /// Seatbelt lines appended last to the worker's profile. Non-empty means the route is enforced by the sandbox, so
    /// a worker that cannot be confined must not run.
    fn profile_lines(&self) -> Vec<String> {
        Vec::new()
    }
}

/// Egress through a local proxy that applies an allow-list: the CLI gets the proxy in its environment, and its Seatbelt
/// profile denies every other route out, DNS included.
pub struct RulesEgress {
    addr: String,
    lines: Vec<String>,
}

impl RulesEgress {
    /// For a loaded rule set whose proxy is a loopback TCP port (the coding CLIs speak `CONNECT`).
    pub fn new(rules: &sandbox_seatbelt::egress::EgressRules) -> Result<Self, String> {
        let sandbox_seatbelt::egress::ProxyEndpoint::Tcp(port) = rules.proxy() else {
            return Err("the coding CLIs need a TCP egress proxy (they speak CONNECT)".into());
        };
        Ok(Self { addr: format!("http://127.0.0.1:{port}"), lines: sandbox_seatbelt::worker::egress_lines(rules) })
    }
}

impl Egress for RulesEgress {
    fn env(&self) -> Result<Vec<(String, String)>, String> {
        Ok(proxy_env(&self.addr))
    }

    fn profile_lines(&self) -> Vec<String> {
        self.lines.clone()
    }
}

/// `--allow-direct`, for one run: the CLI reaches the network directly, still inside its Seatbelt profile.
pub struct Direct;

impl Egress for Direct {
    fn env(&self) -> Result<Vec<(String, String)>, String> {
        Ok(Vec::new())
    }
}

/// No route: every step of this worker fails with the reason, before anything is spawned.
pub struct Refused(pub String);

impl Egress for Refused {
    fn env(&self) -> Result<Vec<(String, String)>, String> {
        Err(self.0.clone())
    }
}

#[cfg(test)]
mod tests {
    use sandbox_seatbelt::egress::{EgressRules, ProxyEndpoint};

    use super::*;

    #[test]
    fn the_proxy_route_names_the_proxy_and_the_profile_holds_the_worker_to_it() {
        let rules = EgressRules::load(&["api.anthropic.com:443"], ProxyEndpoint::Tcp(4321)).unwrap();
        let egress = RulesEgress::new(&rules).unwrap();
        let env = egress.env().unwrap();
        assert!(env.contains(&("HTTPS_PROXY".into(), "http://127.0.0.1:4321".into())), "{env:?}");
        assert!(env.contains(&("NO_PROXY".into(), "127.0.0.1,localhost,::1".into())), "{env:?}");
        let lines = egress.profile_lines();
        assert!(lines.iter().any(|l| l.contains("localhost:4321") && l.starts_with("(allow network-outbound")), "{lines:?}");
        assert!(lines.iter().any(|l| l.starts_with("(deny network-outbound")), "{lines:?}");
    }

    #[test]
    fn direct_adds_nothing_and_refused_refuses() {
        assert_eq!(Direct.env(), Ok(vec![]));
        assert!(Direct.profile_lines().is_empty());
        assert_eq!(Refused("no route".into()).env(), Err("no route".into()));
    }
}
