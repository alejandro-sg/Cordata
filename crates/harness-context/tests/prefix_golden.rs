//! Byte-stable prefix golden test (harness RFC M5, T4, B9).
//!
//! Verifies that:
//! 1. Static prefix + frozen micro-skills + monotone registry-ordered tool schemas produce a byte-identical prefix
//!    across rounds while volatile tail context (clock, git status, repo-map slice, running tasks) changes.
//! 2. `PrefixTracker` feeds `ContextMetrics`, keeping prefix breaks at most 1 over a scripted multi-turn session.

use std::collections::BTreeSet;
use std::path::Path;

use harness_context::cache_align::{PrefixTracker, layout};
use harness_context::microskills::{MicroSkills, SkillCategory};
use harness_context::toolprune::{ToolDefinition, ToolPruner};
use harness_context::{ContextMetrics, Profile};
use harness_protocol::{TokenUsage, ToolKind};
use serde_json::json;

const STATIC_PREFIX: &str = "You are Cordata, a coding agent running in the user's terminal. Answer concisely.";

fn catalog() -> Vec<ToolDefinition> {
    let tool = |name: &str, kind: ToolKind, params: &[&str]| {
        let properties: serde_json::Map<_, _> = params.iter().map(|p| ((*p).to_owned(), json!({"type": "string"}))).collect();
        ToolDefinition {
            name: name.into(),
            kind,
            description: format!("Tool {name}"),
            schema: json!({"type": "object", "properties": properties, "required": params}),
        }
    };
    vec![
        tool("read_file", ToolKind::Read, &["path"]),
        tool("edit_file", ToolKind::Edit, &["path", "target", "replacement"]),
        tool("run_command", ToolKind::Execute, &["cmd"]),
        tool("code_search", ToolKind::Search, &["pattern"]),
        tool("code_outline", ToolKind::Read, &["path"]),
        tool("code_map", ToolKind::Search, &["query"]),
    ]
}

#[test]
fn static_prefix_and_frozen_skills_stay_byte_identical_across_volatile_updates() {
    let repo = Path::new("/repo/app");
    let mut skills = MicroSkills::default();
    skills.record(repo, SkillCategory::Test, "cargo test", "use `cargo test --offline`", 10);
    let frozen_skills = skills.render(repo, "run cargo test", 6);

    // Mutating skills mid-session must not affect the frozen prompt captured at prompt 1.
    skills.record(repo, SkillCategory::Lint, "clippy", "run `cargo clippy`", 20);

    let r1 = layout(STATIC_PREFIX, &frozen_skills, &["time: 12:00:01".into(), "git: clean".into(), "map: src/lib.rs".into()]);
    let r2 = layout(STATIC_PREFIX, &frozen_skills, &["time: 12:04:59".into(), "git: 2 modified".into(), "map: src/main.rs".into()]);

    const GOLDEN_SYSTEM: &str = concat!(
        "You are Cordata, a coding agent running in the user's terminal. Answer concisely.\n\n",
        "Known facts about this repository (learned in earlier sessions):\n",
        "- [Test] use `cargo test --offline`"
    );

    assert_eq!(r1.system, GOLDEN_SYSTEM);
    assert_eq!(r1.system.as_bytes(), r2.system.as_bytes(), "prefix bytes must stay identical");
    assert_ne!(r1.tail, r2.tail, "volatile data belongs in the tail");
    assert!(r1.tail.starts_with("<context>\n") && r1.tail.ends_with("\n</context>"));
}

#[test]
fn scripted_session_has_at_most_one_prefix_break_and_surfaces_metrics() {
    let repo = Path::new("/repo/app");
    let profile = Profile::for_model("claude-sonnet-5-5");
    let all_tools = catalog();
    let pruner = ToolPruner::default();
    let mut active = BTreeSet::new();
    let mut tracker = PrefixTracker::default();
    let mut metrics = ContextMetrics::new();

    // Turn 1 (3 rounds): core tools only, changing volatile tail every round -> 0 breaks.
    // Turn 2 (2 rounds): asks for architecture map -> pulls in `code_map` monotonically -> 1 break on round 0 of turn 2, 0 after.
    let prompts = [
        ("fix the bug in src/lib.rs", 3usize),
        ("show the architecture map of the module", 2usize),
    ];

    let mut seen_prefixes: Vec<(String, String)> = Vec::new();
    for (turn_idx, (prompt, rounds)) in prompts.iter().enumerate() {
        let picked: Vec<String> = pruner
            .select_tools(repo, prompt, &all_tools, &profile)
            .into_iter()
            .map(|t| t.name.clone())
            .collect();
        active.extend(picked);
        let selected: Vec<&ToolDefinition> = all_tools.iter().filter(|t| active.contains(&t.name)).collect();
        let tools_json = serde_json::to_string(
            &selected
                .iter()
                .map(|t| json!({"name": t.name, "description": t.description, "schema": t.schema}))
                .collect::<Vec<_>>(),
        )
        .unwrap();

        for round_idx in 0..*rounds {
            let shaped = layout(
                STATIC_PREFIX,
                &[],
                &[format!("turn={turn_idx} round={round_idx}"), format!("dirty={round_idx}")],
            );
            tracker.observe(&shaped.system, &tools_json);
            metrics.record_prefix(&tracker);
            metrics.record_usage(TokenUsage {
                input: 1_000 + (round_idx as u64) * 200,
                output: 100,
                cached: if turn_idx == 0 && round_idx == 0 { 0 } else { 800 },
            });
            seen_prefixes.push((shaped.system, tools_json.clone()));
        }
    }

    // Golden byte-equality within Turn 1 and within Turn 2.
    assert_eq!(seen_prefixes[0], seen_prefixes[1]);
    assert_eq!(seen_prefixes[1], seen_prefixes[2]);
    assert_eq!(seen_prefixes[3], seen_prefixes[4]);

    // M5 golden gate: at most 1 prefix break across the scripted session, surfaced in ContextMetrics (B9).
    assert_eq!(metrics.prefix_requests, 5);
    assert_eq!(metrics.prefix_breaks, 1);
    assert!(metrics.prefix_breaks <= 1, "prefix broke {} times", metrics.prefix_breaks);
    assert!((metrics.prefix_break_rate() - 0.2).abs() < 1e-9);
    assert!(metrics.cache_hit_rate() > 0.5);
}
