//! Remaining-quota signals the vendors publish, parsed into the ledger's `{status, windows}` shape (shunt plan S2).
//!
//! Pure functions: the caller runs `agy usage`, `grok usage`, or fetches the Ollama balance and hands the JSON in. A window the
//! signal does not carry is left out, never filled with a guess. A reset time the signal does not carry (agy sends
//! `1970-01-01T00:00:00Z` for a group not used yet) is `null`, so the ledger never marks a pool limited on it.

use serde_json::{Map, Value, json};

/// Antigravity's `/usage` group name for the Gemini models, and the pool it meters.
const AGY_GROUPS: &[(&str, &str)] = &[
    ("gemini", "antigravity"),
    // `/usage` still labels the Claude group "Claude and GPT models". There is no GPT pool.
    ("claude", "antigravity_claude"),
];

/// `agy usage --output-format json` (CLI 1.5.22+): one `(pool_id, quota)` per group the document names.
///
/// `command.data.groups[].buckets[]` carry `window` (`5h`, `weekly`), `remaining_fraction` (0–1) and `reset_time`.
/// Utilization is `1 - remaining_fraction`. `5h` is stored as `five_hour` and `weekly` as `seven_day`, the names the
/// Claude parser already uses, so the floor draws both families the same way.
pub fn agy_usage(doc: &Value) -> Vec<(&'static str, Value)> {
    let groups = doc
        .pointer("/command/data/groups")
        .and_then(Value::as_array)
        .into_iter()
        .flatten();
    let mut out = Vec::new();
    for group in groups {
        let name = group.get("name").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
        let Some(pool) = AGY_GROUPS.iter().find(|(key, _)| name.starts_with(key)).map(|(_, pool)| *pool) else {
            continue;
        };
        let mut windows = Map::new();
        for bucket in group.get("buckets").and_then(Value::as_array).into_iter().flatten() {
            let Some(remaining) = bucket.get("remaining_fraction").and_then(Value::as_f64) else {
                continue;
            };
            let window = match bucket.get("window").and_then(Value::as_str) {
                Some("5h") => "five_hour",
                Some("weekly") => "seven_day",
                Some(other) if !other.is_empty() => other,
                _ => continue,
            };
            let resets = bucket
                .get("reset_time")
                .and_then(Value::as_str)
                .and_then(iso_utc)
                .filter(|ts| *ts > 0.0)
                .map_or(Value::Null, |ts| json!(ts));
            windows.insert(
                window.to_owned(),
                json!({"utilization": (1.0 - remaining.clamp(0.0, 1.0)), "resets_at": resets}),
            );
        }
        if !windows.is_empty() {
            out.push((pool, json!({"status": "reported", "source": "agy usage", "windows": windows})));
        }
    }
    out
}

/// `grok usage --json`: the single Grok Build usage window and pay-as-you-go state.
///
/// Returns `None` unless `status == "ok"` and `usedPercent` is a number. Maps `period == "weekly"` (or a missing
/// `period`) to `seven_day` with unclamped `usedPercent / 100` utilization, since pay-as-you-go can exceed 100%.
pub fn grok_usage(doc: &Value) -> Option<Value> {
    if doc.get("status").and_then(Value::as_str) != Some("ok") {
        return None;
    }
    let used_percent = doc.get("usedPercent").and_then(Value::as_f64)?;
    let window = match doc.get("period").and_then(Value::as_str).filter(|p| !p.is_empty()) {
        Some("weekly") | None => "seven_day",
        Some(other) => other,
    };
    let resets = doc
        .get("resetsAt")
        .and_then(Value::as_str)
        .and_then(iso_utc)
        .map_or(Value::Null, |ts| json!(ts));
    let mut windows = Map::new();
    windows.insert(
        window.to_owned(),
        json!({"utilization": used_percent / 100.0, "resets_at": resets}),
    );

    let plan = doc.get("plan").cloned().unwrap_or(Value::Null);
    let payg = doc.get("payAsYouGo").or_else(|| doc.get("pay_as_you_go"));
    let mode = payg.and_then(|p| p.get("mode")).cloned().unwrap_or(Value::Null);
    let used_cents = payg
        .and_then(|p| p.get("usedCents").or_else(|| p.get("used_cents")))
        .cloned()
        .unwrap_or(Value::Null);

    Some(json!({
        "status": "reported",
        "source": "grok usage",
        "plan": plan,
        "pay_as_you_go": {
            "mode": mode,
            "used_cents": used_cents,
        },
        "windows": windows,
    }))
}

/// `GET https://ollama.com/api/balance`, both shapes.
///
/// Current Pro: `included.balance_usd` of `included.allowance_usd` for `included.period`; stored as the `month`
/// window. Legacy Pro (not switched yet): `session` and `weekly` `remaining_percent`; stored as `five_hour` and
/// `seven_day`. A document with neither is `None`: an unknown shape is not an empty balance.
pub fn ollama_balance(doc: &Value) -> Option<Value> {
    let mut windows = Map::new();
    if let Some(included) = doc.get("included") {
        let balance = included.get("balance_usd").and_then(Value::as_f64);
        let allowance = included.get("allowance_usd").and_then(Value::as_f64).filter(|a| *a > 0.0);
        if let (Some(balance), Some(allowance)) = (balance, allowance) {
            windows.insert(
                "month".into(),
                json!({"utilization": (1.0 - balance / allowance).clamp(0.0, 1.0), "resets_at": Value::Null,
                       "balance_usd": balance, "allowance_usd": allowance}),
            );
        }
    }
    for (key, window) in [("session", "five_hour"), ("weekly", "seven_day")] {
        if let Some(pct) = doc.pointer(&format!("/{key}/remaining_percent")).and_then(Value::as_f64) {
            windows.insert(
                window.into(),
                json!({"utilization": (1.0 - pct / 100.0).clamp(0.0, 1.0), "resets_at": Value::Null}),
            );
        }
    }
    (!windows.is_empty()).then(|| json!({"status": "reported", "source": "ollama balance", "windows": windows}))
}

/// Claude Code's status-line document (relay, decision 14): `rate_limits.five_hour` / `seven_day` carry
/// `used_percentage` (0–100) and `resets_at` (unix seconds). Stored under those window names, the ones the stream
/// parser uses. `rate_limits` appears only for subscribers and only after the session's first response, and each
/// window may be absent: a document without one is `None`, never an empty pool.
pub fn claude_statusline(doc: &Value) -> Option<Value> {
    let limits = doc.get("rate_limits")?.as_object()?;
    let mut windows = Map::new();
    for name in ["five_hour", "seven_day"] {
        let Some(window) = limits.get(name) else { continue };
        let Some(pct) = window.get("used_percentage").and_then(Value::as_f64).filter(|p| p.is_finite()) else {
            continue;
        };
        let resets = window.get("resets_at").and_then(Value::as_f64).filter(|t| *t > 0.0);
        windows.insert(name.into(), json!({"utilization": (pct / 100.0).clamp(0.0, 1.0), "resets_at": resets}));
    }
    (!windows.is_empty()).then(|| json!({"status": "reported", "source": "claude status line", "windows": windows}))
}

/// `YYYY-MM-DDTHH:MM:SS[.frac]Z` as unix seconds. Offsets other than `Z` are not parsed.
pub fn iso_utc(text: &str) -> Option<f64> {
    let text = text.strip_suffix('Z')?;
    let (date, time) = text.split_once('T')?;
    let mut d = date.split('-').map(|p| p.parse::<i64>().ok());
    let (y, m, day) = (d.next()??, d.next()??, d.next()??);
    let mut t = time.split(':');
    let (h, min) = (t.next()?.parse::<i64>().ok()?, t.next()?.parse::<i64>().ok()?);
    let sec = t.next()?.parse::<f64>().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&day) {
        return None;
    }
    // Howard Hinnant's days_from_civil.
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some((days * 86_400 + h * 3600 + min * 60) as f64 + sec)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_times_read_as_unix_seconds() {
        assert_eq!(iso_utc("1970-01-01T00:00:00Z"), Some(0.0));
        assert_eq!(iso_utc("2026-12-13T17:55:20Z"), Some(1_797_184_520.0));
        assert_eq!(iso_utc("2026-12-13T17:55:20+01:00"), None);
    }

    #[test]
    fn a_legacy_balance_is_not_read_as_dollars() {
        let legacy = json!({"session": {"remaining_percent": 75.0}, "weekly": {"remaining_percent": 40.0}});
        let quota = ollama_balance(&legacy).unwrap();
        assert_eq!(quota["windows"]["five_hour"]["utilization"], 0.25);
        assert_eq!(quota["windows"]["seven_day"]["utilization"], 0.6);
        assert!(quota["windows"].get("month").is_none());
        let current = json!({"included": {"balance_usd": 45.0, "allowance_usd": 60.0, "period": "month"}});
        assert_eq!(ollama_balance(&current).unwrap()["windows"]["month"]["utilization"], 0.25);
        assert!(ollama_balance(&json!({"error": "unauthorized"})).is_none());
    }

    #[test]
    fn the_status_line_names_only_the_windows_it_carries() {
        let doc = json!({"rate_limits": {"five_hour": {"used_percentage": 72.5, "resets_at": 1_900_000_000},
                                          "spend_limit": {"used_percentage": 10.0}}});
        let quota = claude_statusline(&doc).unwrap();
        assert_eq!(quota["windows"]["five_hour"]["utilization"], 0.725);
        assert_eq!(quota["windows"]["five_hour"]["resets_at"], 1_900_000_000.0);
        assert!(quota["windows"].get("seven_day").is_none(), "absent stays absent");
        assert!(quota["windows"].get("spend_limit").is_none(), "a gateway spend limit is not a Pro window");
        assert!(claude_statusline(&json!({"model": {"id": "claude-opus-5-5"}})).is_none(), "before the first response");
        assert!(claude_statusline(&json!({"rate_limits": {}})).is_none());
    }
}
