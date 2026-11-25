//! The window: the sidebar on the left (project, open conversations), the conversation in the centre (header, transcript, the approval card, the
//! composer), the side panel on the right (files, editor, review, terminal), the status bar
//! across the bottom, and the overlays above it all (the command palette, the project picker, settings).
//!
//! Several sessions can be open at once, one shown; each is its own engine. Keys: ⌘K palette, ⌘O project,
//! ⌘N new, ⌘1–9 switch, ⌘\ side panel, ⌃` terminal, ⌘, settings, esc deny / close, esc esc stop.
//! The rendering lives in the submodules; this file holds the state and the behaviour.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use harness::ApprovalDecision;
use cordata_theme::tokens as t;
use cordata_view::app::{ConnState, SwitchTarget};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, ClipboardItem, Context, Entity, EntityId, Focusable as _, InteractiveElement as _, IntoElement, KeyDownEvent, ListAlignment, ListState, ParentElement, Render, SharedString,
    StatefulInteractiveElement as _, Styled, Subscription, Window, actions, div, list, px,
};
use gpui_component::input::{InputEvent, InputState, TextareaState};

use crate::prefs::{self, Prefs};
use crate::session::{Connection, Session, SessionEvent, WindowRequest};
use crate::threads;
use crate::theme::{c, ca, line, mono, tk};
use crate::transcript::{self, GroupEdge};
use cordata_view::fold;
use crate::ui::{self, Dot, Kind};

mod agents;
mod attachments;
mod board;
mod conversation;
pub(crate) use conversation::prompt_mark;
mod desk;
mod field;
mod menubar;
mod rack;
mod sheet;
pub use sheet::DeskMode;
mod artifacts;
mod editor;
mod git_ops;
mod palette;
mod picker;
mod meter;
mod resize;
mod review;
mod settings_modal;
mod settings_view;
mod side_panel;
mod sidebar;
mod terminal;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DockTab {
    #[default]
    Files,
    Editor,
    Review,
    Artifacts,
    Terminal,
}

/// What floats over the window; the last one is on top and esc closes it first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Overlay {
    Palette,
    Picker,
    Settings,
    Clone,
    Confirm,
    Rename,
    About,
}

/// What the small naming dialog names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Naming {
    Worktree,
}

/// A destructive or trust-changing action waiting for a yes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Confirm {
    SignOut,
    ResetPrefs,
    /// A merged linked checkout, and its branch.
    RemoveWorktree { path: PathBuf, branch: Option<String> },
}

actions!(
    cordata,
    [
        StopTurn,
        FocusComposer,
        NewSession,
        CloseSession,
        NextSession,
        PrevSession,
        NextAttention,
        CommandMenu,
        OpenPalette,
        SwitchProject,
        ToggleSidebar,
        TogglePanel,
        ToggleTerminal,
        OpenSettings,
        ToggleThoughts,
        ToggleTools,
        CycleMode,
        Help,
        ShowFiles,
        ShowEditor,
        ShowReview,
        ShowArtifacts,
        ShowTerminal,
        ShowMcpHub,
        OpenFiles,
        SaveFile,
        SwitchTo1,
        SwitchTo2,
        SwitchTo3,
        SwitchTo4,
        SwitchTo5,
        SwitchTo6,
        SwitchTo7,
        SwitchTo8,
        SwitchTo9,
        ToggleDeck,
        ToggleRack,
        ShowBoard,
        ForceAllowGate,
        About,
        HideApp,
        HideOthers,
        ShowAll,
        QuitApp,
        Minimize,
        Zoom,
        AttachFiles,
    ]
);

/// How many of the newest blocks are re-measured when anything changes (a streaming reply, a tool card updating).
const REMEASURE_TAIL: usize = 8;
/// Two presses of esc this close together stop the run.
const DOUBLE_ESC: Duration = Duration::from_millis(700);

pub struct Workspace {
    connection: Connection,
    pub(super) cwd: PathBuf,
    /// Every open session, and the one shown.
    sessions: Vec<Entity<Session>>,
    pub(super) session: Entity<Session>,
    subscriptions: Vec<(EntityId, Vec<Subscription>)>,
    composer: Entity<TextareaState>,
    composer_placeholder: &'static str,
    transcript: ListState,
    /// (session, messages, version) last laid out.
    seen: (EntityId, usize, u64),
    /// Tool rows opened to their output.
    expanded: HashSet<String>,
    /// The project's conversations (the hub's, or the saved stdio sessions).
    /// `w` on an approval card: the next Enter sends the composer's text as the answer (the reason, or one's own words).
    saying: bool,
    pub(super) dock_tab: DockTab,
    /// The left sidebar is shown (`⌘B`).
    pub(super) sidebar_open: bool,
    /// The side panel is shown (the person's choice, or the width's default).
    pub(super) panel_open: bool,
    pub(super) files: editor::Files,
    pub(super) file_filter: Entity<InputState>,
    pub(super) review: review::Review,
    pub(super) artifacts: artifacts::ArtifactsState,
    pub(super) terminal: terminal::Terminal,
    /// Start the dock shell when the Terminal tab is shown (`Launch::shell`).
    shell_on_show: bool,
    pub(super) settings_view: settings_view::SettingsView,
    /// The window's own preferences.
    pub(super) prefs: Prefs,
    pub(super) desk_mode: DeskMode,
    pub(super) board: board::BoardSheet,
    /// Selected agent slot in the Supervisory Control Room (`None` = overview).
    pub(super) rack_selected_slot: Option<usize>,
    /// Lanes (when) or ground (where) on the flight deck.
    pub(super) rack_view_mode: cordata_view::flight::RackViewMode,
    /// Where the field looks (pan and zoom); kept while the window is open.
    pub(super) field_cam: cordata_view::field::Camera,
    /// The field's box in the window as last drawn, so zoom can hold the point under the cursor.
    pub(super) field_bounds: std::rc::Rc<std::cell::Cell<gpui::Bounds<gpui::Pixels>>>,
    /// Last mouse position while the ground is being dragged.
    pub(super) field_drag: Option<gpui::Point<gpui::Pixels>>,
    /// This project's newest orchestrated runs, read from `cordata-run` while the field is open.
    pub(super) field_runs: Vec<cordata_view::runs::Run>,
    pub(super) field_runs_note: Option<String>,
    pub(super) field_runs_busy: bool,
    /// What the run polls have seen change: the only events an orchestrated run gives the window.
    pub(super) field_pulse: cordata_view::runs::Pulse,
    pub(super) field_polling: bool,
    pub(super) selected_step_tape: Option<(String, String)>,
    pub(super) step_tape_lines: Vec<String>,
    /// Show the idle threads on the field too (they are only counted by default).
    #[allow(dead_code)]
    pub(super) field_idle_open: bool,
    /// The menu bar item, while the pref is on (`menubar.rs`).
    pub(super) tray: Option<crate::tray::Native>,
    pub(super) tray_tick: u32,
    /// Selected tape stop for forensic inspection, turn-level forking, or post-turn rollback.
    pub(super) selected_turn: Option<usize>,
    /// Whether the Change Sheet's agent summary is expanded beyond its 5-line clamp.
    pub(super) sheet_expanded: bool,
    /// Per-file fold overrides in the Change Sheet (`⌘D`).
    pub(super) sheet_toggled_files: HashSet<String>,
    /// Expanded large hunks (`(raw_path, hunk_idx)`) in the Change Sheet (`⌘D`).
    pub(super) sheet_expanded_hunks: HashSet<(String, usize)>,
    /// Explicit `[expand all]` / `[collapse all]` override on the Change Sheet (`None` = smart default: first 2 + sensitive).
    pub(super) sheet_all_expanded: Option<bool>,
    /// Memoized desk & folded-row snapshot for the active session, avoiding per-frame message/diff scans at 120Hz.
    pub(super) desk_cache: DeskCache,
    /// Paces the header cord's pulses to the shown thread's events.
    pub(super) tugs: crate::motion::Tugs,
    /// Tool call ID of a high-risk gate whose challenge token was explicitly confirmed.
    pub(super) gate_unlocked: Option<String>,
    /// Inline feedback shown when a locked high-risk gate is triggered without token confirmation.
    pub(super) gate_hint: Option<String>,
    overlays: Vec<Overlay>,
    confirm: Option<Confirm>,
    palette_input: Entity<InputState>,
    palette_ix: usize,
    picker_input: Entity<InputState>,
    picker_ix: usize,
    picker_note: Option<(String, bool)>,
    clone_url: Entity<InputState>,
    clone_dest: Entity<InputState>,
    clone_note: Option<(String, bool)>,
    settings_section: settings_modal::Section,
    open_select: Option<settings_modal::Select>,
    api_key_input: Entity<InputState>,
    api_key_masked: Option<String>,
    /// The MCP servers a chat here starts, read when the MCP section opens (never per frame).
    mcp: crate::mcp_catalog::Snapshot,
    pub(super) mcp_search: Entity<InputState>,
    pub(super) mcp_category: &'static str,
    /// Settings' “Search settings…” box: narrows the section list.
    pub(super) settings_search: Entity<InputState>,
    /// Focus for the settings modal and the confirm dialog (their keys).
    settings_focus: gpui::FocusHandle,
    /// The first esc of a possible double press.
    esc_at: Option<Instant>,
    /// Whether each session was mid-turn when last seen (a finished turn plays the completion sound).
    turn_seen: HashMap<EntityId, bool>,
    /// Sessions that already saw their current pending approval (a held approval notifies once, not on every redraw).
    pending_seen: HashSet<EntityId>,
    /// A notification went out since the window was last in front: a burst of approvals while away is one banner, not one each.
    notified_away: bool,
    /// Cordata's two sounds (`sound.rs`), one at a time.
    pub(super) sounds: crate::sound::Gate,
    /// Images and files waiting to go with the next prompt.
    staged: Vec<attachments::Staged>,
    /// Why the last attachment or send was refused, shown above the composer.
    attach_note: Option<String>,
    /// What the naming dialog is for: naming a new worktree.
    renaming: Option<Naming>,
    /// Git and GitHub state for the Review tab and the header.
    git: git_ops::Git,
    /// This project's saved conversations (read off the UI thread, refreshed when a thread opens, closes or finishes).
    saved: Vec<harness::history::Summary>,
    /// What `threads.toml` holds now, and the (conversation, turns finished) each thread had when it was written: a
    /// thread is written again only when one of those moved, not on every streamed token.
    threads: threads::Store,
    thread_marks: HashMap<EntityId, (String, u64)>,
    /// An empty list is written only once the window has had something to list (or a thread was closed): a window
    /// that has just opened on a fresh folder must not erase what the last run left until it has its own.
    threads_armed: bool,
    /// Whether a conversation exists on disk (`harness::history::exists`); a test swaps it.
    session_exists: fn(&Path, &str) -> bool,
    /// The rail's "Earlier" list shows more than its first few.
    rail_more: bool,
    /// The rail's "Other checkouts" list is unfolded.
    rail_checkouts: bool,
    rename_input: Entity<InputState>,
    /// The sidebar row whose ⋯ menu is open (a hub handle).
    row_menu: Option<String>,
    /// Full-text matches for the palette's query (hub), and which query they answer.
    search_for: String,
    /// `--selftest`: answer every approval with Allow and quit with a summary once the first turn ends.
    selftest: Option<SelfTest>,
    pub(super) agents: agents::Agents,
    /// The project's check command (`cordata_view::desk::check_command`), and the folder it was read for.
    pub(super) check: (PathBuf, Option<String>),
    /// The column edge being dragged.
    resizing: Option<resize::Edge>,
    /// The meter's readout or the model switcher, when one is open.
    popup: Option<meter::Popup>,
    keys: meter::Keys,
    model_filter: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
}

/// What the window was launched to do (command-line flags).
#[derive(Default)]
pub struct Launch {
    /// `--prompt`: sent once connected.
    pub prompt: Option<String>,
    /// `--selftest` with a prompt or a run: drive it to its end and quit with a summary.
    pub selftest: bool,
    /// Open the project picker first (Settings → Open on launch).
    pub picker: bool,
    /// `CORDATA_APP_SHOW`: open one surface at launch for layout checks — `terminal`, `about`, or `settings:<section>`.
    pub show: Option<String>,
    /// Serve `cordata-app status|ls|do` (`control.rs`). Off in tests, which must not take the real socket.
    pub control: bool,
    /// Start a real shell when the Terminal tab is first shown. Off in tests, which start one by clicking.
    pub shell: bool,
    /// The threads the last run left open (`threads.rs`), already checked against disk. Empty: start one fresh thread.
    pub restore: threads::Layout,
    /// Where the open-thread list is kept; in memory only unless given a folder.
    pub store: threads::Store,
    /// A folder was named at launch: with threads restored, it is shown too (its open thread, else a new one).
    pub open_folder: bool,
}

#[derive(Default, PartialEq, Eq)]
pub(super) struct DeskCacheKey {
    session_id: EntityId,
    version: u64,
    msg_len: usize,
    pending_id: Option<String>,
    check: Option<String>,
    peers: Vec<(usize, EntityId, u64, usize)>,
}

pub(super) struct DeskCache {
    key: Option<DeskCacheKey>,
    pub(super) snap: std::rc::Rc<cordata_view::desk::Snapshot>,
    pub(super) rows: std::rc::Rc<Vec<fold::Row>>,
    pub(super) fold_ctx: std::rc::Rc<fold::Context>,
}

impl Default for DeskCache {
    fn default() -> Self {
        Self {
            key: None,
            snap: std::rc::Rc::new(cordata_view::desk::Snapshot::default()),
            rows: std::rc::Rc::new(Vec::new()),
            fold_ctx: std::rc::Rc::new(fold::Context::here(PathBuf::new())),
        }
    }
}

#[derive(Default)]
struct SelfTest {
    approvals: usize,
    /// A turn has started (`turns_done` counts the real backend's `_cordata/turn` receipts, which a fake agent lacks).
    started: bool,
}

/// `~/x` for a path under the home folder.
pub fn tilde(path: &Path) -> String {
    let text = path.display().to_string();
    match harness_security::env::var_home_text() {
        Ok(home) if !home.is_empty() && text.starts_with(&home) => format!("~{}", &text[home.len()..]),
        _ => text,
    }
}

/// The harness's state folder.
pub fn cordata_home() -> PathBuf {
    harness_security::env::var_cordata_home().map(PathBuf::from).unwrap_or_else(|| harness_security::env::var_home().map(PathBuf::from).unwrap_or_default().join(".cordata"))
}

impl Workspace {
    /// A thread's event count (its session's `version`): what its mark beats to. 0 for a thread that is not open.
    pub(super) fn beat_of(&self, index: usize, cx: &App) -> u64 {
        self.sessions.get(index).map_or(0, |s| s.read(cx).version)
    }

    pub fn new(connection: Connection, cwd: PathBuf, launch: Launch, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let cwd = cwd.canonicalize().unwrap_or(cwd);
        let Launch { prompt: initial_prompt, selftest, picker, show, control, shell, restore, store, open_folder } = launch;
        let launch_cwd = cwd.clone();
        if control {
            Self::serve_control(window, cx);
        }
        let prefs = cx.try_global::<Prefs>().cloned().unwrap_or_default();
        let default_desk_mode = match prefs.default_mode.as_str() {
            "transcript" => DeskMode::Transcript,
            "sheet" => DeskMode::ChangeSheet,
            _ => DeskMode::Rack,
        };
        let composer = cx.new(|cx| TextareaState::new(window, cx).auto_grow(1, 10).submit_on_enter(prefs.send_with != "cmd-enter").placeholder("Ask anything, @mention files, or type / for commands…"));
        // Threads left open by the last run come back as they were: the shown one is built first (the window starts in
        // its folder), the rest are added in their old order below.
        let restoring = (!restore.is_empty()).then_some(&restore);
        let (cwd, first) = match restoring {
            Some(layout) => {
                let shown = &layout.open[layout.active_index()];
                (shown.cwd.canonicalize().unwrap_or_else(|_| shown.cwd.clone()), Self::resumed(&connection, shown, prefs.model.clone(), cx))
            }
            None => {
                let first = cx.new(|cx| Session::start(&connection, cwd.clone(), initial_prompt, prefs.model.clone(), cx));
                (cwd, first)
            }
        };
        let file_filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter files…"));
        let palette_input = cx.new(|cx| InputState::new(window, cx).placeholder("Type a command or search conversations…"));
        let picker_input = cx.new(|cx| InputState::new(window, cx).placeholder("Search projects or paste a path…"));
        let clone_url = cx.new(|cx| InputState::new(window, cx).placeholder("https://github.com/owner/repo.git"));
        let clone_dest = cx.new(|cx| InputState::new(window, cx).placeholder("~/Development"));
        let api_key_input = cx.new(|cx| InputState::new(window, cx).masked(true).placeholder("sk-ant-…"));
        let settings_search = cx.new(|cx| InputState::new(window, cx).placeholder("Search settings…"));
        let mcp_search = cx.new(|cx| InputState::new(window, cx).placeholder("Search servers"));
        let rename_input = cx.new(|cx| InputState::new(window, cx).placeholder("Conversation title"));
        let model_filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter, or type any model id…"));
        let git = git_ops::Git::new(window, cx);
        let terminal = terminal::Terminal::new(window, cx);
        let settings_view = settings_view::SettingsView::default();
        let subscriptions = vec![
            cx.observe_window_activation(window, |this: &mut Self, window, cx| {
                if window.is_window_active() {
                    this.notified_away = false;
                    // Back in front: what the shown thread finished meanwhile is seen now.
                    this.session.update(cx, |s, _| s.view.mark_seen());
                    cx.notify();
                }
            }),
            cx.subscribe_in(&composer, window, Self::on_composer),
            cx.subscribe_in(&file_filter, window, Self::on_file_filter),
            cx.subscribe_in(&palette_input, window, |this: &mut Self, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    this.palette_ix = 0;
                    this.search_conversations(cx);
                    cx.notify();
                }
            }),
            cx.subscribe_in(&model_filter, window, |this: &mut Self, _, event: &InputEvent, _, cx| this.on_model_filter(event, cx)),
            cx.subscribe_in(&rename_input, window, |this: &mut Self, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.finish_rename(window, cx);
                }
            }),
            cx.subscribe_in(&picker_input, window, |this: &mut Self, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    this.picker_ix = 0;
                    cx.notify();
                }
            }),
            cx.subscribe_in(&settings_search, window, |this: &mut Self, input, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change | InputEvent::PressEnter { .. }) {
                    let query = input.read(cx).value().to_string();
                    this.on_settings_search(&query, cx);
                }
            }),
            cx.subscribe_in(&mcp_search, window, |_, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }),
            cx.subscribe_in(&api_key_input, window, |this: &mut Self, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.save_api_key(window, cx);
                }
            }),
        ];
        let mut subscriptions = subscriptions;
        let this_handle = cx.entity().downgrade();
        subscriptions.push(cx.intercept_keystrokes(move |event, window, cx| {
            if let Some(this) = this_handle.upgrade() {
                this.update(cx, |this, cx| {
                    if this.should_intercept_keystroke(&event.keystroke, window, cx) {
                        cx.stop_propagation();
                    }
                });
            }
        }));
        composer.update(cx, |state, cx| state.focus(window, cx));
        let sidebar_open = prefs.sidebar_open.unwrap_or(false);
        // Closed until the person opens it (⌘\): the conversation is the window's default, not three columns.
        let panel_open = prefs.panel_open.unwrap_or(false);
        let mut this = Self {
            connection,
            cwd,
            sessions: Vec::new(),
            session: first.clone(),
            subscriptions: Vec::new(),
            composer,
            composer_placeholder: "Ask anything, @mention files, or type / for commands…",
            transcript: ListState::new(0, ListAlignment::Bottom, px(1200.)),
            seen: (first.entity_id(), 0, 0),
            expanded: HashSet::new(),
            saying: false,
            dock_tab: DockTab::default(),
            sidebar_open,
            panel_open,
            files: editor::Files::default(),
            file_filter,
            review: review::Review::default(),
            artifacts: artifacts::ArtifactsState::default(),
            terminal,
            shell_on_show: shell,
            settings_view,
            prefs,
            overlays: Vec::new(),
            confirm: None,
            palette_input,
            palette_ix: 0,
            picker_input,
            picker_ix: 0,
            picker_note: None,
            clone_url,
            clone_dest,
            clone_note: None,
            settings_section: settings_modal::Section::default(),
            open_select: None,
            api_key_input,
            api_key_masked: None,
            mcp: Default::default(),
            mcp_search,
            mcp_category: "All",
            settings_search,
            settings_focus: cx.focus_handle(),
            esc_at: None,
            turn_seen: HashMap::new(),
            pending_seen: HashSet::new(),
            notified_away: false,
            sounds: crate::sound::Gate::default(),
            staged: Vec::new(),
            attach_note: None,
            renaming: None,
            git,
            saved: Vec::new(),
            threads: store,
            thread_marks: HashMap::new(),
            threads_armed: false,
            session_exists: harness::history::exists,
            rail_more: false,
            rail_checkouts: false,
            rename_input,
            row_menu: None,
            search_for: String::new(),
            selftest: selftest.then(SelfTest::default),
            resizing: None,
            agents: agents::Agents::default(),
            check: (PathBuf::new(), None),
            popup: None,
            keys: meter::Keys::default(),
            model_filter,
            desk_mode: default_desk_mode,
            board: board::BoardSheet::default(),
            rack_selected_slot: None,
            rack_view_mode: cordata_view::flight::RackViewMode::Field,
            field_cam: cordata_view::field::Camera::default(),
            field_bounds: Default::default(),
            field_drag: None,
            field_runs: Vec::new(),
            field_runs_note: None,
            field_runs_busy: false,
            field_pulse: Default::default(),
            field_polling: false,
            selected_step_tape: None,
            step_tape_lines: Vec::new(),
            field_idle_open: false,
            tray: None,
            tray_tick: 0,
            selected_turn: None,
            sheet_expanded: false,
            sheet_toggled_files: HashSet::new(),
            sheet_expanded_hunks: HashSet::new(),
            sheet_all_expanded: None,
            desk_cache: DeskCache::default(),
            tugs: crate::motion::Tugs::default(),
            gate_unlocked: None,
            gate_hint: None,
            _subscriptions: subscriptions,
        };
        if this.desk_mode == DeskMode::Rack {
            this.ensure_run_poll(cx);
        }
        this.start_tray(window, cx);
        let cwd = this.cwd.clone();
        this.prefs.touch_recent(&cwd, prefs::now());
        this.prefs.save();
        if restoring.is_some() {
            let shown = restore.active_index();
            for (i, entry) in restore.open.iter().enumerate() {
                let session = if i == shown { first.clone() } else { Self::resumed(&this.connection, entry, this.prefs.model.clone(), cx) };
                this.track(session, window, cx);
            }
            this.show(first, cx);
            // Retain user's configured default desk mode upon launch/restoration
            this.desk_mode = default_desk_mode;
            if open_folder {
                this.switch_project(launch_cwd, window, cx);
            }
        } else {
            this.adopt(first, window, cx);
        }
        this.schedule_git(cx);
        this.watch_hotkey(window, cx);
        this.start_meter(window, cx);
        this.load_tree(cx);
        this.load_review(cx);
        if picker {
            this.open_overlay(Overlay::Picker, window, cx);
        }
        if let Some(show) = show {
            this.show_at_launch(&show, window, cx);
        }
        this
    }

    fn show_at_launch(&mut self, what: &str, window: &mut Window, cx: &mut Context<Self>) {
        match what.split_once(':') {
            Some(("settings", section)) => {
                if let Some(&found) = settings_modal::Section::ALL.iter().find(|s| s.matches(section)) {
                    self.settings_section = found;
                }
                self.open_overlay(Overlay::Settings, window, cx);
            }
            _ if what == "about" => self.open_overlay(Overlay::About, window, cx),
            _ if what == "agents" => {
                self.settings_section = settings_modal::Section::Agents;
                self.open_overlay(Overlay::Settings, window, cx);
            }
            _ if what == "sheet" => self.desk_mode = DeskMode::ChangeSheet,
            _ if what == "rack" => self.desk_mode = DeskMode::Rack,
            _ if what == "field" => {
                self.desk_mode = DeskMode::Rack;
                self.rack_view_mode = cordata_view::flight::RackViewMode::Field;
                self.ensure_run_poll(cx);
            }
            _ if what == "models" => self.popup = Some(meter::Popup::Models),
            _ if what == "terminal" => {
                self.panel_open = true;
                self.dock_tab = DockTab::Terminal;
                if self.shell_on_show {
                    self.ensure_terminal(cx);
                }
            }
            _ => {}
        }
    }

    /// The quick-ask combination (prefs are normalised on load, so this parses).
    pub(crate) fn quick_ask_combo(&self) -> crate::platform::Combo {
        crate::platform::Combo::parse(&self.prefs.quick_ask_key).unwrap_or_else(|_| crate::platform::Combo::parse("ctrl-alt-space").expect("the default parses"))
    }

    /// Bind (or unbind) the hotkey as the prefs say. False when another app holds the combination.
    pub(crate) fn apply_hotkey(&self) -> bool {
        // Never from a test run: a global hotkey belongs to the installed app.
        if cfg!(test) {
            return true;
        }
        let combo = self.quick_ask_combo();
        crate::platform::set_hotkey(self.prefs.quick_ask_hotkey.then_some(&combo))
    }

    /// The quick-ask hotkey from anywhere: the window comes forward with the composer focused.
    /// `cordata-app status|ls|do`: requests from the control socket, answered on the UI thread.
    fn serve_control(window: &mut Window, cx: &mut Context<Self>) {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        crate::control::listen(tx);
        cx.spawn_in(window, async move |this, cx| {
            while let Some(request) = rx.recv().await {
                let crate::control::Request { command, reply } = request;
                let answered = this.update_in(cx, |this, window, cx| this.on_control(&command, window, cx));
                match answered {
                    Ok(value) => {
                        let _ = reply.send(value);
                    }
                    Err(_) => break,
                }
            }
        })
        .detach();
    }

    /// The agent in the dock terminal, if one is recognised (`detect.rs`).
    fn control_agent(&self) -> serde_json::Value {
        self.terminal.detection.as_ref().map_or(serde_json::Value::Null, |d| serde_json::json!({"id": d.id, "name": d.name, "state": d.state.label()}))
    }

    /// One thread as a script sees it.
    fn control_thread(&self, index: usize, cx: &App) -> serde_json::Value {
        let entity = &self.sessions[index];
        let view = &entity.read(cx).view;
        serde_json::json!({
            "n": index + 1,
            "title": view.title(),
            "state": view.tab_state().lifecycle(),
            "shown": entity.entity_id() == self.session.entity_id(),
            "session_id": view.session.as_ref().map(|s| s.session_id.clone()),
        })
    }

    fn on_control(&mut self, request: &harness_protocol::AppCommand, window: &mut Window, cx: &mut Context<Self>) -> harness_protocol::AppResponse {
        use harness_protocol::{AppAction, AppCommand, AppResponse};
        use serde_json::json;
        let shown = |this: &Self| this.sessions.iter().position(|s| s.entity_id() == this.session.entity_id()).unwrap_or(0);
        match request {
            AppCommand::Status => AppResponse::ok(json!({"project": self.cwd.display().to_string(), "threads": self.sessions.len(), "thread": self.control_thread(shown(self), cx), "terminal_agent": self.control_agent()})),
            AppCommand::Ls => AppResponse::ok(json!({"threads": (0..self.sessions.len()).map(|i| self.control_thread(i, cx)).collect::<Vec<_>>()})),
            // herdr's `pane read`: what the dock terminal shows, as text.
            AppCommand::Read => match self.terminal_text(cx) {
                Some(text) => AppResponse::ok(json!({"title": text.title, "lines": text.lines, "exited": text.exited, "agent": self.control_agent()})),
                None => AppResponse::err("no terminal is running; `cordata-app do run <command>` starts one"),
            },
            AppCommand::Do { action } => {
                match action {
                    AppAction::New => self.open_new(window, cx),
                    AppAction::Close => self.close_active(cx),
                    AppAction::Next => self.switch(SwitchTarget::Next, cx),
                    AppAction::Prev => self.switch(SwitchTarget::Prev, cx),
                    AppAction::Attention => self.switch(SwitchTarget::Attention, cx),
                    AppAction::Switch { slot } => {
                        let n = *slot;
                        if (1..=self.sessions.len()).contains(&n) {
                            self.switch(SwitchTarget::Slot(n), cx);
                        } else {
                            return AppResponse::err(format!("no thread {n}; `cordata-app ls` lists them"));
                        }
                    }
                    AppAction::Prompt { text } => {
                        let text = text.trim();
                        if text.is_empty() {
                            return AppResponse::err("prompt text is empty");
                        }
                        let session = self.session.clone();
                        if !session.read(cx).view.input_enabled() {
                            return AppResponse::err("the shown thread is busy or waiting for an approval");
                        }
                        session.update(cx, |s, cx| s.submit(text, cx));
                    }
                    // herdr's `pane run`: types a command into the dock terminal (your shell) and presses Return.
                    AppAction::Run { command } => {
                        let command = command.trim();
                        if command.is_empty() {
                            return AppResponse::err("run command is empty");
                        }
                        if !self.panel_open || self.dock_tab != DockTab::Terminal {
                            self.switch_dock(DockTab::Terminal, cx);
                        }
                        self.ensure_terminal(cx);
                        if !self.terminal_type(&format!("{command}\r")) {
                            return AppResponse::err("the terminal is not running");
                        }
                    }
                    AppAction::Focus => {
                        cx.activate(true);
                        window.activate_window();
                    }
                }
                cx.notify();
                AppResponse::ok(json!({"thread": self.control_thread(shown(self), cx)}))
            }
        }
    }

    fn watch_hotkey(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.apply_hotkey() {
            eprintln!("cordata: {} is taken by another app; quick ask is off", self.quick_ask_combo().label);
        }
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(200)).await;
                if crate::platform::take_hotkey() {
                    let alive = this.update_in(cx, |this, window, cx| {
                        cx.activate(true);
                        window.activate_window();
                        this.focus_top(window, cx);
                        if this.overlays.is_empty() {
                            this.composer.update(cx, |s, cx| s.focus(window, cx));
                        }
                    });
                    if alive.is_err() {
                        break;
                    }
                } else if this.update(cx, |_, _| ()).is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    pub(super) fn project_name(&self) -> String {
        self.cwd.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| self.cwd.display().to_string())
    }

    // -------------------------------------------------------------------------------------------- sessions

    /// Watch a session and show it.
    fn adopt(&mut self, session: Entity<Session>, window: &mut Window, cx: &mut Context<Self>) {
        self.track(session.clone(), window, cx);
        self.show(session, cx);
    }

    /// A thread continuing the saved conversation `entry` names, in its folder.
    fn resumed(connection: &Connection, entry: &threads::Open, model: Option<String>, cx: &mut Context<Self>) -> Entity<Session> {
        cx.new(|cx| {
            let mut session = Session::start(connection, entry.cwd.clone(), None, model, cx);
            session.resume(entry.id.clone(), cx);
            session
        })
    }

    /// Watch a session and add it to the open threads, without showing it.
    fn track(&mut self, session: Entity<Session>, window: &mut Window, cx: &mut Context<Self>) {
        let id = session.entity_id();
        self.refresh_saved(cx);
        let subs = vec![
            cx.observe_in(&session, window, move |this, observed, window, cx| {
                this.sound_and_notify(&observed, window, cx);
                // The conversation's id arrives after the engine starts, and its file appears when a turn ends.
                let mark = observed.read(cx).saved_id().map(|id| (id.to_owned(), observed.read(cx).view.turns_done));
                let mark_changed = mark.is_some() && this.thread_marks.get(&observed.entity_id()) != mark.as_ref();
                if mark_changed {
                    this.persist_threads(cx);
                    if observed.entity_id() == this.session.entity_id() && this.desk_mode == DeskMode::ChangeSheet {
                        this.load_review(cx);
                    }
                }
                if observed.entity_id() == this.session.entity_id() {
                    this.step_selftest(cx);
                }
                cx.notify();
            }),
            cx.subscribe_in(&session, window, |this, _, event: &SessionEvent, window, cx| match event {
                // The Dock icon bounces when the window is not in front (an approval, a finished turn).
                SessionEvent::NeedsAttention => {
                    window.request_attention();
                    this.refresh_saved(cx);
                }
                SessionEvent::Window(request) => this.on_window_request(request.clone(), window, cx),
                SessionEvent::ModelChosen(model) => {
                    this.prefs.model = Some(model.clone());
                    this.prefs.save();
                }
            }),
        ];
        self.subscriptions.push((id, subs));
        self.sessions.push(session);
    }

    /// Writes which conversations are open, in order, and which is shown — when that changed. Only conversations that
    /// exist on disk are listed: a thread that has not finished a turn has nothing to come back to.
    fn persist_threads(&mut self, cx: &mut Context<Self>) {
        if !self.prefs.restore_threads {
            return;
        }
        let exists = self.session_exists;
        let shown = self.session.read(cx).saved_id().map(str::to_owned);
        let mut marks = HashMap::new();
        let mut open = Vec::new();
        for entity in &self.sessions {
            let session = entity.read(cx);
            let Some(id) = session.saved_id() else { continue };
            marks.insert(entity.entity_id(), (id.to_owned(), session.view.turns_done));
            if exists(&session.cwd, id) {
                open.push(threads::Open { id: id.to_owned(), cwd: session.cwd.clone() });
            }
        }
        self.thread_marks = marks;
        self.threads_armed |= !open.is_empty();
        if self.threads_armed {
            self.threads.update(threads::Layout::new(shown, open));
        }
    }

    pub(super) fn show(&mut self, session: Entity<Session>, cx: &mut Context<Self>) {
        session.update(cx, |s, _| s.view.mark_seen());
        // A thread owns its folder: the tree, review and branch follow it, so an approval is never read against another
        // project's diff.
        let home = session.read(cx).cwd.clone();
        self.session = session;
        self.desk_mode = DeskMode::Transcript;
        self.selected_turn = None;
        self.sheet_expanded = false;
        self.gate_unlocked = None;
        self.gate_hint = None;
        if home != self.cwd {
            self.retarget(home, cx);
        }
        let len = self.row_count(cx);
        self.transcript.reset(len);
        self.seen = (self.session.entity_id(), len, self.session.read(cx).version);
        self.persist_threads(cx);
        cx.notify();
    }

    pub(super) fn open_new(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (connection, cwd, model) = (self.connection.clone(), self.cwd.clone(), self.prefs.model.clone());
        let session = cx.new(|cx| Session::start(&connection, cwd, None, model, cx));
        self.adopt(session, window, cx);
        self.focus_composer(&FocusComposer, window, cx);
    }

    fn close_active(&mut self, cx: &mut Context<Self>) {
        let id = self.session.entity_id();
        if let Some(index) = self.sessions.iter().position(|s| s.entity_id() == id) {
            self.close_session_at(index, cx);
        }
    }

    pub(super) fn close_session_at(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.sessions.len() <= 1 || index >= self.sessions.len() {
            return; // the window always shows one session; ⌘Q quits
        }
        let removed = self.sessions.remove(index);
        let removed_id = removed.entity_id();
        self.threads_armed = true;
        self.refresh_saved(cx);
        self.subscriptions.retain(|(sid, _)| *sid != removed_id);
        if self.session.entity_id() == removed_id {
            let next = self.sessions[index.min(self.sessions.len() - 1)].clone();
            self.show(next, cx);
        } else {
            self.persist_threads(cx);
            cx.notify();
        }
    }

    fn switch(&mut self, target: SwitchTarget, cx: &mut Context<Self>) {
        let len = self.sessions.len();
        let index = self.sessions.iter().position(|s| s.entity_id() == self.session.entity_id()).unwrap_or(0);
        let next = match target {
            SwitchTarget::Next => (index + 1) % len,
            SwitchTarget::Prev => (index + len - 1) % len,
            SwitchTarget::Slot(n) => n.saturating_sub(1).min(len - 1),
            SwitchTarget::Attention => {
                use cordata_view::app::TabState;
                let states: Vec<_> = self.sessions.iter().map(|s| s.read(cx).view.tab_state()).collect();
                let next = cordata_view::app::attention_index(&states, index);
                // A thread waiting on an approval first, then an agent waiting in the terminal, then a Done thread.
                let terminal_waits = self.terminal.blocked() && !(self.panel_open && self.dock_tab == DockTab::Terminal);
                match next {
                    Some(next) if states[next] == TabState::NeedsApproval => next,
                    _ if terminal_waits => return self.switch_dock(DockTab::Terminal, cx),
                    Some(next) => next,
                    None => return,
                }
            }
        };
        let session = self.sessions[next].clone();
        if self.desk_mode == DeskMode::Rack {
            self.desk_mode = DeskMode::Transcript;
        }
        self.show(session, cx);
    }

    fn on_window_request(&mut self, request: WindowRequest, window: &mut Window, cx: &mut Context<Self>) {
        match request {
            WindowRequest::New => self.open_new(window, cx),
            WindowRequest::Close => self.close_active(cx),
            WindowRequest::Review => {
                self.load_review(cx);
                sheet::record_ux_event("mode_switch", serde_json::json!({ "mode": "change_sheet", "source": "slash_review" }));
                self.desk_mode = DeskMode::ChangeSheet;
                cx.notify();
            }
            WindowRequest::Board => self.open_board(cx),
            WindowRequest::Switch(target) => self.switch(target, cx),
        }
    }

    /// Retry, by hand: a fresh session in the stopped one's place. The error stays on screen until this is clicked, and
    /// the conversation lived in the stopped engine.
    pub(super) fn reconnect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.session.entity_id();
        let (connection, cwd, model) = (self.connection.clone(), self.cwd.clone(), self.prefs.model.clone());
        let fresh = cx.new(|cx| Session::start(&connection, cwd, None, model, cx));
        self.sessions.retain(|s| s.entity_id() != id);
        self.subscriptions.retain(|(sid, _)| *sid != id);
        self.adopt(fresh, window, cx);
    }

    // -------------------------------------------------------------------------------------------- selftest

    /// Driven by the session's own changes, not by frames: an occluded window draws nothing, and this must still run.
    fn step_selftest(&mut self, cx: &mut Context<Self>) {
        let Some(test) = self.selftest.as_mut() else { return };
        let (pending, done, active, closed) = {
            let view = &self.session.read(cx).view;
            (!view.pending.is_empty(), view.turns_done, view.turn_active, matches!(view.conn, ConnState::Closed { .. }))
        };
        if std::env::var_os("CORDATA_SELFTEST_TRACE").is_some() {
            eprintln!("selftest: pending={pending} turns_done={done} active={active} closed={closed}");
        }
        test.started |= active;
        if pending {
            test.approvals += 1;
            let session = self.session.clone();
            // Deferred: answering re-enters the session, which is being observed right now.
            cx.defer(move |cx| session.update(cx, |session, cx| session.answer(ApprovalDecision::Allow, cx)));
            return;
        }
        if (test.started && !active) || closed {
            let view = &self.session.read(cx).view;
            let tools = view.messages.iter().filter(|m| matches!(m, cordata_view::app::Message::Tool(_))).count();
            let agent = view.messages.iter().filter(|m| matches!(m, cordata_view::app::Message::Agent(_))).count();
            let errors: Vec<String> = view.messages.iter().filter_map(|m| if let cordata_view::app::Message::Error(e) = m { Some(e.clone()) } else { None }).collect();
            println!("SELFTEST connected={} turns={} messages={} agent_blocks={} tool_cards={} approvals={} errors={:?}", !closed, done, view.messages.len(), agent, tools, test.approvals, errors);
            self.selftest = None;
            cx.quit();
        }
    }

    /// How many display rows the transcript has (messages after folding).
    fn row_count(&self, cx: &App) -> usize {
        display_rows(self.session.read(cx)).0.len()
    }

    fn sync_desk_cache(&mut self, cx: &App) {
        let active_id = self.session.entity_id();
        let check = self.check_command();
        let peers_sig: Vec<(usize, EntityId, u64, usize)> = self
            .sessions
            .iter()
            .enumerate()
            .filter(|(_, entity)| entity.entity_id() != active_id)
            .map(|(ix, entity)| {
                let p = entity.read(cx);
                (ix + 1, entity.entity_id(), p.version, p.view.messages.len())
            })
            .collect();
        let (version, msg_len, pending_id) = {
            let s = self.session.read(cx);
            (s.version, s.view.messages.len(), s.view.pending.front().map(|p| p.info.tool_call_id.clone()))
        };
        let key = DeskCacheKey {
            session_id: active_id,
            version,
            msg_len,
            pending_id: pending_id.clone(),
            check: check.clone(),
            peers: peers_sig,
        };
        if self.desk_cache.key.as_ref() == Some(&key) {
            return;
        }
        let active_cwd = self.session.read(cx).cwd.clone();
        let peers_edited: Vec<(usize, Vec<String>)> = self
            .sessions
            .iter()
            .enumerate()
            .filter(|(_, entity)| entity.entity_id() != active_id)
            .filter_map(|(ix, entity)| {
                let peer = entity.read(cx);
                (peer.cwd == active_cwd).then(|| (ix + 1, cordata_view::desk::edited_paths(&peer.view.messages, &peer.cwd)))
            })
            .filter(|(_, paths)| !paths.is_empty())
            .collect();
        let session = self.session.read(cx);
        let snap = cordata_view::desk::snapshot(&session.view.messages, &session.cwd, pending_id.as_deref(), check.as_deref(), &peers_edited);
        let (rows, fold_ctx) = display_rows(session);
        self.desk_cache = DeskCache {
            key: Some(key),
            snap: std::rc::Rc::new(snap),
            rows: std::rc::Rc::new(rows),
            fold_ctx: std::rc::Rc::new(fold_ctx),
        };
    }

    fn sync_transcript(&mut self, cx: &App) {
        let session = self.session.read(cx);
        let (id, len, version) = (self.session.entity_id(), self.desk_cache.rows.len(), session.version);
        let (old_id, old_len, old_version) = self.seen;
        // Another thread, or a cleared one (folding shrinks the count by a row or two, never by a screenful).
        if id != old_id || len + REMEASURE_TAIL < old_len {
            self.transcript.reset(len);
        } else if len != old_len || version != old_version {
            // A new card may fold into the group before it, so the row count can shrink: re-measure the tail either way.
            let start = old_len.min(len).saturating_sub(REMEASURE_TAIL);
            self.transcript.splice(start..old_len, len - start);
        }
        self.seen = (id, len, version);
    }

    // -------------------------------------------------------------------------------------------- actions

    /// esc: the topmost overlay or menu closes first; then an approval is denied; then, pressed twice, the run stops.
    fn stop(&mut self, _: &StopTurn, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(top) = self.top_overlay() {
            self.close_overlay(top, window, cx);
            return;
        }
        if self.sidebar_open {
            self.set_sidebar(false, cx);
            return;
        }
        if self.row_menu.is_some() {
            self.row_menu = None;
            cx.notify();
            return;
        }
        if self.session.read(cx).view.menu.is_some() {
            self.session.update(cx, |session, cx| session.menu_dismiss(cx));
            return;
        }
        if self.saying {
            self.saying = false;
            cx.notify();
            return;
        }
        if self.desk_mode == DeskMode::Rack {
            self.desk_mode = DeskMode::Transcript;
            cx.notify();
            return;
        }
        if !self.session.read(cx).view.pending.is_empty() {
            self.answer_gate(ApprovalDecision::Reject, cx);
            return;
        }
        if self.desk_mode == DeskMode::ChangeSheet {
            self.desk_mode = DeskMode::Transcript;
            cx.notify();
            return;
        }
        if self.desk_mode == DeskMode::Board {
            self.board.stop();
            self.desk_mode = DeskMode::Transcript;
            cx.notify();
            return;
        }
        if self.session.read(cx).view.turn_active {
            match self.esc_at {
                Some(at) if at.elapsed() < DOUBLE_ESC => {
                    self.esc_at = None;
                    self.session.update(cx, |session, cx| session.cancel(cx));
                }
                _ => {
                    self.esc_at = Some(Instant::now());
                    cx.spawn(async move |this, cx| {
                        cx.background_executor().timer(DOUBLE_ESC).await;
                        let _ = this.update(cx, |_, cx| cx.notify());
                    })
                    .detach();
                }
            }
            cx.notify();
        }
    }

    fn focus_composer(&mut self, _: &FocusComposer, window: &mut Window, cx: &mut Context<Self>) {
        self.composer.update(cx, |state, cx| state.focus(window, cx));
    }
}

mod actions;
mod render;
#[cfg(test)]
mod tests;

pub use render::{bind_keys, install_menus};
use render::{age, display_rows, should_notify};
