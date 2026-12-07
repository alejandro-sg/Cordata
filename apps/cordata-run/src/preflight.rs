//! What a run must have before it spends anything or says "started": worker names it knows, an installed worker, a route
//! hook that loads, a network route for the coding CLIs and the Seatbelt sandbox. The parent of a `--detach` run runs
//! the same checks, so a refusal reaches the person instead of the run's log.

use std::collections::HashMap;

use cordata_doctor::Settings;
use cordata_orchestrator::workers::vault::{Egress as _, JsonPrefs, VaultEgress};

use crate::config;

/// Exit status of a refusal the settings or the machine cause (`EX_CONFIG`): nothing has been done at that point.
pub const NOT_READY: i32 = 78;

/// Why a run cannot start, and its exit status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    pub code: i32,
    pub reason: String,
}

/// What the checks found: the worker families this run may use.
#[derive(Debug, Clone)]
pub struct Ready {
    pub families: Vec<String>,
}

/// `--workers a,b`: every name must be a family `cordata run` has a worker for.
pub fn parse_workers(list: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for name in list.split(',').map(str::trim).filter(|n| !n.is_empty()) {
        if !config::KNOWN_FAMILIES.contains(&name) {
            let note = if name == "grok" { "; grok is relay/shunt only" } else { "" };
            return Err(format!("unknown worker '{name}' (known: {}{note})", config::KNOWN_FAMILIES.join(", ")));
        }
        if !out.iter().any(|f| f == name) {
            out.push(name.to_owned());
        }
    }
    Ok(out)
}

/// Is a worker of one of `families` installed (or, for `ollama`, its key present)?
pub fn has_native_worker(families: &[String], environ: &HashMap<String, String>) -> bool {
    config::specs(families).iter().any(|s| config::family_available(&s.candidate.family, environ))
}

/// The checks, in the order a person fixes them. `environ` already carries `CORDATA_VAULT_DIRECT` for `--allow-direct`.
pub fn check(workers: Option<&str>, settings: &Settings, environ: &HashMap<String, String>) -> Result<Ready, Refused> {
    let families = match workers {
        Some(list) => parse_workers(list).map_err(|reason| Refused { code: 2, reason })?,
        None => config::enabled_families(settings),
    };
    if !has_native_worker(&families, environ) {
        let named = if families.is_empty() { "an empty roster".to_owned() } else { families.join(", ") };
        return Err(Refused {
            code: NOT_READY,
            reason: format!("no worker is available for {named}: install claude or agy and sign in once, or set OLLAMA_API_KEY for ollama"),
        });
    }
    config::route(settings).map_err(|reason| Refused { code: 2, reason })?;
    network_route(settings, environ).map_err(|reason| Refused { code: NOT_READY, reason })?;
    sandbox(environ).map_err(|reason| Refused { code: NOT_READY, reason })?;
    Ok(Ready { families })
}

/// The coding CLIs' egress, decided without serving anything: `orchestrator.egress` rules that load, or the vault switch.
fn network_route(settings: &Settings, environ: &HashMap<String, String>) -> Result<(), String> {
    let rules = config::egress_rules(settings);
    if !rules.is_empty() {
        return crate::egress::check(&rules);
    }
    VaultEgress::new(JsonPrefs(settings.merged().clone()), environ.clone()).env().map(|_| ()).map_err(config::route_refusal)
}

/// The workers run under `sandbox-exec`; inside another sandbox it cannot apply, and every step would be refused.
fn sandbox(environ: &HashMap<String, String>) -> Result<(), String> {
    if !cfg!(target_os = "macos") || environ.get("CORDATA_SANDBOX_SEATBELT").is_some_and(|v| v == "off") {
        return Ok(());
    }
    if cordata_orchestrator::workers::cli::seatbelt_works() {
        return Ok(());
    }
    Err("the Seatbelt sandbox (sandbox-exec) cannot be applied here, so the coding CLIs would run unconfined. Run cordata run outside the other sandbox, or set CORDATA_SANDBOX_SEATBELT=off to accept that.".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unknown_worker_name_is_refused_with_the_known_ones() {
        assert_eq!(parse_workers("claude_code, antigravity,claude_code").unwrap(), ["claude_code", "antigravity"]);
        let grok = parse_workers("grok").unwrap_err();
        assert_eq!(grok, "unknown worker 'grok' (known: claude_code, antigravity, ollama; grok is relay/shunt only)");
        assert!(parse_workers("claude").unwrap_err().starts_with("unknown worker 'claude'"));
        let refused = check(Some("grok"), &Settings::from_value(serde_json::json!({})), &HashMap::new()).unwrap_err();
        assert_eq!(refused.code, 2);
    }

    /// With no CLI on PATH and no key, the refusal names what to install, before anything is started.
    #[test]
    fn no_installed_worker_is_refused_before_the_run_starts() {
        let environ: HashMap<String, String> = [("PATH".to_owned(), "/nonexistent".to_owned())].into();
        let refused = check(None, &Settings::from_value(serde_json::json!({})), &environ).unwrap_err();
        assert_eq!(refused.code, NOT_READY);
        assert!(refused.reason.starts_with("no worker is available for claude_code, antigravity, ollama"), "{}", refused.reason);
    }

    #[test]
    fn no_network_route_says_the_three_ways_to_give_one() {
        let refused = network_route(&Settings::from_value(serde_json::json!({})), &HashMap::new()).unwrap_err();
        assert_eq!(refused, cordata_doctor::NETWORK_ROUTE_FIX);
        let direct = Settings::from_value(serde_json::json!({"vault": {"allowDirect": true}}));
        assert_eq!(network_route(&direct, &HashMap::new()), Ok(()));
        let flag: HashMap<String, String> = [("CORDATA_VAULT_DIRECT".to_owned(), "1".to_owned())].into();
        assert_eq!(network_route(&Settings::from_value(serde_json::json!({})), &flag), Ok(()));
    }
}
