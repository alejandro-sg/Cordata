//! UI-independent application state: everything the screen shows and every
//! key's effect lives here so it can be unit-tested without a terminal.

mod dispatch;
#[cfg(test)]
mod tests;

use dispatch::card_from;
pub use dispatch::sanitize;

use std::collections::{HashMap, VecDeque};
use std::time::Instant;

use crate::key::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use harness::{
    AppEvent, ApprovalDecision, FileDiff, Mode, PermissionInfo, Restored, SessionInfo, StopReason,
    ToolCallInfo, ToolKind, ToolStatus,
};
use serde_json::Value;
use tokio::sync::oneshot;

use crate::commands::{self, Command};
use crate::input::Input;
use crate::settings::{Settings, Store};

#[derive(Debug, Clone)]
pub struct ToolCard {
    pub id: String,
    pub name: String,
    pub kind: ToolKind,
    pub status: ToolStatus,
    pub raw_input: Option<Value>,
    /// The tool's result (what it returned).
    pub content: String,
    /// What an edit changes (old text read before it ran), for the diff viewer.
    pub diffs: Vec<FileDiff>,
}

#[derive(Debug, Clone)]
pub enum Message {
    /// The key/command reference, printed on demand (`?`, `/help`).
    Help,
    /// Session banner printed once when the backend connects.
    Welcome(SessionInfo),
    User(String),
    Agent(String),
    Thought(String),
    Tool(ToolCard),
    Divider(String),
    Info(String),
    /// A unified diff, drawn with colour (`/diff`).
    Diff(String),
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnState {
    Connecting,
    Connected,
    Closed { error: Option<String> },
}

pub struct PendingPermission {
    pub info: PermissionInfo,
    decision: Option<oneshot::Sender<ApprovalDecision>>,
}

impl PendingPermission {
    fn answer(&mut self, decision: ApprovalDecision) {
        if let Some(tx) = self.decision.take() {
            let _ = tx.send(decision);
        }
    }
}

/// Side effects the event loop performs on the session (kept out of `App`
/// so state transitions stay pure).
#[derive(Debug, PartialEq, Eq)]
pub enum Effect {
    SendPrompt(String),
    Cancel,
    /// Wipe the visible screen and scrollback (`/clear`).
    ClearScreen,
    /// Start another session (a new engine) in the same project.
    NewSession,
    /// Show another session: `Next`, `Prev` or a 1-based slot number.
    SwitchSession(SwitchTarget),
    /// End the shown session (its engine shuts down).
    CloseSession,
    /// Load a saved session into the shown one (`SessionHandle::resume`).
    Resume(String),
    /// Delete this project's saved sessions and stop saving the shown one (`SessionHandle::forget`).
    Forget,
    /// Answer with another model from the next turn (`SessionHandle::set_model`).
    SetModel(String),
    /// Switch who answers approvals for the rest of the session (`SessionHandle::set_mode`).
    SetMode(Mode),
    /// Pin `auto` mode's write scope to relative prefixes (`SessionHandle::set_scope`).
    SetScope(Vec<String>),
    /// A command run in the project folder, reported back as a `LocalEvent`. `share` hands its output to the agent
    /// with the next prompt (`!command`); `as_diff` shows it as a coloured diff (`/diff`).
    Shell {
        command: String,
        share: bool,
        as_diff: bool,
    },
    /// A program started with an argument vector in the project folder, never through a shell (`/run`, `/floorplan`;
    /// B6): chat text reaches it as one argument and is never expanded. Reported back as `LocalEvent::ShellDone` with
    /// `share` and `as_diff` off.
    Exec {
        program: String,
        args: Vec<String>,
    },
    /// Put text on the clipboard.
    Copy(String),
    /// Read the working tree's diff for the review overlay; it comes back as `LocalEvent::ReviewDone`.
    Review,
    /// The run board (M8c): `cordata board RUN [--upto N] --json` for `run` (the newest run in this project when
    /// `None`); it comes back as `LocalEvent::BoardDone`.
    Board {
        run: Option<String>,
        upto: Option<u64>,
    },
    /// The supervisor floor (S10): `cordata status --json`. It comes back as `LocalEvent::FloorDone`.
    Floor,
    Quit,
}

/// Something that happened outside the session's own event stream (`main` delivers it).
#[derive(Debug)]
pub enum LocalEvent {
    /// The review overlay's `git diff`.
    ReviewDone(crate::shell::Outcome),
    /// The board overlay's `cordata board --json`, with the seq it was asked for (a late answer for another seq is
    /// dropped).
    BoardDone {
        upto: Option<u64>,
        outcome: crate::shell::Outcome,
    },
    /// The floor overlay's `cordata status --json`.
    FloorDone(crate::shell::Outcome),
    ShellDone {
        command: String,
        outcome: crate::shell::Outcome,
        share: bool,
        as_diff: bool,
    },
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum SwitchTarget {
    Next,
    Prev,
    Slot(usize),
    /// The next session that wants the person: one waiting on an approval first, then one that finished unseen.
    Attention,
}

/// Where `SwitchTarget::Attention` goes from `active`: the most urgent session by the one attention order
/// (`harness_ui_model`: an approval, then a finish nobody saw), the next one after `active` on a tie (wrapping, the shown
/// one last). `None` when nothing wants the person.
pub fn attention_index(states: &[TabState], active: usize) -> Option<usize> {
    let len = states.len();
    (1..=len)
        .map(|step| (active + step) % len)
        .filter(|&i| harness_ui_model::attention::wants_person(states[i].attention()))
        .enumerate()
        .min_by_key(|&(order, i)| (states[i].attention(), order))
        .map(|(_, i)| i)
}

/// One session's badge in the footer's tab strip (filled in by `main`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabBadge {
    pub number: usize,
    pub active: bool,
    pub state: TabState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabState {
    Connecting,
    Idle,
    Working,
    NeedsApproval,
    /// Finished (or failed) while the person was looking elsewhere; `Idle` once they have seen it.
    Done,
    Closed,
}

impl TabState {
    /// Where this session stands on the one attention scale (`harness_ui_model`).
    pub fn attention(self) -> harness_ui_model::Attention {
        use harness_ui_model::Attention;
        match self {
            TabState::NeedsApproval => Attention::NeedsApproval,
            TabState::Done => Attention::DoneUnseen,
            TabState::Working => Attention::Working,
            TabState::Connecting | TabState::Idle | TabState::Closed => Attention::Idle,
        }
    }

    /// The lifecycle word other tools use (herdr, the terminal title): `working`, `blocked`, `done` or `idle`.
    pub fn lifecycle(self) -> &'static str {
        match self {
            TabState::Working => "working",
            TabState::NeedsApproval => "blocked",
            TabState::Done => "done",
            TabState::Connecting | TabState::Idle | TabState::Closed => "idle",
        }
    }
}

pub struct App {
    pub messages: Vec<Message>,
    pub input: Input,
    pub pending: VecDeque<PendingPermission>,
    /// Where the settings files are (None in unit tests that don't need them).
    pub store: Option<Store>,
    /// Merged settings as last read.
    pub settings: Settings,
    pub session: Option<SessionInfo>,
    pub conn: ConnState,
    pub turn_active: bool,
    pub cancelling: bool,
    pub hint: Option<String>,
    pub expand_tools: bool,
    /// Reasoning shows as a one-line preview unless expanded (Ctrl+R, /thinking).
    pub thoughts_expanded: bool,
    /// Messages already written to the terminal's scrollback. Everything
    /// before this index is final and never redrawn.
    pub committed: usize,
    /// Rows of the message at `committed` already written (a long reply is
    /// committed progressively as complete lines arrive).
    pub committed_rows: usize,
    /// Kind of the last committed message, for spacing between blocks.
    pub last_committed: Option<crate::view::Kind>,
    /// Prompts sent this run, oldest first, for Up/Down recall.
    history: Vec<String>,
    history_idx: Option<usize>,
    /// What was typed before the first Up, restored when Down walks past the newest.
    draft: String,
    pub turn_started: Option<Instant>,
    pub turn_tools: usize,
    pub spinner: usize,
    /// The approval panel shows the whole diff instead of its first rows (`d`).
    pub diff_expanded: bool,
    /// Every open session, for the footer (empty / one entry: no tab strip).
    pub tabs: Vec<TabBadge>,
    /// An initial prompt provided from CLI invocation (e.g. `cordata "prompt"`).
    pub initial_prompt: Option<String>,
    /// The completion menu above the prompt box (`/` commands, `@` files), derived from the text.
    pub menu: Option<crate::menu::Menu>,
    pub menu_dismissed: Option<String>,
    /// The project's files, listed the first time an `@` asks.
    pub files: Option<Vec<String>>,
    /// Slash commands from `commands/*.md` files.
    pub custom: Vec<crate::custom::Custom>,
    /// Prompts typed while the agent was still working, sent one by one as it frees up.
    pub queue: VecDeque<String>,
    /// What `!commands` printed since the last prompt: handed to the agent with the next one.
    pub shell_context: Vec<String>,
    /// Tokens in and out over this client's session, and the turns that spent them.
    pub session_tokens: (u64, u64),
    pub turns_done: u64,
    /// Latency, tokens and context fill, per turn (`telemetry`).
    pub telemetry: crate::telemetry::Telemetry,
    /// The project's git branch, for the footer.
    pub branch: Option<String>,
    /// A prompt offered as grey text in the empty box after a turn; Tab takes it, typing replaces it.
    pub suggestion: Option<String>,
    last_turn_secs: f64,
    /// Something wants the person (an approval, a long turn finished): the terminal is rung once, then this clears.
    pub attention: bool,
    /// A turn ended that the person has not looked at yet (the tab shows `Done` until `mark_seen`).
    pub unseen: bool,
    /// How many messages there were when the person first did something (a prompt, a command, `!shell`): what came
    /// before is the session's opening notes, not conversation. `None` until then.
    pub opening: Option<usize>,
    /// What the last attention was for, worded for a desktop notification.
    pub attention_reason: Option<String>,
    /// The full-screen overlay in front of the conversation (command deck, HUD, diff review), if one is open.
    pub overlay: Option<crate::overlay::Overlay>,
    /// Builds an overlay when one is asked for: the front end's (`overlay::none` for one that draws these its own way).
    pub overlay_factory: crate::overlay::Factory,
    /// The person's own words for the approval card in front of them (`w`): a reason for refusing, what a plan should
    /// change, or an answer to a question the offered options did not cover.
    pub note: Option<Input>,
    /// Who answers approvals no rule decides: the person (`Ask`) or `auto::judge` (`Auto`). Shift+Tab flips it.
    pub mode: Mode,
    /// Relative path prefixes restricting `auto` mode edits (`empty` = whole project).
    pub scope: Vec<String>,
    /// `auto · <reason>` for each tool call auto mode let run without a card, by tool call id. Shown on the call's own
    /// row, never as a message of its own.
    pub auto_meta: HashMap<String, String>,
    /// The goal of a `/run` waiting for the person's y or n: a run spends money, so it never starts on one keystroke.
    pub run_confirm: Option<String>,
}

impl Default for App {
    fn default() -> Self {
        Self::new()
    }
}

impl App {
    pub fn new() -> Self {
        Self {
            initial_prompt: None,
            messages: Vec::new(),
            input: Input::default(),
            pending: VecDeque::new(),
            store: None,
            settings: Settings::default(),
            session: None,
            conn: ConnState::Connecting,
            turn_active: false,
            cancelling: false,
            hint: None,
            expand_tools: false,
            thoughts_expanded: false,
            committed: 0,
            committed_rows: 0,
            last_committed: None,
            history: Vec::new(),
            history_idx: None,
            draft: String::new(),
            turn_started: None,
            turn_tools: 0,
            spinner: 0,
            diff_expanded: false,
            tabs: Vec::new(),
            menu: None,
            menu_dismissed: None,
            files: None,
            custom: Vec::new(),
            queue: VecDeque::new(),
            shell_context: Vec::new(),
            session_tokens: (0, 0),
            turns_done: 0,
            telemetry: crate::telemetry::Telemetry::default(),
            branch: None,
            suggestion: None,
            last_turn_secs: 0.0,
            attention: false,
            unseen: false,
            opening: None,
            attention_reason: None,
            overlay: None,
            overlay_factory: crate::overlay::none,
            note: None,
            mode: Mode::Ask,
            scope: Vec::new(),
            auto_meta: HashMap::new(),
            run_confirm: None,
        }
    }

    /// `auto · <reason>` when auto mode ran tool call `id` without asking.
    pub fn auto_meta(&self, id: &str) -> Option<&str> {
        self.auto_meta.get(id).map(String::as_str)
    }

    /// Shift+Tab: `ask` ↔ `auto`. The mode shows at once; the engine is told through the effect.
    pub fn cycle_mode(&mut self) -> Effect {
        self.mode = match self.mode {
            Mode::Ask => Mode::Auto,
            Mode::Auto => Mode::Ask,
        };
        Effect::SetMode(self.mode)
    }

    /// Updates the pinned write scope on the brief and notifies the engine.
    pub fn set_scope(&mut self, scope: Vec<String>) -> Effect {
        self.scope = scope.clone();
        Effect::SetScope(scope)
    }

    /// For the footer of *another* session's tab strip.
    pub fn tab_state(&self) -> TabState {
        match self.conn {
            ConnState::Connecting => TabState::Connecting,
            ConnState::Closed { .. } => TabState::Closed,
            ConnState::Connected if !self.pending.is_empty() => TabState::NeedsApproval,
            ConnState::Connected if self.turn_active => TabState::Working,
            ConnState::Connected if self.unseen => TabState::Done,
            ConnState::Connected => TabState::Idle,
        }
    }

    /// The person is looking at this session: a finished turn stops counting as `Done`.
    pub fn mark_seen(&mut self) {
        self.unseen = false;
    }

    fn want_attention(&mut self, reason: String) {
        self.attention = true;
        self.attention_reason = Some(reason);
    }

    /// What the thread is called in lists: the first thing asked, shortened.
    pub fn title(&self) -> String {
        self.messages
            .iter()
            .find_map(|m| match m {
                Message::User(text) if !text.trim().is_empty() => {
                    Some(text.split_whitespace().collect::<Vec<_>>().join(" "))
                }
                _ => None,
            })
            .map_or_else(
                || "New thread".to_owned(),
                |text| text.chars().take(48).collect(),
            )
    }

    pub fn tick(&mut self) {
        self.spinner = self.spinner.wrapping_add(1);
    }

    /// The open overlay's clock: what it asks for to stay fresh (the floor's periodic `cordata status --live`).
    pub fn overlay_tick(&mut self) -> Option<Effect> {
        self.overlay.as_mut()?.tick()
    }

    /// Can the person type? Also while the agent works: what is typed then waits in the queue.
    pub fn can_type(&self) -> bool {
        self.conn == ConnState::Connected && self.pending.is_empty() && self.overlay.is_none()
    }

    /// Can a prompt be sent right now?
    pub fn input_enabled(&self) -> bool {
        self.can_type() && !self.turn_active
    }

    /// The next queued prompt, once the agent is free. Taken one at a time: each is a turn of its own.
    pub fn take_queued(&mut self) -> Option<Effect> {
        if !self.input_enabled() || self.queue.is_empty() {
            return None;
        }
        let line = self.queue.pop_front()?;
        self.run_line(line)
    }

    /// A turn that did not finish (cancelled, failed): what was queued behind it goes back into the prompt box, so
    /// the person decides — it was typed for a conversation that went somewhere else.
    fn return_queue_to_input(&mut self) {
        if self.queue.is_empty() {
            return;
        }
        let queued: Vec<String> = self.queue.drain(..).collect();
        let mut text = queued.join("\n");
        if !self.input.is_empty() {
            text = format!("{text}\n{}", self.input.text());
        }
        self.input.set_text(&text);
        let count = queued.len();
        self.info(format!(
            "{count} queued message{} back in the prompt box — the turn ended early",
            if count == 1 { "" } else { "s" }
        ));
    }

    /// An initial prompt provided from CLI invocation, sent once the session connects and is idle. Taken at most once.
    pub fn take_initial_prompt(&mut self) -> Option<Effect> {
        if self.initial_prompt.is_none() || !self.input_enabled() {
            return None;
        }
        let prompt = self.initial_prompt.take()?;
        let trimmed = prompt.trim().to_owned();
        if trimmed.is_empty() {
            return None;
        }
        self.messages.push(Message::User(sanitize(&trimmed)));
        Some(self.begin_turn(trimmed))
    }

    /// Can a prompt be sent right now? (Same as `input_enabled`, named for the
    /// commands that send one on the user's behalf.)
    pub fn input_enabled_for_prompt(&self) -> bool {
        self.input_enabled()
    }

    /// Start a turn with `text` as the prompt.
    pub fn begin_turn(&mut self, text: String) -> Effect {
        self.suggestion = None;
        self.turn_active = true;
        self.turn_started = Some(Instant::now());
        self.telemetry.begin(Instant::now());
        self.turn_tools = 0;
        Effect::SendPrompt(text)
    }

    pub fn awaiting_approval(&self, tool_call_id: &str) -> bool {
        self.pending
            .front()
            .is_some_and(|pending| pending.info.tool_call_id == tool_call_id)
    }

    // ---------------------------------------------------------------- events

    pub fn on_event(&mut self, event: AppEvent) {
        match event {
            AppEvent::Connected(info) => {
                self.conn = ConnState::Connected;
                self.messages.push(Message::Welcome(info.clone()));
                self.branch = crate::extras::git_branch(std::path::Path::new(&info.cwd));
                for notice in self.settings_notices() {
                    self.messages.push(Message::Info(notice));
                }
                self.session = Some(info);
            }
            AppEvent::AgentText(text) => {
                self.telemetry.output(Instant::now());
                self.append_agent(&text)
            }
            AppEvent::AgentThought(text) => {
                self.telemetry.output(Instant::now());
                self.append_thought(&text)
            }
            AppEvent::Usage(usage) => {
                self.telemetry.usage(usage);
                self.session_tokens = (self.telemetry.session_in, self.telemetry.session_out);
            }
            AppEvent::ModelChanged(model) => {
                self.messages.push(Message::Info(format!(
                    "model: {} — the conversation carries on",
                    sanitize(&model)
                )));
                if let Some(session) = &mut self.session {
                    session.transport = format!("native · {model}");
                    session.model = model;
                }
            }
            AppEvent::Compacted {
                before,
                after,
                summary,
            } => {
                let note =
                    format!("compacted conversation (~{before} → ~{after} tokens):\n{summary}");
                self.messages.push(Message::Info(note));
            }
            AppEvent::Context(breakdown) => {
                self.telemetry.last_context = Some(breakdown);
            }
            AppEvent::AutoAllowed { id, reason } => {
                self.auto_meta
                    .insert(id, format!("auto · {}", sanitize(&reason)));
            }
            AppEvent::PlanUpdated(plan) => match plan {
                harness::PlanUpdate::Items { explanation, items } => {
                    let header = explanation.unwrap_or_else(|| "plan:".to_string());
                    let steps = items
                        .iter()
                        .map(|item| {
                            let icon = match item.status {
                                harness::PlanItemStatus::Completed => "✓",
                                harness::PlanItemStatus::InProgress => "►",
                                harness::PlanItemStatus::Cancelled => "✗",
                                harness::PlanItemStatus::Pending => "○",
                            };
                            format!("  {icon} {}", sanitize(&item.step))
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    self.messages
                        .push(Message::Info(format!("{header}\n{steps}")));
                }
                harness::PlanUpdate::Markdown(md) => {
                    self.messages
                        .push(Message::Info(format!("plan:\n{}", sanitize(&md))));
                }
            },
            AppEvent::ModeChanged(mode) => self.mode = mode,
            AppEvent::ScopeChanged(scope) => self.scope = scope,
            AppEvent::ToolCallStarted(info) => {
                self.telemetry.output(Instant::now());
                self.turn_tools += 1;
                self.messages.push(Message::Tool(card_from(info)));
            }
            AppEvent::ToolCallUpdated(patch) => {
                if let Some(card) = self.card_mut(&patch.id) {
                    if let Some(status) = patch.status {
                        card.status = status;
                    }
                    if let Some(input) = patch.raw_input {
                        card.raw_input = Some(input);
                    }
                    if let Some(diffs) = patch.diffs {
                        card.diffs = diffs;
                    }
                    if let Some(content) = patch.content {
                        card.content = sanitize(&content);
                    }
                }
            }
            AppEvent::PermissionRequested { info, decision } => {
                // The card's own input is whatever was streaming when the
                // call started (often partial); the request carries the final one.
                if let Some(input) = info.raw_input.clone()
                    && let Some(card) = self.card_mut(&info.tool_call_id)
                {
                    card.raw_input = Some(input);
                }
                self.want_attention(format!("needs approval: {}", info.title));
                self.pending.push_back(PendingPermission {
                    info,
                    decision: Some(decision),
                });
            }
            AppEvent::TurnComplete(reason) => {
                if !matches!(reason, StopReason::Cancelled) {
                    self.turns_done += 1;
                }
                self.last_turn_secs = self.turn_started.map_or(0.0, |t| t.elapsed().as_secs_f64());
                self.telemetry.end(
                    Instant::now(),
                    self.turn_tools,
                    !matches!(reason, StopReason::Cancelled),
                );
                self.end_turn();
                // A turn may have switched branches.
                self.branch = crate::extras::git_branch(&self.project_dir());
                self.suggestion = matches!(reason, StopReason::EndTurn)
                    .then(|| crate::extras::suggest_next(&self.messages))
                    .flatten();
                if !matches!(reason, StopReason::Cancelled) {
                    self.unseen = true;
                }
                if self.last_turn_secs >= 20.0 {
                    self.want_attention(format!("finished after {:.0}s", self.last_turn_secs));
                }
                if matches!(reason, StopReason::Cancelled) {
                    self.return_queue_to_input();
                }
                if reason == StopReason::MaxTurnRequests {
                    self.messages.push(Message::Divider(format!(
                        "paused after {} steps — send \"continue\" to go on",
                        harness::MAX_ROUNDS
                    )));
                } else if reason != StopReason::EndTurn {
                    self.messages
                        .push(Message::Divider(format!("turn ended: {}", reason.as_str())));
                }
            }
            AppEvent::TurnFailed(error) => {
                self.telemetry.end(Instant::now(), self.turn_tools, false);
                self.end_turn();
                self.unseen = true;
                self.want_attention("the turn failed".into());
                self.return_queue_to_input();
                let clean_err = if error.contains("ApiKeyEnvNotFound")
                    || error.contains("NoAuthFound")
                {
                    let provider = if error.contains("Anthropic") {
                        "Anthropic"
                    } else {
                        "the configured"
                    };
                    format!(
                        "turn failed: missing API key for {provider} model.\n→ Run `make key` in your terminal to save it to macOS Keychain, or export ANTHROPIC_API_KEY."
                    )
                } else {
                    format!("turn failed: {}", sanitize(&error))
                };
                self.messages.push(Message::Error(clean_err));
            }
            AppEvent::Notice(note) => {
                self.messages.push(Message::Info(sanitize(&note)));
            }
            AppEvent::SessionRestored {
                session_id,
                entries,
            } => {
                self.messages
                    .push(Message::Divider(format!("resumed session {session_id}")));
                for (ix, entry) in entries.into_iter().enumerate() {
                    self.messages.push(match entry {
                        Restored::User(text) => Message::User(sanitize(&text)),
                        Restored::Agent(text) => Message::Agent(sanitize(&text)),
                        Restored::Tool { name, summary } => {
                            let kind = match crate::fold::verb(&name) {
                                "read" => ToolKind::Read,
                                "search" => ToolKind::Search,
                                "run" => ToolKind::Execute,
                                "edit" => ToolKind::Edit,
                                _ => ToolKind::Other,
                            };
                            let raw_input = if name == "run_command" {
                                Some(serde_json::json!({ "cmd": summary }))
                            } else if name == "read_file"
                                || name == "code_outline"
                                || kind == ToolKind::Edit
                            {
                                Some(serde_json::json!({ "path": summary }))
                            } else if name == "code_search" {
                                Some(serde_json::json!({ "pattern": summary }))
                            } else {
                                Some(serde_json::json!({ "summary": summary }))
                            };
                            Message::Tool(ToolCard {
                                id: format!("restored-{ix}"),
                                name,
                                raw_input,
                                content: String::new(),
                                status: ToolStatus::Completed,
                                kind,
                                diffs: Vec::new(),
                            })
                        }
                    });
                }
                if let Some(session) = &mut self.session {
                    session.session_id = session_id;
                }
            }
            AppEvent::ResumeRefused { why, .. } => {
                self.messages.push(Message::Info(sanitize(&why)));
            }
            AppEvent::ConnectionError(error) => {
                self.close(Some(error.clone()));
                self.messages.push(Message::Error(format!(
                    "connection error: {}",
                    sanitize(&error)
                )));
            }
            AppEvent::Closed => {
                if !matches!(self.conn, ConnState::Closed { .. }) {
                    self.close(None);
                    self.messages.push(Message::Info("engine stopped".into()));
                }
            }
        }
    }

    fn end_turn(&mut self) {
        self.turn_active = false;
        self.turn_started = None;
        self.cancelling = false;
        self.hint = None;
    }

    fn close(&mut self, error: Option<String>) {
        self.conn = ConnState::Closed { error };
        self.end_turn();
        // Dropping the senders answers every waiting request as a denial.
        self.pending.clear();
    }

    fn append_agent(&mut self, text: &str) {
        let text = sanitize(text);
        if text.is_empty() {
            return;
        }
        match self.messages.last_mut() {
            Some(Message::Agent(existing)) => existing.push_str(&text),
            _ => self.messages.push(Message::Agent(text)),
        }
    }

    fn append_thought(&mut self, text: &str) {
        let text = sanitize(text);
        if text.is_empty() {
            return;
        }
        match self.messages.last_mut() {
            Some(Message::Thought(existing)) => existing.push_str(&text),
            _ => self.messages.push(Message::Thought(text)),
        }
    }

    pub fn card(&self, id: &str) -> Option<&ToolCard> {
        self.messages
            .iter()
            .rev()
            .find_map(|message| match message {
                Message::Tool(card) if card.id == id => Some(card),
                _ => None,
            })
    }

    fn card_mut(&mut self, id: &str) -> Option<&mut ToolCard> {
        self.messages
            .iter_mut()
            .rev()
            .find_map(|message| match message {
                Message::Tool(card) if card.id == id => Some(card),
                _ => None,
            })
    }

    // ------------------------------------------------------------------ keys

    /// Bracketed paste: the text goes into the prompt box verbatim (newlines
    /// included) instead of arriving as a burst of key presses that would
    /// submit on the first newline.
    pub fn on_paste(&mut self, text: &str) {
        if !self.can_type() {
            return;
        }
        for c in text.replace("\r\n", "\n").replace('\r', "\n").chars() {
            match c {
                '\n' => self.input.insert('\n'),
                '\t' => (0..4).for_each(|_| self.input.insert(' ')),
                c if c.is_control() => {}
                c => self.input.insert(c),
            }
        }
        self.refresh_menu();
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Option<Effect> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);

        if ctrl && key.code == KeyCode::Char('q') {
            return Some(Effect::Quit);
        }

        if key.code == KeyCode::F(1) && self.pending.is_empty() {
            self.messages.push(Message::Help);
            return None;
        }

        // An open overlay owns the keyboard (session tabs and the approval below still work from inside it).
        if self.overlay.is_some()
            && !(ctrl && matches!(key.code, KeyCode::Char('n' | 'N')))
            && !(alt || ctrl && matches!(key.code, KeyCode::Right | KeyCode::Left))
        {
            return self.on_key_overlay(key);
        }
        if self.run_confirm.is_some() && self.pending.is_empty() {
            return self.confirm_run(matches!(key.code, KeyCode::Char('y' | 'Y')));
        }
        if self.pending.is_empty() {
            if ctrl && key.code == KeyCode::Char('k') {
                return self.open_overlay(crate::overlay::Kind::Palette);
            }
            if ctrl && key.code == KeyCode::Char('b') {
                return self.open_overlay(crate::overlay::Kind::Board);
            }
            if let KeyCode::F(4) = key.code {
                return self.open_overlay(crate::overlay::Kind::Review);
            }
            if let KeyCode::F(2) = key.code {
                return self.open_overlay(crate::overlay::Kind::Floor);
            }
        }

        // Session tabs work from anywhere — even with an approval open, so a
        // waiting session never traps you.
        if ctrl && key.code == KeyCode::Char('n') {
            return Some(Effect::NewSession);
        }
        if ctrl && key.code == KeyCode::Right {
            return Some(Effect::SwitchSession(SwitchTarget::Next));
        }
        if ctrl && key.code == KeyCode::Left {
            return Some(Effect::SwitchSession(SwitchTarget::Prev));
        }
        // "Go to the one that needs me": an approval first, then a turn that finished unseen.
        if ctrl && key.code == KeyCode::Char('g') {
            return Some(Effect::SwitchSession(SwitchTarget::Attention));
        }
        if alt && let KeyCode::Char(c @ '1'..='9') = key.code {
            return Some(Effect::SwitchSession(SwitchTarget::Slot(
                c as usize - '0' as usize,
            )));
        }

        if !self.pending.is_empty() {
            return self.on_key_permission(key);
        }

        if ctrl {
            return match key.code {
                KeyCode::Char('c') => self.on_ctrl_c(),
                KeyCode::Char('e') => {
                    self.expand_tools = !self.expand_tools;
                    None
                }
                KeyCode::Char('r') => {
                    self.thoughts_expanded = !self.thoughts_expanded;
                    None
                }
                KeyCode::Char('u') => {
                    if self.can_type() {
                        self.input.clear();
                        self.refresh_menu();
                    }
                    None
                }
                KeyCode::Char('j') => {
                    if self.can_type() {
                        self.input.insert('\n');
                    }
                    None
                }
                _ => None,
            };
        }

        // Shift+Tab flips ask/auto unless the completion menu has the keyboard (an open overlay returned above).
        if key.code == KeyCode::BackTab && self.menu.is_none() {
            return Some(self.cycle_mode());
        }

        self.handle_input_key(key)
    }

    pub fn handle_input_key(&mut self, key: KeyEvent) -> Option<Effect> {
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        // While the completion menu is open it owns the keys that would otherwise walk history, cycle the mode or
        // send the prompt.
        if self.menu.is_some() && self.can_type() {
            let shift = key.modifiers.contains(KeyModifiers::SHIFT);
            match key.code {
                KeyCode::Up => {
                    self.menu_move(-1);
                    return None;
                }
                KeyCode::Down => {
                    self.menu_move(1);
                    return None;
                }
                KeyCode::Tab => return self.menu_accept(false),
                KeyCode::Enter if !alt && !shift => return self.menu_accept(true),
                KeyCode::Esc => {
                    self.menu_dismiss();
                    return None;
                }
                _ => {}
            }
        }

        match key.code {
            KeyCode::Tab
                if self.input.is_empty() && self.suggestion.is_some() && self.can_type() =>
            {
                if let Some(text) = self.suggestion.take() {
                    self.input.set_text(&text);
                }
                return None;
            }
            KeyCode::Esc => return self.on_escape(),
            _ => {}
        }

        if !self.can_type() {
            return None;
        }
        // An empty prompt box + `?` is "help", not a question mark.
        if key.code == KeyCode::Char('?') && self.input.is_empty() {
            self.messages.push(Message::Help);
            return None;
        }
        match key.code {
            KeyCode::Enter if alt || key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.input.insert('\n')
            }
            KeyCode::Enter => return self.submit(),
            KeyCode::Up if self.input.on_first_line() => self.history_back(),
            KeyCode::Down if self.input.on_last_line() => self.history_forward(),
            KeyCode::Char(c) => {
                self.suggestion = None;
                self.input.insert(c)
            }
            KeyCode::Backspace => self.input.backspace(),
            KeyCode::Delete => self.input.delete(),
            KeyCode::Left => self.input.left(),
            KeyCode::Right => self.input.right(),
            KeyCode::Home => self.input.home(),
            KeyCode::End => self.input.end(),
            _ => {}
        }
        self.refresh_menu();
        None
    }

    /// Open an overlay (closing any other). The review needs the diff, which the event loop fetches.
    pub fn open_overlay(&mut self, kind: crate::overlay::Kind) -> Option<Effect> {
        self.overlay = (self.overlay_factory)(kind, self);
        match kind {
            crate::overlay::Kind::Review => Some(Effect::Review),
            crate::overlay::Kind::Board => Some(Effect::Board {
                run: None,
                upto: None,
            }),
            crate::overlay::Kind::Floor => Some(Effect::Floor),
            crate::overlay::Kind::Palette => None,
        }
    }

    /// Run what an overlay asked for: close it, open the next one, hand the effect on.
    fn apply_outcome(
        &mut self,
        overlay: crate::overlay::Overlay,
        outcome: crate::overlay::Outcome,
    ) -> Option<Effect> {
        let mut effect = outcome.effect;
        if outcome.close {
            self.overlay = None;
            if let Some(kind) = outcome.open {
                let fetch = self.open_overlay(kind);
                effect = effect.or(fetch);
            }
        } else {
            self.overlay = Some(overlay);
        }
        effect
    }

    fn on_key_overlay(&mut self, key: KeyEvent) -> Option<Effect> {
        let mut overlay = self.overlay.take()?;
        let outcome = overlay.on_key(self, key);
        self.apply_outcome(overlay, outcome)
    }

    /// A mouse event, delivered only while an overlay is open (the terminal's own mouse handling is untouched otherwise).
    pub fn on_mouse(&mut self, mouse: crate::key::MouseEvent) -> Option<Effect> {
        let mut overlay = self.overlay.take()?;
        let outcome = overlay.on_mouse(self, mouse);
        self.apply_outcome(overlay, outcome)
    }
}
