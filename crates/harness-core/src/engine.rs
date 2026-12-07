//! The sans-I/O chat agent loop: history in memory (and on disk via [`crate::history`]), a streamed model turn,
//! tool calls through policy, guard, hooks, and the permission gate, repeating until the model answers without a tool.

use std::collections::{BTreeSet, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use harness_context::cache_align::{self, PrefixTracker};
use harness_context::loopguard::{GuardDecision, LoopGuard, ToolCall};
use harness_context::microskills::{CommandOutcome, MicroSkills};
use harness_context::toolprune::ToolPruner;
use harness_context::{ContextMetrics, OffloadStore, Profile};
use futures::StreamExt;
use harness_protocol::{Call, Msg};
use harness_sandbox::{Confinement, Sandbox};
use harness_security::HarnessEnv;
use harness_security::guard::{self, GuardVerdict};
use harness_security::policy::auto::{self, Judgement};
use harness_security::policy::hooks::HookDecision;
use harness_security::policy::{self, Mode, Network, Policy};
use tokio::sync::mpsc;
use tokio::sync::oneshot;

use crate::brand::{default_system_prompt, project_instructions};
use crate::compact::{
    age_history, compact_history_if_needed, estimate_context_breakdown, force_compact_history,
};
use crate::events::{AppEvent, Restored, SessionInfo, StopReason, ToolCallInfo, ToolCallPatch, ToolKind, ToolStatus};
use crate::history;
use crate::hooks::Hooks;
use crate::permission::{self, ApprovalDecision, Verdict};
use crate::provider::{Delta, Provider, ProviderError, ToolSpec};
use crate::tool::{ProtocolToolKind, ToolCx, ToolRegistry};

/// Model round-trips per prompt before the turn pauses. 25 cut an ordinary two-file refactor short (dogfood,
/// 2026-12-06: a read-grep-edit-test loop used them up); every tool call still asks or passes the auto judge.
pub const MAX_ROUNDS: usize = 50;

/// Something sent with a prompt: an image (a pasted screenshot, a dropped picture) or a file's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Attachment {
    /// Base64-encoded image bytes and their MIME type.
    Image { mime: String, data_base64: String },
    /// A text file, with its `file://` URI.
    Text { uri: String, text: String },
}

/// Commands accepted by the engine loop.
#[derive(Debug)]
pub enum Command {
    Prompt(String, Vec<Attachment>),
    /// Load a saved session (`last`, an id or a prefix) in place of this one's conversation.
    Resume(String),
    /// Delete this project's saved sessions and stop saving this one.
    Forget,
    /// Answer with this model from the next request on (between turns).
    SetModel(String),
    /// Who answers approvals from now on: the person (`Ask`) or `auto::judge` first (`Auto`).
    SetMode(Mode),
    /// Restricts `auto` mode file edits to these relative path prefixes (`empty` = whole project).
    SetScope(Vec<String>),
    Cancel,
    Shutdown,
}

pub type Events = mpsc::UnboundedSender<AppEvent>;
pub type Commands = mpsc::UnboundedReceiver<Command>;

/// Dependencies and initial configuration injected into [`drive`].
pub struct Setup {
    /// Validated environment snapshot (`home`, `user_home`, `brand`).
    pub env: HarnessEnv,
    /// Builds the provider for a model the person switches to.
    pub switch: fn(&str) -> Result<Box<dyn Provider>, ProviderError>,
    /// Tool registry (built-ins plus any MCP or domain tools).
    pub tools: ToolRegistry,
    /// Confinement sandbox used to run [`crate::tool::ToolPlan::Exec`] plans.
    pub sandbox: Arc<dyn Sandbox>,
    /// Pre- and post-tool lifecycle hooks.
    pub hooks: Box<dyn Hooks>,
    /// Optional system prompt override; `None` builds the default from `env.brand`.
    pub system_prompt: Option<String>,
    /// Extra project instruction filenames checked after `<BRAND>.md` and `.<brand>/<BRAND>.md`.
    pub extra_project_instructions: Vec<String>,
    /// Notices emitted right after session startup (`Connected` / `ModeChanged` / policy warnings).
    pub startup_notices: Vec<String>,
    /// Where offloaded tool outputs go.
    pub offload: PathBuf,
    /// Economizer state directory (`None` disables reading/writing economizer state).
    pub state_dir: Option<PathBuf>,
    pub policy: Policy,
    pub history_home: Option<PathBuf>,
    pub sessions_home: Option<PathBuf>,
}

enum Interrupt {
    Cancel,
    Shutdown,
}

/// Awaits `fut`, but gives up the moment the user cancels or the session is shut down. A mode switch lands at once,
/// so the next call this turn is judged under it.
async fn interruptible<F: Future>(
    fut: F,
    commands: &mut Commands,
    events: &Events,
    mode: &ModeSwitch,
) -> Result<F::Output, Interrupt> {
    tokio::pin!(fut);
    loop {
        tokio::select! {
            biased;
            command = commands.recv() => match command {
                Some(Command::Cancel) => return Err(Interrupt::Cancel),
                Some(Command::Shutdown) | None => return Err(Interrupt::Shutdown),
                Some(Command::SetMode(next)) => set_mode(mode, next, events),
                Some(Command::SetScope(next)) => set_scope(mode, next, events),
                Some(Command::Prompt(..) | Command::Resume(_) | Command::Forget | Command::SetModel(_)) => {
                    let _ = events.send(AppEvent::Notice("a turn is still running; wait or cancel it first".into()));
                }
            },
            out = &mut fut => return Ok(out),
        }
    }
}

fn set_mode(mode: &ModeSwitch, next: Mode, events: &Events) {
    mode.set(next);
    let _ = events.send(AppEvent::ModeChanged(next));
}

fn set_scope(mode: &ModeSwitch, next: Vec<String>, events: &Events) {
    mode.set_scope(next.clone());
    let _ = events.send(AppEvent::ScopeChanged(next));
}

/// The session's mode and pinned write scope, switched through a shared reference by the command loop while a turn
/// holds the agent. Atomic + `std::sync::Mutex` keeps the session future `Send`.
struct ModeSwitch {
    auto: AtomicBool,
    scope: std::sync::Mutex<Vec<String>>,
}

impl ModeSwitch {
    fn new(mode: Mode) -> Self {
        Self { auto: AtomicBool::new(mode == Mode::Auto), scope: std::sync::Mutex::new(Vec::new()) }
    }

    fn get(&self) -> Mode {
        if self.auto.load(Ordering::Relaxed) { Mode::Auto } else { Mode::Ask }
    }

    fn set(&self, mode: Mode) {
        self.auto.store(mode == Mode::Auto, Ordering::Relaxed);
    }

    fn scope(&self) -> Vec<String> {
        self.scope.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn set_scope(&self, next: Vec<String>) {
        *self.scope.lock().unwrap_or_else(|e| e.into_inner()) = next;
    }
}

struct Agent<'a> {
    provider: &'a dyn Provider,
    /// The model the person switched to, in place of `provider`.
    switched: Option<Box<dyn Provider>>,
    env: HarnessEnv,
    cwd: PathBuf,
    offload: PathBuf,
    /// Tools the user chose "always allow" for, this session (`permission::always_key`).
    always: HashSet<String>,
    economizer: Economizer,
    policy: Policy,
    /// Who answers a call no rule decides: the person (`ask`), or `auto::judge` first (`auto`). Starts at `chat.mode`;
    /// `Command::SetMode` changes it, mid-turn too.
    mode: ModeSwitch,
    tools: ToolRegistry,
    sandbox: Arc<dyn Sandbox>,
    hooks: Box<dyn Hooks>,
    base_system_prompt: String,
    extra_project_instructions: Vec<String>,
}

/// Where this conversation is saved after each turn, if anywhere.
struct Keeper {
    home: Option<PathBuf>,
    id: String,
    /// The first failure is reported; later ones are not.
    warned: bool,
    /// Held while this engine writes `id`: no other window or terminal can resume the same conversation under it.
    claim: Option<history::Claim>,
}

impl Keeper {
    fn save(&mut self, cwd: &Path, model: &str, history: &[Msg], events: &Events) {
        let Some(home) = &self.home else { return };
        if history.is_empty() {
            return;
        }
        if self.claim.is_none() {
            self.claim = history::claim_in(home, cwd, &self.id).ok();
        }
        if let Err(error) = history::save_in(home, cwd, &self.id, model, history)
            && !std::mem::replace(&mut self.warned, true)
        {
            let _ = events.send(AppEvent::Notice(format!("this session could not be saved: {error}")));
        }
    }
}

/// A one-line reminder of what a tool call was given, for a resumed transcript.
fn call_summary(call: &Call) -> String {
    let arg = ["cmd", "path", "pattern"].iter().find_map(|k| call.args.get(*k).and_then(|v| v.as_str())).unwrap_or_default();
    let line = arg.lines().next().unwrap_or_default();
    if line.chars().count() > 80 { format!("{}…", line.chars().take(79).collect::<String>()) } else { line.to_owned() }
}

fn restored(history: &[Msg]) -> Vec<Restored> {
    let mut out = Vec::new();
    for msg in history {
        match msg {
            Msg::User { text } => out.push(Restored::User(text.clone())),
            Msg::Assistant { text, calls } => {
                if !text.is_empty() {
                    out.push(Restored::Agent(text.clone()));
                }
                out.extend(calls.iter().map(|c| Restored::Tool { name: c.name.clone(), summary: call_summary(c) }));
            }
            Msg::ToolResult { .. } => {}
        }
    }
    out
}

/// Token-saving state for one session. With no `state_dir` nothing is read from or written to disk.
struct Economizer {
    profile: Profile,
    state_dir: Option<PathBuf>,
    pruner: ToolPruner,
    skills: MicroSkills,
    guard: LoopGuard,
    prefix: PrefixTracker,
    metrics: ContextMetrics,
    /// Tools sent so far this session. It only grows, so the tool list (part of the cached prefix) changes rarely.
    active: BTreeSet<String>,
    /// The system prompt, fixed at the first prompt of the session.
    system: Option<String>,
    commands: Vec<CommandOutcome>,
}

impl Economizer {
    fn new(model: &str, state_dir: Option<PathBuf>) -> Self {
        let (pruner, skills) = match &state_dir {
            Some(dir) => (ToolPruner::load(&dir.join("tools.json")), MicroSkills::load(&dir.join("skills.json"))),
            None => (ToolPruner::default(), MicroSkills::default()),
        };
        Self {
            profile: Profile::for_model(model),
            state_dir,
            pruner,
            skills,
            guard: LoopGuard::default(),
            prefix: PrefixTracker::default(),
            metrics: ContextMetrics::new(),
            active: BTreeSet::new(),
            system: None,
            commands: Vec::new(),
        }
    }

    /// Learned facts and tool usage go to disk when the session ends. Failures are ignored: this is an optimisation.
    fn persist(&mut self, cwd: &Path) {
        let Some(dir) = &self.state_dir else { return };
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        self.skills.fold(cwd, &self.commands, now);
        let _ = self.pruner.save(&dir.join("tools.json"));
        let _ = self.skills.save(&dir.join("skills.json"));
    }
}

/// Runs the chat session loop until `Command::Shutdown` or `commands` closes.
pub async fn drive(
    provider: &dyn Provider,
    cwd: PathBuf,
    mut commands: Commands,
    events: Events,
    setup: Setup,
) {
    let Setup {
        env,
        switch,
        tools,
        sandbox,
        hooks,
        system_prompt,
        extra_project_instructions,
        startup_notices,
        offload,
        state_dir,
        policy,
        history_home,
        sessions_home,
    } = setup;
    let mut keeper = Keeper { home: history_home, id: history::new_id(), warned: false, claim: None };
    let _ = events.send(AppEvent::Connected(SessionInfo {
        session_id: keeper.id.clone(),
        cwd: cwd.display().to_string(),
        transport: format!("native · {}", provider.model()),
        model: provider.model().to_owned(),
    }));
    let _ = events.send(AppEvent::ModeChanged(policy.mode));
    for warning in &policy.warnings {
        let _ = events.send(AppEvent::Notice(format!("settings: {warning}")));
    }
    for notice in startup_notices {
        let _ = events.send(AppEvent::Notice(notice));
    }

    let economizer = Economizer::new(provider.model(), state_dir);
    let mode = ModeSwitch::new(policy.mode);
    let base_system_prompt = system_prompt.unwrap_or_else(|| default_system_prompt(env.brand));
    let mut agent = Agent {
        provider,
        switched: None,
        env,
        cwd: cwd.clone(),
        // This project's own folder: the only one its sandboxed commands may read (audit M3).
        offload: OffloadStore::for_project(offload, &cwd).root().to_path_buf(),
        always: HashSet::new(),
        economizer,
        policy,
        mode,
        tools,
        sandbox,
        hooks,
        base_system_prompt,
        extra_project_instructions,
    };
    let mut history: Vec<Msg> = Vec::new();
    while let Some(command) = commands.recv().await {
        match command {
            Command::Prompt(text, attachments) => {
                history.push(Msg::User { text: with_attachments(text, &attachments) });
                let ended = agent.turn(&mut history, &mut commands, &events).await;
                keeper.save(&cwd, agent.llm().model(), &history, &events);
                if let Err(Interrupt::Shutdown) = ended {
                    break;
                }
            }
            Command::Resume(wanted) => {
                let Some(home) = keeper.home.clone() else {
                    let _ = events.send(AppEvent::Notice("session history is off (chat.history), so there is nothing to resume".into()));
                    continue;
                };
                match history::load_in(&home, &cwd, &wanted) {
                    Ok(saved) => {
                        if saved.id != keeper.id {
                            match history::claim_in(&home, &cwd, &saved.id) {
                                Ok(claim) => keeper.claim = Some(claim),
                                Err(history::ClaimError::Busy) => {
                                    let why = format!("that conversation ({}) is open in another window or thread; it stays there", saved.id);
                                    let _ = events.send(AppEvent::ResumeRefused { session_id: saved.id, why });
                                    continue;
                                }
                                Err(history::ClaimError::Unavailable) => keeper.claim = None,
                            }
                        }
                        history = saved.messages;
                        keeper.id = saved.id;
                        let _ = events.send(AppEvent::SessionRestored { session_id: keeper.id.clone(), entries: restored(&history) });
                    }
                    Err(error) => {
                        let _ = events.send(AppEvent::Notice(error));
                    }
                }
            }
            Command::Forget => {
                // Saving may be off now while sessions from before are still on disk: delete them either way.
                let note = match sessions_home.as_deref().map(|home| history::forget_in(home, &cwd)) {
                    None => "no home folder, so nothing was saved".to_owned(),
                    Some(Ok(n)) => {
                        keeper.home = None;
                        keeper.claim = None;
                        format!(
                            "deleted {n} saved session{} of this project; this session will not be saved",
                            if n == 1 { "" } else { "s" }
                        )
                    }
                    Some(Err(error)) => format!("could not delete the saved sessions: {error}"),
                };
                let _ = events.send(AppEvent::Notice(note));
            }
            Command::SetModel(model) => match switch(model.trim()) {
                Ok(next) => {
                    agent.economizer.profile = Profile::for_model(next.model());
                    let name = next.model().to_owned();
                    agent.switched = Some(next);
                    let _ = events.send(AppEvent::ModelChanged(name));
                }
                Err(error) => {
                    let _ = events.send(AppEvent::Notice(format!("could not switch to {model}: {error}")));
                }
            },
            Command::SetMode(next) => set_mode(&agent.mode, next, &events),
            Command::SetScope(next) => set_scope(&agent.mode, next, &events),
            Command::Cancel => {}
            Command::Shutdown => break,
        }
    }
    agent.economizer.persist(&cwd);
    let _ = events.send(AppEvent::Closed);
}

impl Agent<'_> {
    /// The model answering now.
    fn llm(&self) -> &dyn Provider {
        self.switched.as_deref().unwrap_or(self.provider)
    }

    /// One prompt: model round-trips until an answer with no tool calls. `Err(Shutdown)` ends the session;
    /// a cancel is reported to the UI and returns `Ok`.
    async fn turn(&mut self, history: &mut Vec<Msg>, commands: &mut Commands, events: &Events) -> Result<(), Interrupt> {
        self.economizer.guard.reset_turn();
        let prompt = history.iter().rev().find_map(|m| if let Msg::User { text } = m { Some(text.clone()) } else { None }).unwrap_or_default();
        let specs = self.choose_tools(&prompt);
        let system = self.system_prompt(&prompt).to_owned();
        let tools_json = specs.iter().map(|s| format!("{}{}", s.name, s.schema)).collect::<String>();

        // G4: age older tool results in history (only on uncached local small models; hosted providers keep history append-only for prompt caching)
        age_history(history, &self.economizer.profile);

        let window_tokens = self.llm().window();
        let total_tools = self.tools.len();
        let pruned_count = total_tools.saturating_sub(specs.len());

        for _ in 0..MAX_ROUNDS {
            // G4 / T2: window-aware, pair-safe compaction at 0.8 * Provider::window() before every model round
            if let Some((before, after, summary)) = compact_history_if_needed(history, window_tokens) {
                self.economizer.metrics.record_compaction();
                let _ = events.send(AppEvent::Compacted { before, after, summary });
            }

            self.economizer.prefix.observe_messages(&system, &tools_json, history);
            self.economizer.metrics.record_prefix(&self.economizer.prefix);
            let breakdown = estimate_context_breakdown(&system, history, &specs, pruned_count, self.economizer.metrics);
            let _ = events.send(AppEvent::Context(breakdown));

            let (mut text, mut calls, mut round_usage) = (String::new(), Vec::<Call>::new(), Vec::new());
            for attempt in 0..2 {
                enum StreamOutcome {
                    Done,
                    Overflow(ProviderError),
                    Failed(ProviderError),
                    Interrupted(Interrupt),
                }
                let outcome = match interruptible(self.llm().stream(&system, history.clone(), &specs), commands, events, &self.mode).await {
                    Ok(Ok(mut stream)) => {
                        let mut out = StreamOutcome::Done;
                        loop {
                            let item = match interruptible(stream.next(), commands, events, &self.mode).await {
                                Ok(item) => item,
                                Err(interrupt) => {
                                    out = StreamOutcome::Interrupted(interrupt);
                                    break;
                                }
                            };
                            match item {
                                Some(Ok(Delta::Text(t))) => {
                                    text.push_str(&t);
                                    let _ = events.send(AppEvent::AgentText(t));
                                }
                                Some(Ok(Delta::Thought(t))) => {
                                    let _ = events.send(AppEvent::AgentThought(t));
                                }
                                Some(Ok(Delta::Call(call))) => calls.push(call),
                                Some(Ok(Delta::Usage(usage))) => {
                                    round_usage.push(usage);
                                    let _ = events.send(AppEvent::Usage(usage));
                                }
                                Some(Err(error)) if attempt == 0 && error.is_context_overflow() => {
                                    text.clear();
                                    calls.clear();
                                    round_usage.clear();
                                    out = StreamOutcome::Overflow(error);
                                    break;
                                }
                                Some(Err(error)) => {
                                    out = StreamOutcome::Failed(error);
                                    break;
                                }
                                None => break,
                            }
                        }
                        out
                    }
                    Ok(Err(error)) if attempt == 0 && error.is_context_overflow() => StreamOutcome::Overflow(error),
                    Ok(Err(error)) => StreamOutcome::Failed(error),
                    Err(interrupt) => StreamOutcome::Interrupted(interrupt),
                };
                match outcome {
                    StreamOutcome::Done => break,
                    StreamOutcome::Overflow(error) => {
                        if let Some((before, after, summary)) = force_compact_history(history) {
                            self.economizer.metrics.record_compaction();
                            let _ = events.send(AppEvent::Compacted { before, after, summary });
                            continue;
                        }
                        self.fail(history, events, error.to_string());
                        return Ok(());
                    }
                    StreamOutcome::Failed(error) => {
                        if !text.is_empty() {
                            history.push(Msg::Assistant { text, calls: Vec::new() });
                        }
                        self.fail(history, events, error.to_string());
                        return Ok(());
                    }
                    StreamOutcome::Interrupted(interrupt) => {
                        return self.interrupted(interrupt, history, text, events);
                    }
                }
            }
            if !round_usage.is_empty() {
                for usage in round_usage {
                    self.economizer.metrics.record_usage(usage);
                }
                let breakdown = estimate_context_breakdown(&system, history, &specs, pruned_count, self.economizer.metrics);
                let _ = events.send(AppEvent::Context(breakdown));
            }
            if calls.is_empty() {
                if !text.is_empty() {
                    history.push(Msg::Assistant { text, calls });
                }
                let _ = events.send(AppEvent::TurnComplete(StopReason::EndTurn));
                return Ok(());
            }
            history.push(Msg::Assistant { text, calls: calls.clone() });
            for (index, call) in calls.iter().enumerate() {
                match self.run_call(call, commands, events).await {
                    Ok(output) => {
                        history.push(Msg::ToolResult { id: call.id.clone(), output });
                    }
                    Err(interrupt) => {
                        // Every call the model made needs a result, or the next request is malformed.
                        for rest in &calls[index..] {
                            history.push(Msg::ToolResult { id: rest.id.clone(), output: "cancelled by the user".into() });
                        }
                        return self.interrupted(interrupt, history, String::new(), events);
                    }
                }
            }
        }
        let _ = events.send(AppEvent::TurnComplete(StopReason::MaxTurnRequests));
        Ok(())
    }

    /// The tools for this prompt: core tools plus whatever the prompt or the repository history asks for,
    /// added to those already sent this session.
    fn choose_tools(&mut self, prompt: &str) -> Vec<ToolSpec> {
        struct NamedSpec<'a> {
            spec: &'a ToolSpec,
            kind: ProtocolToolKind,
        }
        impl harness_context::toolprune::Named for NamedSpec<'_> {
            fn tool_name(&self) -> &str {
                &self.spec.name
            }

            fn tool_kind(&self) -> ProtocolToolKind {
                self.kind
            }
        }
        let empty = serde_json::Value::Null;
        let all = self.tools.specs();
        let refs: Vec<NamedSpec<'_>> = all
            .iter()
            .map(|spec| NamedSpec { spec, kind: self.tools.kind_of(&spec.name, &empty) })
            .collect();
        let eco = &mut self.economizer;
        let picked: Vec<String> =
            eco.pruner.select_tools(&self.cwd, prompt, &refs, &eco.profile).into_iter().map(|t| t.spec.name.to_string()).collect();
        eco.active.extend(picked);
        all.into_iter().filter(|s| eco.active.contains(s.name.as_ref())).collect()
    }

    /// Static prefix plus the micro-skills chosen at the first prompt. Fixed for the session, so it caches.
    fn system_prompt(&mut self, prompt: &str) -> &str {
        let eco = &mut self.economizer;
        eco.system.get_or_insert_with(|| {
            let facts = eco.skills.render(&self.cwd, prompt, 6);
            let base = match project_instructions(&self.env, &self.cwd, &self.extra_project_instructions) {
                Some(text) => format!("{}\n\n{text}", self.base_system_prompt),
                None => self.base_system_prompt.clone(),
            };
            cache_align::layout(&base, &facts, &[]).system
        })
    }

    /// A failed round-trip: the prompt that had no answer is dropped so the next one doesn't follow it.
    fn fail(&self, history: &mut Vec<Msg>, events: &Events, error: String) {
        if matches!(history.last(), Some(Msg::User { .. })) {
            history.pop();
        }
        let _ = events.send(AppEvent::TurnFailed(error));
    }

    fn interrupted(&self, interrupt: Interrupt, history: &mut Vec<Msg>, partial: String, events: &Events) -> Result<(), Interrupt> {
        if !partial.is_empty() {
            history.push(Msg::Assistant { text: partial, calls: Vec::new() });
        }
        match interrupt {
            Interrupt::Cancel => {
                let _ = events.send(AppEvent::TurnComplete(StopReason::Cancelled));
                Ok(())
            }
            Interrupt::Shutdown => Err(Interrupt::Shutdown),
        }
    }

    /// Announces the call, asks for approval when it mutates, runs it, reports the result.
    /// The returned text is what the model sees; failures are results, not errors.
    async fn run_call(&mut self, call: &Call, commands: &mut Commands, events: &Events) -> Result<String, Interrupt> {
        let protocol_kind = self.tools.kind_of(&call.name, &call.args);
        let display_kind = ToolKind::for_tool(&call.name, protocol_kind);
        let cx = ToolCx::new(&self.cwd).with_offload_dir(&self.offload);
        let diffs = self.tools.preview(&call.name, cx, &call.args);
        let _ = events.send(AppEvent::ToolCallStarted(ToolCallInfo {
            id: call.id.clone(),
            name: call.name.clone(),
            kind: display_kind,
            status: ToolStatus::Pending,
            raw_input: Some(call.args.clone()),
            content: String::new(),
            diffs,
        }));
        let patch = |status, content: Option<String>| {
            AppEvent::ToolCallUpdated(ToolCallPatch { id: call.id.clone(), status: Some(status), content, ..Default::default() })
        };

        // The kill switch (H-12): `$<HOME>/HALT`, which no sandbox can write, stops every call.
        if let Some(reason) = policy::halted() {
            let _ = events.send(patch(ToolStatus::Failed, Some(reason.clone())));
            return Ok(reason);
        }
        // The pre-tool guard, by kind (H-04, H-05): refuses without asking `.env` and `.git/` writes, recursive deletes
        // and redirects into `.env`, for every tool, MCP included. A tool of unknown kind must reach a person.
        let must_ask = match guard::check_call(protocol_kind, &call.args) {
            GuardVerdict::Refuse(reason) => {
                let _ = events.send(patch(ToolStatus::Failed, Some(reason.clone())));
                return Ok(reason);
            }
            GuardVerdict::Ask(_) => true,
            GuardVerdict::Pass => false,
        };

        // Lifecycle hooks ($c_8): pre-tool interceptor inside the tool loop.
        if let HookDecision::Block { reason } = self.hooks.evaluate_pre_tool_use(&call.name, &call.args) {
            let _ = events.send(patch(ToolStatus::Failed, Some(reason.clone())));
            return Ok(reason);
        }

        if call.name == "run_command" && policy::wants_network(&call.args) && self.policy.network == Network::Off {
            let reason = "refused: network access for commands is off (chat.network). Run it without `network`, or ask the user to run it.".to_owned();
            let _ = events.send(patch(ToolStatus::Failed, Some(reason.clone())));
            return Ok(reason);
        }
        // The person's rules: a deny refuses without asking, an allow skips the card for a call that would ask.
        let rule = self.policy.decide(&call.name, &call.args, &self.cwd);
        if let policy::Verdict::Deny(rule) = &rule {
            let reason = format!("refused by the rule `{rule}` in the user's settings; do not retry it");
            let _ = events.send(patch(ToolStatus::Failed, Some(reason.clone())));
            return Ok(reason);
        }
        let needs_approval = !protocol_kind.is_read_only();
        let scope = self.mode.scope();
        let always_eligible = auto::is_always_eligible(&call.name, &call.args, &self.cwd, &self.policy, &scope);
        let key = permission::always_key(&call.name, &call.args);
        if needs_approval && let policy::Verdict::Allow(rule) = &rule {
            let _ = events.send(AppEvent::Notice(format!("{} ran without asking: your rule `{rule}`", call.name)));
        } else if needs_approval && (must_ask || !(always_eligible && self.always.contains(&key))) {
            // Auto mode answers first; a call it cannot show is safe goes to the card with the reason why. A tool of
            // unknown kind skips the judge: it goes to the person.
            let judged = match self.mode.get() {
                Mode::Ask => None,
                Mode::Auto if must_ask => None,
                Mode::Auto => Some(auto::judge_with_scope(&call.name, &call.args, &self.cwd, &self.policy, &scope)),
            };
            if let Some(Judgement::Allow(reason)) = judged {
                let _ = events.send(AppEvent::AutoAllowed { id: call.id.clone(), reason });
            } else {
                let mut info = permission::request(&call.id, &call.name, display_kind, &call.args);
                if !always_eligible || must_ask {
                    info.always_label = None;
                }
                if let Some(Judgement::Ask(reason)) = judged {
                    info.reason = Some(reason);
                }
                let (tx, rx) = oneshot::channel::<ApprovalDecision>();
                let _ = events.send(AppEvent::PermissionRequested { info, decision: tx });
                // A dropped sender counts as a rejection.
                let decision = interruptible(rx, commands, events, &self.mode).await?.unwrap_or(ApprovalDecision::Reject);
                match permission::interpret_call(decision) {
                    Verdict::Allow { always } => {
                        if always && always_eligible {
                            self.always.insert(key);
                        }
                    }
                    Verdict::Deny(reason) => {
                        let _ = events.send(patch(ToolStatus::Failed, Some(reason.clone())));
                        return Ok(reason);
                    }
                }
            }
        }

        let tool_call = ToolCall { name: &call.name, args: &call.args };
        if let GuardDecision::Refuse(reason) = self.economizer.guard.precheck(&tool_call) {
            let _ = events.send(patch(ToolStatus::Failed, Some(reason.clone())));
            return Ok(reason);
        }
        self.economizer.pruner.record_tool_invoked(&self.cwd, &call.name);

        let _ = events.send(patch(ToolStatus::InProgress, None));
        let confinement = Confinement {
            project: self.cwd.clone(),
            write_roots: self.policy.writable.clone(),
            // Only `run_command` may ask for the network (and only when `chat.network` allows, checked above): another
            // tool's input cannot turn it on, whatever it says (M11 review).
            network: call.name == "run_command" && policy::wants_network(&call.args),
            timeout: Duration::from_secs(600),
        };
        let cx = ToolCx::new(&self.cwd).with_offload_dir(&self.offload);
        let result = interruptible(
            self.tools.run(&call.name, cx, call.args.clone(), self.sandbox.as_ref(), &confinement),
            commands,
            events,
            &self.mode,
        )
        .await;
        let (status, output) = match result {
            Err(interrupt) => {
                let _ = events.send(patch(ToolStatus::Failed, Some("cancelled".into())));
                return Err(interrupt);
            }
            Ok(Ok(out)) => (ToolStatus::Completed, out),
            Ok(Err(error)) => (ToolStatus::Failed, format!("error: {error}")),
        };
        if call.name == "run_command" {
            let cmd = call.args.get("cmd").and_then(|v| v.as_str()).unwrap_or_default().to_owned();
            self.economizer.commands.push(CommandOutcome { cmd, ok: status == ToolStatus::Completed });
        }
        let offloaded = OffloadStore::new(&self.offload).offload(&output, self.economizer.profile.output_chars);
        if offloaded.path.is_some() {
            self.economizer.metrics.record_offload();
        }
        let mut output = offloaded.text;
        // Lifecycle hooks ($c_8): post-tool interceptor inside the tool loop.
        match self.hooks.evaluate_post_tool_use(&call.name, &call.args, &output, status == ToolStatus::Completed) {
            HookDecision::Block { reason } => {
                let _ = events.send(patch(ToolStatus::Failed, Some(reason.clone())));
                return Ok(reason);
            }
            HookDecision::Feedback { reason } => {
                output.push_str("\n\n");
                output.push_str(&reason);
            }
            HookDecision::Allow => {}
        }
        match self.economizer.guard.inspect(&tool_call, &output) {
            GuardDecision::Allow => {}
            GuardDecision::Nudge(note) | GuardDecision::Refuse(note) => {
                output.push_str("\n\n");
                output.push_str(&note);
            }
        }
        let _ = events.send(patch(status, Some(output.clone())));
        Ok(output)
    }
}

/// Text files travel inline; images need a vision-capable request shape and are skipped for now.
pub fn with_attachments(mut text: String, attachments: &[Attachment]) -> String {
    for attachment in attachments {
        if let Attachment::Text { uri, text: body } = attachment {
            text.push_str(&format!("\n\n<file uri=\"{uri}\">\n{body}\n</file>"));
        }
    }
    text
}

#[cfg(test)]
#[path = "engine_tests.rs"]
mod tests;
