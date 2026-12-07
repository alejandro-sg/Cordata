//! The coding CLIs' one network route (harness RFC M9c, H-09): an allow-only proxy per CLI family, serving that
//! family's own hosts (`cordata_doctor::FAMILY_HOSTS`) plus what `orchestrator.egress` adds.
//!
//! The run serves each proxy (`harness-egress`) itself, on a loopback port, for as long as the process lives: no
//! daemon. Each CLI gets its family's proxy in its environment, and its Seatbelt profile denies every other route out,
//! DNS included, so a host the proxy refuses cannot be reached another way. A worker that cannot be confined does not
//! run. Rules that do not load (a bad rule) refuse the run before anything starts. `--allow-direct` is the one way to
//! run without the proxies, for one run.

use std::collections::HashMap;
use std::sync::Arc;

use cordata_orchestrator::workers::egress::{Direct, Egress, Refused, RulesEgress};
use harness_security::credentials::ProcessCredentials;
use sandbox_seatbelt::egress::{EgressRules, ProxyEndpoint};

/// The coding CLIs' network for one run.
pub enum RunRoute {
    /// `--allow-direct`: no proxy; the CLIs reach any host, still inside their Seatbelt profile.
    Direct,
    /// One proxy per CLI family the run may use, by family id.
    Proxied(HashMap<String, RunProxy>),
}

impl RunRoute {
    /// `family`'s egress. A family the run started no proxy for gets no route at all: never a direct one by omission.
    pub fn egress(&self, family: &str) -> Arc<dyn Egress> {
        match self {
            Self::Direct => Arc::new(Direct),
            Self::Proxied(proxies) => proxies.get(family).map_or_else(
                || Arc::new(Refused(format!("Refused: this run has no network route for {family}"))) as Arc<dyn Egress>,
                |p| p.egress.clone(),
            ),
        }
    }
}

/// One proxy for this run, serving on a loopback port; its handle is the workers' egress.
pub struct RunProxy {
    pub port: u16,
    pub egress: Arc<dyn Egress>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for RunProxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Start the proxy for `rules` on the current runtime. Errors say which rule or why.
pub fn start(rules: &[String]) -> Result<RunProxy, String> {
    let config = serde_json::json!({"allow": rules}).to_string();
    // No swaps: the CLIs keep their own logins; the proxy only decides where they may go.
    let proxy = harness_egress::Egress::from_json(&config, Arc::new(ProcessCredentials)).map_err(|e| format!("orchestrator.egress: {e:?}"))?;
    let (v4, v6) = bind_loopback()?;
    let port = v4.local_addr().map_err(|e| format!("egress proxy: {e}"))?.port();
    let tokio_listener = |l: std::net::TcpListener| {
        l.set_nonblocking(true).and_then(|()| tokio::net::TcpListener::from_std(l)).map_err(|e| format!("egress proxy: {e}"))
    };
    let v4 = tokio_listener(v4)?;
    let v6 = v6.map(tokio_listener).transpose()?;
    let loaded = EgressRules::load(rules, ProxyEndpoint::Tcp(port)).map_err(|e| format!("orchestrator.egress: {e}"))?;
    let egress: Arc<dyn Egress> = Arc::new(RulesEgress::new(&loaded)?);
    let proxy = Arc::new(proxy);
    let task = tokio::spawn(async move {
        match v6 {
            Some(v6) => drop(tokio::join!(proxy.clone().serve_tcp(v4), proxy.serve_tcp(v6))),
            None => drop(proxy.serve_tcp(v4).await),
        }
    });
    Ok(RunProxy { port, egress, task })
}

/// Do `rules` load, for the proxy and for the sandbox? The same errors as [`start`], without binding or serving anything
/// (the parent of a `--detach` run checks before it forks).
pub fn check(rules: &[String]) -> Result<(), String> {
    let config = serde_json::json!({"allow": rules}).to_string();
    harness_egress::Egress::from_json(&config, Arc::new(ProcessCredentials)).map_err(|e| format!("orchestrator.egress: {e:?}"))?;
    let loaded = EgressRules::load(rules, ProxyEndpoint::Tcp(1)).map_err(|e| format!("orchestrator.egress: {e}"))?;
    RulesEgress::new(&loaded).map(|_| ())
}

/// A loopback port free on `127.0.0.1` and on `[::1]`, bound on both. The sandbox's route (`localhost:PORT`) matches
/// either family, so the proxy holds both: no other local process can listen on the IPv6 side of its port. `None` for
/// the IPv6 side only where the host has no IPv6 loopback, so nothing can listen there either.
fn bind_loopback() -> Result<(std::net::TcpListener, Option<std::net::TcpListener>), String> {
    let mut last = String::new();
    for _ in 0..16 {
        let v4 = std::net::TcpListener::bind("127.0.0.1:0").map_err(|e| format!("egress proxy: {e}"))?;
        let port = v4.local_addr().map_err(|e| format!("egress proxy: {e}"))?.port();
        match std::net::TcpListener::bind(("::1", port)) {
            Ok(v6) => return Ok((v4, Some(v6))),
            Err(e) if matches!(e.kind(), std::io::ErrorKind::AddrNotAvailable | std::io::ErrorKind::Unsupported) || e.raw_os_error() == Some(libc::EAFNOSUPPORT) => {
                return Ok((v4, None));
            }
            Err(e) => last = e.to_string(),
        }
    }
    Err(format!("egress proxy: no loopback port free on both 127.0.0.1 and [::1] ({last})"))
}
