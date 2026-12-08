//! Native in-process orchestrator worker driving [`harness_core::drive`] as a
//! [`harness_orchestra::Worker`] (extracted from `apps/cordata-run/src/native_worker.rs`, harness RFC M6d).
//!
//! The engine runs the tool loop (`read_file`, `edit_file`, `run_command`, `code_search`) with its guard and
//! confinement sandbox; this worker answers its approval prompts for the step: edits only inside the step's
//! files, offline commands only for roles that change files, nothing else.

pub mod price;


use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use harness_core::{
    AppEvent, ApprovalDecision, Command, NoopHooks, PermissionInfo, Provider, ProviderError, Setup, StopReason,
};
use harness_orchestra::scope;
use harness_orchestra::worker::{EventSink, GAVE_UP, TaskPacket, Worker, WorkerEvent, WorkerResult};
use harness_providers::GenaiProvider;
use harness_sandbox::Sandbox;
use harness_security::HarnessEnv;
use harness_security::policy::{Network, Policy};
use sandbox_seatbelt::SeatbeltSandbox;
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};
use worker_cli::{cli::schema_problem, prompting, tree};

/// Factory building a [`Provider`] for a resolved model identifier.
pub type ProviderFactory = Arc<dyn Fn(&str) -> Result<Box<dyn Provider>, ProviderError> + Send + Sync>;

fn genai_factory(model: &str) -> Result<Box<dyn Provider>, ProviderError> {
    Ok(Box::new(GenaiProvider::new(model)?))
}

pub struct NativeWorker {
    id: String,
    /// Optional provider prefix (e.g. `ollama_cloud` -> `ollama_cloud::<model>`).
    provider: Option<String>,
    factory: ProviderFactory,
    sandbox: Arc<dyn Sandbox>,
    env: Option<HarnessEnv>,
    state_dir: Option<Option<PathBuf>>,
    offload_dir: Option<PathBuf>,
    policy: Option<Policy>,
    /// If set, refuse to run before touching any provider (e.g. when `orchestrator.egress` rules are active and this
    /// in-process worker cannot route through the egress proxy).
    egress_refusal: Option<String>,
    running: Mutex<HashMap<String, Arc<Notify>>>,
}

impl NativeWorker {
    /// Builds a worker using Ollama Cloud models (`ollama_cloud::<name>`) through [`GenaiProvider`].
    pub fn ollama_cloud() -> Self {
        Self {
            id: "ollama".into(),
            provider: Some("ollama_cloud".into()),
            factory: Arc::new(genai_factory),
            sandbox: Arc::new(SeatbeltSandbox),
            env: None,
            state_dir: None,
            offload_dir: None,
            policy: None,
            egress_refusal: None,
            running: Mutex::new(HashMap::new()),
        }
    }

    /// Builds a worker using local `$0` Ollama models (`ollama::<name>`) on `127.0.0.1:11434`.
    pub fn ollama_local() -> Self {
        Self {
            id: "ollama_local".into(),
            provider: Some("ollama".into()),
            factory: Arc::new(genai_factory),
            sandbox: Arc::new(SeatbeltSandbox),
            env: None,
            state_dir: None,
            offload_dir: None,
            policy: None,
            egress_refusal: None,
            running: Mutex::new(HashMap::new()),
        }
    }

    /// Builds a worker with a custom [`ProviderFactory`] (for tests or alternate providers).
    pub fn with_factory(id: impl Into<String>, factory: ProviderFactory) -> Self {
        Self {
            id: id.into(),
            provider: None,
            factory,
            sandbox: Arc::new(SeatbeltSandbox),
            env: None,
            state_dir: None,
            offload_dir: None,
            policy: None,
            egress_refusal: None,
            running: Mutex::new(HashMap::new()),
        }
    }

    /// Fail closed before starting a provider when an egress policy cannot be enforced on this worker.
    pub fn with_egress_refusal(mut self, reason: impl Into<String>) -> Self {
        self.egress_refusal = Some(reason.into());
        self
    }

    pub fn with_sandbox(mut self, sandbox: Arc<dyn Sandbox>) -> Self {
        self.sandbox = sandbox;
        self
    }

    pub fn with_env(mut self, env: HarnessEnv) -> Self {
        self.env = Some(env);
        self
    }

    pub fn with_state_dir(mut self, state_dir: Option<PathBuf>) -> Self {
        self.state_dir = Some(state_dir);
        self
    }

    pub fn with_offload_dir(mut self, offload_dir: impl Into<PathBuf>) -> Self {
        self.offload_dir = Some(offload_dir.into());
        self
    }

    pub fn with_policy(mut self, policy: Policy) -> Self {
        self.policy = Some(policy);
        self
    }
}

/// The answer to one approval prompt: `None` allows it, `Some(why)` refuses it with the reason the model reads.
pub fn decide(info: &PermissionInfo, root: &Path, scope: &[String]) -> Option<String> {
    let args = info.raw_input.clone().unwrap_or(Value::Null);
    match info.tool_name.as_str() {
        "edit_file" => {
            let raw = args.get("path").and_then(Value::as_str).unwrap_or("");
            let path = Path::new(raw);
            let rel = if path.is_absolute() {
                path.strip_prefix(root).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default()
            } else {
                raw.to_owned()
            };
            if !rel.is_empty() && !rel.split('/').any(|part| part == "..") && scope::matches(&rel, scope, &root.to_string_lossy()) {
                None
            } else if scope.is_empty() {
                Some("this step changes no files: report instead".into())
            } else {
                Some(format!("{raw} is outside the files this step may change ({})", scope.join(", ")))
            }
        }
        "run_command" if scope.is_empty() => Some("this step changes nothing, so it runs no commands: read the files instead".into()),
        "run_command" if args.get("network").and_then(Value::as_bool) == Some(true) => Some("workers run commands offline only".into()),
        "run_command" => None,
        other => Some(format!("{other} is not available to orchestrator workers")),
    }
}

/// A provider error that means the account's limit, not the task.
/// The provider's own limit wording only (worker-cli's, R7): a tool error that mentions "quota" is not one.
fn is_limit(error: &str) -> bool {
    worker_cli::cli::rate_limit(error)
}

/// How many times a turn cut off at the engine's round limit is continued on the same session.
const MAX_CONTINUES: usize = 5;
/// Starts the error of a worker that was still working when its last turn ran out.
pub const CUT_OFF: &str = "cut off";

/// What a worker is told when its turn hit the round limit and it gets another.
fn continue_prompt(wants_answer: bool, left: usize) -> String {
    let budget = if left == 0 { "This is your last turn".to_owned() } else { format!("You have this turn and at most {left} more") };
    if wants_answer {
        format!("Your turn ended at the tool-call limit before you answered. {budget}. Do not re-read what you have already read. If you know enough, answer now with only the JSON object the task asked for; otherwise look up only what is still missing, then answer.")
    } else {
        format!("Your turn ended at the tool-call limit before the step was finished. {budget}. Carry on from where you stopped: do not re-read files you have already read, make the remaining edits now, run the step's check, then say you are done.")
    }
}

/// The follow-up sent when a turn ended without an answer the schema accepts.
fn answer_nudge(problem: &str) -> String {
    format!("Your turn ended without a usable answer ({problem}). Do not call any more tools. Reply now with only the JSON object the task asked for, built from what you have already read.")
}

impl Worker for NativeWorker {
    fn worker_id(&self) -> &str {
        &self.id
    }

    fn run<'a>(&'a self, task: TaskPacket, events: EventSink) -> BoxFuture<'a, WorkerResult> {
        Box::pin(async move {
            let started = Instant::now();
            let root = std::fs::canonicalize(&task.cwd).unwrap_or_else(|_| PathBuf::from(&task.cwd));
            let root_str = root.to_string_lossy().into_owned();
            let scope = task.writable_scope();
            let model = task.model.clone().unwrap_or_else(|| "kimi-k3".into());
            let model_spec = match &self.provider {
                Some(prefix) => format!("{prefix}::{model}"),
                None => model.clone(),
            };
            let stop = Arc::new(Notify::new());
            self.running.lock().unwrap().insert(task.task_id.clone(), stop.clone());
            let before = tree::snapshot(&root);

            events(WorkerEvent {
                event_type: "start".into(),
                payload: json!({"worker_id": self.id, "role": task.role.as_str(), "model": model, "scope": scope}),
            });

            let mut r = WorkerResult::new(&self.id, "failed");
            r.model = Some(model.clone());
            r.epoch = task.epoch;
            if let Some(reason) = &self.egress_refusal {
                r.error_message = Some(reason.clone());
                r.duration_s = started.elapsed().as_secs_f64();
                self.running.lock().unwrap().remove(&task.task_id);
                return r;
            }
            let (mut text, mut requests, mut denied) = (String::new(), 0i64, Vec::<String>::new());
            // Ollama Cloud bills per token; local Ollama is free. Rounded like the CLI workers' cost.
            let priced = self.provider.as_deref() == Some("ollama_cloud");
            let mut unpriced = false;

            let outcome: Result<(), String> = match (self.factory)(&model_spec) {
                Err(error) => Err(format!("could not start the native agent: {error}")),
                Ok(provider) => {
                    let env = self.env.clone().unwrap_or_else(HarnessEnv::from_process);
                    let state_dir = match &self.state_dir {
                        Some(custom) => custom.clone(),
                        None => {
                            let off = std::env::var_os("CORDATA_ECONOMIZER").is_some_and(|v| v == "off");
                            if off { None } else { harness_context::default_state_dir() }
                        }
                    };
                    let offload = self.offload_dir.clone().unwrap_or_else(harness_tools::offload_dir);
                    // Never inherit user `chat.mode = "auto"` or `chat.allow` rules: every mutating tool must ask `decide()`.
                    let policy = self.policy.clone().unwrap_or_else(|| {
                        let mut p = Policy::default();
                        p.network = Network::Off;
                        // Explicit: the shipped default is auto, and auto would skip `decide()` (the file scope).
                        p.mode = harness_security::policy::Mode::Ask;
                        p
                    });
                    let setup = Setup {
                        env,
                        switch: genai_factory,
                        tools: harness_tools::default_registry(),
                        sandbox: self.sandbox.clone(),
                        hooks: Box::new(NoopHooks),
                        system_prompt: None,
                        extra_project_instructions: vec!["AGENTS.md".into(), "CLAUDE.md".into()],
                        startup_notices: Vec::new(),
                        offload,
                        state_dir,
                        policy,
                        history_home: None,
                        sessions_home: None,
                    };
                    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
                    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
                    let drive_cwd = root.clone();
                    let driver = tokio::spawn(async move {
                        harness_core::drive(provider.as_ref(), drive_cwd, cmd_rx, ev_tx, setup).await;
                    });

                    let prompt = prompting::compose(&task, false, !scope.is_empty());
                    let result = if cmd_tx.send(Command::Prompt(prompt, Vec::new())).is_err() {
                        Err("the agent engine stopped".to_owned())
                    } else {
                        let mut nudged = false;
                        let mut continues = 0usize;
                        let deadline = tokio::time::sleep(Duration::from_secs_f64(task.timeout_s.max(1.0)));
                        tokio::pin!(deadline);
                        loop {
                            tokio::select! {
                                () = &mut deadline => {
                                    let _ = cmd_tx.send(Command::Cancel);
                                    break Err(format!("timed out after {}s", task.timeout_s as i64));
                                }
                                () = stop.notified() => {
                                    let _ = cmd_tx.send(Command::Cancel);
                                    r.status = "cancelled".into();
                                    break Err("cancelled".into());
                                }
                                event = ev_rx.recv() => match event {
                                    None | Some(AppEvent::Closed) => break Err("the agent engine stopped".into()),
                                    Some(AppEvent::ConnectionError(e)) => break Err(e),
                                    Some(AppEvent::TurnFailed(e)) => break Err(e),
                                    Some(AppEvent::TurnComplete(StopReason::Cancelled)) => break Err("cancelled".into()),
                                    Some(AppEvent::TurnComplete(StopReason::MaxTurnRequests)) if continues < MAX_CONTINUES => {
                                        continues += 1;
                                        events(WorkerEvent { event_type: "continue".into(), payload: json!({"n": continues, "of": MAX_CONTINUES}) });
                                        if task.json_schema.is_some() {
                                            text.clear();
                                        }
                                        if cmd_tx.send(Command::Prompt(continue_prompt(task.json_schema.is_some(), MAX_CONTINUES - continues), Vec::new())).is_err() {
                                            break Err("the agent engine stopped".into());
                                        }
                                    }
                                    Some(AppEvent::TurnComplete(StopReason::MaxTurnRequests)) if task.json_schema.is_none() => {
                                        break Err(format!("{CUT_OFF}: it used every round it was given ({} turns) without finishing", continues + 1));
                                    }
                                    Some(AppEvent::TurnComplete(_)) => {
                                        let problem = task.json_schema.as_ref().and_then(|schema| schema_problem(prompting::parse_json_answer(&text).as_ref(), schema));
                                        match problem {
                                            Some(problem) if !nudged => {
                                                nudged = true;
                                                text.clear();
                                                events(WorkerEvent { event_type: "nudge".into(), payload: json!({"problem": problem}) });
                                                if cmd_tx.send(Command::Prompt(answer_nudge(&problem), Vec::new())).is_err() {
                                                    break Err("the agent engine stopped".into());
                                                }
                                            }
                                            _ => break Ok(()),
                                        }
                                    }
                                    Some(AppEvent::AgentText(t)) => text.push_str(&t),
                                    Some(AppEvent::Usage(u)) => {
                                        requests += 1;
                                        r.tokens_in += u.input as i64;
                                        r.tokens_out += u.output as i64;
                                        if priced {
                                            match price::cost(&model, u.input, u.cached, u.output) {
                                                Some(usd) => r.cost_usd += usd,
                                                None if !unpriced => {
                                                    unpriced = true;
                                                    events(WorkerEvent { event_type: "note".into(), payload: json!({"note": format!("no Ollama price for {model}: this step's cost is not counted")}) });
                                                }
                                                None => {}
                                            }
                                        }
                                    }
                                    Some(AppEvent::ToolCallStarted(call)) => {
                                        let detail = call.raw_input.as_ref().and_then(|i| i.get("path").or_else(|| i.get("cmd"))).and_then(Value::as_str).unwrap_or("").to_owned();
                                        events(WorkerEvent { event_type: "tool_use".into(), payload: json!({"tool": call.name, "detail": detail}) });
                                    }
                                    Some(AppEvent::PermissionRequested { info, decision }) => {
                                        let answer = match decide(&info, &root, &scope) {
                                            None => ApprovalDecision::Allow,
                                            Some(why) => {
                                                denied.push(info.tool_name.clone());
                                                ApprovalDecision::Say(why)
                                            }
                                        };
                                        let _ = decision.send(answer);
                                    }
                                    Some(_) => {}
                                }
                            }
                        }
                    };
                    let _ = cmd_tx.send(Command::Shutdown);
                    let _ = driver.await;
                    result
                }
            };

            self.running.lock().unwrap().remove(&task.task_id);
            let changed = tree::changed(before.as_ref(), tree::snapshot(&root).as_ref()).unwrap_or_default();
            match outcome {
                Ok(()) => r.status = "completed".into(),
                Err(e) if r.status == "cancelled" || e == "cancelled" => {
                    r.status = "cancelled".into();
                    r.error_message = Some(e);
                }
                Err(e) => {
                    r.rate_limited = is_limit(&e);
                    r.status = if r.rate_limited { "quota_limit" } else { "failed" }.into();
                    r.error_message = Some(e);
                }
            }
            if r.status == "completed"
                && let Some(schema) = &task.json_schema
            {
                r.structured = prompting::parse_json_answer(&text);
                // H-10: the `harness.*` namespace is the harness's own; a worker's answer cannot set a field in it.
                if let Some(answer) = r.structured.as_mut() {
                    harness_protocol::strip_harness_keys(answer);
                }
                if let Some(problem) = schema_problem(r.structured.as_ref(), schema) {
                    (r.status, r.error_message) = ("failed".into(), Some(format!("the answer does not match the schema: {problem}")));
                }
            }
            if r.status == "completed" && !scope.is_empty() && changed.is_empty() && !denied.is_empty() {
                r.status = "failed".into();
                r.error_message = Some(format!("{} {}: it stopped instead of finishing the step", GAVE_UP, denied.join(", ")));
            }
            r.out_of_scope = scope::out_of_scope(&changed, &scope, &root_str);
            r.diff_stat = tree::diff_stat(&root, &changed);
            r.files_changed = changed;
            r.raw_output = text.chars().take(20_000).collect();
            r.denied = denied;
            r.requests = requests.max(1);
            r.cost_usd = (r.cost_usd * 1e6).round() / 1e6;
            r.exit_code = i32::from(r.status != "completed");
            r.duration_s = (started.elapsed().as_secs_f64() * 1000.0).round() / 1000.0;
            if r.status != "completed" {
                events(WorkerEvent {
                    event_type: "error".into(),
                    payload: json!({"message": r.error_message.clone().unwrap_or_else(|| r.status.clone())}),
                });
            }
            events(WorkerEvent { event_type: "done".into(), payload: serde_json::to_value(&r).unwrap_or(Value::Null) });
            r
        })
    }

    fn cancel<'a>(&'a self, task_id: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            match self.running.lock().unwrap().get(task_id) {
                Some(stop) => {
                    stop.notify_one();
                    true
                }
                None => false,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use futures::stream::{self, BoxStream, StreamExt as _};
    use harness_core::{Delta, TokenUsage, ToolKind, ToolSpec};
    use harness_orchestra::Role;
    use harness_protocol::{Call, Msg};
    use harness_sandbox::{Capabilities, ConfinedChild, Confinement, ExecPlan, Exit, SandboxError, Unavailable};

    use super::*;

    fn ask(tool: &str, args: Value) -> PermissionInfo {
        PermissionInfo { tool_call_id: "c".into(), tool_name: tool.into(), title: String::new(), kind: ToolKind::Other, raw_input: Some(args), always_label: None, reason: None }
    }

    #[test]
    fn approvals_follow_the_step_scope_and_stay_offline() {
        let root = Path::new("/p");
        let scope = vec!["src/a.rs".to_owned(), "docs/".to_owned()];
        assert_eq!(decide(&ask("edit_file", json!({"path": "src/a.rs"})), root, &scope), None);
        assert_eq!(decide(&ask("edit_file", json!({"path": "/p/src/a.rs"})), root, &scope), None);
        assert!(decide(&ask("edit_file", json!({"path": "src/b.rs"})), root, &scope).unwrap().contains("outside the files"));
        assert!(decide(&ask("edit_file", json!({"path": "src/../../etc/x"})), root, &scope).is_some());
        assert!(decide(&ask("edit_file", json!({"path": "/elsewhere/a.rs"})), root, &scope).is_some());
        assert_eq!(decide(&ask("run_command", json!({"cmd": "cargo test"})), root, &scope), None);
        assert!(decide(&ask("run_command", json!({"cmd": "curl x", "network": true})), root, &scope).unwrap().contains("offline"));
        assert!(decide(&ask("run_command", json!({"cmd": "ls"})), root, &[]).unwrap().contains("runs no commands"));
        assert!(decide(&ask("edit_file", json!({"path": "a"})), root, &[]).unwrap().contains("changes no files"));
        assert!(decide(&ask("mcp__x__y", json!({})), root, &scope).is_some());
    }

    #[test]
    fn provider_limits_are_told_apart_from_failures() {
        assert!(is_limit("HTTP 429 Too Many Requests"));
        assert!(is_limit("weekly usage limit reached"));
        assert!(!is_limit("tests failed"));
        assert!(!is_limit("error: unresolved import `cordata_quota`"), "a crate's name is no limit");
    }

    struct StubSandbox;
    impl Sandbox for StubSandbox {
        fn probe(&self) -> Result<Capabilities, Unavailable> {
            Ok(Capabilities { backend: "stub", egress_rules: false })
        }
        fn run<'a>(&'a self, plan: ExecPlan, _: &'a Confinement) -> harness_sandbox::BoxFuture<'a, Result<Exit, SandboxError>> {
            Box::pin(async move { Ok(Exit { code: Some(0), output: plan.argv.join(" "), dropped: 0 }) })
        }
        fn spawn_stdio<'a>(&'a self, _: ExecPlan, _: &'a Confinement) -> harness_sandbox::BoxFuture<'a, Result<ConfinedChild, SandboxError>> {
            Box::pin(async move { Err(SandboxError::Unavailable("stub".into())) })
        }
    }

    struct ScriptedProvider {
        model_id: String,
        rounds: Mutex<VecDeque<Vec<Result<Delta, ProviderError>>>>,
    }

    impl ScriptedProvider {
        fn new(rounds: Vec<Vec<Result<Delta, ProviderError>>>) -> Self {
            Self { model_id: "scripted-model".into(), rounds: Mutex::new(rounds.into()) }
        }
    }

    impl Provider for ScriptedProvider {
        fn model(&self) -> &str {
            &self.model_id
        }

        fn stream<'a>(&'a self, _system: &'a str, _history: Vec<Msg>, _tools: &'a [ToolSpec]) -> harness_sandbox::BoxFuture<'a, Result<BoxStream<'a, Result<Delta, ProviderError>>, ProviderError>> {
            let items = self.rounds.lock().unwrap().pop_front().unwrap_or_default();
            Box::pin(async move { Ok(stream::iter(items).boxed()) })
        }
    }

    fn worker_for(dir: &Path, rounds: Vec<Vec<Result<Delta, ProviderError>>>) -> NativeWorker {
        let rounds = Arc::new(Mutex::new(Some(rounds)));
        let env = HarnessEnv::resolve(Some(dir.join(".cordata").into_os_string()), Some(dir.as_os_str().to_os_string()), dir);
        NativeWorker::with_factory(
            "native-test",
            Arc::new(move |_| {
                let items = rounds.lock().unwrap().take().unwrap_or_default();
                Ok(Box::new(ScriptedProvider::new(items)))
            }),
        )
        .with_sandbox(Arc::new(StubSandbox))
        .with_env(env)
        .with_state_dir(None)
        .with_offload_dir(dir.join(".offload"))
        .with_policy({ let mut p = Policy::default(); p.mode = harness_security::policy::Mode::Ask; p })
    }

    fn sink() -> (EventSink, Arc<Mutex<Vec<WorkerEvent>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s = seen.clone();
        (Arc::new(move |e| s.lock().unwrap().push(e)), seen)
    }

    #[tokio::test]
    async fn scripted_provider_edits_in_scope_and_accounts_usage() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("proj");
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::write(project.join("src/a.txt"), "before\n").unwrap();

        let rounds = vec![
            vec![
                Ok(Delta::Call(Call {
                    id: "c1".into(),
                    name: "edit_file".into(),
                    args: json!({"path": "src/a.txt", "target": "before\n", "replacement": "after\n"}),
                    thought_signatures: None,
                })),
                Ok(Delta::Usage(TokenUsage { input: 100, output: 15, ..Default::default() })),
            ],
            vec![
                Ok(Delta::Text("Updated src/a.txt.".into())),
                Ok(Delta::Usage(TokenUsage { input: 120, output: 10, ..Default::default() })),
            ],
        ];
        let w = worker_for(dir.path(), rounds);
        let mut task = TaskPacket::new("run:s1:1", Role::Execute, "Update src/a.txt", &project.to_string_lossy());
        task.file_scope = vec!["src/a.txt".into()];
        task.model = Some("scripted-model".into());

        let (events_tx, seen) = sink();
        let res = w.run(task, events_tx).await;
        assert_eq!(res.status, "completed", "{:?}", res.error_message);
        assert_eq!(res.files_changed, ["src/a.txt"]);
        assert!(res.out_of_scope.is_empty());
        assert_eq!(res.tokens_in, 220);
        assert_eq!(res.tokens_out, 25);
        assert_eq!(res.requests, 2);
        assert_eq!(res.raw_output, "Updated src/a.txt.");
        assert_eq!(std::fs::read_to_string(project.join("src/a.txt")).unwrap(), "after\n");

        let events = seen.lock().unwrap();
        let kinds: Vec<&str> = events.iter().map(|e| e.event_type.as_str()).collect();
        assert!(kinds.contains(&"start") && kinds.contains(&"tool_use") && kinds.contains(&"done"), "{kinds:?}");
    }

    #[tokio::test]
    async fn scripted_provider_denied_outside_scope_fails_with_gave_up() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("proj");
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::write(project.join("src/a.txt"), "before\n").unwrap();
        std::fs::write(project.join("src/secret.txt"), "keep\n").unwrap();

        let rounds = vec![
            vec![Ok(Delta::Call(Call {
                id: "c1".into(),
                name: "edit_file".into(),
                args: json!({"path": "src/secret.txt", "target": "keep\n", "replacement": "bad\n"}),
                thought_signatures: None,
            }))],
            vec![Ok(Delta::Text("I could not edit that file.".into()))],
        ];
        let w = worker_for(dir.path(), rounds);
        let mut task = TaskPacket::new("run:s2:1", Role::Execute, "Update src/a.txt", &project.to_string_lossy());
        task.file_scope = vec!["src/a.txt".into()];

        let (events_tx, _) = sink();
        let res = w.run(task, events_tx).await;
        assert_eq!(res.status, "failed");
        assert!(res.error_message.as_deref().unwrap().starts_with(GAVE_UP), "{:?}", res.error_message);
        assert_eq!(res.denied, ["edit_file"]);
        assert_eq!(std::fs::read_to_string(project.join("src/secret.txt")).unwrap(), "keep\n");
    }

    #[tokio::test]
    async fn scripted_provider_nudges_off_schema_answer_and_strips_harness_keys() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("proj");
        std::fs::create_dir_all(&project).unwrap();

        let rounds = vec![
            vec![Ok(Delta::Text("not json yet".into()))],
            vec![Ok(Delta::Text(r#"{"verdict":"pass","harness.grant":true}"#.into()))],
        ];
        let w = worker_for(dir.path(), rounds);
        let mut task = TaskPacket::new("run:audit:1", Role::Audit, "Audit project", &project.to_string_lossy());
        task.json_schema = Some(json!({"type": "object", "required": ["verdict"], "properties": {"verdict": {"enum": ["pass", "fail"]}}}));

        let (events_tx, seen) = sink();
        let res = w.run(task, events_tx).await;
        assert_eq!(res.status, "completed", "{:?}", res.error_message);
        assert_eq!(res.structured, Some(json!({"verdict": "pass"})));
        assert!(seen.lock().unwrap().iter().any(|e| e.event_type == "nudge"));
    }
}
