//! The 34 hook cases of Spotify's shunt (`spotify/portal-ai-plugins` at `aa252eb`, `plugins/shunt/evals/`,
//! Apache-2.0), ported as a table of [`Decision`]s, plus the cases Cordata adds.
//!
//! Each row keeps Spotify's expected decision next to Cordata's. They differ in two places, on purpose:
//! * `head -100 large.txt` (Bash #5): Spotify blocks; Cordata allows, because the count bounds the read to 100 lines.
//! * Read #13 and #14 (`offset: 0`, `limit: 0`) agree, but Spotify calls them a known bypass. In Cordata any `offset`
//!   or `limit` is the targeted-read exemption, which the deny reason tells the model to use.
//!
//! Bash #17 (`head -n 5`) agrees for a different reason: Spotify's parser took `5` as the file; Cordata reads the count.
//! The 17 transport cases are not ported: they assert `aika.sh` argv behavior, which the shunt does not share.

use std::collections::HashMap;

use serde_json::{Value, json};

use super::*;

const SPOTIFY_LINES: usize = 350;

struct Case {
    set: &'static str,
    id: u32,
    name: &'static str,
    tool: &'static str,
    input: Value,
    /// Lines of the fixture file at `{{FIXTURES}}/...`, or `None` when the case has no fixture.
    lines: Option<usize>,
    /// `SHUNT_MIN_LINES`.
    env: Option<&'static str>,
    spotify: &'static str,
    cordata: &'static str,
}

fn f(name: &str) -> String {
    format!("/fx/{name}")
}

fn read(id: u32, name: &'static str, input: Value, lines: Option<usize>, env: Option<&'static str>, both: &'static str) -> Case {
    Case { set: "read", id, name, tool: "Read", input, lines, env, spotify: both, cordata: both }
}

fn bash(id: u32, name: &'static str, command: String, lines: Option<usize>, spotify: &'static str, cordata: &'static str) -> Case {
    Case { set: "bash", id, name, tool: "Bash", input: json!({"command": command}), lines, env: None, spotify, cordata }
}

fn cases() -> Vec<Case> {
    let fp = |n: &str| json!({"file_path": f(n)});
    vec![
        read(1, "small-file", fp("small.txt"), Some(100), None, "allow"),
        read(2, "boundary-exact-350", fp("boundary.txt"), Some(350), None, "allow"),
        read(3, "just-over-threshold", fp("over.txt"), Some(351), None, "block"),
        read(4, "large-file", fp("large.txt"), Some(1200), None, "block"),
        read(5, "very-large-file", fp("huge.txt"), Some(5000), None, "block"),
        read(6, "empty-file", fp("empty.txt"), Some(0), None, "allow"),
        read(7, "targeted-read-offset", json!({"file_path": f("large.txt"), "offset": 100}), Some(1200), None, "allow"),
        read(8, "targeted-read-limit", json!({"file_path": f("large.txt"), "limit": 50}), Some(1200), None, "allow"),
        read(9, "targeted-read-both", json!({"file_path": f("large.txt"), "offset": 100, "limit": 50}), Some(1200), None, "allow"),
        read(10, "nonexistent-file", json!({"file_path": "/tmp/shunt-does-not-exist.txt"}), None, None, "allow"),
        read(11, "empty-filepath", json!({"file_path": ""}), None, None, "allow"),
        read(12, "missing-filepath-field", json!({}), None, None, "allow"),
        read(13, "offset-zero", json!({"file_path": f("large.txt"), "offset": 0}), Some(1200), None, "allow"),
        read(14, "limit-zero", json!({"file_path": f("large.txt"), "limit": 0}), Some(1200), None, "allow"),
        read(15, "env-override-lower", fp("medium.txt"), Some(250), Some("200"), "block"),
        read(16, "env-override-higher", fp("over.txt"), Some(351), Some("500"), "allow"),
        read(17, "env-non-numeric-fallback", fp("over.txt"), Some(351), Some("abc"), "block"),
        bash(1, "cat-large-file", format!("cat {}", f("large.txt")), Some(800), "block", "block"),
        bash(2, "cat-small-file", format!("cat {}", f("small.txt")), Some(100), "allow", "allow"),
        bash(3, "cat-with-flag", format!("cat -n {}", f("large.txt")), Some(800), "block", "block"),
        bash(4, "head-large-file", format!("head {}", f("large.txt")), Some(800), "block", "block"),
        bash(5, "head-with-count", format!("head -100 {}", f("large.txt")), Some(800), "block", "allow"),
        bash(6, "tail-large-file", format!("tail {}", f("large.txt")), Some(800), "block", "block"),
        bash(7, "less-large-file", format!("less {}", f("large.txt")), Some(800), "block", "block"),
        bash(8, "cat-pipe", format!("cat {} | grep export", f("large.txt")), Some(800), "allow", "allow"),
        bash(9, "cat-redirect", format!("cat {} > /tmp/out.txt", f("large.txt")), Some(800), "allow", "allow"),
        bash(10, "non-read-command", "git status".into(), None, "allow", "allow"),
        bash(11, "grep-command", format!("grep -n 'export' {}", f("large.txt")), Some(800), "allow", "allow"),
        bash(12, "cat-quoted-path", format!("cat \"{}\"", f("large.txt")), Some(800), "block", "block"),
        bash(13, "cat-nonexistent", "cat /tmp/shunt-does-not-exist.txt".into(), None, "allow", "allow"),
        bash(14, "empty-command", String::new(), None, "allow", "allow"),
        Case {
            set: "bash",
            id: 15,
            name: "missing-command-field",
            tool: "Bash",
            input: json!({}),
            lines: None,
            env: None,
            spotify: "allow",
            cordata: "allow",
        },
        bash(16, "more-large-file", format!("more {}", f("large.txt")), Some(800), "block", "block"),
        // Spotify's fixture is null here: the file does not exist for its parser. Cordata reads the count; the file
        // exists and is large, and five lines of it are still allowed.
        bash(17, "head-n-space-count", format!("head -n 5 {}", f("large.txt")), Some(800), "allow", "allow"),
    ]
}

fn decide_case(case: &Case) -> &'static str {
    let policy = Policy { max_lines: Policy::lines_from(case.env, SPOTIFY_LINES), max_bytes: usize::MAX, max_tokens: usize::MAX };
    let files: HashMap<String, usize> = case
        .lines
        .map(|n| {
            let path = case.input.get("file_path").and_then(Value::as_str).map(str::to_owned).unwrap_or_else(|| {
                let cmd = case.input.get("command").and_then(Value::as_str).unwrap_or("");
                cmd.split_whitespace().find(|w| w.contains("/fx/")).unwrap_or("").trim_matches('"').to_owned()
            });
            HashMap::from([(path, n)])
        })
        .unwrap_or_default();
    let event = Event::from_host(&json!({"tool_name": case.tool, "tool_input": case.input}));
    let measure = |p: &str| files.get(p).map(|n| Measurement { bytes: None, lines: Some(*n) });
    match decide(policy, &event, measure, |_| None) {
        Decision::Allow => "allow",
        Decision::Deny { .. } => "block",
    }
}

#[test]
fn spotifys_34_hook_cases() {
    let all = cases();
    assert_eq!(all.len(), 34);
    let mut failures = Vec::new();
    for case in &all {
        let got = decide_case(case);
        if got != case.cordata {
            failures.push(format!("{} #{} {}: got {got}, want {}", case.set, case.id, case.name, case.cordata));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    let differs: Vec<_> = all.iter().filter(|c| c.spotify != c.cordata).map(|c| (c.set, c.id)).collect();
    assert_eq!(differs, [("bash", 5)], "only head -100 differs from Spotify, on purpose");
}

#[test]
fn compound_commands_are_walked_unlike_spotify() {
    let policy = Policy { max_lines: 350, ..Policy::default() };
    let big = |p: &str| (p == "big.rs").then_some(Measurement { bytes: Some(10), lines: Some(900) });
    let deny = |cmd: &str| {
        let e = Event::from_host(&json!({"tool_name": "Bash", "tool_input": {"command": cmd}}));
        matches!(decide(policy, &e, big, |_| None), Decision::Deny { .. })
    };
    assert!(deny("cd src && cat big.rs"), "Spotify only matched a command that begins with cat");
    assert!(deny("cat big.rs 2>/dev/null"), "stderr going away is not the file going away");
    assert!(deny("wc -l < big.rs; cat < big.rs"));
    assert!(!deny("wc -l < big.rs"), "wc prints a count");
    assert!(!deny("cat big.rs | head -20"));
    assert!(deny("tail -n 2000 big.rs"));
    assert!(!deny("tail -n 20 big.rs"));
    assert!(!deny("echo \"cat big.rs\""));
}

#[test]
fn credentials_are_denied_on_every_host_shape() {
    let deny = |doc: Value| matches!(decide(Policy::default(), &Event::from_host(&doc), |_| None, |_| None), Decision::Deny { .. });
    assert!(deny(json!({"tool_name": "Read", "tool_input": {"file_path": "config/.env"}})));
    assert!(deny(json!({"tool_name": "Write", "tool_input": {"file_path": ".env.local"}})));
    assert!(deny(json!({"tool_name": "Bash", "tool_input": {"command": "grep KEY .envrc"}})));
    assert!(deny(json!({"tool_name": "Bash", "tool_input": {"command": "source ~/.ssh/id_rsa"}})));
    assert!(deny(json!({"toolName": "view_file", "toolInput": {"AbsolutePath": "/k/server.pem"}})));
    assert!(!deny(json!({"tool_name": "Bash", "tool_input": {"command": "echo .env is ignored"}})));
    assert!(!deny(json!({"tool_name": "Read", "tool_input": {"file_path": "src/environment.rs"}})));
    assert!(!deny(json!({"tool_name": "Edit", "tool_input": {"file_path": "src/a.rs"}})));
}

#[test]
fn a_deny_carries_the_outline_and_the_way_out_within_budget() {
    let e = Event::from_host(&json!({"tool_name": "Read", "tool_input": {"file_path": "src/lib.rs"}}));
    let size = |_: &str| Some(Measurement { bytes: Some(90_000), lines: Some(3000) });
    let Decision::Deny { reason } = decide(Policy::default(), &e, size, |_| Some("   12  pub fn parse(".into())) else {
        panic!("a 3,000-line read is denied");
    };
    assert!(reason.contains("3000 lines (limit 1200)") && reason.contains("offset and limit") && reason.contains("pub fn parse"));
    let long = decide(Policy::default(), &e, size, |_| Some("x\n".repeat(20_000)));
    let Decision::Deny { reason } = long else { panic!() };
    assert!(reason.len() <= REASON_BUDGET + 32, "{}", reason.len());
}

#[test]
fn the_three_hosts_do_not_share_one_deny_document() {
    let decision = Decision::Deny { reason: "outline".into() };
    let claude = hook(Host::Claude, &decision);
    assert_eq!(claude["hookSpecificOutput"]["hookEventName"], "PreToolUse");
    assert_eq!(claude["hookSpecificOutput"]["permissionDecision"], "deny");
    assert_eq!(claude["hookSpecificOutput"]["permissionDecisionReason"], "outline");
    assert!(claude.get("decision").is_none());
    for host in [Host::Agy, Host::Grok] {
        let doc = hook(host, &decision);
        assert_eq!(doc["decision"], "deny");
        assert_eq!(doc["reason"], "outline");
        assert!(doc.get("hookSpecificOutput").is_none());
        assert!(doc.get("updatedInput").is_none() && doc.get("updatedToolOutput").is_none());
    }
    assert_eq!(hook(Host::Grok, &Decision::Allow), json!({}));
}

#[test]
fn a_line_cap_shrinks_the_bytes_judged() {
    let policy = Policy::default();
    let event = Event::from_host(&json!({"tool_name": "Bash", "tool_input": {"command": "head -n 200 big.log"}}));
    // 5,000 lines, 300,000 bytes: the whole file is over the byte limit, 200 lines of it are not.
    let measure = |_: &str| Some(Measurement { bytes: Some(300_000), lines: Some(5_000) });
    assert_eq!(decide(policy, &event, measure, |_| None), Decision::Allow);
    let whole = Event::from_host(&json!({"tool_name": "Bash", "tool_input": {"command": "cat big.log"}}));
    assert!(matches!(decide(policy, &whole, measure, |_| None), Decision::Deny { .. }));
}
