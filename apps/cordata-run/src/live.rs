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

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use cordata_quota::{Ledger, signals};
use harness_security::credentials::{CredentialSource, CredentialUri, OLLAMA_SERVICE, ProcessCredentials};
use serde_json::{Value, json};

const AGY_TIMEOUT: Duration = Duration::from_secs(20);
const GROK_TIMEOUT: Duration = Duration::from_secs(20);
const CURL_TIMEOUT: Duration = Duration::from_secs(10);
const BALANCE_URL: &str = "https://ollama.com/api/balance";

/// Read every live source and record what came back. Returns `{source: {"ok": bool, "note": text, ...}}`.
pub fn refresh(ledger: &Ledger) -> Value {
    let mut report = serde_json::Map::new();
    report.insert("antigravity".into(), agy(ledger));
    report.insert("ollama_cloud".into(), ollama(ledger));
    report.insert("claude_code".into(), json!({"ok": false, "note": "read from a run's stream"}));
    report.insert("grok_build".into(), grok(ledger));
    Value::Object(report)
}

fn agy(ledger: &Ledger) -> Value {
    let Some(binary) = on_path("agy") else {
        return json!({"ok": false, "note": "agy not installed"});
    };
    let out = match run(Command::new(binary).args(["usage", "--output-format", "json"]), None, AGY_TIMEOUT) {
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
    let out = match run(Command::new(binary).args(["usage", "--json"]), None, GROK_TIMEOUT) {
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
    let Some(curl) = on_path("curl") else {
        return json!({"ok": false, "note": "curl not installed"});
    };
    let header = format!("Authorization: Bearer {}\n", key.expose());
    let mut command = Command::new(curl);
    command.args(["-sS", "--max-time", "8", "-w", "\n%{http_code}", "-H", "@-", BALANCE_URL]);
    let out = match run(&mut command, Some(header.as_bytes()), CURL_TIMEOUT) {
        Ok(out) => out,
        Err(why) => return json!({"ok": false, "note": why}),
    };
    drop(header);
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

/// A program by name on `PATH`.
fn on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|dir| dir.join(name)).find(|p| is_executable(p))
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    path.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Run with an optional stdin and a deadline; stdout on exit 0.
fn run(command: &mut Command, stdin: Option<&[u8]>, timeout: Duration) -> Result<String, String> {
    let mut child = command
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("could not start: {e}"))?;
    if let (Some(bytes), Some(mut pipe)) = (stdin, child.stdin.take()) {
        let _ = pipe.write_all(bytes);
    }
    let mut stdout = child.stdout.take().ok_or("no stdout")?;
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stdout.read_to_string(&mut text);
        text
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() > timeout => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("timed out after {}s", timeout.as_secs()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(40)),
            Err(e) => return Err(e.to_string()),
        }
    };
    let text = reader.join().unwrap_or_default();
    if status.success() { Ok(text) } else { Err(format!("exit {}", status.code().unwrap_or(-1))) }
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
