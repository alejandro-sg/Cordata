//! The floor's SHUNT strip: whether this project's hosts have the hook and the MCP server, the Ollama model that
//! answers, and the shunt ledger (reads blocked, Ollama tokens measured, subscription tokens kept out, estimated).
//! Fed by the `shunt` section of `cordata status --json`.

use std::time::{SystemTime, UNIX_EPOCH};

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use serde_json::Value;

use super::dim;

/// What the strip lights when it moved since the last read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Moved {
    pub blocked: u64,
    pub answered: u64,
}

pub fn counts(shunt: &Value) -> (u64, u64) {
    let ledger = &shunt["ledger"];
    let denies = ledger["denies"].as_u64().unwrap_or(0);
    let entries = ledger["entries"].as_u64().unwrap_or(0);
    (denies, entries.saturating_sub(denies))
}

fn on(label: &str, state: &str) -> Vec<Span<'static>> {
    let lit = state != "off";
    vec![
        Span::styled(if lit { "● " } else { "○ " }, Style::new().fg(if lit { Color::Green } else { Color::DarkGray })),
        Span::styled(label.to_owned(), Style::new().fg(Color::White).add_modifier(Modifier::BOLD)),
        Span::styled(format!(" {state}   "), if lit { Style::new().fg(Color::Gray) } else { dim() }),
    ]
}

fn k(n: u64) -> String {
    match n {
        n if n >= 1_000_000 => format!("{:.1}M", n as f64 / 1e6),
        n if n >= 10_000 => format!("{:.0}k", n as f64 / 1e3),
        n if n >= 1_000 => format!("{:.1}k", n as f64 / 1e3),
        n => n.to_string(),
    }
}

fn meter(label: &str, value: String, color: Color) -> Vec<Span<'static>> {
    vec![
        Span::styled(format!("{label} "), dim()),
        Span::styled(value, Style::new().fg(color).add_modifier(Modifier::BOLD)),
        Span::raw("   "),
    ]
}

fn clock(ts: f64) -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
    let ago = (now - ts).max(0.0);
    match ago {
        a if a < 60.0 => format!("{:.0}s", a),
        a if a < 3600.0 => format!("{:.0}m", a / 60.0),
        a if a < 86_400.0 => format!("{:.0}h", a / 3600.0),
        a => format!("{:.0}d", a / 86_400.0),
    }
}

/// Three lines: hosts and model, the ledger's meters, and the latest entries.
pub fn lines(shunt: Option<&Value>, moved: Option<Moved>) -> Vec<Vec<Span<'static>>> {
    let Some(shunt) = shunt.filter(|s| s.is_object()) else {
        return vec![vec![Span::styled("no shunt state in status (an older cordata-run?)", dim())]];
    };
    let hook = |h: &str| shunt["hooks"][h].as_str().unwrap_or("off").to_owned();
    let mut first = Vec::new();
    first.extend(on("claude", &hook("claude")));
    first.extend(on("grok", &hook("grok")));
    first.extend(on("mcp", if shunt["mcp"].as_bool() == Some(true) { ".mcp.json" } else { "off" }));
    first.extend(on("workers", if shunt["orchestrated"].as_bool() == Some(true) { "shunt.enabled" } else { "off" }));
    let model = shunt["backend"].as_str().unwrap_or("");
    let (place, name) = match model.strip_prefix("ollama_cloud::") {
        Some(name) => ("ollama cloud", name),
        None => ("ollama local", model),
    };
    first.push(Span::styled(format!("{place} "), dim()));
    first.push(Span::styled(name.to_owned(), Style::new().fg(Color::Cyan)));
    if let Some(why) = shunt["config_error"].as_str() {
        first.push(Span::styled(format!("  modes.toml: {why}"), Style::new().fg(Color::Red)));
    }

    let ledger = &shunt["ledger"];
    let (blocked, answered) = counts(shunt);
    let n = |key: &str| ledger[key].as_u64().unwrap_or(0);
    let mut second = Vec::new();
    second.extend(meter("BLOCKED", blocked.to_string(), Color::Yellow));
    second.extend(meter("ANSWERED", answered.to_string(), Color::Green));
    second.extend(meter("OLLAMA", format!("{} in · {} out", k(n("worker_input")), k(n("worker_output"))), Color::Cyan));
    second.extend(meter("KEPT OUT ~", format!("{} est", k(n("avoided_est"))), Color::Magenta));
    if let Some(m) = moved {
        let mut bits = Vec::new();
        if m.blocked > 0 {
            bits.push(format!("+{} blocked", m.blocked));
        }
        if m.answered > 0 {
            bits.push(format!("+{} answered", m.answered));
        }
        if !bits.is_empty() {
            second.push(Span::styled(format!("▲ {}", bits.join(" ")), Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD)));
        }
    }

    let recent = ledger["recent"].as_array().cloned().unwrap_or_default();
    let third = if recent.is_empty() {
        vec![Span::styled("no shunt activity yet", dim())]
    } else {
        let mut line = vec![Span::styled("latest ", dim())];
        for (i, e) in recent.iter().enumerate() {
            if i > 0 {
                line.push(Span::styled(" · ", dim()));
            }
            let kind = e["kind"].as_str().unwrap_or("?");
            let host = e["host"].as_str().map(|h| format!(" {h}")).unwrap_or_default();
            let (word, color) = if kind == "deny" { ("⛔ blocked", Color::Yellow) } else { ("✓", Color::Green) };
            line.push(Span::styled(format!("{} ", clock(e["ts"].as_f64().unwrap_or(0.0))), dim()));
            line.push(Span::styled(word.to_owned(), Style::new().fg(color)));
            if kind != "deny" {
                line.push(Span::styled(format!(" {kind}"), Style::new().fg(Color::Gray)));
            }
            line.push(Span::styled(host, Style::new().fg(Color::Gray)));
        }
        line
    };
    vec![first, second, third]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(lines: &[Vec<Span<'static>>]) -> String {
        lines.iter().map(|l| l.iter().map(|s| s.content.to_string()).collect::<String>()).collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn the_strip_states_hosts_model_and_the_ledger() {
        let shunt = serde_json::json!({
            "hooks": {"claude": "project", "grok": "off"}, "mcp": true, "orchestrated": false,
            "backend": "ollama_cloud::deepseek-v4.1-flash",
            "ledger": {"entries": 3, "denies": 2, "worker_input": 52338, "worker_output": 579, "avoided_est": 60133,
                       "recent": [{"ts": 1.0, "kind": "reader", "host": null}, {"ts": 1.0, "kind": "deny", "host": "claude"}]}
        });
        let out = text(&lines(Some(&shunt), Some(Moved { blocked: 1, answered: 0 })));
        for needle in ["● claude project", "○ grok off", "mcp .mcp.json", "ollama cloud deepseek-v4.1-flash", "BLOCKED 2", "ANSWERED 1",
                       "OLLAMA 52k in · 579 out", "60k est", "▲ +1 blocked", "⛔ blocked claude", "✓ reader"] {
            assert!(out.contains(needle), "missing {needle} in\n{out}");
        }
        assert!(text(&lines(None, None)).contains("no shunt state"));
    }
}
