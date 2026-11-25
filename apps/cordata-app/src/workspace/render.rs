use super::*;

impl Workspace {
    pub(super) fn overlay_layer(&self, window: &Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.overlays.is_empty() {
            return None;
        }
        let tk = tk(cx);
        // A scrim under modals; the picker is a popover and keeps the window visible.
        let modal = self.overlays.iter().any(|o| matches!(o, Overlay::Palette | Overlay::Settings | Overlay::Clone | Overlay::Confirm | Overlay::Rename | Overlay::About));
        let mut layer = div().id("overlays").absolute().inset_0().when(modal, |l| l.bg(ca(tk.bg_window, t::SCRIM))).occlude();
        for overlay in &self.overlays {
            let element = match overlay {
                Overlay::Palette => self.palette(window, cx),
                Overlay::Picker => self.picker(window, cx),
                Overlay::Settings => self.settings_modal(window, cx),
                Overlay::Clone => self.clone_sheet(cx),
                Overlay::Confirm => self.confirm_dialog(cx),
                Overlay::Rename => self.rename_dialog(cx),
                Overlay::About => self.about_dialog(cx),
            };
            layer = layer.child(div().absolute().inset_0().child(element));
        }
        Some(layer.into_any_element())
    }
}

/// What the transcript draws (docs/auto-mode.md §1.1): quiet tool calls folded into activity rows, targets shortened
/// against the thread's folder and `$HOME`. A call waiting for approval stays its own row.
pub(super) fn display_rows(session: &Session) -> (Vec<fold::Row>, fold::Context) {
    let mut ctx = fold::Context::here(session.cwd.clone());
    ctx.waiting = session.view.pending.iter().map(|p| p.info.tool_call_id.clone()).collect();
    // The session's own notes are said once, in the brief's meta line, not as the transcript's first screen; and
    // the brief's prompt is the page's title, so its row is not drawn again.
    let notes = cordata_view::desk::session_notes(&session.view.messages);
    let brief = cordata_view::desk::brief_message(&session.view.messages);
    let rows = fold::rows_with(&session.view.messages, &ctx).into_iter().filter(|r| !matches!(r, fold::Row::Message(i) if notes.contains(i) || Some(*i) == brief)).collect();
    (rows, ctx)
}

/// Whether a pending approval earns a system notification: only the first sighting, only with the window out of front,
/// and only once per absence (the Dock bounce covers the rest), so ten approvals in a minute are one banner.
pub(super) fn should_notify(first_sighting: bool, enabled: bool, window_active: bool, notified_away: bool) -> bool {
    first_sighting && enabled && !window_active && !notified_away
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.poll_disk(window, cx);
        self.refresh_check();
        self.sync_desk_cache(cx);
        self.sync_transcript(cx);
        let placeholder = self.placeholder(cx);
        if placeholder != self.composer_placeholder {
            self.composer_placeholder = placeholder;
            self.composer.update(cx, |s, cx| s.set_placeholder(placeholder, window, cx));
        }
        let tk = tk(cx);
        let size = window.viewport_size();
        let window_w = size.width.as_f32();
        let sidebar_w = self.rail_w();
        let panel_w = self.dock_w(window_w);
        let column_w = (window_w - panel_w).max(0.);
        let session = self.session.clone();
        let expanded = self.expanded.clone();
        let thoughts = session.read(cx).view.thoughts_expanded;
        // Anything past the session banner (a reply, a `!command`'s output, `/cost`) is worth the transcript.
        let has_conversation = transcript::has_content(&session.read(cx).view);
        let this = cx.entity().downgrade();
        // Memoized across frames when session.version is unchanged.
        let rows = std::rc::Rc::clone(&self.desk_cache.rows);
        let fold_ctx = std::rc::Rc::clone(&self.desk_cache.fold_ctx);
        let transcript_list = list(self.transcript.clone(), move |ix, _window, cx| {
            let view = &session.read(cx).view;
            let Some(row) = rows.get(ix) else { return div().into_any_element() };
            let is_tool_row = |r: Option<&fold::Row>| matches!(r, Some(fold::Row::Message(j)) if matches!(view.messages.get(*j), Some(cordata_view::app::Message::Tool(_))));
            let edge = GroupEdge { first: ix == 0 || !is_tool_row(rows.get(ix - 1)), last: !is_tool_row(rows.get(ix + 1)) };
            let (card_id, is_thought) = match row {
                // An activity row opens and closes on its first card's id.
                fold::Row::Activity(a) => (match view.messages.get(a.first) {
                    Some(cordata_view::app::Message::Tool(card)) => Some(card.id.clone()),
                    _ => None,
                }, false),
                fold::Row::Message(i) => match view.messages.get(*i) {
                    Some(cordata_view::app::Message::Tool(card)) => (Some(card.id.clone()), false),
                    Some(cordata_view::app::Message::Thought(_)) => (None, true),
                    _ => (None, false),
                },
            };
            // The approval card shows the call waiting on it: its own row would say it twice.
            if let fold::Row::Message(i) = row
                && let Some(cordata_view::app::Message::Tool(card)) = view.messages.get(*i)
                && view.awaiting_approval(&card.id)
            {
                return div().into_any_element();
            }
            let open = view.expand_tools || card_id.as_ref().is_some_and(|id| expanded.contains(id));
            let fold_ctx = fold_ctx.clone();
            let last_row = ix + 1 == rows.len();
            let row = row.clone();
            let (this, session) = (this.clone(), session.clone());

            let (turn_label, is_anchor, is_pitch, is_tool) = match &row {
                fold::Row::Message(i) => match view.messages.get(*i) {
                    Some(cordata_view::app::Message::User(_)) => {
                        let turn = view.messages.iter().take(*i + 1).filter(|m| matches!(m, cordata_view::app::Message::User(_))).count();
                        (Some(format!("{:02}", turn)), true, false, false)
                    }
                    Some(cordata_view::app::Message::Agent(_)) => (None, false, true, false),
                    Some(cordata_view::app::Message::Tool(_)) => (None, false, false, true),
                    _ => (None, false, false, false),
                },
                fold::Row::Activity(_) => (None, false, false, true),
            };

            let block = match &row {
                fold::Row::Message(i) => match view.messages.get(*i) {
                    Some(message) => transcript::block(message, *i, edge, open, thoughts, &fold_ctx, cx),
                    None => div().into_any_element(),
                },
                fold::Row::Activity(a) => {
                    // Opened, the group lists its calls as plain rows (Ctrl+E opens each one's output).
                    let body = if open {
                        let tool_at = |j: usize| matches!(view.messages.get(j), Some(cordata_view::app::Message::Tool(_)));
                        (a.first..=a.last)
                            .filter_map(|j| {
                                let message = view.messages.get(j)?;
                                let edge = GroupEdge { first: j == a.first || !tool_at(j - 1), last: j == a.last || !tool_at(j + 1) };
                                Some(transcript::block(message, j, edge, view.expand_tools, thoughts, &fold_ctx, cx))
                            })
                            .collect()
                    } else {
                        Vec::new()
                    };
                    transcript::activity(a, open, body, cx)
                }
            };
            // The newest block rises 6px into place as it fades in (200 ms): you see what arrived.
            let animated_block = if last_row && crate::ui::motion(cx) {
                gpui::AnimationExt::with_animation(
                    div().relative().child(block),
                    ("arrive", ix), gpui::Animation::new(crate::motion::SETTLE).with_easing(gpui::ease_out_quint()), |el, t| {
                        el.opacity(t).top(px(crate::motion::SETTLE_RISE * (1. - t)))
                    },
                )
                .into_any_element()
            } else {
                block
            };

            div()
                .w_full()
                .flex()
                .justify_center()
                .px(px(24.))
                .child(
                    div()
                        .id(("block", ix))
                        .w_full()
                        .max_w(px(t::PAGE_WIDTH + t::ROPE_MARGIN))
                        .when(card_id.is_some() || is_thought, |el| el.cursor_pointer())
                        .on_click(move |_, _, cx| {
                            if let Some(id) = &card_id {
                                let id = id.clone();
                                let _ = this.update(cx, |this, cx| {
                                    if !this.expanded.remove(&id) {
                                        this.expanded.insert(id);
                                    }
                                    // The row's height changes: lay it out again.
                                    this.transcript.splice(ix..ix + 1, 1);
                                    cx.notify();
                                });
                            } else if is_thought {
                                session.update(cx, |session, cx| session.toggle_thoughts(cx));
                            }
                        })
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .child(
                                    // 120px left margin: cord + marginalia
                                    div()
                                        .w(px(t::ROPE_MARGIN))
                                        .flex_shrink_0()
                                        .relative()
                                        .flex()
                                        .justify_end()
                                        .items_start()
                                        .pr(px(20.))
                                        .pt(px(if is_anchor { 18. } else if is_pitch { 10. } else { 6. }))
                                        // The vertical cord
                                        .child(
                                            div()
                                                .absolute()
                                                .top_0()
                                                .bottom_0()
                                                .right(px(10.))
                                                .w(px(1.))
                                                .bg(ca(tk.amber, 0.35)),
                                        )
                                        // Node on the cord
                                        .child(if is_anchor {
                                            // Small square knot
                                            div()
                                                .absolute()
                                                .top(px(24.))
                                                .right(px(8.5))
                                                .size(px(4.))
                                                .rounded(px(1.))
                                                .bg(c(tk.amber))
                                                .into_any_element()
                                        } else if is_pitch {
                                            // Pitch round node
                                            div()
                                                .absolute()
                                                .top(px(14.))
                                                .right(px(8.5))
                                                .size(px(4.))
                                                .rounded_full()
                                                .bg(ca(tk.amber, t::LIVE_REST))
                                                .into_any_element()
                                        } else if is_tool {
                                            // Quiet tool node
                                            div()
                                                .absolute()
                                                .top(px(14.))
                                                .right(px(9.))
                                                .size(px(3.))
                                                .rounded_full()
                                                .bg(c(tk.text_faint))
                                                .into_any_element()
                                        } else {
                                            div().into_any_element()
                                        })
                                        // Marginalia (turn number)
                                        .children(turn_label.map(|lbl| {
                                            div()
                                                .font_family(mono(cx))
                                                .text_size(px(t::TEXT_META))
                                                .text_color(c(tk.text_faint))
                                                .child(SharedString::from(lbl))
                                        })),
                                )
                                // Manuscript column (680px)
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .max_w(px(t::PAGE_WIDTH))
                                        .child(animated_block),
                                ),
                        ),
                )
                .into_any_element()
        })
        .size_full();
        let pending_info = self.session.read(cx).view.pending.front().map(|p| p.info.clone());
        let pending = (self.desk_mode == DeskMode::Transcript).then(|| pending_info.as_ref().map(|info| self.approval_card(info, cx))).flatten();
        let actions_row = (self.desk_mode == DeskMode::Transcript).then(|| self.receipt(cx)).flatten();
        let brief = (!matches!(self.desk_mode, DeskMode::Rack | DeskMode::Board)).then(|| self.brief_block(cx)).flatten();
        let places = (has_conversation && !matches!(self.desk_mode, DeskMode::Rack | DeskMode::Board) && column_w >= desk::PLACES_MIN_COLUMN).then(|| self.places_margin(cx));
        // The field takes the whole window: no thread list, no side panel, no header, no bottom composer.
        let field_window = self.desk_mode == DeskMode::Rack && self.rack_view_mode == cordata_view::flight::RackViewMode::Field;
        let sidebar_drawer = (self.sidebar_open && !field_window).then(|| {
            div()
                .id("sidebar-drawer-layer")
                .absolute()
                .inset_0()
                .child(
                    div()
                        .id("sidebar-scrim")
                        .absolute()
                        .inset_0()
                        .bg(ca(tk.shadow, 0.45))
                        .on_mouse_down(gpui::MouseButton::Left, cx.listener(|this, _, _, cx| {
                            this.set_sidebar(false, cx);
                        }))
                )
                .child(
                    div()
                        .id("sidebar-drawer-slide")
                        .absolute()
                        .top_0()
                        .left_0()
                        .bottom_0()
                        .w(px(sidebar_w))
                        .shadow(crate::theme::modal_shadow(cx))
                        .child(self.sidebar(cx))
                        .child(self.grip(crate::workspace::resize::Edge::Rail, sidebar_w - crate::workspace::resize::GRIP_W / 2., true, cx))
                )
        });
        let header = self.header(column_w, cx);
        let panel = (self.panel_open && !field_window).then(|| self.side_panel(window_w, window, cx));
        let overlays = self.overlay_layer(window, cx);
        let grips = if field_window { Vec::new() } else { self.resize_grips(window_w, cx) };
        let drop_ring = crate::theme::amber(cx, t::AMBER_BORDER_STRONG);
        let (body, bottom_composer): (AnyElement, Option<AnyElement>) = match self.desk_mode {
            DeskMode::Rack => (
                div().flex_1().min_h_0().child(self.triage_rack_view(cx)).into_any_element(),
                Some(self.composer(cx)),
            ),
            DeskMode::ChangeSheet => (
                div().flex_1().min_h_0().child(self.change_sheet(cx)).into_any_element(),
                Some(self.composer(cx)),
            ),
            DeskMode::Board => (div().flex_1().min_h_0().child(self.board_sheet(cx)).into_any_element(), None),
            _ if has_conversation => (
                div().id("transcript").role(gpui::Role::Log).aria_label("Transcript").flex_1().min_h_0().child(transcript_list).into_any_element(),
                Some(self.composer(cx)),
            ),
            _ => (
                div().flex_1().min_h_0().child(self.empty_state(self.composer(cx), self.slash_menu(cx), cx)).into_any_element(),
                None,
            ),
        };

        let header = (!field_window).then_some(header);
        let desk: AnyElement = if field_window {
            self.field_window(self.composer(cx), self.slash_menu(cx), window_w, cx)
        } else {
            div()
                .flex()
                .flex_1()
                .min_h_0()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .children(brief)
                        .child(body)
                        .when_some(bottom_composer, |col, comp| {
                            col.child(
                                div()
                                    .w_full()
                                    .flex()
                                    .justify_center()
                                    .px(px(24.))
                                    .pb(px(16.))
                                    .child(div().w_full().max_w(px(t::PAGE_WIDTH + t::ROPE_MARGIN)).flex().flex_col().children(actions_row).children(pending).children(self.slash_menu(cx)).child(comp)),
                            )
                        }),
                )
                .children(places)
                .into_any_element()
        };

        div()
            .id("workspace")
            .key_context("Workspace")
            .on_action(cx.listener(Self::stop))
            .on_action(cx.listener(Self::focus_composer))
            .on_action(cx.listener(|this, _: &CycleMode, _, cx| this.cycle_mode(cx)))
            .on_action(cx.listener(Self::new_session))
            .on_action(cx.listener(Self::close_session))
            .on_action(cx.listener(Self::next_session))
            .on_action(cx.listener(Self::next_attention))
            .on_action(cx.listener(Self::prev_session))
            .on_action(cx.listener(Self::command_menu))
            .on_action(cx.listener(Self::open_palette))
            .on_action(cx.listener(Self::switch_project_action))
            .on_action(cx.listener(Self::toggle_sidebar))
            .on_action(cx.listener(Self::toggle_panel))
            .on_action(cx.listener(Self::toggle_terminal))
            .on_action(cx.listener(Self::open_settings))
            .on_action(cx.listener(Self::toggle_thoughts))
            .on_action(cx.listener(Self::toggle_tools))
            .on_action(cx.listener(Self::help))
            .on_action(cx.listener(Self::show_files_action))
            .on_action(cx.listener(Self::show_editor_action))
            .on_action(cx.listener(Self::show_review_action))
            .on_action(cx.listener(Self::show_artifacts_action))
            .on_action(cx.listener(Self::show_terminal_action))
            .on_action(cx.listener(Self::show_mcphub_action))
            .on_action(cx.listener(Self::open_files_action))
            .on_action(cx.listener(Self::save_file_action))
            .on_action(cx.listener(Self::toggle_deck_action))
            .on_action(cx.listener(Self::toggle_rack_action))
            .on_action(cx.listener(Self::show_board_action))
            .on_action(cx.listener(Self::force_allow_gate_action))
            .on_action(cx.listener(|this, _: &SwitchTo1, _, cx| this.switch_slot(1, cx)))
            .on_action(cx.listener(|this, _: &SwitchTo2, _, cx| this.switch_slot(2, cx)))
            .on_action(cx.listener(|this, _: &SwitchTo3, _, cx| this.switch_slot(3, cx)))
            .on_action(cx.listener(|this, _: &SwitchTo4, _, cx| this.switch_slot(4, cx)))
            .on_action(cx.listener(|this, _: &SwitchTo5, _, cx| this.switch_slot(5, cx)))
            .on_action(cx.listener(|this, _: &SwitchTo6, _, cx| this.switch_slot(6, cx)))
            .on_action(cx.listener(|this, _: &SwitchTo7, _, cx| this.switch_slot(7, cx)))
            .on_action(cx.listener(|this, _: &SwitchTo8, _, cx| this.switch_slot(8, cx)))
            .on_action(cx.listener(|this, _: &SwitchTo9, _, cx| this.switch_slot(9, cx)))
            .on_action(cx.listener(|this, _: &About, window, cx| this.open_overlay(Overlay::About, window, cx)))
            .on_action(cx.listener(|this, _: &AttachFiles, window, cx| this.choose_attachments(window, cx)))
            .on_action(cx.listener(|_, _: &Minimize, window, _| window.minimize_window()))
            .on_action(cx.listener(|_, _: &Zoom, window, _| window.zoom_window()))
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .bg(crate::theme::c(crate::theme::tk(cx).bg_window))
            .font_family(crate::theme::sans(cx))
            .text_color(c(tk.text_body))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .when(self.resizing.is_some(), |el| el.cursor_col_resize())
                    .on_mouse_move(cx.listener(move |this, event: &gpui::MouseMoveEvent, _, cx| this.on_resize_move(event, window_w, cx)))
                    .on_mouse_up(gpui::MouseButton::Left, cx.listener(|this, _, _, cx| this.end_resize(cx)))
                    .child(
                        div()
                            .id("conversation")
                            .on_drop(cx.listener(|this, paths: &gpui::ExternalPaths, _, cx| this.add_paths(paths.paths(), cx)))
                            .drag_over::<gpui::ExternalPaths>(move |style, _, _, _| style.border_2().border_color(drop_ring))
                            .flex_1()
                            .h_full()
                            .min_w_0()
                            .relative()
                            .flex()
                            .flex_col()
                            .bg(crate::theme::c(crate::theme::tk(cx).bg_main))
                            .children(header)
                            .child(desk)
                    )
                    .children(panel)
                    .children(grips),
            )
            .children(sidebar_drawer)
            .children(overlays)
            .child(div().absolute().bottom(px(36.)).right(px(panel_w + 12.)).when(std::env::var_os("CORDATA_FPS").is_some(), |this| this.child(gpui_fps::fps_monitor(window, cx))))
    }
}

pub(super) fn age(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    match s {
        0..60 => "now".into(),
        60..3600 => format!("{}m", s / 60),
        3600..86_400 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86_400),
    }
}

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        gpui::KeyBinding::new("escape", StopTurn, Some("Workspace")),
        gpui::KeyBinding::new("cmd-.", StopTurn, Some("Workspace")),
        // In the terminal these keys belong to the program (vim's Escape, readline's ⌃R, ⌃K, ⌃E).
        gpui::KeyBinding::new("escape", gpui::NoAction, Some("CordataTerminal")),
        gpui::KeyBinding::new("ctrl-k", gpui::NoAction, Some("CordataTerminal")),
        gpui::KeyBinding::new("ctrl-r", gpui::NoAction, Some("CordataTerminal")),
        gpui::KeyBinding::new("ctrl-e", gpui::NoAction, Some("CordataTerminal")),
        gpui::KeyBinding::new("cmd-l", FocusComposer, Some("Workspace")),
        gpui::KeyBinding::new("shift-tab", CycleMode, Some("Workspace")),
        gpui::KeyBinding::new("cmd-n", NewSession, Some("Workspace")),
        gpui::KeyBinding::new("cmd-w", CloseSession, Some("Workspace")),
        gpui::KeyBinding::new("cmd-w", CloseSession, Some("CordataEditor")),
        gpui::KeyBinding::new("cmd-]", NextSession, Some("Workspace")),
        gpui::KeyBinding::new("cmd-[", PrevSession, Some("Workspace")),
        gpui::KeyBinding::new("cmd-j", NextAttention, Some("Workspace")),
        gpui::KeyBinding::new("cmd-k", OpenPalette, Some("Workspace")),
        gpui::KeyBinding::new("ctrl-k", CommandMenu, Some("Workspace")),
        gpui::KeyBinding::new("cmd-o", SwitchProject, Some("Workspace")),
        gpui::KeyBinding::new("cmd-b", ToggleSidebar, Some("Workspace")),
        gpui::KeyBinding::new("cmd-d", ToggleDeck, Some("Workspace")),
        gpui::KeyBinding::new("cmd-0", ToggleRack, Some("Workspace")),
        gpui::KeyBinding::new("cmd-shift-b", ShowBoard, Some("Workspace")),
        gpui::KeyBinding::new("cmd-y", ForceAllowGate, Some("Workspace")),
        gpui::KeyBinding::new("cmd-\\", TogglePanel, Some("Workspace")),
        gpui::KeyBinding::new("ctrl-`", ToggleTerminal, Some("Workspace")),
        gpui::KeyBinding::new("cmd-,", OpenSettings, Some("Workspace")),
        gpui::KeyBinding::new("ctrl-r", ToggleThoughts, Some("Workspace")),
        gpui::KeyBinding::new("ctrl-e", ToggleTools, Some("Workspace")),
        gpui::KeyBinding::new("f1", Help, Some("Workspace")),
        gpui::KeyBinding::new("cmd-1", SwitchTo1, Some("Workspace")),
        gpui::KeyBinding::new("cmd-2", SwitchTo2, Some("Workspace")),
        gpui::KeyBinding::new("cmd-3", SwitchTo3, Some("Workspace")),
        gpui::KeyBinding::new("cmd-4", SwitchTo4, Some("Workspace")),
        gpui::KeyBinding::new("cmd-5", SwitchTo5, Some("Workspace")),
        gpui::KeyBinding::new("cmd-6", SwitchTo6, Some("Workspace")),
        gpui::KeyBinding::new("cmd-7", SwitchTo7, Some("Workspace")),
        gpui::KeyBinding::new("cmd-8", SwitchTo8, Some("Workspace")),
        gpui::KeyBinding::new("cmd-9", SwitchTo9, Some("Workspace")),
        gpui::KeyBinding::new("cmd-alt-2", ShowFiles, Some("Workspace")),
        gpui::KeyBinding::new("cmd-alt-3", ShowEditor, Some("Workspace")),
        gpui::KeyBinding::new("cmd-alt-4", ShowReview, Some("Workspace")),
        gpui::KeyBinding::new("cmd-alt-5", ShowTerminal, Some("Workspace")),
        gpui::KeyBinding::new("cmd-alt-6", ShowArtifacts, Some("Workspace")),
        gpui::KeyBinding::new("cmd-alt-7", ShowMcpHub, Some("Workspace")),
        gpui::KeyBinding::new("cmd-p", OpenFiles, Some("Workspace")),
        gpui::KeyBinding::new("cmd-s", SaveFile, Some("Workspace")),
        gpui::KeyBinding::new("cmd-s", SaveFile, Some("CordataEditor")),
        gpui::KeyBinding::new("cmd-shift-a", AttachFiles, Some("Workspace")),
        gpui::KeyBinding::new("cmd-m", Minimize, Some("Workspace")),
        gpui::KeyBinding::new("cmd-h", HideApp, None),
        gpui::KeyBinding::new("cmd-alt-h", HideOthers, None),
        gpui::KeyBinding::new("cmd-q", QuitApp, None),
    ]);
}

/// The macOS menu bar and the Dock icon's menu. Call after [`bind_keys`]: each item shows the key its action is bound to.
pub fn install_menus(cx: &mut App) {
    use gpui::{Menu, MenuItem, OsAction, SystemMenuType};
    use gpui_component::input::{Copy, Cut, Paste, Redo, SelectAll, Undo};
    cx.on_action(|_: &HideApp, cx| cx.hide());
    cx.on_action(|_: &HideOthers, cx| cx.hide_other_apps());
    cx.on_action(|_: &ShowAll, cx| cx.unhide_other_apps());
    cx.on_action(|_: &QuitApp, cx| {
        crate::tray::QUITTING.store(true, std::sync::atomic::Ordering::Relaxed);
        cx.quit();
    });
    cx.set_menus([
        Menu::new("Cordata").items([
            MenuItem::action("About Cordata", About),
            MenuItem::separator(),
            MenuItem::action("Settings…", OpenSettings),
            MenuItem::separator(),
            MenuItem::os_submenu("Services", SystemMenuType::Services),
            MenuItem::separator(),
            MenuItem::action("Hide Cordata", HideApp),
            MenuItem::action("Hide Others", HideOthers),
            MenuItem::action("Show All", ShowAll),
            MenuItem::separator(),
            MenuItem::action("Quit Cordata", QuitApp),
        ]),
        Menu::new("File").items([
            MenuItem::action("New Thread", NewSession),
            MenuItem::action("Open Project…", SwitchProject),
            MenuItem::separator(),
            MenuItem::action("Attach Files or Images…", AttachFiles),
            MenuItem::action("Open File…", OpenFiles),
            MenuItem::action("Save", SaveFile),
            MenuItem::separator(),
            MenuItem::action("Close", CloseSession),
        ]),
        Menu::new("Edit").items([
            MenuItem::os_action("Undo", Undo, OsAction::Undo),
            MenuItem::os_action("Redo", Redo, OsAction::Redo),
            MenuItem::separator(),
            MenuItem::os_action("Cut", Cut, OsAction::Cut),
            MenuItem::os_action("Copy", Copy, OsAction::Copy),
            MenuItem::os_action("Paste", Paste, OsAction::Paste),
            MenuItem::os_action("Select All", SelectAll, OsAction::SelectAll),
        ]),
        Menu::new("View").items([
            MenuItem::action("Command Palette", OpenPalette),
            MenuItem::separator(),
            MenuItem::action("Toggle Sidebar", ToggleSidebar),
            MenuItem::action("Toggle Panel", TogglePanel),
            MenuItem::action("Change Sheet / Transcript", ToggleDeck),
            MenuItem::action("Every Thread at Once", ToggleRack),
            MenuItem::action("Run Board", ShowBoard),
            MenuItem::action("Terminal", ToggleTerminal),
            MenuItem::separator(),
            MenuItem::action("Show Thinking", ToggleThoughts),
            MenuItem::action("Show Tool Output", ToggleTools),
        ]),
        Menu::new("Go").items([
            MenuItem::action("Next Thread", NextSession),
            MenuItem::action("Previous Thread", PrevSession),
            MenuItem::action("Thread That Needs You", NextAttention),
            MenuItem::separator(),
            MenuItem::action("Files", ShowFiles),
            MenuItem::action("Editor", ShowEditor),
            MenuItem::action("Review", ShowReview),
            MenuItem::action("Canvas", ShowArtifacts),
            MenuItem::action("Terminal", ShowTerminal),
            MenuItem::action("MCP Hub", ShowMcpHub),
            MenuItem::separator(),
            MenuItem::action("Focus Composer", FocusComposer),
        ]),
        Menu::new("Window").items([MenuItem::action("Minimize", Minimize), MenuItem::action("Zoom", Zoom)]),
        Menu::new("Help").items([MenuItem::action("Cordata Help", Help), MenuItem::action("Command Palette", OpenPalette)]),
    ]);
    cx.set_dock_menu(vec![
        MenuItem::action("New Thread", NewSession),
        MenuItem::action("Open Project…", SwitchProject),
        MenuItem::action("Settings…", OpenSettings),
    ]);
}
