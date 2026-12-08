//! `cordata review | land | reject RUN`: the hand-off of a finished run, one step each.
//!
//! A run works in the project itself (`--land all` and `--land review` both leave its changes in the working tree; the
//! second only ends in `to_review`). So the run's own work is what changed since its start checkpoint inside its plan's
//! file scopes. `review` shows that diff with each step's worker and result, the failing checks and the cost; `land`
//! commits exactly those files; `reject` puts exactly those files back from the start checkpoint, after the checkpoint
//! store has snapshotted the present, so `reject --undo` can bring them back. Files changed outside the plan's scopes
//! (perhaps the person's own edits) are listed and never touched.

use std::path::Path;

use cordata_orchestrator::machine::{self, RunRecord};
use harness_orchestra::plan::Plan;
use cordata_quota::Ledger;
use harness_checkpoints::{RestoreOptions, Store};
use serde_json::{Value, json};

use crate::cli::cordata_home;

/// The files changed since the run started, split into the run's own (inside a step's file scope) and the rest.
pub fn split(record: &RunRecord, changed: &[String]) -> (Vec<String>, Vec<String>) {
    let scopes: Vec<String> = record
        .plan
        .as_ref()
        .and_then(|p| Plan::from_json(p).ok())
        .map(|plan| plan.steps.into_iter().flat_map(|s| s.file_scope).collect())
        .unwrap_or_default();
    changed.iter().cloned().partition(|f| !scopes.is_empty() && cordata_orchestrator::scope::matches(f, &scopes, &record.cwd))
}

/// The history entry `land` or `reject` left, if one did and no `reject --undo` came after it.
fn handed_off(record: &RunRecord) -> Option<&Value> {
    record
        .history
        .iter()
        .rev()
        .find(|h| ["landed", "rejected", "unrejected"].iter().any(|k| h.get(*k).is_some()))
        .filter(|h| h.get("unrejected").is_none())
}

/// `review`'s text, from what the run recorded and what changed: pure, so it is tested as printed.
pub fn review_text(record: &RunRecord, mine: &[String], others: &[String], stat: &str, cost: Option<f64>) -> String {
    let id = &record.run_id;
    let mut out = vec![format!("{id} · {} · {}", record.state, record.goal)];
    if !record.reason.is_empty() {
        out.push(format!("reason: {}", record.reason));
    }
    if let Some(cp) = &record.start_checkpoint {
        out.push(format!("start checkpoint: {cp}"));
    }
    if let Some(plan) = record.plan.as_ref().and_then(|p| Plan::from_json(p).ok()) {
        out.push(String::new());
        out.push("steps".into());
        for step in &plan.steps {
            let files: Vec<&String> = mine.iter().filter(|f| !step.file_scope.is_empty() && cordata_orchestrator::scope::matches(f, &step.file_scope, &record.cwd)).collect();
            let worker = step.worker.as_deref().unwrap_or("no worker");
            out.push(format!("  {} {} · {worker} · {} · {} file{}", step.step_id, step.name, step.status, files.len(), if files.len() == 1 { "" } else { "s" }));
        }
    }
    let audit = record.audit.clone().unwrap_or(Value::Null);
    let failing: Vec<String> = audit.get("checks").and_then(Value::as_array).into_iter().flatten()
        .filter(|c| c.get("ok").and_then(Value::as_bool) == Some(false))
        .map(|c| format!("{} ({})", c.get("id").and_then(Value::as_str).unwrap_or("?"), c.get("kind").and_then(Value::as_str).unwrap_or("check")))
        .collect();
    if !failing.is_empty() {
        out.push(String::new());
        out.push(format!("failing checks: {}", failing.join(", ")));
        for failure in audit.get("failures").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
            out.push(format!("  - {}", failure.lines().next().unwrap_or("")));
        }
    }
    for w in &record.warnings {
        out.push(format!("warning: {w}"));
    }
    out.push(String::new());
    out.push(format!("cost: {}", cost.map_or_else(|| "unknown".to_owned(), |c| format!("${c:.2}"))));
    out.push(format!("changed by the run: {} file{}{}", mine.len(), if mine.len() == 1 { "" } else { "s" }, if stat.is_empty() { String::new() } else { format!(" · {stat}") }));
    if !others.is_empty() {
        out.push(format!("also changed since it started, outside its plan (kept by land and reject): {}", others.join(", ")));
    }
    match handed_off(record) {
        Some(h) if h.get("landed").is_some() => out.push(format!("landed as {}", h["landed"].as_str().unwrap_or("?"))),
        Some(_) => out.push(format!("rejected; cordata reject {id} --undo puts the files back")),
        None if crate::runner::EXECUTING.contains(&record.state.as_str()) => out.push(format!("still running ({}): cordata attach {id} waits for it; land or reject once it stops", record.state)),
        None => out.push(format!("land: cordata land {id} (commit as \"{}\") · reject: cordata reject {id} (restore the checkpoint)", commit_subject(&record.goal))),
    }
    out.join("\n")
}

/// `cordata: <goal>`, one line, short enough for a commit subject.
pub fn commit_subject(goal: &str) -> String {
    let line = goal.lines().next().unwrap_or("").trim();
    let short: String = line.chars().take(62).collect();
    format!("cordata: {short}{}", if line.chars().count() > 62 { "…" } else { "" })
}

/// What the commands share: the ledger, the record and its version, the project, the checkpoint store, and the files
/// changed since the run started (the run's own, then the rest).
struct Loaded {
    ledger: Ledger,
    record: RunRecord,
    version: u64,
    project: std::path::PathBuf,
    store: Store,
    mine: Vec<String>,
    others: Vec<String>,
}

fn load(run_id: &str, verb: &str) -> Result<Loaded, i32> {
    let ledger = Ledger::open_default(Vec::new()).map_err(|e| {
        eprintln!("cordata {verb}: cannot open the ledger: {e}");
        2
    })?;
    let Some((record, version)) = machine::load_versioned(ledger.store(), run_id) else {
        eprintln!("cordata {verb}: no run {run_id}");
        return Err(2);
    };
    let project = std::path::PathBuf::from(&record.cwd);
    let store = Store::new(cordata_home(&harness_security::env::vars()));
    let Some(start) = record.start_checkpoint.clone() else {
        eprintln!("cordata {verb}: {run_id} has no start checkpoint, so what it changed is unknown");
        return Err(1);
    };
    let Some(changed) = store.changes_since(&project, &start, None) else {
        eprintln!("cordata {verb}: cannot read what changed in {} since checkpoint {start}", project.display());
        return Err(1);
    };
    let paths: Vec<String> = changed.into_iter().map(|c| c.path).collect();
    let (mine, others) = split(&record, &paths);
    Ok(Loaded { ledger, record, version, project, store, mine, others })
}

/// Record what `land` or `reject` did: the new state, the reason and one history entry.
fn settle(loaded: &mut Loaded, state: &str, reason: String, entry: Value) -> Result<(), String> {
    let record = &mut loaded.record;
    record.state = state.to_owned();
    record.reason = reason;
    let mut entry = entry;
    entry["ts"] = json!(harness_checkpoints::now());
    entry["state"] = json!(state);
    record.history.push(entry);
    harness_orchestra::save_run(loaded.ledger.store(), record, Some(loaded.version)).map(|_| ()).map_err(|e| e.to_string())
}

/// `cordata review RUN [--stat]`.
pub fn review_cmd(run_id: &str, stat_only: bool) -> i32 {
    let loaded = match load(run_id, "review") {
        Ok(l) => l,
        Err(code) => return code,
    };
    let start = loaded.record.start_checkpoint.clone().unwrap_or_default();
    let (diff, stat) = if loaded.mine.is_empty() { (String::new(), String::new()) } else { loaded.store.diff_since(&loaded.project, &start, Some(&loaded.mine)) };
    let spent = loaded.ledger.envelope(run_id, None, None);
    let cost = (!spent.exhausted).then_some(spent.spent_usd);
    println!("{}", review_text(&loaded.record, &loaded.mine, &loaded.others, stat.trim(), cost));
    if !stat_only && !diff.is_empty() {
        println!("\n{diff}");
    }
    0
}

fn git(project: &Path, args: &[&str]) -> Result<String, String> {
    let mut cmd = std::process::Command::new(harness_security::env::git());
    harness_security::env::for_child(&mut cmd);
    // The tree holds what workers wrote: no program its git config names runs. Hooks stay on, so `land` still runs the
    // person's own commit hooks (workers cannot write `.git/hooks`).
    let out = cmd.args(["-c", "core.fsmonitor=false"]).arg("-C").arg(project).args(args).stdin(std::process::Stdio::null()).output().map_err(|e| format!("git: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).lines().next().unwrap_or("git failed").to_owned())
    }
}

/// Commit exactly `files` in `project` as `subject` (other staged changes stay staged, not committed). The short id.
pub fn commit_files(project: &Path, files: &[String], subject: &str, body: &str) -> Result<String, String> {
    let mut add = vec!["add", "-A", "--"];
    add.extend(files.iter().map(String::as_str));
    git(project, &add)?;
    let message = format!("{subject}\n\n{body}");
    let mut commit = vec!["commit", "-q", "-m", message.as_str(), "--"];
    commit.extend(files.iter().map(String::as_str));
    git(project, &commit)?;
    git(project, &["rev-parse", "--short", "HEAD"])
}

/// `cordata land RUN`: commit what the run changed, as `cordata: <goal>`.
pub fn land_cmd(run_id: &str) -> i32 {
    let mut loaded = match load(run_id, "land") {
        Ok(l) => l,
        Err(code) => return code,
    };
    let state = loaded.record.state.clone();
    if !matches!(state.as_str(), "to_review" | "done") {
        eprintln!("cordata land: {run_id} is {state}; only a run that is done or ready to review lands (cordata review {run_id})");
        return 1;
    }
    if let Some(done) = handed_off(&loaded.record) {
        eprintln!("cordata land: {run_id} was already {}", if done.get("landed").is_some() { "landed" } else { "rejected" });
        return 1;
    }
    if loaded.mine.is_empty() {
        eprintln!("cordata land: {run_id} changed no file in its plan's scope; nothing to commit");
        return 1;
    }
    let subject = commit_subject(&loaded.record.goal);
    match commit_files(&loaded.project, &loaded.mine, &subject, &format!("Run {run_id}.")) {
        Ok(sha) => {
            let files = loaded.mine.len();
            if let Err(e) = settle(&mut loaded, "done", format!("landed as {sha}"), json!({"landed": sha, "files": files})) {
                eprintln!("cordata land: committed {sha}, but the run record was not updated: {e}");
                return 1;
            }
            println!("{run_id} landed as {sha}: {subject} ({files} file{})", if files == 1 { "" } else { "s" });
            if !loaded.others.is_empty() {
                println!("  not committed (outside the run's plan): {}", loaded.others.join(", "));
            }
            0
        }
        Err(e) => {
            eprintln!("cordata land: {e}");
            1
        }
    }
}

/// `cordata reject RUN [--undo]`: put the run's files back as they were before it, or undo that.
pub fn reject_cmd(run_id: &str, undo: bool) -> i32 {
    let mut loaded = match load(run_id, "reject") {
        Ok(l) => l,
        Err(code) => return code,
    };
    let home = cordata_home(&harness_security::env::vars());
    if crate::runner::EXECUTING.contains(&loaded.record.state.as_str()) && crate::runner::runner_alive(&home, run_id) == Some(true) {
        eprintln!("cordata reject: {run_id} is still running; stop it first: cordata stop {run_id}");
        return 1;
    }
    let previous = handed_off(&loaded.record).cloned();
    if undo {
        let Some((target, files)) = previous.as_ref().filter(|h| h.get("rejected").is_some()).and_then(|h| Some((h.get("undo_with")?.as_str()?.to_owned(), h.get("files")?.as_array()?.clone()))) else {
            eprintln!("cordata reject: {run_id} has no reject to undo");
            return 1;
        };
        let files: Vec<String> = files.iter().filter_map(Value::as_str).map(str::to_owned).collect();
        let report = loaded.store.restore(&loaded.project, &target, &RestoreOptions { paths: Some(files.clone()), session_id: run_id.to_owned(), ..Default::default() });
        if !report.ok {
            eprintln!("cordata reject --undo: {}", report.reason.unwrap_or_else(|| format!("could not restore {}", report.failed.join(", "))));
            return 1;
        }
        let was = previous.as_ref().and_then(|h| h.get("was")).and_then(Value::as_str).unwrap_or("to_review").to_owned();
        let _ = settle(&mut loaded, &was, "the reject was undone".into(), json!({"unrejected": target}));
        println!("{run_id}: {} file{} put back as they were before the reject", report.count, if report.count == 1 { "" } else { "s" });
        return 0;
    }
    if let Some(done) = previous {
        let what = if done.get("landed").is_some() { "landed; revert its commit with git instead" } else { "rejected" };
        eprintln!("cordata reject: {run_id} was already {what}");
        return 1;
    }
    if loaded.mine.is_empty() {
        eprintln!("cordata reject: {run_id} changed no file in its plan's scope; nothing to put back");
        return 1;
    }
    let start = loaded.record.start_checkpoint.clone().unwrap_or_default();
    let report = loaded.store.restore(&loaded.project, &start, &RestoreOptions { paths: Some(loaded.mine.clone()), session_id: run_id.to_owned(), ..Default::default() });
    if !report.ok {
        eprintln!("cordata reject: {}", report.reason.unwrap_or_else(|| format!("could not restore {}", report.failed.join(", "))));
        return 1;
    }
    let undo_with = report.undo_with.clone();
    let files = loaded.mine.clone();
    let entry = json!({"rejected": start, "undo_with": undo_with, "files": files, "was": loaded.record.state});
    if let Err(e) = settle(&mut loaded, "cancelled", format!("rejected: {} file(s) restored from checkpoint {start}", report.count), entry) {
        eprintln!("cordata reject: the files were restored, but the run record was not updated: {e}");
        return 1;
    }
    println!("{run_id} rejected: {} file{} put back as they were before the run", report.count, if report.count == 1 { "" } else { "s" });
    if undo_with.is_some() {
        println!("  undo: cordata reject {run_id} --undo");
    }
    if !loaded.others.is_empty() {
        println!("  kept (outside the run's plan): {}", loaded.others.join(", "));
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(dir: &Path) -> RunRecord {
        let plan = json!({"plan_id": "p", "goal": "g", "acceptance_criteria": [], "steps": [
            {"step_id": "s1", "name": "Parser", "description": "d", "file_scope": ["src/**"], "status": "completed", "worker": "claude_code:sonnet"},
            {"step_id": "s2", "name": "Docs", "description": "d", "file_scope": ["docs/**"], "status": "failed", "worker": "antigravity:gemini-4-neon-high"}]});
        let mut r: RunRecord = serde_json::from_value(json!({"run_id": "run-r", "goal": "Add retries\nand tests", "cwd": dir, "plan": plan})).unwrap();
        r.state = "to_review".into();
        r.reason = "kept for review: 1 of 2 checks still fail".into();
        r.start_checkpoint = Some("abc123".into());
        r.audit = Some(json!({"checks": [{"id": "c1", "kind": "test", "ok": false}, {"id": "c2", "kind": "file_exists", "ok": true}], "failures": ["c1 (test): exit 1\nmore"]}));
        r
    }

    #[test]
    fn review_shows_steps_workers_failing_checks_cost_and_the_next_command() {
        let dir = tempfile::tempdir().unwrap();
        let r = record(dir.path());
        let (mine, others) = split(&r, &["src/a.rs".into(), "src/b.rs".into(), "notes.txt".into()]);
        assert_eq!((mine.clone(), others.clone()), (vec!["src/a.rs".to_owned(), "src/b.rs".to_owned()], vec!["notes.txt".to_owned()]));
        let text = review_text(&r, &mine, &others, "2 files changed, 9 insertions(+)", Some(0.314));
        for want in [
            "run-r · to_review · Add retries",
            "reason: kept for review",
            "start checkpoint: abc123",
            "  s1 Parser · claude_code:sonnet · completed · 2 files",
            "  s2 Docs · antigravity:gemini-4-neon-high · failed · 0 files",
            "failing checks: c1 (test)",
            "  - c1 (test): exit 1",
            "cost: $0.31",
            "changed by the run: 2 files · 2 files changed",
            "outside its plan (kept by land and reject): notes.txt",
            "land: cordata land run-r (commit as \"cordata: Add retries\") · reject: cordata reject run-r (restore the checkpoint)",
        ] {
            assert!(text.contains(want), "missing {want:?} in\n{text}");
        }
        let mut running = r.clone();
        running.state = "execute".into();
        let text = review_text(&running, &mine, &others, "", None);
        assert!(text.contains("still running (execute): cordata attach run-r waits for it") && !text.contains("land: cordata land"), "{text}");
    }

    #[test]
    fn a_commit_subject_is_one_short_line() {
        assert_eq!(commit_subject("fix it\nmore"), "cordata: fix it");
        assert_eq!(commit_subject(&"x".repeat(100)).chars().count(), "cordata: ".len() + 63);
    }

    /// The store and git end to end (skipped without git): reject puts back only the run's files and can be undone;
    /// land commits only the run's files.
    #[test]
    fn reject_restores_only_the_runs_files_and_land_commits_only_them() {
        let ok = std::process::Command::new("git").arg("--version").output().is_ok_and(|o| o.status.success());
        if !ok {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let p = project.path();
        let run = |args: &[&str]| assert!(std::process::Command::new("git").arg("-C").arg(p).args(args).output().unwrap().status.success(), "{args:?}");
        run(&["init", "-q"]);
        run(&["config", "user.email", "t@example.com"]);
        run(&["config", "user.name", "t"]);
        std::fs::create_dir_all(p.join("src")).unwrap();
        std::fs::write(p.join("src/a.rs"), "old\n").unwrap();
        std::fs::write(p.join("notes.txt"), "mine\n").unwrap();
        run(&["add", "-A"]);
        run(&["commit", "-qm", "base"]);
        let store = Store::new(home.path());
        let start = store.take(p, &harness_checkpoints::TakeOptions { kind: "pre".into(), tool: "test".into(), ..Default::default() });
        let start = start.id.expect("a checkpoint");
        std::fs::write(p.join("src/a.rs"), "new\n").unwrap();
        std::fs::write(p.join("src/new.rs"), "added\n").unwrap();
        std::fs::write(p.join("notes.txt"), "mine, edited\n").unwrap();
        let mut r = record(p);
        r.start_checkpoint = Some(start.clone());
        let changed: Vec<String> = store.changes_since(p, &start, None).unwrap().into_iter().map(|c| c.path).collect();
        let (mine, others) = split(&r, &changed);
        assert_eq!(others, ["notes.txt"]);
        let report = store.restore(p, &start, &RestoreOptions { paths: Some(mine.clone()), session_id: "run-r".into(), ..Default::default() });
        assert!(report.ok, "{report:?}");
        assert_eq!(std::fs::read_to_string(p.join("src/a.rs")).unwrap(), "old\n");
        assert!(!p.join("src/new.rs").exists());
        assert_eq!(std::fs::read_to_string(p.join("notes.txt")).unwrap(), "mine, edited\n", "the person's file is kept");
        let undo = report.undo_with.expect("an undo point");
        assert!(store.restore(p, &undo, &RestoreOptions { paths: Some(mine.clone()), session_id: "run-r".into(), ..Default::default() }).ok);
        assert_eq!(std::fs::read_to_string(p.join("src/a.rs")).unwrap(), "new\n");
        let sha = commit_files(p, &mine, "cordata: Add retries", "Run run-r.").unwrap();
        assert!(!sha.is_empty());
        let committed = git(p, &["show", "--name-only", "--format=%s", "HEAD"]).unwrap();
        assert!(committed.starts_with("cordata: Add retries") && committed.contains("src/a.rs") && committed.contains("src/new.rs") && !committed.contains("notes.txt"), "{committed}");
    }
}
