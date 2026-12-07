//! `cordata status --live`: read each pool's remaining-quota signal now and record it (shunt plan S2), then report
//! what was read. The floor overlay (F2) asks for this; plain `cordata status` stays a ledger read with no process.
//!
//! * Antigravity: the user's own `agy usage --output-format json` (CLI 1.5.22+). No token, no internal API.
//! * Grok Build: the user's own `grok usage --json`. No token, no API key, no credential file read.
//! * Ollama Cloud: `GET https://ollama.com/api/balance` with Cordata's own Keychain key (`cordata-ollama-api-key`).
//!   The key goes to `curl` on stdin as a header (`-H @-`), never in argv, the environment, or a file.
//! * Claude Pro has no read-on-demand signal: Claude's windows arrive in a run's stream.
//!
//! A source that is absent or fails is reported as such and recorded as nothing. Absence is never "empty" or "full".

use std::process::Command;
use std::time::Duration;

use cordata_quota::{Ledger, signals};

use crate::proc::{on_path, run};
use harness_security::credentials::{CredentialSource, CredentialUri, OLLAMA_SERVICE, ProcessCredentials};
use serde_json::{Value, json};

const AGY_TIMEOUT: Duration = Duration::from_secs(20);
const GROK_TIMEOUT: Duration = Duration::from_secs(20);
const CURL_TIMEOUT: Duration = Duration::from_secs(10);
/// The most any usage document may be.
const MAX_OUT: u64 = 1 << 20;
const BALANCE_URL: &str = "https://ollama.com/api/balance";

/// The system's curl, never the first one on `PATH`: a `curl` planted in `~/.local/bin` would be handed the key (L4).
fn system_curl() -> Option<std::path::PathBuf> {
    Some(std::path::PathBuf::from("/usr/bin/curl")).filter(|p| crate::proc::is_executable(p))
}

/// Read every live source and record what came back. Returns `{source: {"ok": bool, "note": text, ...}}`.
/// The three probes run side by side (each has its own deadline), so the wait is the slowest one, not their sum.
pub fn refresh(ledger: &Ledger) -> Value {
    let (agy, ollama, grok) = std::thread::scope(|scope| {
        let (a, o, g) = (scope.spawn(|| agy(ledger)), scope.spawn(|| ollama(ledger)), scope.spawn(|| grok(ledger)));
        let joined = |h: std::thread::ScopedJoinHandle<'_, Value>| h.join().unwrap_or_else(|e| std::panic::resume_unwind(e));
        (joined(a), joined(o), joined(g))
    });
    let mut report = serde_json::Map::new();
    report.insert("antigravity".into(), agy);
    report.insert("ollama_cloud".into(), ollama);
    report.insert("claude_code".into(), json!({"ok": false, "note": "read from a run's stream"}));
    report.insert("grok_build".into(), grok);
    Value::Object(report)
}

fn agy(ledger: &Ledger) -> Value {
    let Some(binary) = on_path("agy") else {
        return json!({"ok": false, "note": "agy not installed"});
    };
    let out = match run(Command::new(binary).args(["usage", "--output-format", "json"]), None, AGY_TIMEOUT, MAX_OUT) {
        Ok(out) => out,
        Err(why) => return json!({"ok": false, "note": why}),
    };
    let Ok(doc) = serde_json::from_str::<Value>(out.trim()) else {
        return json!({"ok": false, "note": "agy usage did not read"});
    };
    let groups = signals::agy_usage(&doc);
    if groups.is_empty() {
        return json!({"ok": false, "note": "agy usage named no group"});
    }
    for (pool, quota) in &groups {
        let _ = ledger.record_signal(pool, quota);
    }
    json!({"ok": true, "note": format!("{} groups", groups.len())})
}

fn grok(ledger: &Ledger) -> Value {
    let Some(binary) = on_path("grok") else {
        return json!({"ok": false, "note": "grok not installed"});
    };
    let out = match run(Command::new(binary).args(["usage", "--json"]), None, GROK_TIMEOUT, MAX_OUT) {
        Ok(out) => out,
        Err(why) => return json!({"ok": false, "note": why}),
    };
    record_grok(ledger, &out)
}

fn record_grok(ledger: &Ledger, out: &str) -> Value {
    let Ok(doc) = serde_json::from_str::<Value>(out.trim()) else {
        return json!({"ok": false, "note": "grok usage did not read"});
    };
    let Some(quota) = signals::grok_usage(&doc) else {
        let note = doc
            .get("status")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && *s != "ok")
            .map_or_else(
                || "grok usage shape not recognized".to_owned(),
                |s| format!("grok usage status: {s}"),
            );
        return json!({"ok": false, "note": note});
    };
    let _ = ledger.record_signal("grok_build", &quota);
    let plan = quota.get("plan").and_then(Value::as_str).filter(|p| !p.is_empty());
    let note = plan.map_or_else(|| "usage read".to_owned(), |p| format!("{p} usage read"));
    let mut entry = serde_json::Map::new();
    entry.insert("ok".into(), Value::Bool(true));
    entry.insert("note".into(), Value::String(note));
    if let Some(plan) = plan {
        entry.insert("plan".into(), Value::String(plan.to_owned()));
    }
    if let Some(warning) = payg_warning(&quota) {
        entry.insert("warning".into(), Value::String(warning));
    }
    Value::Object(entry)
}

fn payg_warning(quota: &Value) -> Option<String> {
    let mode = quota.pointer("/pay_as_you_go/mode").and_then(Value::as_str)?.trim();
    if mode.is_empty() || mode.eq_ignore_ascii_case("off") || mode.eq_ignore_ascii_case("disabled") {
        return None;
    }
    Some(format!("pay-as-you-go is {mode}: grok can bill past the plan; overage cap is 0"))
}

fn ollama(ledger: &Ledger) -> Value {
    let Ok(key) = ProcessCredentials.get(&CredentialUri::Keychain(OLLAMA_SERVICE)) else {
        return json!({"ok": false, "note": "no Ollama key in the Keychain"});
    };
    let Some(curl) = system_curl() else {
        return json!({"ok": false, "note": "curl not installed"});
    };
    let header = format!("Authorization: Bearer {}\n", key.expose());
    let mut command = Command::new(curl);
    command.args(["-sS", "--max-time", "8", "-w", "\n%{http_code}", "-H", "@-", BALANCE_URL]);
    let out = match run(&mut command, Some(header.into_bytes()), CURL_TIMEOUT, MAX_OUT) {
        Ok(out) => out,
        Err(why) => return json!({"ok": false, "note": why}),
    };
    let (body, code) = out.trim_end().rsplit_once('\n').unwrap_or(("", out.trim()));
    match code.trim() {
        "200" => {}
        // The balance route allows 10 requests a minute. A 429 says nothing about the credit.
        "429" => return json!({"ok": false, "note": "balance route rate-limited; credit unknown"}),
        other => return json!({"ok": false, "note": format!("balance HTTP {other}")}),
    }
    let Some(quota) = serde_json::from_str::<Value>(body).ok().as_ref().and_then(signals::ollama_balance) else {
        return json!({"ok": false, "note": "balance shape not recognized"});
    };
    let _ = ledger.record_signal("ollama_cloud", &quota);
    json!({"ok": true, "note": "balance read"})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_ledger() -> (tempfile::TempDir, Ledger) {
        let dir = tempfile::tempdir().expect("tempdir");
        let ledger = Ledger::open(&dir.path().join("state.db"), Vec::new())
            .expect("ledger")
            .with_clock(|| 1_797_000_000.0);
        (dir, ledger)
    }

    #[test]
    fn grok_records_signal_and_warns_only_when_payg_is_active() {
        let (_dir, ledger) = test_ledger();
        let pool = ledger.pools.iter().find(|p| p.pool_id == "grok_build").expect("grok pool").clone();

        let active = r#"{"status":"ok","plan":"plus","period":"weekly","usedPercent":25.0,"resetsAt":"2026-12-13T17:55:20Z","payAsYouGo":{"mode":"auto","usedCents":0}}"#;
        let report = record_grok(&ledger, active);
        assert_eq!(report["ok"], json!(true));
        assert_eq!(report["note"], "plus usage read");
        assert_eq!(report["plan"], "plus");
        assert_eq!(
            report["warning"],
            "pay-as-you-go is auto: grok can bill past the plan; overage cap is 0"
        );
        let windows = ledger.provider_windows(&pool);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0]["window"], "seven_day");
        assert_eq!(windows[0]["utilization"], 0.25);
        assert_eq!(windows[0]["resets_at"], 1_797_184_520.0);

        for quiet_mode in ["off", "disabled", "OFF", "Disabled"] {
            let body = json!({
                "status": "ok",
                "period": "weekly",
                "usedPercent": 10.0,
                "resetsAt": "2026-12-13T17:55:20Z",
                "payAsYouGo": {"mode": quiet_mode, "usedCents": 0}
            })
            .to_string();
            let report = record_grok(&ledger, &body);
            assert_eq!(report["ok"], json!(true));
            assert!(report.get("warning").is_none(), "unexpected warning for {quiet_mode}");
        }

        let no_payg = r#"{"status":"ok","usedPercent":5.0,"resetsAt":"2026-12-13T17:55:20Z"}"#;
        let report = record_grok(&ledger, no_payg);
        assert_eq!(report["ok"], json!(true));
        assert!(report["plan"].is_null());
        assert!(report.get("warning").is_none());
    }

    #[test]
    fn the_ollama_key_goes_only_to_the_system_curl() {
        let want = std::path::Path::new("/usr/bin/curl");
        assert_eq!(system_curl().as_deref(), crate::proc::is_executable(want).then_some(want));
    }

    #[test]
    fn grok_bad_output_reports_not_ok_without_recording() {
        let (_dir, ledger) = test_ledger();
        let pool = ledger.pools.iter().find(|p| p.pool_id == "grok_build").expect("grok pool").clone();

        let bad_json = record_grok(&ledger, "not json");
        assert_eq!(bad_json["ok"], json!(false));
        assert!(bad_json["note"].as_str().is_some_and(|s| !s.is_empty()));

        let non_ok = record_grok(&ledger, r#"{"status":"unauthenticated"}"#);
        assert_eq!(non_ok["ok"], json!(false));
        assert_eq!(non_ok["note"], "grok usage status: unauthenticated");

        assert!(ledger.provider_windows(&pool).is_empty());
    }
}
