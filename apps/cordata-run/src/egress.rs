//! Egress rules for the coding CLIs (harness RFC M9c, H-09), in place of the Vault switch when
//! `orchestrator.egress` lists rules (`"api.anthropic.com:443"`, `"*.googleapis.com"`).
//!
//! The run serves the allow-only proxy (`harness-egress`) itself, on a loopback port, for as long as the process lives:
//! no daemon. Each CLI gets that proxy in its environment, and its Seatbelt profile denies every other route out,
//! DNS included, so a rule the proxy refuses cannot be reached another way. A worker that cannot be confined does not
//! run. Rules that do not load (a bad rule, a tie) refuse the run before anything starts.

use std::sync::Arc;

use cordata_orchestrator::workers::vault::{Egress, RulesEgress};
use harness_security::credentials::ProcessCredentials;
use sandbox_seatbelt::egress::{EgressRules, ProxyEndpoint};

/// The proxy for this run, serving on a loopback port; its handle is the workers' egress.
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
    let listener = std::net::TcpListener::bind("127.0.0.1:0").map_err(|e| format!("egress proxy: {e}"))?;
    let port = listener.local_addr().map_err(|e| format!("egress proxy: {e}"))?.port();
    listener.set_nonblocking(true).map_err(|e| format!("egress proxy: {e}"))?;
    let listener = tokio::net::TcpListener::from_std(listener).map_err(|e| format!("egress proxy: {e}"))?;
    let loaded = EgressRules::load(rules, ProxyEndpoint::Tcp(port)).map_err(|e| format!("orchestrator.egress: {e}"))?;
    let egress: Arc<dyn Egress> = Arc::new(RulesEgress::new(&loaded)?);
    let task = tokio::spawn(async move {
        let _ = Arc::new(proxy).serve_tcp(listener).await;
    });
    Ok(RunProxy { port, egress, task })
}
