//! `show`, `export`, and `evolve` inspection/utility subcommands for `cordata-run`.

use std::path::PathBuf;

use cordata_evolve::evolution::{EvolutionConfig, EvolutionTarget, run_evolution_cycle};
use cordata_orchestrator::machine;
use cordata_orchestrator::plan::Plan;
use cordata_quota::Ledger;
use serde_json::{Value, json};

use crate::cli::cordata_home;
use crate::display::usage_table;
use crate::local_time;

pub fn show_cmd(run_id: &str, as_json: bool, step: Option<&str>, attempt: Option<usize>, follow: bool, timeline: bool) -> i32 {
    if timeline {
        return show_timeline(run_id, as_json);
    }
    if let Some(step_id) = step {
        return show_step_tape(run_id, step_id, attempt, follow, as_json);
    }
    let Ok(ledger) = Ledger::open_default(Vec::new()) else {
        eprintln!("cannot open the ledger");
        return 2;
    };
    let Some(record) = machine::load(ledger.store(), run_id) else {
        eprintln!("no run {run_id}");
        return 2;
    };
    if as_json {
        println!("{}", serde_json::to_string_pretty(&record.to_json()).expect("serializes"));
        return 0;
    }
    println!("{}  {}  {}", record.run_id, record.state, record.goal);
    if !record.reason.is_empty() {
        println!("reason: {}", record.reason);
    }
    for w in &record.warnings {
        println!("warning: {w}");
    }
    println!();
    if let Some(research) = &record.research {
        println!("Research: {} verified finding(s)\n", research.get("findings").and_then(Value::as_array).map_or(0, Vec::len));
    }
    if let Some(plan) = record.plan.as_ref().and_then(|p| Plan::from_json(p).ok()) {
        println!("{}", plan_text(&plan));
    }
    for entry in &record.history {
        println!("  {} {}", local_time(entry.get("ts").and_then(Value::as_f64).unwrap_or(0.0), "%H:%M:%S"), entry.get("state").and_then(Value::as_str).unwrap_or(""));
    }
    if let Some(audit) = &record.audit {
        let verdict = audit.get("verdict").and_then(Value::as_str).filter(|v| !v.is_empty()).map(|v| match v {
            "accept (deterministic checks)" | "accept(tier1)" => "accepted on the deterministic checks".to_owned(),
            other => format!("verdict {other}"),
        });
        println!("\nAudit: {}{}", if audit.get("tier1_ok").and_then(Value::as_bool).unwrap_or(false) { "passed" } else { "failed" }, verdict.map_or(String::new(), |v| format!(", {v}")));
        for failure in audit.get("failures").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
            println!("  - {}", failure.lines().next().unwrap_or(""));
        }
    }
    println!("\nConformance rounds: {}", record.rounds);
    if !record.usage.is_empty() {
        println!("\nUsage:");
        for line in usage_table(&record.usage) {
            println!("{line}");
        }
    }
    0
}

/// The plan for a terminal: no Mermaid, no Markdown callouts. One line per step (`1. s1 name · low · scope a, b ·
/// depends on — · worker · status`), its expected behavior under it, then the criteria. `plan.md` keeps `render()`.
pub fn plan_text(plan: &Plan) -> String {
    let mut out = vec![format!("Plan (v{}): {}", plan.version, plan.goal)];
    for (i, step) in plan.steps.iter().enumerate() {
        let scope = if step.file_scope.is_empty() { "—".to_owned() } else { step.file_scope.join(", ") };
        let deps = if step.depends_on.is_empty() { "—".to_owned() } else { step.depends_on.join(", ") };
        let worker = step.worker.as_deref().map_or(String::new(), |w| format!(" · {w}"));
        out.push(format!("  {}. {} {} · {} · scope {scope} · depends on {deps}{worker} · {}", i + 1, step.step_id, step.name, step.complexity, step.status));
        let behavior = if step.behavior.is_empty() { &step.description } else { &step.behavior };
        if !behavior.is_empty() {
            out.push(format!("       {}", behavior.lines().next().unwrap_or("")));
        }
    }
    if !plan.acceptance_criteria.is_empty() {
        out.push("Done when:".into());
        for c in &plan.acceptance_criteria {
            out.push(format!("  {} ({}) {}", c.id, c.kind, c.description));
        }
    }
    out.join("\n")
}

pub fn show_step_tape(run_id: &str, step_id: &str, attempt: Option<usize>, follow: bool, as_json: bool) -> i32 {
    let home = cordata_home(&harness_security::env::vars());
    let art_dir = machine::artifacts_dir(&home, run_id);
    let path = cordata_orchestrator::tape::tape_path(&art_dir, step_id, attempt);
    if !path.exists() && !follow {
        eprintln!("no tape found for step {step_id} in run {run_id} at {}", path.display());
        return 2;
    }

    if !follow {
        match cordata_orchestrator::tape::read_tape(&path) {
            Ok(events) => {
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&events).unwrap());
                } else {
                    for ev in &events {
                        print_tape_event(ev);
                    }
                }
                0
            }
            Err(e) => {
                eprintln!("error reading tape: {e}");
                2
            }
        }
    } else {
        use std::io::{BufRead, BufReader, Seek, SeekFrom};
        let load_state = || store_sqlite::SqliteStore::open_default().ok().and_then(|s| machine::load(&s, run_id));
        let Some(record) = load_state() else {
            eprintln!("no run {run_id}");
            return 2;
        };
        // A mistyped step would be waited on forever: say which steps there are instead.
        if let Some(plan) = record.plan.as_ref().and_then(|p| Plan::from_json(p).ok())
            && !plan.steps.iter().any(|s| s.step_id == step_id)
        {
            let ids: Vec<&str> = plan.steps.iter().map(|s| s.step_id.as_str()).collect();
            eprintln!("no step {step_id} in {run_id}; steps: {}", ids.join(", "));
            return 2;
        }
        let mut pos = 0u64;
        let mut finished = false;
        let mut quiet_since_stop = 0;
        println!("== Tailing step {step_id} (run {run_id}) ==");
        while !finished {
            let before = pos;
            if path.exists()
                && let Ok(mut file) = std::fs::File::open(&path)
            {
                let _ = file.seek(SeekFrom::Start(pos));
                let mut reader = BufReader::new(file);
                let mut line = String::new();
                while let Ok(n) = reader.read_line(&mut line) {
                    if n == 0 {
                        break;
                    }
                    pos += n as u64;
                    if let Ok(val) = serde_json::from_str::<Value>(&line) {
                        if as_json {
                            println!("{}", line.trim());
                        } else {
                            print_tape_event(&val);
                        }
                        if val.get("kind").and_then(Value::as_str) == Some("result") {
                            finished = true;
                            break;
                        }
                    }
                    line.clear();
                }
            }
            if !finished {
                // A run that stopped without this step writing its result: stop following after a last quiet look.
                let stopped = load_state().is_none_or(|r| crate::detach::stopped(&r.state));
                quiet_since_stop = if stopped && pos == before { quiet_since_stop + 1 } else { 0 };
                if quiet_since_stop >= 3 {
                    println!("== {run_id} stopped; step {step_id} wrote no result ==");
                    return 1;
                }
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
        }
        0
    }
}

fn print_tape_event(ev: &Value) {
    let kind = ev.get("kind").and_then(Value::as_str).unwrap_or("event");
    let ts = ev.get("at").and_then(Value::as_f64).unwrap_or(0.0);
    let time_str = local_time(ts, "%H:%M:%S");
    let payload = ev.get("payload").unwrap_or(&Value::Null);

    match kind {
        "prompt" => {
            let role = payload.get("role").and_then(Value::as_str).unwrap_or("worker");
            let model = payload.get("model").and_then(Value::as_str).unwrap_or("default");
            println!("{time_str} [prompt] role={role} model={model}");
        }
        "tool_use" => {
            let tool = payload.get("tool").or_else(|| payload.get("name")).and_then(Value::as_str).unwrap_or("tool");
            let args = payload.get("args").or_else(|| payload.get("input")).unwrap_or(&Value::Null);
            println!("{time_str} [tool_use] {tool}: {args}");
        }
        "text" => {
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            for line in text.lines() {
                println!("{time_str} [text] {line}");
            }
        }
        "progress" => {
            println!("{time_str} [progress] {payload}");
        }
        "result" => {
            let status = payload.get("status").and_then(Value::as_str).unwrap_or("unknown");
            let cost = payload.get("cost_usd").and_then(Value::as_f64).unwrap_or(0.0);
            let in_tok = payload.get("tokens_in").and_then(Value::as_i64).unwrap_or(0);
            let out_tok = payload.get("tokens_out").and_then(Value::as_i64).unwrap_or(0);
            println!("{time_str} [result] status={status} in={in_tok} out={out_tok} cost=${cost:.4}");
        }
        "omitted" => {
            let count = ev.get("omitted_count").and_then(Value::as_i64).unwrap_or(0);
            println!("{time_str} ... [omitted {count} intermediate lines] ...");
        }
        other => {
            println!("{time_str} [{other}] {payload}");
        }
    }
}

pub fn show_timeline(run_id: &str, as_json: bool) -> i32 {
    let home = cordata_home(&harness_security::env::vars());
    let art_dir = machine::artifacts_dir(&home, run_id);
    let steps_dir = art_dir.join("steps");
    let trace_id = cordata_orchestrator::tape::trace_id_for_run(run_id);
    let mut spans = Vec::new();

    spans.push(json!({
        "name": "invoke_agent",
        "span_id": trace_id[..16].to_string(),
        "trace_id": trace_id,
        "parent_span_id": null,
        "kind": "agent",
    }));

    if let Ok(entries) = std::fs::read_dir(&steps_dir) {
        let mut sorted_entries: Vec<_> = entries.flatten().collect();
        sorted_entries.sort_by_key(|e| e.file_name());
        for entry in sorted_entries {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("ndjson")
                && let Ok(events) = cordata_orchestrator::tape::read_tape(&path)
                && let Some(first) = events.first()
            {
                let step_id = first.get("step_id").and_then(Value::as_str).unwrap_or("step");
                let attempt = first.get("attempt").and_then(Value::as_i64).unwrap_or(1);
                let span_id = first.get("span_id").and_then(Value::as_str).unwrap_or("").to_string();
                let start_at = first.get("at").and_then(Value::as_f64).unwrap_or(0.0);
                let last = events.last().unwrap_or(first);
                let end_at = last.get("at").and_then(Value::as_f64).unwrap_or(start_at);
                let dur = (end_at - start_at).max(0.0);
                let status = last.get("payload").and_then(|p| p.get("status")).and_then(Value::as_str).unwrap_or("completed");

                spans.push(json!({
                    "name": format!("step:{step_id}:attempt_{attempt}"),
                    "span_id": span_id,
                    "trace_id": trace_id,
                    "parent_span_id": trace_id[..16].to_string(),
                    "duration_s": (dur * 100.0).round() / 100.0,
                    "status": status,
                    "event_count": events.len(),
                }));
            }
        }
    }

    if as_json {
        println!("{}", serde_json::to_string_pretty(&spans).unwrap());
        return 0;
    }

    println!("Timeline for run {run_id} (trace: {trace_id}):");
    println!("  [0.00s] ◉ invoke_agent");
    for span in &spans[1..] {
        let name = span.get("name").and_then(Value::as_str).unwrap_or("");
        let dur = span.get("duration_s").and_then(Value::as_f64).unwrap_or(0.0);
        let status = span.get("status").and_then(Value::as_str).unwrap_or("");
        let count = span.get("event_count").and_then(Value::as_i64).unwrap_or(0);
        println!("    ├─ ▷ {name:<24} ({dur:5.2}s) [{status}] {count} events");
    }
    0
}

pub fn export_cmd(run_id: &str, _otlp: bool) -> i32 {
    let home = cordata_home(&harness_security::env::vars());
    let art_dir = machine::artifacts_dir(&home, run_id);
    let trace_id = cordata_orchestrator::tape::trace_id_for_run(run_id);
    let root_span_id = trace_id[..16].to_string();

    let mut otlp_spans = Vec::new();
    otlp_spans.push(json!({
        "traceId": trace_id,
        "spanId": root_span_id,
        "name": "invoke_agent",
        "kind": 1,
        "attributes": [
            {"key": "gen_ai.system", "value": {"stringValue": "cordata"}},
            {"key": "gen_ai.operation.name", "value": {"stringValue": "orchestrator_run"}},
        ]
    }));

    let steps_dir = art_dir.join("steps");
    if let Ok(entries) = std::fs::read_dir(&steps_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("ndjson")
                && let Ok(events) = cordata_orchestrator::tape::read_tape(&path)
            {
                for ev in events {
                    let kind = ev.get("kind").and_then(Value::as_str).unwrap_or("");
                    let span_id = ev.get("span_id").and_then(Value::as_str).unwrap_or(&root_span_id);
                    if matches!(kind, "tool_use" | "result" | "prompt") {
                        otlp_spans.push(json!({
                            "traceId": trace_id,
                            "spanId": span_id,
                            "parentSpanId": root_span_id,
                            "name": format!("execute_{kind}"),
                            "kind": 3,
                            "attributes": [
                                {"key": "gen_ai.system", "value": {"stringValue": "cordata"}},
                                {"key": "gen_ai.event.kind", "value": {"stringValue": kind}},
                            ]
                        }));
                    }
                }
            }
        }
    }

    let otlp = json!({
        "resourceSpans": [{
            "resource": {
                "attributes": [
                    {"key": "service.name", "value": {"stringValue": "cordata"}}
                ]
            },
            "scopeSpans": [{
                "scope": {"name": "cordata-orchestrator", "version": "0.5.0"},
                "spans": otlp_spans
            }]
        }]
    });
    println!("{}", serde_json::to_string_pretty(&otlp).unwrap());
    0
}

#[allow(clippy::too_many_arguments)]
pub fn evolve_cmd(target: &str, threshold: f64, dry_run: bool, as_json: bool, cwd: Option<PathBuf>, mutate_cmd: Option<String>, propose: Option<String>, propose_usd: f64, propose_workers: Option<String>) -> i32 {
    let target: EvolutionTarget = target.parse().unwrap_or(EvolutionTarget::Repomap);
    let project_root = cwd.unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let config = EvolutionConfig {
        target,
        threshold,
        dry_run,
        project_root,
        mutate_cmd,
        propose: propose.and_then(|d| {
            let exe = std::env::current_exe().ok()?;
            Some(cordata_evolve::evolution::ModelProposal { exe, direction: (!d.trim().is_empty()).then_some(d), max_usd: propose_usd, workers: propose_workers.clone() })
        }),
    };
    if !as_json {
        println!("Cordata Recursive Self-Improvement Engine (RSI)");
        println!("Target: {} · Threshold: {:+.4} · Dry run: {}\n", config.target, config.threshold, config.dry_run);
    }

    match run_evolution_cycle(config) {
        Ok(report) => {
            if as_json {
                println!("{}", serde_json::to_string_pretty(&report).unwrap_or_default());
                return if report.promoted { 0 } else { 1 };
            }
            println!("Baseline Fitness:  {:.4} ({})", report.baseline_fitness.primary, report.baseline_fitness.details);
            if let Some(cand) = &report.candidate_fitness {
                println!("Candidate Fitness: {:.4} ({})", cand.primary, cand.details);
                println!("Delta Fitness:     {:+.4} (latency: {:.1}ms)", report.delta_fitness, cand.latency_ms);
            }
            println!("\nChecks:");
            for gate in &report.gates {
                let mark = if gate.passed { "✓ PASS" } else { "✗ FAIL" };
                println!("  Gate {}: {:<30} [{}] — {}", gate.gate_number, gate.name, mark, gate.output);
            }
            println!();
            if report.promoted {
                println!("Promoted: the change passed all four checks and improved fitness by {:+.4}.", report.delta_fitness);
                0
            } else {
                println!("Not promoted: the change did not pass all four checks (builds, tests pass, evaluator untouched, fitness up), or this was a dry run.");
                1
            }
        }
        Err(e) => {
            eprintln!("Evolution cycle error: {e}");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_terminal_plan_has_no_mermaid() {
        let plan = Plan::from_json(&json!({"plan_id": "p", "goal": "add retries", "version": 1,
            "acceptance_criteria": [{"id": "c1", "type": "test", "description": "cargo test passes"}],
            "steps": [{"step_id": "s1", "name": "Retry loop", "description": "d", "file_scope": ["src/http.rs"], "status": "pending", "complexity": "low",
                       "behavior": "a failed request is tried three times"}]})).unwrap();
        let text = plan_text(&plan);
        assert!(text.contains("  1. s1 Retry loop · low · scope src/http.rs · depends on — · pending"), "{text}");
        assert!(text.contains("a failed request is tried three times") && text.contains("c1 (test) cargo test passes"), "{text}");
        assert!(!text.contains("mermaid") && !text.contains("[!NOTE]") && !text.contains("-->"), "{text}");
    }

    #[test]
    fn show_step_tape_and_timeline_read_from_tape() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let run_id = "run-tape-test";
        let art_dir = machine::artifacts_dir(home, run_id);
        let tape = cordata_orchestrator::tape::StepTape::new(&art_dir, run_id, "s1", 1, None, None);
        tape.record_prompt("Build feature", "t1", Some("claude"), "execute");
        tape.record_worker_event("tool_use", &json!({"tool": "read_file", "path": "main.rs"}));
        tape.record_result("completed", &json!({"cost_usd": 0.01, "tokens_in": 100, "tokens_out": 50}));

        let tape_path = cordata_orchestrator::tape::tape_path(&art_dir, "s1", Some(1));
        assert!(tape_path.exists());
        let events = cordata_orchestrator::tape::read_tape(&tape_path).unwrap();
        assert_eq!(events.len(), 3);
    }
}
