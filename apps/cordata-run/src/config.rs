//! The default worker roster and the settings that shape a run.
//!
//! The roster is every (worker, model) pair the dispatcher may choose from, each with its tier and a relative price
//! (strong = 1). A family is in the roster when `orchestrator.workers` names it and it is usable here (its CLI is
//! installed). The Ollama family is listed so settings that name it still parse, but it has no native worker yet.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use cordata_doctor::Settings;
use cordata_orchestrator::dispatch::{Candidate, Spec};
use cordata_orchestrator::machine::RunConfig;
use cordata_orchestrator::worker::Worker;
use cordata_orchestrator::workers::vault::{Egress, JsonPrefs, VaultEgress};
use cordata_orchestrator::workers::{agy, claude, model_family_of};
use serde_json::Value;

pub const DEFAULT_WORKERS: [&str; 3] = ["claude_code", "antigravity", "ollama"];
pub const KNOWN_FAMILIES: [&str; 3] = ["claude_code", "antigravity", "ollama"];
/// Families this binary can run.
pub const NATIVE_FAMILIES: [&str; 3] = ["claude_code", "antigravity", "ollama"];

type Row = (
    &'static str,
    &'static str,
    Option<&'static str>,
    &'static str,
    f64,
    Option<&'static [&'static str]>,
);

/// family, model, effort, tier, price, roles (`None` = every role). Checked 2026-12-05 against the providers' docs.
/// Anthropic recommends one strong model tuned by effort over splitting work across models, so Claude Code is listed
/// at two efforts per model and the bandit learns which earns its price per role. Claude Code's own default is
/// `medium`; Haiku at `low` skips checks on long agent prompts, so it runs at `medium`. `fable` is not a default: on
/// Pro it bills usage credits, and `orchestrator.allowFable` opts in. agy bakes effort into the model id. The rows
/// below are the public Pro slugs (Neon, Carbon is unused here, Hydrogen, Claude). Ids the installed CLI does not
/// list are dropped at run time (`live_specs`). Ollama Cloud ids are the bare API names from the pricing page.
pub const ROSTER: [Row; 17] = [
    ("claude_code", "haiku", Some("medium"), "fast", 0.10, None),
    (
        "claude_code",
        "sonnet",
        Some("medium"),
        "standard",
        0.35,
        None,
    ),
    (
        "claude_code",
        "sonnet",
        Some("high"),
        "standard",
        0.45,
        None,
    ),
    ("claude_code", "opus", Some("medium"), "strong", 1.00, None),
    ("claude_code", "opus", Some("high"), "strong", 1.30, None),
    (
        "antigravity",
        "gemini-4-hydrogen-medium",
        None,
        "fast",
        0.05,
        Some(&["execute", "harden", "audit"]),
    ),
    (
        "antigravity",
        "claude-sonnet-5-5-medium",
        None,
        "standard",
        0.30,
        None,
    ),
    (
        "antigravity",
        "claude-opus-5-5-high",
        None,
        "strong",
        0.70,
        None,
    ),
    (
        "antigravity",
        "gemini-4-neon-high",
        None,
        "strong",
        0.60,
        None,
    ),
    (
        "ollama",
        "deepseek-v4.1-flash",
        None,
        "fast",
        0.02,
        Some(&["execute", "harden", "audit"]),
    ),
    (
        "ollama",
        "glm-5.3-flash",
        None,
        "fast",
        0.03,
        Some(&["plan", "execute", "audit"]),
    ),
    (
        "ollama",
        "minimax-m3.1-flash",
        None,
        "fast",
        0.02,
        Some(&["execute", "audit"]),
    ),
    ("ollama", "kimi-k3", None, "standard", 0.05, None),
    (
        "ollama",
        "gpt-oss:120b",
        Some("medium"),
        "standard",
        0.04,
        Some(&["plan", "audit"]),
    ),
    ("ollama", "glm-5.3", None, "strong", 0.08, None),
    (
        "ollama",
        "kimi-k2.7-code",
        None,
        "strong",
        0.08,
        Some(&["execute", "harden"]),
    ),
    ("ollama", "deepseek-v4-pro:0813", None, "strong", 0.10, None),
];

pub fn setting<'a>(settings: &'a Settings, key: &str) -> Option<&'a Value> {
    settings.get(key).filter(|v| !v.is_null())
}

/// The execute phase's route hook from `orchestrator.routeCeiling` and `orchestrator.routeFallbacks` (harness RFC M9a);
/// `None` when routing is off, the default.
pub fn route(settings: &Settings) -> Result<Option<harness_orchestra::executor::Route>, String> {
    let ceiling = setting(settings, "orchestrator.routeCeiling").and_then(Value::as_str);
    let fallbacks: Vec<String> = setting(settings, "orchestrator.routeFallbacks")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    crate::routing::route(ceiling, &fallbacks)
}

pub fn setting_f64(settings: &Settings, key: &str, default: f64) -> f64 {
    setting(settings, key)
        .and_then(|v| {
            v.as_f64()
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        })
        .unwrap_or(default)
}

pub fn setting_bool(settings: &Settings, key: &str, default: bool) -> bool {
    setting(settings, key)
        .and_then(Value::as_bool)
        .unwrap_or(default)
}

/// `orchestrator.workers` (`"claude_code,antigravity"` or `["claude_code", "antigravity"]`), restricted to known families.
pub fn enabled_families(settings: &Settings) -> Vec<String> {
    let raw = match setting(settings, "orchestrator.workers") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(","),
        _ => DEFAULT_WORKERS.join(","),
    };
    raw.split(',')
        .map(str::trim)
        .filter(|f| KNOWN_FAMILIES.contains(f))
        .map(str::to_owned)
        .collect()
}

/// Is the family's CLI installed (`$CORDATA_*_BIN`, on `PATH`, or `~/.local/bin`)?
pub fn family_available(family: &str, environ: &HashMap<String, String>) -> bool {
    let (env_var, bin) = match family {
        "claude_code" => ("CORDATA_CLAUDE_BIN", "claude"),
        "antigravity" => ("CORDATA_AGY_BIN", "agy"),
        // Ollama Cloud runs in Cordata's own engine: it needs a key, not a CLI. The Keychain is asked for the
        // account in `environ` (none, as in the hermetic tests, means no Keychain).
        "ollama" => {
            return environ
                .get("OLLAMA_API_KEY")
                .is_some_and(|k| !k.trim().is_empty())
                || (environ.get("USER").is_some_and(|u| !u.is_empty())
                    && harness::native::key_present("ollama_cloud"));
        }
        _ => return false,
    };
    // A `$CORDATA_*_BIN` override counts only when it names a file that exists: a stale one must not hide the fallback.
    environ
        .get(env_var)
        .is_some_and(|v| !v.is_empty() && Path::new(v).exists())
        || environ
            .get("PATH")
            .is_some_and(|p| p.split(':').any(|d| Path::new(d).join(bin).is_file()))
        || environ
            .get("HOME")
            .is_some_and(|h| Path::new(h).join(".local/bin").join(bin).exists())
}

pub fn run_config(settings: &Settings) -> RunConfig {
    let max_tokens = setting_f64(settings, "orchestrator.maxTokens", 0.0);
    RunConfig {
        max_usd: setting_f64(settings, "orchestrator.maxUsd", 2.0),
        max_tokens: (max_tokens > 0.0).then_some(max_tokens as i64),
        harden: setting_bool(settings, "orchestrator.harden", true),
        review: setting_bool(settings, "orchestrator.review", false),
        tier2: setting_bool(settings, "orchestrator.tier2", true),
        step_check: setting_bool(settings, "orchestrator.stepCheck", true),
        keep_for_review: setting_bool(settings, "orchestrator.keepForReview", true),
        review_plan: setting_bool(settings, "orchestrator.reviewPlan", false),
        screen: setting_bool(settings, "orchestrator.screen", true),
        // A cap the person wrote down binds the subscription families too; the built-in default bounds only real spend.
        max_usd_explicit: setting(settings, "orchestrator.maxUsd").is_some(),
        lead: setting(settings, "orchestrator.lead").and_then(Value::as_str).map(str::to_owned),
        research: true, // a code default, not a setting: `run --no-research` turns it off for one run
        ..RunConfig::default()
    }
}

pub fn pools(settings: &Settings) -> Vec<cordata_quota::Pool> {
    cordata_quota::pools_from_settings(setting(settings, "orchestrator.pools"))
}

/// The specs for `families` that this binary can run, in roster order.
pub fn specs(families: &[String]) -> Vec<Spec> {
    ROSTER
        .iter()
        .filter(|(family, ..)| {
            families.iter().any(|f| f == family) && NATIVE_FAMILIES.contains(family)
        })
        .map(|(family, model, effort, tier, price, roles)| {
            let candidate = Candidate {
                worker_id: (*family).into(),
                family: (*family).into(),
                model: Some((*model).into()),
                effort: effort.map(str::to_owned),
                model_family: model_family_of(family, Some(model)),
            };
            let mut spec = Spec::new(candidate, tier);
            spec.price = Some(*price);
            if let Some(roles) = roles {
                spec = spec.roles(roles);
            }
            spec
        })
        .collect()
}

/// `orchestrator.models`: a list of model ids. A family with at least one model named there runs only the named
/// ones; a family with none named keeps its whole roster. This is how a person keeps a run on the one model of a
/// family that still has quota.
pub fn only_models(specs: Vec<Spec>, settings: &Settings) -> Vec<Spec> {
    let named: Vec<&str> = setting(settings, "orchestrator.models")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    narrow_models(specs, &named)
}

fn narrow_models(specs: Vec<Spec>, named: &[&str]) -> Vec<Spec> {
    let is_named = |s: &Spec| {
        s.candidate
            .model
            .as_deref()
            .is_some_and(|m| named.contains(&m))
    };
    let narrowed: HashSet<String> = specs
        .iter()
        .filter(|s| is_named(s))
        .map(|s| s.candidate.family.clone())
        .collect();
    specs
        .into_iter()
        .filter(|s| !narrowed.contains(&s.candidate.family) || is_named(s))
        .collect()
}

/// The ready workers by family id, sharing one egress policy built from the settings.
pub fn workers(
    settings: &Settings,
    environ: &HashMap<String, String>,
    egress: Option<Arc<dyn Egress>>,
) -> HashMap<String, Arc<dyn Worker>> {
    let has_egress_rules = egress.is_some();
    let egress: Arc<dyn Egress> = egress.unwrap_or_else(|| {
        Arc::new(VaultEgress::new(
            JsonPrefs(settings.merged().clone()),
            environ.clone(),
        ))
    });
    let mut out: HashMap<String, Arc<dyn Worker>> = HashMap::new();
    let mut claude_worker = claude::worker(egress.clone()).environ(environ.clone());
    if setting_bool(settings, "orchestrator.allowFable", false) {
        claude_worker = claude_worker.allow_fable(true);
    }
    // The shunt (shunt plan S8) stays off unless `shunt.enabled` is set: decision 8 sets no threshold that turns it on.
    if setting_bool(settings, "shunt.enabled", false) {
        claude_worker = claude_worker.shunt(shunt_binary(environ));
    }
    out.insert("claude_code".into(), Arc::new(claude_worker));
    out.insert(
        "antigravity".into(),
        Arc::new(agy::worker(egress).environ(environ.clone())),
    );
    let mut ollama = crate::native_worker::NativeWorker::ollama_cloud();
    if has_egress_rules {
        ollama = ollama.with_egress_refusal(
            "worker-native (ollama) cannot enforce orchestrator.egress rules yet",
        );
    }
    out.insert("ollama".into(), Arc::new(ollama));
    let mut ollama_local = crate::native_worker::NativeWorker::ollama_local();
    if has_egress_rules {
        ollama_local = ollama_local.with_egress_refusal(
            "worker-native (ollama_local) cannot enforce orchestrator.egress rules yet",
        );
    }
    out.insert("ollama_local".into(), Arc::new(ollama_local));
    out
}

/// The families whose workers cannot run under `orchestrator.egress` rules (they refuse every step; see [`workers`]).
pub const NO_EGRESS_FAMILIES: [&str; 2] = ["ollama", "ollama_local"];

/// `specs` without the workers that would refuse every step of this run, and a note naming them. With egress rules the
/// native Ollama workers refuse; left in, the router would spend each step's retries on them (one family, three
/// models, the same refusal) before the run fails, while Claude and agy sat ready.
pub fn runnable_specs(specs: Vec<Spec>, egress_rules: bool) -> (Vec<Spec>, Option<String>) {
    if !egress_rules {
        return (specs, None);
    }
    let (kept, dropped): (Vec<Spec>, Vec<Spec>) =
        specs.into_iter().partition(|s| !NO_EGRESS_FAMILIES.contains(&s.candidate.family.as_str()));
    let note = (!dropped.is_empty()).then(|| {
        format!(
            "{} worker(s) of {} left out: they cannot enforce orchestrator.egress rules yet",
            dropped.len(),
            NO_EGRESS_FAMILIES.join(" and ")
        )
    });
    (kept, note)
}

/// `orchestrator.egress`: allow rules for the coding CLIs (empty: the Vault switch decides, as before).
pub fn egress_rules(settings: &Settings) -> Vec<String> {
    setting(settings, "orchestrator.egress")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect()
}

/// The coding CLIs' egress, decided once before a run spends anything: with `orchestrator.egress` rules, this run's
/// proxy (kept alive by the returned handle); else the Vault switch. `Err` is the refusal every worker would hit.
pub fn egress(
    settings: &Settings,
    environ: &HashMap<String, String>,
) -> Result<Option<crate::egress::RunProxy>, String> {
    let rules = egress_rules(settings);
    if !rules.is_empty() {
        return crate::egress::start(&rules).map(Some);
    }
    VaultEgress::new(JsonPrefs(settings.merged().clone()), environ.clone()).env().map(|_| None).map_err(|refused| {
        let refused = route_refusal(refused);
        // A project file that set `orchestrator.egress` or `vault.*` is the usual reason; say so, or the refusal reads
        // as though the setting were never made.
        let ignored: Vec<&str> = settings
            .warnings
            .iter()
            .filter(|w| w.contains("'orchestrator.egress") || w.contains("'vault."))
            .map(String::as_str)
            .collect();
        if ignored.is_empty() { refused } else { format!("{refused}\n  {}", ignored.join("\n  ")) }
    })
}

/// The vault's "no route" refusal in the one wording the README and `cordata doctor` use; other refusals as they are.
pub fn route_refusal(refused: String) -> String {
    if refused == cordata_orchestrator::workers::vault::REFUSED_DIRECT {
        cordata_doctor::NETWORK_ROUTE_FIX.to_owned()
    } else {
        refused
    }
}

/// `specs` without the agy models the installed CLI does not offer (`agy models`), and a note naming them. When the
/// CLI cannot be asked, nothing is dropped: a wrong guess fails one step, a missing worker fails the run.
pub fn live_specs(
    specs: Vec<Spec>,
    environ: &HashMap<String, String>,
) -> (Vec<Spec>, Option<String>) {
    if !specs.iter().any(|s| s.candidate.family == "antigravity")
        || !family_available("antigravity", environ)
    {
        return (specs, None);
    }
    let Some(offered) = agy::live_models(environ) else {
        return (specs, None);
    };
    let (kept, dropped): (Vec<Spec>, Vec<Spec>) = specs.into_iter().partition(|s| {
        s.candidate.family != "antigravity"
            || s.candidate
                .model
                .as_ref()
                .is_some_and(|m| offered.contains(m))
    });
    let note = (!dropped.is_empty()).then(|| {
        format!(
            "agy does not offer {}; left out of this run",
            dropped
                .iter()
                .filter_map(|s| s.candidate.model.clone())
                .collect::<Vec<_>>()
                .join(", ")
        )
    });
    (kept, note)
}

/// Which of the named families are dropped and why (for a warning).
pub fn unsupported(families: &[String]) -> Vec<String> {
    let native: HashSet<&str> = NATIVE_FAMILIES.into_iter().collect();
    families
        .iter()
        .filter(|f| !native.contains(f.as_str()))
        .cloned()
        .collect()
}

/// `cordata-shunt` beside this binary (a release build puts them together), else on `PATH`.
fn shunt_binary(environ: &HashMap<String, String>) -> Option<claude::ShuntGrant> {
    let beside = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join("cordata-shunt"))).filter(|p| p.is_file());
    let on_path = || {
        environ.get("PATH")?.split(':').map(|d| std::path::Path::new(d).join("cordata-shunt")).find(|p| p.is_file())
    };
    let home = harness_security::env::cordata_home();
    let ledger = home.as_deref().map(cordata_shunt::ledger::path);
    let config = home.as_deref().map(cordata_shunt::config::user_file).filter(|p| p.is_file());
    beside.or_else(on_path).map(|command| claude::ShuntGrant { command, ledger, spool: None, config })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workers_may_be_a_comma_string_or_a_list() {
        let of = |v: Value| enabled_families(&Settings::from_value(serde_json::json!({"orchestrator": {"workers": v}})));
        assert_eq!(of(serde_json::json!("claude_code, antigravity")), ["claude_code", "antigravity"]);
        assert_eq!(of(serde_json::json!(["claude_code"])), ["claude_code"]);
        assert_eq!(enabled_families(&Settings::from_value(serde_json::json!({}))), DEFAULT_WORKERS);
    }

    #[test]
    fn naming_a_model_narrows_only_its_own_family() {
        let all = specs(&["antigravity".to_owned(), "ollama".to_owned()]);
        let ollama = all
            .iter()
            .filter(|s| s.candidate.family == "ollama")
            .count();
        let kept = narrow_models(all.clone(), &["gemini-4-hydrogen-medium", "no-such-model"]);
        let agy: Vec<_> = kept
            .iter()
            .filter(|s| s.candidate.family == "antigravity")
            .filter_map(|s| s.candidate.model.clone())
            .collect();
        assert_eq!(agy, ["gemini-4-hydrogen-medium"]);
        assert_eq!(
            kept.iter()
                .filter(|s| s.candidate.family == "ollama")
                .count(),
            ollama,
            "a family with no model named keeps its roster"
        );
        assert_eq!(narrow_models(all.clone(), &[]).len(), all.len());
    }

    #[test]
    fn egress_rules_leave_out_the_workers_that_would_refuse_every_step() {
        let all = specs(&["claude_code".to_owned(), "antigravity".to_owned(), "ollama".to_owned(), "ollama_local".to_owned()]);
        let (open, note) = runnable_specs(all.clone(), false);
        assert_eq!((open.len(), note), (all.len(), None));
        let (kept, note) = runnable_specs(all, true);
        assert!(!kept.is_empty() && kept.iter().all(|s| !NO_EGRESS_FAMILIES.contains(&s.candidate.family.as_str())));
        assert!(kept.iter().any(|s| s.candidate.family == "claude_code"));
        assert!(note.unwrap().contains("cannot enforce orchestrator.egress"));
    }

    /// S0b: every antigravity roster slug is one `agy models` listed on this machine (agy 1.5.25).
    #[test]
    fn antigravity_rows_are_slugs_the_installed_cli_lists() {
        let listed: Vec<&str> = include_str!("../../cordata-quota/tests/fixtures/agy_models.txt")
            .lines()
            .filter_map(|line| line.split('\t').next())
            .collect();
        for (family, model, ..) in ROSTER.iter() {
            if *family == "antigravity" {
                assert!(listed.contains(model), "{model} is not in agy models");
            }
        }
    }

    #[test]
    fn fable_and_the_dropped_slugs_are_not_default_rows() {
        let models: Vec<_> = ROSTER.iter().map(|(_, model, ..)| *model).collect();
        for gone in [
            "fable",
            "gemini-3.8-flash-medium",
            "gpt-oss-120b-medium",
            "gemini-4-argon-high",
            "qwen3-coder:480b",
        ] {
            assert!(!models.contains(&gone), "{gone}");
        }
    }
}
