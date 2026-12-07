//! Scripted-provider engine tests for `harness-core` (harness RFC M4c).

use std::borrow::Cow;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use futures::stream::{self, BoxStream};
use harness_protocol::{Call, Msg, TokenUsage};
use harness_sandbox::{Capabilities, ConfinedChild, Confinement, ExecPlan, Exit, Sandbox, SandboxError, Unavailable};
use harness_security::HarnessEnv;
use harness_security::policy::{Mode, Policy};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::*;
use crate::hooks::{HookDecision, Hooks, NoopHooks};
use crate::permission::PermissionInfo;
use crate::provider::{Delta, Provider, ProviderError, ToolSpec};
use crate::tool::{FileDiff, ProtocolToolKind, Tool, ToolCx, ToolPlan, ToolRegistry};

/// Replays one scripted round per `stream` call and records the history it was given.
struct Fake {
    rounds: Mutex<VecDeque<Vec<Result<Delta, ProviderError>>>>,
    seen: Mutex<Vec<Vec<Msg>>>,
}

impl Fake {
    fn new(rounds: Vec<Vec<Result<Delta, ProviderError>>>) -> Self {
        Self { rounds: Mutex::new(rounds.into()), seen: Mutex::new(Vec::new()) }
    }
}

impl Provider for Fake {
    fn model(&self) -> &str {
        "fake"
    }

    fn stream<'a>(
        &'a self,
        _system: &'a str,
        history: Vec<Msg>,
        _tools: &'a [ToolSpec],
    ) -> BoxFuture<'a, Result<BoxStream<'a, Result<Delta, ProviderError>>, ProviderError>> {
        self.seen.lock().unwrap().push(history);
        let items = self.rounds.lock().unwrap().pop_front().unwrap_or_else(|| vec![Ok(Delta::Text("(script exhausted)".into()))]);
        Box::pin(async move { Ok(stream::iter(items).boxed()) })
    }
}

struct TestSandbox;

impl Sandbox for TestSandbox {
    fn probe(&self) -> Result<Capabilities, Unavailable> {
        Ok(Capabilities { backend: "test", egress_rules: false })
    }

    fn run<'a>(&'a self, plan: ExecPlan, _confinement: &'a Confinement) -> BoxFuture<'a, Result<Exit, SandboxError>> {
        Box::pin(async move {
            let cmd = plan.argv.last().map(String::as_str).unwrap_or("");
            let code = if cmd == "false" { 1 } else { 0 };
            Ok(Exit { code: Some(code), output: cmd.to_owned(), dropped: 0 })
        })
    }

    fn spawn_stdio<'a>(&'a self, _plan: ExecPlan, _confinement: &'a Confinement) -> BoxFuture<'a, Result<ConfinedChild, SandboxError>> {
        Box::pin(async { Err(SandboxError::Unavailable("test".into())) })
    }
}

struct StubTool {
    spec: ToolSpec,
    kind: ProtocolToolKind,
}

impl StubTool {
    fn new(name: &'static str, kind: ProtocolToolKind) -> Self {
        Self {
            spec: ToolSpec { name: Cow::Borrowed(name), description: Cow::Borrowed(name), schema: json!({"type": "object"}) },
            kind,
        }
    }
}

impl Tool for StubTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn kind(&self, input: &Value) -> ProtocolToolKind {
        if self.spec.name == "run_command" && policy::wants_network(input) {
            ProtocolToolKind::Network
        } else {
            self.kind
        }
    }

    fn preview(&self, cx: ToolCx<'_>, input: &Value) -> Vec<FileDiff> {
        if self.spec.name != "edit_file" {
            return Vec::new();
        }
        let Some(rel) = input.get("path").and_then(Value::as_str) else { return Vec::new() };
        let Some(target) = input.get("target").and_then(Value::as_str) else { return Vec::new() };
        let Some(replacement) = input.get("replacement").and_then(Value::as_str) else { return Vec::new() };
        let path = cx.cwd.join(rel);
        let old = std::fs::read_to_string(&path).ok();
        let new = match &old {
            Some(text) if !target.is_empty() => text.replacen(target, replacement, 1),
            _ => replacement.to_owned(),
        };
        vec![FileDiff { path: path.display().to_string(), old_text: old, new_text: new }]
    }

    fn plan<'a>(&'a self, cx: ToolCx<'a>, input: Value) -> BoxFuture<'a, ToolPlan> {
        Box::pin(async move {
            match self.spec.name.as_ref() {
                "read_file" => {
                    let Some(rel) = input.get("path").and_then(Value::as_str) else { return ToolPlan::error("missing path") };
                    match std::fs::read_to_string(cx.cwd.join(rel)) {
                        Ok(text) => ToolPlan::ok(text),
                        Err(e) => ToolPlan::error(e.to_string()),
                    }
                }
                "edit_file" => {
                    let Some(rel) = input.get("path").and_then(Value::as_str) else { return ToolPlan::error("missing path") };
                    let target = input.get("target").and_then(Value::as_str).unwrap_or("");
                    let replacement = input.get("replacement").and_then(Value::as_str).unwrap_or("");
                    let path = cx.cwd.join(rel);
                    if let Some(parent) = path.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let next = match std::fs::read_to_string(&path) {
                        Ok(old) if !target.is_empty() => old.replacen(target, replacement, 1),
                        _ => replacement.to_owned(),
                    };
                    match std::fs::write(&path, next) {
                        Ok(()) => ToolPlan::ok(format!("edited {}", path.display())),
                        Err(e) => ToolPlan::error(e.to_string()),
                    }
                }
                "run_command" => {
                    let cmd = input.get("cmd").and_then(Value::as_str).unwrap_or("");
                    ToolPlan::Exec(ExecPlan::new(cx.cwd, ["/bin/sh", "-c", cmd]))
                }
                _ => ToolPlan::ok("ok"),
            }
        })
    }
}

fn test_tools() -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    reg.register(StubTool::new("read_file", ProtocolToolKind::Read));
    reg.register(StubTool::new("edit_file", ProtocolToolKind::Edit));
    reg.register(StubTool::new("run_command", ProtocolToolKind::Execute));
    reg.register(StubTool::new("code_search", ProtocolToolKind::Search));
    reg.register(StubTool::new("code_outline", ProtocolToolKind::Read));
    reg.register(StubTool::new("code_map", ProtocolToolKind::Search));
    reg
}

fn text(t: &str) -> Result<Delta, ProviderError> {
    Ok(Delta::Text(t.into()))
}

fn call(id: &str, name: &str, args: Value) -> Result<Delta, ProviderError> {
    Ok(Delta::Call(Call { id: id.into(), name: name.into(), args, thought_signatures: None }))
}

/// A model the person switched to: it says who it is and how much conversation it was handed.
struct Named(String);

impl Provider for Named {
    fn model(&self) -> &str {
        &self.0
    }

    fn stream<'a>(
        &'a self,
        _system: &'a str,
        history: Vec<Msg>,
        _tools: &'a [ToolSpec],
    ) -> BoxFuture<'a, Result<BoxStream<'a, Result<Delta, ProviderError>>, ProviderError>> {
        let reply = format!("{} saw {} messages", self.0, history.len());
        Box::pin(async move { Ok(stream::iter(vec![Ok(Delta::Text(reply))]).boxed()) })
    }
}

fn fake_switch(model: &str) -> Result<Box<dyn Provider>, ProviderError> {
    if model.is_empty() { Err(ProviderError::Other("no model named".into())) } else { Ok(Box::new(Named(model.into()))) }
}

/// No rules, nothing saved, no economizer state.
fn plain(cwd: &Path) -> Setup {
    Setup {
        env: HarnessEnv::resolve(Some(cwd.join(".harness-home").into()), None, cwd).with_brand("TestBrand"),
        switch: fake_switch,
        tools: test_tools(),
        sandbox: Arc::new(TestSandbox),
        hooks: Box::new(NoopHooks),
        system_prompt: None,
        extra_project_instructions: Vec::new(),
        startup_notices: Vec::new(),
        offload: cwd.join(".offload"),
        state_dir: None,
        // These tests are about the approval card: ask, not the shipped default (auto).
        policy: { let mut p = Policy::default(); p.mode = Mode::Ask; p },
        history_home: None,
        sessions_home: None,
    }
}

/// A user file; ask mode unless it says otherwise (these tests are about the card, not the shipped default).
fn rules(doc: Value) -> Policy {
    let says_mode = doc.pointer("/chat/mode").is_some() || doc.get("chat.mode").is_some();
    let mut p = Policy::from_files(&[("user".into(), doc, true)]);
    if !says_mode {
        p.mode = Mode::Ask;
    }
    p
}

/// Sends `commands` in order, each after the previous one's answer, approving every card; returns all events.
async fn script(provider: &Fake, cwd: &Path, setup: Setup, commands: Vec<Command>) -> Vec<AppEvent> {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let driver = drive(provider, cwd.to_path_buf(), cmd_rx, ev_tx, setup);
    let run = async {
        let mut out = Vec::new();
        for command in commands {
            cmd_tx.send(command).unwrap();
            loop {
                let event = ev_rx.recv().await.expect("events open");
                if let AppEvent::PermissionRequested { info, decision } = event {
                    let _ = decision.send(ApprovalDecision::Allow);
                    out.push(AppEvent::Notice(format!("asked:{}", info.tool_name)));
                    continue;
                }
                let answered = matches!(event, AppEvent::TurnComplete(_) | AppEvent::TurnFailed(_) | AppEvent::SessionRestored { .. } | AppEvent::ResumeRefused { .. } | AppEvent::ModelChanged(_))
                    || matches!(&event, AppEvent::Notice(n) if !n.contains("without asking"));
                out.push(event);
                if answered {
                    break;
                }
            }
        }
        cmd_tx.send(Command::Shutdown).unwrap();
        while let Some(event) = ev_rx.recv().await {
            out.push(event);
        }
        out
    };
    let (_, out) = tokio::join!(driver, run);
    out
}

fn prompt(text: &str) -> Command {
    Command::Prompt(text.into(), Vec::new())
}

fn notices(events: &[AppEvent]) -> Vec<String> {
    events.iter().filter_map(|e| if let AppEvent::Notice(n) = e { Some(n.clone()) } else { None }).collect()
}

/// Sends each prompt after the previous turn ended, answering permission cards with `policy`.
async fn session(
    provider: &Fake,
    cwd: &Path,
    prompts: &[&str],
    policy: impl Fn(&PermissionInfo) -> ApprovalDecision,
) -> Vec<AppEvent> {
    session_in(provider, cwd, plain(cwd), prompts, policy).await
}

async fn session_in(
    provider: &Fake,
    cwd: &Path,
    setup: Setup,
    prompts: &[&str],
    policy: impl Fn(&PermissionInfo) -> ApprovalDecision,
) -> Vec<AppEvent> {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let driver = drive(provider, cwd.to_path_buf(), cmd_rx, ev_tx, setup);
    let script = async {
        let mut out = Vec::new();
        for prompt in prompts {
            cmd_tx.send(Command::Prompt((*prompt).into(), Vec::new())).unwrap();
            loop {
                let event = ev_rx.recv().await.expect("events open");
                let ended = matches!(event, AppEvent::TurnComplete(_) | AppEvent::TurnFailed(_));
                if let AppEvent::PermissionRequested { info, decision } = event {
                    let _ = decision.send(policy(&info));
                    out.push(AppEvent::Notice(format!("asked:{}", info.tool_name)));
                    continue;
                }
                out.push(event);
                if ended {
                    break;
                }
            }
        }
        cmd_tx.send(Command::Shutdown).unwrap();
        while let Some(event) = ev_rx.recv().await {
            out.push(event);
        }
        out
    };
    let (_, out) = tokio::join!(driver, script);
    out
}

fn texts(events: &[AppEvent]) -> String {
    events.iter().filter_map(|e| if let AppEvent::AgentText(t) = e { Some(t.as_str()) } else { None }).collect()
}

fn asked(events: &[AppEvent]) -> Vec<String> {
    events.iter().filter_map(|e| if let AppEvent::Notice(n) = e { n.strip_prefix("asked:").map(str::to_owned) } else { None }).collect()
}

fn auto_allowed(events: &[AppEvent]) -> Vec<String> {
    events.iter().filter_map(|e| if let AppEvent::AutoAllowed { id, reason } = e { Some(format!("{id}: {reason}")) } else { None }).collect()
}

fn modes(events: &[AppEvent]) -> Vec<Mode> {
    events.iter().filter_map(|e| if let AppEvent::ModeChanged(m) = e { Some(*m) } else { None }).collect()
}

fn in_auto_mode(cwd: &Path, chat: Value) -> Setup {
    let mut chat = chat;
    chat["mode"] = json!("auto");
    Setup { policy: rules(json!({ "chat": chat })), ..plain(cwd) }
}

#[tokio::test]
async fn usage_is_reported_per_request() {
    let dir = tempfile::tempdir().unwrap();
    let usage = TokenUsage { input: 1200, output: 40, cached: 1000 };
    let fake = Fake::new(vec![vec![text("hi"), Ok(Delta::Usage(usage))]]);
    let events = script(&fake, dir.path(), plain(dir.path()), vec![prompt("go")]).await;
    assert!(events.iter().any(|e| matches!(e, AppEvent::Usage(u) if *u == usage)));
}

#[tokio::test]
async fn switching_the_model_keeps_the_conversation() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::new(vec![vec![text("first")]]);
    let commands = vec![prompt("one"), Command::SetModel("other-model".into()), prompt("two"), Command::SetModel("  ".into())];
    let events = script(&fake, dir.path(), plain(dir.path()), commands).await;
    assert!(events.iter().any(|e| matches!(e, AppEvent::ModelChanged(m) if m == "other-model")));
    let said: String = events.iter().filter_map(|e| if let AppEvent::AgentText(t) = e { Some(t.as_str()) } else { None }).collect();
    assert!(said.contains("other-model saw 3 messages"), "the new model got the whole conversation: {said}");
    assert!(notices(&events).iter().any(|n| n.starts_with("could not switch")));
}

#[tokio::test]
async fn an_allow_rule_skips_the_card_and_a_deny_rule_refuses_without_asking() {
    let dir = tempfile::tempdir().unwrap();
    let edit = |n: &str| json!({"path": n, "target": "", "replacement": "x"});
    let fake = Fake::new(vec![
        vec![call("c1", "edit_file", edit("src/a.txt"))],
        vec![call("c2", "edit_file", edit("migrations/1.sql"))],
        vec![call("c3", "edit_file", edit("other.txt"))],
        vec![text("done")],
    ]);
    let mut setup = plain(dir.path());
    setup.policy = rules(json!({"chat": {"allow": ["edit_file(src/**)", "edit_file(migrations/**)"], "deny": ["edit_file(migrations/**)"]}}));
    let events = script(&fake, dir.path(), setup, vec![prompt("go")]).await;
    assert_eq!(asked(&events), ["edit_file"], "only the call no rule covers asks");
    assert!(dir.path().join("src/a.txt").exists() && !dir.path().join("migrations/1.sql").exists());
    assert!(notices(&events).iter().any(|n| n.contains("your rule `edit_file(src/**)`")));
    assert!(matches!(&fake.seen.lock().unwrap()[2][4], Msg::ToolResult { output, .. } if output.contains("refused by the rule `edit_file(migrations/**)`")));
}

#[tokio::test]
async fn network_requests_ask_separately_and_are_refused_when_off() {
    let dir = tempfile::tempdir().unwrap();
    let online = json!({"cmd": "true", "network": true});
    let fake = Fake::new(vec![vec![call("c1", "run_command", online.clone())], vec![text("done")]]);
    let mut setup = plain(dir.path());
    setup.policy = rules(json!({"chat": {"network": "off"}}));
    let events = script(&fake, dir.path(), setup, vec![prompt("go")]).await;
    assert!(asked(&events).is_empty());
    assert!(matches!(&fake.seen.lock().unwrap()[1][2], Msg::ToolResult { output, .. } if output.contains("network access for commands is off")));
    // Allowing offline commands for the session still asks before one goes online.
    let fake = Fake::new(vec![
        vec![call("c1", "run_command", json!({"cmd": "true"}))],
        vec![call("c2", "run_command", json!({"cmd": "true"}))],
        vec![call("c3", "run_command", online)],
        vec![text("done")],
    ]);
    let events = session(&fake, dir.path(), &["go"], |info| {
        if info.title.contains("network") { ApprovalDecision::Reject } else { ApprovalDecision::AllowAlways }
    })
    .await;
    assert_eq!(asked(&events), ["run_command", "run_command"]);
    // Even an "always" answer to a network card covers only that call.
    let online = json!({"cmd": "true", "network": true});
    let fake = Fake::new(vec![vec![call("c1", "run_command", online.clone())], vec![call("c2", "run_command", online)], vec![text("done")]]);
    let events = session(&fake, dir.path(), &["go"], |_| ApprovalDecision::AllowAlways).await;
    assert_eq!(asked(&events), ["run_command", "run_command"]);
}

#[tokio::test]
async fn a_session_is_saved_resumed_and_forgotten() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let saving = |cwd: &Path| Setup { history_home: Some(home.clone()), sessions_home: Some(home.clone()), ..plain(cwd) };
    let first = Fake::new(vec![vec![text("first answer")]]);
    let events = script(&first, dir.path(), saving(dir.path()), vec![prompt("remember 42")]).await;
    let Some(AppEvent::Connected(info)) = events.first() else { panic!("connected first") };
    let id = info.session_id.clone();

    let second = Fake::new(vec![vec![text("it was 42")]]);
    let events = script(&second, dir.path(), saving(dir.path()), vec![Command::Resume("last".into()), prompt("what was it?")]).await;
    let restored = events.iter().find_map(|e| if let AppEvent::SessionRestored { session_id, entries } = e { Some((session_id, entries)) } else { None });
    let (session_id, entries) = restored.expect("restored");
    assert_eq!(session_id, &id);
    assert_eq!(entries, &[Restored::User("remember 42".into()), Restored::Agent("first answer".into())]);
    assert_eq!(second.seen.lock().unwrap()[0].len(), 3, "the model sees the resumed conversation");
    let saved = history::load_in(&home, dir.path(), &id).unwrap();
    assert_eq!(saved.messages.len(), 4, "the resumed session keeps its id and grows");

    let third = Fake::new(vec![vec![text("x")]]);
    let events = script(&third, dir.path(), saving(dir.path()), vec![Command::Forget, prompt("not kept")]).await;
    assert!(notices(&events).iter().any(|n| n.starts_with("deleted 1 saved session")), "{:?}", notices(&events));
    assert!(history::load_in(&home, dir.path(), "last").is_err(), "nothing kept after /forget, not even this session");

    // With saving switched off later, /forget still deletes what an earlier session saved.
    script(&Fake::new(vec![vec![text("x")]]), dir.path(), saving(dir.path()), vec![prompt("kept")]).await;
    let off = Setup { history_home: None, ..saving(dir.path()) };
    let events = script(&Fake::new(vec![]), dir.path(), off, vec![Command::Forget]).await;
    assert!(notices(&events).iter().any(|n| n.starts_with("deleted 1 saved session")), "{:?}", notices(&events));
    assert!(history::load_in(&home, dir.path(), "last").is_err());
}

#[tokio::test]
async fn a_conversation_open_elsewhere_is_not_resumed_underneath_its_writer() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let saving = |cwd: &Path| Setup { history_home: Some(home.clone()), sessions_home: Some(home.clone()), ..plain(cwd) };
    let events = script(&Fake::new(vec![vec![text("first answer")]]), dir.path(), saving(dir.path()), vec![prompt("remember 42")]).await;
    let Some(AppEvent::Connected(info)) = events.first() else { panic!("connected first") };
    let id = info.session_id.clone();

    // Another window is writing it now.
    let elsewhere = history::claim_soon(&home, dir.path(), &id).expect("free once the first engine ended");
    let events = script(&Fake::new(vec![]), dir.path(), saving(dir.path()), vec![Command::Resume(id.clone())]).await;
    assert!(events.iter().any(|e| matches!(e, AppEvent::ResumeRefused { session_id, why } if session_id == &id && why.contains("open in another window"))), "refused, with the reason");
    assert!(!events.iter().any(|e| matches!(e, AppEvent::SessionRestored { .. })), "nothing was restored");

    // Closed there: this one can take it.
    drop(elsewhere);
    let events = script(&Fake::new(vec![]), dir.path(), saving(dir.path()), vec![Command::Resume(id)]).await;
    assert!(events.iter().any(|e| matches!(e, AppEvent::SessionRestored { .. })));
}

#[tokio::test]
async fn with_history_off_nothing_is_written_and_resume_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::new(vec![vec![text("ok")]]);
    let events = script(&fake, dir.path(), plain(dir.path()), vec![prompt("hi"), Command::Resume("last".into())]).await;
    assert!(notices(&events).iter().any(|n| n.contains("history is off")));
}

#[tokio::test]
async fn streams_text_then_ends_turn() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::new(vec![vec![text("he"), text("llo")]]);
    let events = session(&fake, dir.path(), &["hi"], |_| ApprovalDecision::Reject).await;
    assert!(matches!(&events[0], AppEvent::Connected(info) if info.transport == "native · fake"));
    assert_eq!(texts(&events), "hello");
    assert!(events.iter().any(|e| matches!(e, AppEvent::TurnComplete(StopReason::EndTurn))));
    assert!(matches!(events.last(), Some(AppEvent::Closed)));
}

#[tokio::test]
async fn stream_error_fails_the_turn_and_drops_the_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::new(vec![vec![Err(ProviderError::Other("boom".into()))], vec![text("ok")]]);
    let events = session(&fake, dir.path(), &["a", "b"], |_| ApprovalDecision::Reject).await;
    assert_eq!(events.iter().filter(|e| matches!(e, AppEvent::TurnFailed(m) if m == "boom")).count(), 1);
    // "a" got no answer, so the second request carries only "b".
    assert_eq!(fake.seen.lock().unwrap()[1], vec![Msg::User { text: "b".into() }]);
}

#[tokio::test]
async fn read_tool_runs_without_asking_and_feeds_the_next_round() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "alpha\n").unwrap();
    let fake = Fake::new(vec![vec![call("c1", "read_file", json!({"path":"a.txt"}))], vec![text("done")]]);
    let events = session(&fake, dir.path(), &["read it"], |_| ApprovalDecision::Reject).await;
    assert!(asked(&events).is_empty());
    assert_eq!(texts(&events), "done");
    let seen = fake.seen.lock().unwrap();
    assert!(matches!(&seen[1][2], Msg::ToolResult { id, output } if id == "c1" && output.contains("alpha")));
    assert!(events.iter().any(|e| matches!(e, AppEvent::ToolCallUpdated(p) if p.status == Some(ToolStatus::Completed))));
}

#[tokio::test]
async fn edit_asks_first_and_a_rejection_leaves_the_file_alone() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "old").unwrap();
    let args = json!({"path":"a.txt","target":"old","replacement":"new"});
    let fake = Fake::new(vec![vec![call("c1", "edit_file", args)], vec![text("ok")]]);
    let events = session(&fake, dir.path(), &["edit"], |_| ApprovalDecision::Reject).await;
    assert_eq!(asked(&events), ["edit_file"]);
    assert_eq!(std::fs::read_to_string(dir.path().join("a.txt")).unwrap(), "old");
    // The card carried the diff before anything ran.
    let started = events.iter().find_map(|e| if let AppEvent::ToolCallStarted(i) = e { Some(i) } else { None }).unwrap();
    assert_eq!(started.diffs[0].new_text, "new");
    assert!(matches!(&fake.seen.lock().unwrap()[1][2], Msg::ToolResult { output, .. } if output.contains("rejected")));
}

#[tokio::test]
async fn hooks_can_block_and_give_feedback() {
    struct BlockRunHooks;
    impl Hooks for BlockRunHooks {
        fn evaluate_pre_tool_use(&self, tool_name: &str, _tool_args: &Value) -> HookDecision {
            if tool_name == "run_command" {
                HookDecision::Block { reason: "blocked by lifecycle hook".into() }
            } else {
                HookDecision::Allow
            }
        }
        fn evaluate_post_tool_use(&self, _tool_name: &str, _tool_args: &Value, _output: &str, _success: bool) -> HookDecision {
            HookDecision::Feedback { reason: "hook feedback note".into() }
        }
    }

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "alpha").unwrap();
    let fake = Fake::new(vec![
        vec![call("c1", "read_file", json!({"path":"a.txt"}))],
        vec![call("c2", "run_command", json!({"cmd":"ls"}))],
        vec![text("done")],
    ]);
    let mut setup = plain(dir.path());
    setup.hooks = Box::new(BlockRunHooks);
    let events = session_in(&fake, dir.path(), setup, &["go"], |_| ApprovalDecision::Allow).await;
    assert!(asked(&events).is_empty(), "pre-hook blocked before permission card");
    let seen = fake.seen.lock().unwrap();
    assert!(matches!(&seen[1][2], Msg::ToolResult { output, .. } if output.contains("alpha") && output.contains("hook feedback note")));
    assert!(matches!(&seen[2][4], Msg::ToolResult { output, .. } if output.contains("blocked by lifecycle hook")));
}

#[tokio::test]
async fn the_guard_refuses_git_and_env_writes_and_recursive_deletes_without_asking() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::new(vec![
        vec![call("c1", "edit_file", json!({"path":".git/config","target":"","replacement":"x"}))],
        vec![call("c2", "run_command", json!({"cmd":"rm -rf ~"}))],
        vec![text("done")],
    ]);
    let events = session(&fake, dir.path(), &["go"], |_| ApprovalDecision::Allow).await;
    assert!(asked(&events).is_empty(), "a blocked call is refused before any prompt");
    let seen = fake.seen.lock().unwrap();
    assert!(matches!(&seen[1][2], Msg::ToolResult { output, .. } if output.contains("GUARD REFUSAL")));
    assert!(matches!(&seen[2][4], Msg::ToolResult { output, .. } if output.contains("GUARD REFUSAL")));
}

#[tokio::test]
async fn allow_always_asks_once_per_tool() {
    let dir = tempfile::tempdir().unwrap();
    let edit = |n: &str| json!({"path":n,"target":"","replacement":"x"});
    let fake = Fake::new(vec![
        vec![call("c1", "edit_file", edit("one.txt"))],
        vec![call("c2", "edit_file", edit("two.txt"))],
        vec![text("done")],
    ]);
    let events = session(&fake, dir.path(), &["go"], |_| ApprovalDecision::AllowAlways).await;
    assert_eq!(asked(&events), ["edit_file"]);
    assert!(dir.path().join("one.txt").exists() && dir.path().join("two.txt").exists());
}

#[tokio::test]
async fn allow_always_on_benign_program_never_skips_destructive_gate() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::new(vec![
        vec![call("c1", "run_command", json!({"cmd":"true"}))],
        vec![call("c2", "run_command", json!({"cmd":"true"}))],
        vec![call("c3", "run_command", json!({"cmd":"git reset --hard HEAD"}))],
        vec![text("done")],
    ]);
    let events = session(&fake, dir.path(), &["go"], |info| {
        if info.raw_input.as_ref().and_then(|v| v.get("cmd")).and_then(|v| v.as_str()).is_some_and(|c| c.contains("reset")) {
            ApprovalDecision::Reject
        } else {
            ApprovalDecision::AllowAlways
        }
    })
    .await;
    assert_eq!(asked(&events), ["run_command", "run_command"]);
}

#[tokio::test]
async fn round_limit_stops_a_runaway_loop() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "x").unwrap();
    let rounds = (0..MAX_ROUNDS + 5).map(|i| vec![call(&format!("c{i}"), "read_file", json!({"path":"a.txt"}))]).collect();
    let fake = Fake::new(rounds);
    let events = session(&fake, dir.path(), &["loop"], |_| ApprovalDecision::Reject).await;
    assert!(events.iter().any(|e| matches!(e, AppEvent::TurnComplete(StopReason::MaxTurnRequests))));
    assert_eq!(fake.seen.lock().unwrap().len(), MAX_ROUNDS);
}

#[tokio::test]
async fn identical_calls_get_a_nudge_then_a_refusal_without_running() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "x").unwrap();
    let mut rounds: Vec<_> = (0..6).map(|i| vec![call(&format!("c{i}"), "read_file", json!({"path":"a.txt"}))]).collect();
    rounds.push(vec![text("done")]);
    let fake = Fake::new(rounds);
    session(&fake, dir.path(), &["loop"], |_| ApprovalDecision::Reject).await;
    let seen = fake.seen.lock().unwrap();
    let result = |round: usize| match seen[round].last() {
        Some(Msg::ToolResult { output, .. }) => output.clone(),
        other => panic!("{other:?}"),
    };
    assert!(!result(1).contains("Notice") && !result(2).contains("Notice"));
    assert!(result(3).contains("3 times consecutively"));
    assert!(result(5).starts_with("Refused"), "{}", result(5));
}

#[tokio::test]
async fn only_the_core_tools_go_out_on_a_small_model_and_the_system_prompt_is_stable() {
    struct Spy(Mutex<Vec<(String, Vec<String>)>>);
    impl Provider for Spy {
        fn model(&self) -> &str {
            "llama3"
        }

        fn stream<'a>(
            &'a self,
            system: &'a str,
            _history: Vec<Msg>,
            tools: &'a [ToolSpec],
        ) -> BoxFuture<'a, Result<BoxStream<'a, Result<Delta, ProviderError>>, ProviderError>> {
            self.0.lock().unwrap().push((system.to_owned(), tools.iter().map(|t| t.name.to_string()).collect()));
            Box::pin(async { Ok(stream::iter(vec![Ok(Delta::Text("ok".into()))]).boxed()) })
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let spy = Spy(Mutex::new(Vec::new()));
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let driver = drive(&spy, dir.path().to_path_buf(), cmd_rx, ev_tx, plain(dir.path()));
    let script = async {
        for prompt in ["hello", "again"] {
            cmd_tx.send(Command::Prompt(prompt.into(), Vec::new())).unwrap();
            while !matches!(ev_rx.recv().await, Some(AppEvent::TurnComplete(_))) {}
        }
        cmd_tx.send(Command::Shutdown).unwrap();
    };
    tokio::join!(driver, script);
    let seen = spy.0.lock().unwrap();
    assert_eq!(seen[0].1, ["read_file", "edit_file", "run_command", "code_search"]);
    assert_eq!(seen[0], seen[1]);
    assert!(seen[0].0.starts_with("You are TestBrand, "), "{}", seen[0].0);
}

#[tokio::test]
async fn a_fixed_command_becomes_a_fact_for_the_next_session() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let fake = Fake::new(vec![
        vec![call("c1", "run_command", json!({"cmd":"false"}))],
        vec![call("c2", "run_command", json!({"cmd":"false || true"}))],
        vec![text("done")],
    ]);
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let driver = drive(&fake, dir.path().to_path_buf(), cmd_rx, ev_tx, Setup { state_dir: Some(state.clone()), ..plain(dir.path()) });
    let script = async {
        cmd_tx.send(Command::Prompt("go".into(), Vec::new())).unwrap();
        loop {
            match ev_rx.recv().await {
                Some(AppEvent::PermissionRequested { decision, .. }) => {
                    let _ = decision.send(ApprovalDecision::AllowAlways);
                }
                Some(AppEvent::TurnComplete(_)) => break,
                _ => {}
            }
        }
        cmd_tx.send(Command::Shutdown).unwrap();
    };
    tokio::join!(driver, script);
    let tools = harness_context::toolprune::ToolPruner::load(&state.join("tools.json"));
    assert_eq!(tools.usage(dir.path(), "run_command"), 2);
    assert!(state.join("skills.json").exists());
}

#[tokio::test]
async fn auto_mode_runs_offline_commands_and_read_only_fetches_without_asking() {
    let dir = tempfile::tempdir().unwrap();
    let fetch = json!({"cmd": "curl -sS --max-time 2 https://example.invalid/x", "network": true});
    let fake = Fake::new(vec![
        vec![call("c1", "run_command", json!({"cmd": "true"}))],
        vec![call("c2", "run_command", fetch)],
        vec![call("c3", "edit_file", json!({"path": "src/a.txt", "target": "", "replacement": "x"}))],
        vec![text("done")],
    ]);
    let events = session_in(&fake, dir.path(), in_auto_mode(dir.path(), json!({})), &["go"], |_| ApprovalDecision::Reject).await;
    assert!(asked(&events).is_empty(), "{:?}", asked(&events));
    assert_eq!(auto_allowed(&events), ["c1: sandboxed, offline", "c2: read-only fetch", "c3: edit inside the project"]);
    assert!(notices(&events).iter().all(|n| !n.contains("without asking")), "auto mode says so on the row, not in a notice");
    assert!(dir.path().join("src/a.txt").exists(), "the judged call ran");
    assert_eq!(modes(&events), [Mode::Auto], "the session announces its starting mode");
    assert!(matches!(&events[1], AppEvent::ModeChanged(Mode::Auto)), "right after Connected");
}

#[tokio::test]
async fn auto_mode_still_asks_for_a_post_and_git_reset_hard_with_a_reason() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::new(vec![
        vec![call("c1", "run_command", json!({"cmd": "curl -X POST https://example.com", "network": true}))],
        vec![call("c2", "run_command", json!({"cmd": "git reset --hard HEAD~1"}))],
        vec![text("done")],
    ]);
    let reasons = Mutex::new(Vec::new());
    let events = session_in(&fake, dir.path(), in_auto_mode(dir.path(), json!({})), &["go"], |info| {
        reasons.lock().unwrap().push(info.reason.clone());
        ApprovalDecision::Reject
    })
    .await;
    assert_eq!(asked(&events), ["run_command", "run_command"]);
    assert!(auto_allowed(&events).is_empty());
    let reasons = reasons.into_inner().unwrap();
    assert_eq!(reasons[0].as_deref(), Some("needs the network to POST"));
    assert!(reasons[1].as_deref().is_some_and(|r| r.contains("git reset --hard")), "{reasons:?}");
    assert!(matches!(&fake.seen.lock().unwrap()[2][4], Msg::ToolResult { output, .. } if output.contains("rejected")), "a rejected card still refuses");

    // Ask mode never consults the judge: the card has no reason.
    let fake = Fake::new(vec![vec![call("c1", "run_command", json!({"cmd": "true"}))], vec![text("done")]]);
    let reasons = Mutex::new(Vec::new());
    let events = session(&fake, dir.path(), &["go"], |info| {
        reasons.lock().unwrap().push(info.reason.clone());
        ApprovalDecision::Reject
    })
    .await;
    assert_eq!(reasons.into_inner().unwrap(), [None]);
    assert!(auto_allowed(&events).is_empty());
    assert_eq!(modes(&events), [Mode::Ask]);
}

#[tokio::test]
async fn deny_rules_and_network_off_win_over_auto_mode() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::new(vec![
        vec![call("c1", "run_command", json!({"cmd": "cargo test -p x"}))],
        vec![call("c2", "run_command", json!({"cmd": "curl -sS https://example.com", "network": true}))],
        vec![call("c3", "edit_file", json!({"path": "src/a.txt", "target": "", "replacement": "x"}))],
        vec![call("c4", "edit_file", json!({"path": ".git/config", "target": "", "replacement": "x"}))],
        vec![text("done")],
    ]);
    let setup = in_auto_mode(dir.path(), json!({"network": "off", "deny": ["run_command(cargo test*)"], "allow": ["edit_file(src/**)"]}));
    let events = session_in(&fake, dir.path(), setup, &["go"], |_| ApprovalDecision::Allow).await;
    assert!(asked(&events).is_empty());
    assert!(auto_allowed(&events).is_empty(), "rules, network-off and the guard decide before auto mode is consulted");
    assert!(notices(&events).iter().any(|n| n.contains("your rule `edit_file(src/**)`")), "an allow rule still says so");
    let seen = fake.seen.lock().unwrap();
    assert!(matches!(&seen[1][2], Msg::ToolResult { output, .. } if output.contains("refused by the rule `run_command(cargo test*)`")));
    assert!(matches!(&seen[2][4], Msg::ToolResult { output, .. } if output.contains("network access for commands is off")));
    assert!(matches!(&seen[4][8], Msg::ToolResult { output, .. } if output.contains("GUARD REFUSAL")));
}

#[tokio::test]
async fn set_mode_applies_mid_session() {
    let dir = tempfile::tempdir().unwrap();
    let edit = |n: &str| json!({"path": n, "target": "", "replacement": "x"});
    let fake = Fake::new(vec![
        vec![call("c1", "edit_file", edit("one.txt"))],
        vec![call("c2", "edit_file", edit("two.txt"))],
        vec![text("first done")],
        vec![call("c3", "edit_file", edit("three.txt"))],
        vec![text("second done")],
    ]);
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let driver = drive(&fake, dir.path().to_path_buf(), cmd_rx, ev_tx, plain(dir.path()));
    let run = async {
        let mut out = Vec::new();
        cmd_tx.send(prompt("one")).unwrap();
        let mut switched = false;
        loop {
            match ev_rx.recv().await.expect("events open") {
                AppEvent::PermissionRequested { info, decision } => {
                    out.push(AppEvent::Notice(format!("asked:{}", info.tool_call_id)));
                    if !switched {
                        switched = true;
                        cmd_tx.send(Command::SetMode(Mode::Auto)).unwrap();
                        loop {
                            let event = ev_rx.recv().await.expect("events open");
                            let landed = matches!(event, AppEvent::ModeChanged(Mode::Auto));
                            out.push(event);
                            if landed {
                                break;
                            }
                        }
                    }
                    let _ = decision.send(ApprovalDecision::Allow);
                }
                event @ AppEvent::TurnComplete(_) => {
                    out.push(event);
                    break;
                }
                event => out.push(event),
            }
        }
        cmd_tx.send(Command::SetMode(Mode::Ask)).unwrap();
        cmd_tx.send(prompt("two")).unwrap();
        loop {
            match ev_rx.recv().await.expect("events open") {
                AppEvent::PermissionRequested { info, decision } => {
                    out.push(AppEvent::Notice(format!("asked:{}", info.tool_call_id)));
                    let _ = decision.send(ApprovalDecision::Allow);
                }
                event @ AppEvent::TurnComplete(_) => {
                    out.push(event);
                    break;
                }
                event => out.push(event),
            }
        }
        cmd_tx.send(Command::Shutdown).unwrap();
        while let Some(event) = ev_rx.recv().await {
            out.push(event);
        }
        out
    };
    let (_, events) = tokio::join!(driver, run);
    assert_eq!(asked(&events), ["c1", "c3"]);
    assert_eq!(auto_allowed(&events), ["c2: edit inside the project"]);
    assert_eq!(modes(&events), [Mode::Ask, Mode::Auto, Mode::Ask]);
    assert!(notices(&events).iter().all(|n| !n.contains("still running")), "a mode switch is not refused mid-turn");
    assert!(["one.txt", "two.txt", "three.txt"].iter().all(|f| dir.path().join(f).exists()));
}

#[test]
fn text_attachments_are_inlined_images_skipped() {
    let out = with_attachments(
        "see".into(),
        &[
            Attachment::Text { uri: "file:///a".into(), text: "body".into() },
            Attachment::Image { mime: "image/png".into(), data_base64: "AA".into() },
        ],
    );
    assert!(out.contains("<file uri=\"file:///a\">\nbody\n</file>"));
    assert!(!out.contains("AA"));
}

#[tokio::test]
async fn context_overflow_variant_triggers_compaction_and_retry_without_word_match() {
    type StreamPlan = Result<Vec<Result<Delta, ProviderError>>, ProviderError>;
    struct OverflowThenOk(Mutex<VecDeque<StreamPlan>>);
    impl Provider for OverflowThenOk {
        fn model(&self) -> &str {
            "overflow-test"
        }

        fn stream<'a>(
            &'a self,
            _system: &'a str,
            _history: Vec<Msg>,
            _tools: &'a [ToolSpec],
        ) -> BoxFuture<'a, Result<BoxStream<'a, Result<Delta, ProviderError>>, ProviderError>> {
            let next = self.0.lock().unwrap().pop_front().unwrap();
            Box::pin(async move { next.map(|items| stream::iter(items).boxed()) })
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let provider = OverflowThenOk(Mutex::new(VecDeque::from([
        Ok(vec![text("r1")]),
        Ok(vec![text("r2")]),
        Err(ProviderError::ContextOverflow { limit: Some(8192), message: "window full".into() }),
        Ok(vec![text("recovered")]),
        Err(ProviderError::Other("context token maximum too long".into())),
    ])));
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let driver = drive(&provider, dir.path().to_path_buf(), cmd_rx, ev_tx, plain(dir.path()));
    let run = async {
        let mut out = Vec::new();
        for p in ["p1", "p2", "p3", "p4"] {
            cmd_tx.send(prompt(p)).unwrap();
            loop {
                let ev = ev_rx.recv().await.expect("events open");
                let done = matches!(ev, AppEvent::TurnComplete(_) | AppEvent::TurnFailed(_));
                out.push(ev);
                if done {
                    break;
                }
            }
        }
        cmd_tx.send(Command::Shutdown).unwrap();
        while let Some(ev) = ev_rx.recv().await {
            out.push(ev);
        }
        out
    };
    let (_, events) = tokio::join!(driver, run);
    assert!(events.iter().any(|e| matches!(e, AppEvent::Compacted { .. })), "ContextOverflow triggers compaction");
    assert_eq!(texts(&events), "r1r2recovered");
    assert!(
        events.iter().any(|e| matches!(e, AppEvent::TurnFailed(m) if m == "context token maximum too long")),
        "ProviderError::Other with context words does not trigger compaction"
    );
}

#[tokio::test]
async fn context_event_surfaces_prefix_tracker_usage_and_offload_metrics() {
    let dir = tempfile::tempdir().unwrap();
    let big_file = format!("START\n{}\nEND", "a".repeat(8_000));
    std::fs::write(dir.path().join("big.txt"), &big_file).unwrap();
    let state = dir.path().join("state");

    let fake = Fake::new(vec![
        vec![
            call("c1", "read_file", json!({"path": "big.txt"})),
            Ok(Delta::Usage(TokenUsage { input: 1_000, output: 50, cached: 0 })),
        ],
        vec![
            text("done"),
            Ok(Delta::Usage(TokenUsage { input: 1_200, output: 30, cached: 900 })),
        ],
    ]);
    let setup = Setup { state_dir: Some(state.clone()), ..plain(dir.path()) };
    let events = session_in(&fake, dir.path(), setup, &["read big.txt"], |_| ApprovalDecision::Reject).await;

    let last_ctx = events
        .iter()
        .rev()
        .find_map(|e| if let AppEvent::Context(c) = e { Some(c) } else { None })
        .expect("Context event emitted");

    assert_eq!(last_ctx.metrics.prefix_requests, 2);
    assert_eq!(last_ctx.metrics.prefix_breaks, 0);
    assert_eq!(last_ctx.metrics.offloads, 1);
    assert_eq!(last_ctx.metrics.input_tokens, 2_200);
    assert_eq!(last_ctx.metrics.cached_tokens, 900);
    assert!((last_ctx.metrics.cache_hit_rate() - 900.0 / 2_200.0).abs() < 1e-9);

    // B2: only the sandbox-readable `offload` folder receives the offloaded file; `state_dir/offloaded` stays absent.
    assert_eq!(std::fs::read_dir(dir.path().join(".offload")).unwrap().count(), 1);
    assert!(!state.join("offloaded").exists());
}

#[tokio::test]
async fn window_aware_compaction_triggers_at_eighty_percent_and_preserves_tool_pairs() {
    struct SmallWindow(Mutex<VecDeque<Vec<Result<Delta, ProviderError>>>>, Mutex<Vec<Vec<Msg>>>);
    impl Provider for SmallWindow {
        fn model(&self) -> &str {
            "small-window"
        }
        fn window(&self) -> usize {
            // 0.8 * 250 = 200 tokens threshold.
            250
        }
        fn stream<'a>(
            &'a self,
            _system: &'a str,
            history: Vec<Msg>,
            _tools: &'a [ToolSpec],
        ) -> BoxFuture<'a, Result<BoxStream<'a, Result<Delta, ProviderError>>, ProviderError>> {
            self.1.lock().unwrap().push(history);
            let items = self.0.lock().unwrap().pop_front().unwrap();
            Box::pin(async move { Ok(stream::iter(items).boxed()) })
        }
    }

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "x".repeat(600)).unwrap();
    let provider = SmallWindow(
        Mutex::new(VecDeque::from([
            vec![call("c1", "read_file", json!({"path": "a.txt"}))],
            vec![text(&"reply ".repeat(80))],
            vec![call("c2", "read_file", json!({"path": "a.txt"}))],
            vec![text("done")],
        ])),
        Mutex::new(Vec::new()),
    );

    let events = {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let driver = drive(&provider, dir.path().to_path_buf(), cmd_rx, ev_tx, plain(dir.path()));
        let run = async {
            let mut out = Vec::new();
            for p in ["turn one", "turn two"] {
                cmd_tx.send(prompt(p)).unwrap();
                loop {
                    let ev = ev_rx.recv().await.expect("events open");
                    let done = matches!(ev, AppEvent::TurnComplete(_) | AppEvent::TurnFailed(_));
                    out.push(ev);
                    if done {
                        break;
                    }
                }
            }
            cmd_tx.send(Command::Shutdown).unwrap();
            while let Some(ev) = ev_rx.recv().await {
                out.push(ev);
            }
            out
        };
        tokio::join!(driver, run).1
    };

    assert!(events.iter().any(|e| matches!(e, AppEvent::Compacted { .. })));
    // Every request seen by the provider has zero orphaned ToolResults.
    for req in provider.1.lock().unwrap().iter() {
        let mut seen = std::collections::HashSet::new();
        for m in req {
            match m {
                Msg::Assistant { calls, .. } => {
                    for c in calls {
                        seen.insert(c.id.clone());
                    }
                }
                Msg::ToolResult { id, .. } => assert!(seen.contains(id), "orphaned ToolResult {id} in {req:?}"),
                Msg::User { .. } => {}
            }
        }
    }
}
