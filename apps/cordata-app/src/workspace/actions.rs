use super::*;

impl Workspace {
    pub(super) fn new_session(&mut self, _: &NewSession, window: &mut Window, cx: &mut Context<Self>) {
        self.open_new(window, cx);
    }

    pub(super) fn close_session(&mut self, _: &CloseSession, _: &mut Window, cx: &mut Context<Self>) {
        if self.dock_tab == DockTab::Editor && !self.files.buffers.is_empty() {
            self.close_active_buffer(cx);
            return;
        }
        self.close_active(cx);
    }

    pub(super) fn show_files_action(&mut self, _: &ShowFiles, _: &mut Window, cx: &mut Context<Self>) {
        self.switch_dock(DockTab::Files, cx);
    }

    pub(super) fn show_editor_action(&mut self, _: &ShowEditor, _: &mut Window, cx: &mut Context<Self>) {
        self.switch_dock(DockTab::Editor, cx);
    }

    pub(super) fn show_review_action(&mut self, _: &ShowReview, _: &mut Window, cx: &mut Context<Self>) {
        self.switch_dock(DockTab::Review, cx);
    }

    pub(super) fn show_artifacts_action(&mut self, _: &ShowArtifacts, _: &mut Window, cx: &mut Context<Self>) {
        self.switch_dock(DockTab::Artifacts, cx);
    }

    pub(super) fn show_terminal_action(&mut self, _: &ShowTerminal, window: &mut Window, cx: &mut Context<Self>) {
        self.toggle_terminal(&ToggleTerminal, window, cx);
    }

    pub(super) fn show_mcphub_action(&mut self, _: &ShowMcpHub, window: &mut Window, cx: &mut Context<Self>) {
        self.settings_section = settings_modal::Section::Mcp;
        self.on_settings_section(cx);
        self.open_overlay(Overlay::Settings, window, cx);
    }

    pub(super) fn open_files_action(&mut self, _: &OpenFiles, window: &mut Window, cx: &mut Context<Self>) {
        self.switch_dock(DockTab::Files, cx);
        self.file_filter.update(cx, |state, cx| state.focus(window, cx));
    }

    pub(super) fn save_file_action(&mut self, _: &SaveFile, _: &mut Window, cx: &mut Context<Self>) {
        self.save_active(cx);
    }

    pub(super) fn toggle_deck_action(&mut self, _: &ToggleDeck, _: &mut Window, cx: &mut Context<Self>) {
        self.toggle_change_sheet(cx);
    }

    pub(super) fn toggle_rack_action(&mut self, _: &ToggleRack, _: &mut Window, cx: &mut Context<Self>) {
        self.toggle_rack(cx);
    }

    pub(super) fn show_board_action(&mut self, _: &ShowBoard, _: &mut Window, cx: &mut Context<Self>) {
        self.open_board(cx);
    }

    pub(super) fn force_allow_gate_action(&mut self, _: &ForceAllowGate, _: &mut Window, cx: &mut Context<Self>) {
        if self.desk_mode != DeskMode::Rack && !self.session.read(cx).view.pending.is_empty() {
            self.answer_gate(ApprovalDecision::Allow, cx);
        }
    }

    pub(super) fn switch_dock(&mut self, tab: DockTab, cx: &mut Context<Self>) {
        self.dock_tab = tab;
        if !self.panel_open {
            self.set_panel(true, cx);
        }
        match tab {
            DockTab::Files => self.load_tree(cx),
            DockTab::Review => self.load_review(cx),
            DockTab::Artifacts => self.load_artifacts(cx),
            // The shell starts the first time the pane is shown (tests click to start one).
            DockTab::Terminal if self.shell_on_show => self.ensure_terminal(cx),
            _ => {}
        }
        cx.notify();
    }

    pub(super) fn next_session(&mut self, _: &NextSession, _: &mut Window, cx: &mut Context<Self>) {
        self.switch(SwitchTarget::Next, cx);
    }

    pub(super) fn prev_session(&mut self, _: &PrevSession, _: &mut Window, cx: &mut Context<Self>) {
        self.switch(SwitchTarget::Prev, cx);
    }

    /// ⌘J: the thread that needs you — one waiting on an approval, then one that finished while you were elsewhere.
    pub(super) fn next_attention(&mut self, _: &NextAttention, _: &mut Window, cx: &mut Context<Self>) {
        self.switch(SwitchTarget::Attention, cx);
    }

    /// ⌘K: the command menu — the composer with `/` typed, so every command (and custom one) is listed and narrows as
    /// you type, exactly as in the terminal.
    pub(super) fn command_menu(&mut self, _: &CommandMenu, window: &mut Window, cx: &mut Context<Self>) {
        self.composer.update(cx, |state, cx| {
            state.set_value("/", window, cx);
            state.focus(window, cx);
        });
        self.session.update(cx, |session, cx| session.mirror_input("/", cx));
    }

    pub(super) fn toggle_thoughts(&mut self, _: &ToggleThoughts, _: &mut Window, cx: &mut Context<Self>) {
        self.session.update(cx, |session, cx| session.toggle_thoughts(cx));
        let len = self.row_count(cx);
        self.transcript.reset(len);
        self.seen.1 = len;
    }

    pub(super) fn toggle_tools(&mut self, _: &ToggleTools, _: &mut Window, cx: &mut Context<Self>) {
        self.session.update(cx, |session, cx| session.toggle_tools(cx));
        let len = self.row_count(cx);
        self.transcript.reset(len);
        self.seen.1 = len;
    }

    pub(super) fn help(&mut self, _: &Help, _: &mut Window, cx: &mut Context<Self>) {
        self.session.update(cx, |session, cx| session.submit("/help", cx));
    }

    // -------------------------------------------------------------------------------------------- the composer

    pub(super) fn on_composer(&mut self, input: &Entity<TextareaState>, event: &InputEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            InputEvent::Change => {
                let text = input.read(cx).value().to_string();
                self.session.update(cx, |session, cx| session.mirror_input(&text, cx));
            }
            InputEvent::PressEnter { secondary, shift: false } => {
                let enter_sends = self.prefs.send_with != "cmd-enter";
                let has_menu = self.session.read(cx).view.menu.is_some();
                if has_menu && !*secondary {
                    let text = self.session.update(cx, |session, cx| session.menu_accept(true, cx));
                    input.update(cx, |state, cx| state.set_value(text, window, cx));
                    return;
                }
                // ↵ sends (⇧↵ is a newline), or with ⌘↵ chosen in Settings, ⌘↵ sends and ↵ is a newline.
                if enter_sends == *secondary {
                    return;
                }
                if self.saying {
                    let text = input.read(cx).value().trim_end_matches('\n').to_string();
                    self.saying = false;
                    input.update(cx, |state, cx| state.set_value("", window, cx));
                    if !text.trim().is_empty() {
                        self.session.update(cx, |session, cx| session.answer(ApprovalDecision::Say(text), cx));
                    }
                    return;
                }
                self.send_composer(window, cx);
            }
            _ => {}
        }
    }

    /// Whether a keystroke should be intercepted before inner input keybindings (e.g. MoveUp/MoveDown in Textarea)
    /// swallow it.
    ///
    /// Menus, overlays and the approval's one-key answers take arrows, Tab, Enter and Escape before the text box
    /// underneath turns them into caret movement.
    pub(super) fn should_intercept_keystroke(&self, keystroke: &gpui::Keystroke, window: &Window, cx: &App) -> bool {
        let plain = !keystroke.modifiers.modified();
        let key = keystroke.key.as_str();

        // 1. Overlay: Palette takes up/down/enter/escape before its input field sees them.
        if self.overlays.last() == Some(&Overlay::Palette) {
            return matches!(key, "up" | "down" | "enter" | "escape");
        }

        // 2. Overlay: Picker takes up/down/enter/escape before its input field sees them.
        if self.overlays.last() == Some(&Overlay::Picker) {
            return matches!(key, "up" | "down" | "enter" | "escape");
        }

        // 3. Other overlays close on plain Escape.
        if self.overlays.last().is_some() && key == "escape" && plain {
            return true;
        }

        // Everything below is the composer's: with focus elsewhere (the terminal, the editor) keys are theirs.
        let is_composer_focused = self.composer.read(cx).focus_handle(cx).is_focused(window);
        if !is_composer_focused {
            return false;
        }

        // 4. The `/` and `@` menu above the composer.
        if self.session.read(cx).view.menu.is_some() {
            return matches!(key, "up" | "down" | "tab" | "enter" | "escape");
        }

        // 5. The composer without a menu.
        {
            let (pending, empty) = {
                let view = &self.session.read(cx).view;
                let pending = view.pending.front();
                (pending.is_some(), self.composer.read(cx).value().is_empty())
            };
            if self.desk_mode != DeskMode::Rack && pending && empty && plain && !self.saying {
                return matches!(key, "a" | "y" | "s" | "r" | "n" | "k" | "w" | "enter");
            }
            let single_line = !self.composer.read(cx).value().contains('\n');
            if plain && single_line && matches!(key, "up" | "down") {
                return true;
            }
        }

        false
    }

    /// Arrow keys, Tab and Escape belong to the `/`/`@` menu while it is open (before the text box sees them).
    pub(super) fn composer_keys(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let mods = event.keystroke.modifiers;
        // ⌘V with an image or files on the clipboard attaches them (text pastes as usual).
        if event.keystroke.key == "v" && mods.platform && !mods.shift && !mods.alt && self.paste_image(cx) {
            cx.stop_propagation();
            return;
        }
        let (has_menu, pending, empty) = {
            let view = &self.session.read(cx).view;
            let pending = view.pending.front();
            (view.menu.is_some(), pending.is_some(), self.composer.read(cx).value().is_empty())
        };
        let plain = !event.keystroke.modifiers.modified();
        let gate_visible = pending && self.desk_mode != DeskMode::Rack;
        // An approval card takes single keys while the composer is empty: routine gates accept a/y/s/↵; high-risk
        // gates hold Allow until their challenge token is confirmed (or ⌘Y is pressed), while r/n/k/esc/w remain instant.
        if gate_visible && empty && plain && !self.saying {
            let locked = self.active_gate_locked(cx);
            match event.keystroke.key.as_str() {
                "a" | "y" | "s" if locked => {
                    self.gate_hint = Some("High-risk gate: confirm the risk token above or press ⌘Y to allow.".into());
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                "a" | "y" => {
                    self.answer_gate(ApprovalDecision::Allow, cx);
                    cx.stop_propagation();
                    return;
                }
                "s" => {
                    let has_always = self.session.read(cx).view.pending.front().is_some_and(|p| p.info.always_label.is_some());
                    let dec = if has_always { ApprovalDecision::AllowAlways } else { ApprovalDecision::Allow };
                    self.answer_gate(dec, cx);
                    cx.stop_propagation();
                    return;
                }
                "r" | "n" | "k" => {
                    self.answer_gate(ApprovalDecision::Reject, cx);
                    cx.stop_propagation();
                    return;
                }
                "w" => {
                    self.saying = true;
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                _ => {}
            }
        }
        // ↵ on an empty composer answers a routine card; high-risk cards require challenge confirmation or ⌘Y.
        if gate_visible && empty && !self.saying && event.keystroke.key == "enter" && !event.keystroke.modifiers.modified() {
            if self.active_gate_locked(cx) {
                self.gate_hint = Some("High-risk gate: confirm the risk token above or press ⌘Y to allow.".into());
                cx.notify();
            } else {
                self.answer_gate(ApprovalDecision::Allow, cx);
            }
            cx.stop_propagation();
            return;
        }
        if !has_menu {
            // ↑/↓ walk the prompts already sent, while the box holds one line.
            let single_line = !self.composer.read(cx).value().contains('\n');
            if plain && single_line && matches!(event.keystroke.key.as_str(), "up" | "down") {
                let back = event.keystroke.key == "up";
                let text = self.session.update(cx, |session, cx| session.history(back, cx));
                self.composer.update(cx, |state, cx| state.set_value(text, window, cx));
                cx.stop_propagation();
            }
            return;
        }
        match event.keystroke.key.as_str() {
            "up" => self.session.update(cx, |session, cx| session.menu_move(-1, cx)),
            "down" => self.session.update(cx, |session, cx| session.menu_move(1, cx)),
            "tab" => {
                let text = self.session.update(cx, |session, cx| session.menu_accept(false, cx));
                self.composer.update(cx, |state, cx| state.set_value(text, window, cx));
            }
            "enter" => {
                let text = self.session.update(cx, |session, cx| session.menu_accept(true, cx));
                self.composer.update(cx, |state, cx| state.set_value(text, window, cx));
            }
            "escape" => self.session.update(cx, |session, cx| session.menu_dismiss(cx)),
            _ => return,
        }
        cx.stop_propagation();
    }

    // -------------------------------------------------------------------------------------------- overlays

    pub(super) fn open_overlay(&mut self, overlay: Overlay, window: &mut Window, cx: &mut Context<Self>) {
        self.overlays.retain(|o| *o != overlay);
        self.overlays.push(overlay);
        match overlay {
            Overlay::Palette => {
                self.palette_ix = 0;
                self.palette_input.update(cx, |s, cx| {
                    s.set_value("", window, cx);
                    s.focus(window, cx);
                });
            }
            Overlay::Picker => {
                self.picker_ix = 0;
                self.picker_note = None;
                self.picker_input.update(cx, |s, cx| {
                    s.set_value("", window, cx);
                    s.focus(window, cx);
                });
            }
            Overlay::Clone => {
                self.reset_clone_sheet(window, cx);
                self.clone_url.update(cx, |s, cx| s.focus(window, cx));
            }
            Overlay::Settings => {
                self.open_select = None;
                self.on_settings_section(cx);
                window.focus(&self.settings_focus, cx);
            }
            Overlay::Confirm | Overlay::About => window.focus(&self.settings_focus, cx),
            Overlay::Rename => self.rename_input.update(cx, |s, cx| s.focus(window, cx)),
        }
        cx.notify();
    }

    pub(super) fn close_overlay(&mut self, overlay: Overlay, window: &mut Window, cx: &mut Context<Self>) {
        self.overlays.retain(|o| *o != overlay);
        if overlay == Overlay::Confirm {
            self.confirm = None;
        }
        self.focus_top(window, cx);
        cx.notify();
    }

    /// Focus what is on top: the overlay's input, or the composer when nothing floats.
    pub(super) fn focus_top(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.top_overlay() {
            Some(Overlay::Palette) => self.palette_input.update(cx, |s, cx| s.focus(window, cx)),
            Some(Overlay::Picker) => self.picker_input.update(cx, |s, cx| s.focus(window, cx)),
            Some(Overlay::Clone) => self.clone_url.update(cx, |s, cx| s.focus(window, cx)),
            Some(Overlay::Settings | Overlay::Confirm | Overlay::About) => window.focus(&self.settings_focus, cx),
            Some(Overlay::Rename) => self.rename_input.update(cx, |s, cx| s.focus(window, cx)),
            None => self.composer.update(cx, |s, cx| s.focus(window, cx)),
        }
    }

    pub(super) fn top_overlay(&self) -> Option<Overlay> {
        self.overlays.last().copied()
    }

    pub(super) fn ask_confirm(&mut self, what: Confirm, window: &mut Window, cx: &mut Context<Self>) {
        self.confirm = Some(what);
        self.open_overlay(Overlay::Confirm, window, cx);
    }

    pub(super) fn confirmed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(what) = self.confirm.take() else { return };
        self.close_overlay(Overlay::Confirm, window, cx);
        match what {
            Confirm::SignOut => {
                match crate::keychain::forget() {
                    Ok(()) => self.settings_view.set_notice("Signed out: the key is gone from the Keychain.".into(), false),
                    Err(error) => self.settings_view.set_notice(error, true),
                }
                self.api_key_masked = crate::keychain::masked();
            }
            Confirm::ResetPrefs => {
                let recents = std::mem::take(&mut self.prefs.recents);
                self.prefs = Prefs { recents: if self.prefs.recents.is_empty() { Vec::new() } else { recents }, ..Prefs::default() };
                self.prefs.touch_recent(&self.cwd.clone(), prefs::now());
                self.prefs.save();
                cx.set_global(self.prefs.clone());
                crate::theme::set_theme(&self.prefs.theme, cx);
                self.apply_send_with(cx);
                self.sidebar_open = true;
                self.settings_view.set_notice("This window's preferences are back to their defaults.".into(), false);
            }
            Confirm::RemoveWorktree { path, branch } => {
                let cwd = self.cwd.clone();
                let job = cx.background_executor().spawn(async move { git_ops::remove_merged_worktree(&cwd, &path, branch.as_deref()) });
                cx.spawn(async move |this, cx| {
                    let outcome = job.await;
                    let _ = this.update(cx, |this, cx| {
                        this.git.note = Some(match outcome {
                            Ok(said) => (said, false),
                            Err(why) => (cordata_view::shown(&why), true),
                        });
                        this.refresh_git(false, cx);
                    });
                })
                .detach();
            }
        }
        cx.notify();
    }

    pub(super) fn confirm_dialog(&self, cx: &mut Context<Self>) -> AnyElement {
        let tk = tk(cx);
        let (title, body, yes): (&str, String, &str) = match self.confirm.as_ref() {
            Some(Confirm::SignOut) => ("Sign out?", "The API key is removed from the Keychain. Requests fail until you add one again (or export it in your shell).".into(), "Sign out"),
            Some(Confirm::ResetPrefs) => ("Reset all settings?", "Theme, layout, sending and notification choices go back to their defaults. Harness settings files are not touched.".into(), "Reset"),
            Some(Confirm::RemoveWorktree { path, branch }) => (
                "Remove this checkout?",
                format!(
                    "{} is deleted from disk{}. Its commits are already in the default branch. Git refuses if anything there is uncommitted.",
                    tilde(path),
                    branch.as_ref().map(|b| format!(", and the merged branch {b} with it")).unwrap_or_default()
                ),
                "Remove",
            ),
            None => ("", String::new(), ""),
        };
        let danger = true;
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .id("confirm")
                    .role(gpui::Role::AlertDialog)
                    .aria_label(SharedString::from(title.to_owned()))
                    .track_focus(&self.settings_focus)
                    .key_context("Confirm")
                    .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| match event.keystroke.key.as_str() {
                        "escape" => {
                            this.close_overlay(Overlay::Confirm, window, cx);
                            cx.stop_propagation();
                        }
                        "enter" => {
                            this.confirmed(window, cx);
                            cx.stop_propagation();
                        }
                        _ => {}
                    }))
                    .w(px(420.))
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .p(px(20.))
                    .rounded(px(t::RADIUS_MODAL))
                    .bg(c(tk.bg_input))
                    .border_1()
                    .border_color(line(cx, t::LINE_CONTROL_STRONG))
                    .shadow(crate::theme::modal_shadow(cx))
                    .child(div().text_size(px(t::TEXT_SETTINGS_TITLE)).font_weight(gpui::FontWeight::MEDIUM).text_color(c(tk.text_primary)).child(title))
                    .child(div().text_size(px(t::TEXT_UI)).line_height(gpui::relative(1.5)).text_color(c(tk.text_secondary)).child(SharedString::from(body)))
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap(px(8.))
                            .pt(px(4.))
                            .child(ui::button("confirm-no", "Cancel  esc", Kind::Ghost, cx).on_click(cx.listener(|this, _, window, cx| this.close_overlay(Overlay::Confirm, window, cx))))
                            .child(ui::button("confirm-yes", SharedString::from(format!("{yes}  ↵")), if danger { Kind::Danger } else { Kind::Primary }, cx).on_click(cx.listener(|this, _, window, cx| this.confirmed(window, cx)))),
                    ),
            )
            .into_any_element()
    }

    pub(super) fn about_dialog(&self, cx: &mut Context<Self>) -> AnyElement {
        let tk = tk(cx);
        let line_of = |text: SharedString, size: f32, color| div().text_size(px(size)).text_color(color).child(text);
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(gpui::MouseButton::Left, cx.listener(|this, _, window, cx| this.close_overlay(Overlay::About, window, cx)))
            .child(
                div()
                    .id("about")
                    .role(gpui::Role::Dialog)
                    .aria_label("About Cordata")
                    .track_focus(&self.settings_focus)
                    .key_context("About")
                    .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                        if matches!(event.keystroke.key.as_str(), "escape" | "enter") {
                            this.close_overlay(Overlay::About, window, cx);
                            cx.stop_propagation();
                        }
                    }))
                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .w(px(340.))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(6.))
                    .p(px(24.))
                    .rounded(px(t::RADIUS_MODAL))
                    .bg(crate::theme::c(crate::theme::tk(cx).bg_input))
                    .border_1()
                    .border_color(line(cx, t::LINE_CONTROL_STRONG))
                    .shadow(crate::theme::modal_shadow(cx))
                    .child(ui::cordata_logo(54., cx))
                    .child(div().pt(px(4.)).text_size(px(t::TEXT_SETTINGS_TITLE)).font_weight(gpui::FontWeight::MEDIUM).text_color(c(tk.text_primary)).child("Cordata"))
                    .child(line_of(SharedString::from(format!("Version {}", env!("CARGO_PKG_VERSION"))), t::TEXT_UI, c(tk.text_secondary)))
                    .child(line_of("A native harness for coding agents.".into(), t::TEXT_UI, c(tk.text_secondary)))
                    .child(line_of(SharedString::from(format!("Project: {}", self.cwd.display())), t::TEXT_UI, c(tk.text_muted)))
                    .child(div().pt(px(10.)).child(ui::button("about-ok", "OK  ↵", Kind::Primary, cx).on_click(cx.listener(|this, _, window, cx| this.close_overlay(Overlay::About, window, cx))))),
            )
            .into_any_element()
    }

    // -------------------------------------------------------------------------------------------- panel, project, trust

    pub(super) fn set_sidebar(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.sidebar_open != open {
            self.sidebar_open = open;
            self.prefs.sidebar_open = Some(open);
            self.prefs.save();
        }
        cx.notify();
    }

    pub(super) fn toggle_sidebar(&mut self, _: &ToggleSidebar, window: &mut Window, cx: &mut Context<Self>) {
        let open = !self.sidebar_open;
        self.set_sidebar(open, cx);
        if !open {
            self.composer.update(cx, |s, cx| s.focus(window, cx));
        }
    }

    pub(super) fn set_panel(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.panel_open != open {
            self.panel_open = open;
            self.prefs.panel_open = Some(open);
            self.prefs.save();
        }
        cx.notify();
    }

    pub(super) fn toggle_panel(&mut self, _: &TogglePanel, window: &mut Window, cx: &mut Context<Self>) {
        let open = !self.panel_open;
        self.set_panel(open, cx);
        if !open {
            // Focus may have been inside the panel: keys must still reach the window.
            self.composer.update(cx, |s, cx| s.focus(window, cx));
        }
    }

    pub(super) fn toggle_terminal(&mut self, _: &ToggleTerminal, window: &mut Window, cx: &mut Context<Self>) {
        if self.panel_open && self.dock_tab == DockTab::Terminal {
            self.set_panel(false, cx);
            self.composer.update(cx, |s, cx| s.focus(window, cx));
        } else {
            self.set_panel(true, cx);
            self.switch_dock(DockTab::Terminal, cx);
            { let focus = self.terminal.focus.clone(); window.focus(&focus, cx); }
        }
    }

    pub(super) fn open_palette(&mut self, _: &OpenPalette, window: &mut Window, cx: &mut Context<Self>) {
        if self.top_overlay() == Some(Overlay::Palette) {
            self.close_overlay(Overlay::Palette, window, cx);
        } else {
            self.open_overlay(Overlay::Palette, window, cx);
        }
    }

    pub(super) fn switch_project_action(&mut self, _: &SwitchProject, window: &mut Window, cx: &mut Context<Self>) {
        // ⌘O again inside the picker is its "Open folder…".
        if self.top_overlay() == Some(Overlay::Picker) {
            self.choose_folder(window, cx);
        } else {
            self.open_overlay(Overlay::Picker, window, cx);
        }
    }

    pub(super) fn open_settings(&mut self, _: &OpenSettings, window: &mut Window, cx: &mut Context<Self>) {
        self.open_overlay(Overlay::Settings, window, cx);
    }

    /// Open a folder as the project: new conversations run there, the panes follow, it goes first in the recents.
    pub(super) fn switch_project(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let path = match path.canonicalize() {
            Ok(path) if path.is_dir() => path,
            _ => {
                self.picker_note = Some((format!("{} is not a folder.", tilde(&path)), true));
                cx.notify();
                return;
            }
        };
        self.overlays.retain(|o| !matches!(o, Overlay::Picker | Overlay::Clone));
        if path == self.cwd {
            cx.notify();
            return;
        }
        self.prefs.touch_recent(&path, prefs::now());
        self.prefs.save();
        // Back to a folder with a thread still open (an agent's worktree, the main checkout): pick it up where it was.
        let open = self.sessions.iter().rev().find(|s| s.read(cx).cwd == path).cloned();
        match open {
            Some(session) => self.show(session, cx),
            None => {
                self.retarget(path.clone(), cx);
                let (connection, model) = (self.connection.clone(), self.prefs.model.clone());
                let session = cx.new(|cx| Session::start(&connection, path, None, model, cx));
                self.adopt(session, window, cx);
            }
        }
        self.composer.update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    /// Reads this project's saved conversations off the UI thread; the rail lists the ones that are not open.
    pub(super) fn refresh_saved(&mut self, cx: &mut Context<Self>) {
        let owner = self.cwd.clone();
        let cwd = owner.clone();
        let job = cx.background_executor().spawn(async move { harness::history::list(&cwd) });
        cx.spawn(async move |this, cx| {
            let saved = job.await;
            let _ = this.update(cx, |this, cx| {
                if this.cwd == owner && this.saved != saved {
                    this.saved = saved;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Opens a saved conversation as a thread of its own (the one shown is left alone).
    pub(super) fn open_saved(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let (connection, cwd, model) = (self.connection.clone(), self.cwd.clone(), self.prefs.model.clone());
        let session = Self::resumed(&connection, &threads::Open { id, cwd }, model, cx);
        self.adopt(session, window, cx);
        self.focus_composer(&FocusComposer, window, cx);
    }

    /// Points the folder-bound panes — tree, review, branch and PR — at `path`. Threads keep their own folders.
    pub(super) fn retarget(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.cwd = path;
        self.files = editor::Files::default();
        self.review = review::Review::default();
        self.sheet_toggled_files.clear();
        self.sheet_expanded_hunks.clear();
        self.sheet_all_expanded = None;
        self.git.pr = None;
        self.git.note = None;
        self.git.worktrees.clear();
        self.saved.clear();
        self.refresh_saved(cx);
        self.load_tree(cx);
        self.load_review(cx);
        self.refresh_git(true, cx);
    }

    /// The sidebar footer and status bar: is the connection well?
    pub(super) fn connection_status(&self, cx: &App) -> (Dot, String) {
        let session = self.session.read(cx);
        match &session.view.conn {
            ConnState::Connecting => (Dot::Hollow, "Connecting…".into()),
            ConnState::Closed { .. } => (Dot::Amber, "Engine stopped".into()),
            _ => (Dot::Ok, format!("Local · {}", session.transport)),
        }
    }


    // -------------------------------------------------------------------------------------------- composer helpers

    pub(super) fn begin_saying(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.saying = true;
        self.composer.update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    pub(super) fn apply_starter(&mut self, prompt: &str, send_now: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.composer.update(cx, |s, cx| {
            s.set_value(prompt.to_owned(), window, cx);
            s.focus(window, cx);
        });
        self.session.update(cx, |session, cx| session.mirror_input(prompt, cx));
        if send_now {
            self.send_composer(window, cx);
        } else {
            cx.notify();
        }
    }


    pub(super) fn send_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.composer.read(cx).value().trim_end_matches('\n').to_string();
        if text.trim().is_empty() && self.staged.is_empty() {
            return;
        }
        if !self.staged.is_empty() {
            let view = &self.session.read(cx).view;
            if view.turn_active || !view.pending.is_empty() {
                self.attach_note = Some("Attachments go with a new prompt — wait for this run to finish (or steer it with text).".into());
                cx.notify();
                return;
            }
            if text.trim_start().starts_with('/') || text.trim_start().starts_with('!') {
                self.attach_note = Some("Attachments go with a prompt, not a command.".into());
                cx.notify();
                return;
            }
            let names: Vec<String> = self.staged.iter().map(|s| s.name.clone()).collect();
            let body = if text.trim().is_empty() { "Here are the attached files.".to_owned() } else { text };
            let shown = format!("{body}\n\n[attached: {}]", names.join(", "));
            let items: Vec<harness::Attachment> = self.staged.drain(..).map(|s| s.attachment).collect();
            self.attach_note = None;
            if self.desk_mode != DeskMode::Transcript {
                self.desk_mode = DeskMode::Transcript;
            }
            self.composer.update(cx, |state, cx| state.set_value("", window, cx));
            self.session.update(cx, |session, cx| session.submit_with(&shown, items, cx));
            return;
        }
        self.attach_note = None;
        if self.desk_mode != DeskMode::Transcript {
            self.desk_mode = DeskMode::Transcript;
        }
        self.composer.update(cx, |state, cx| state.set_value("", window, cx));
        self.session.update(cx, |session, cx| session.submit(&text, cx));
    }

    pub(super) fn stage(&mut self, result: Result<attachments::Staged, String>, cx: &mut Context<Self>) {
        match result {
            Ok(_) if self.staged.len() >= attachments::MAX_ATTACHMENTS => self.attach_note = Some(format!("At most {} attachments on one prompt.", attachments::MAX_ATTACHMENTS)),
            Ok(item) => {
                self.attach_note = None;
                self.staged.push(item);
            }
            Err(why) => self.attach_note = Some(why),
        }
        cx.notify();
    }

    pub(super) fn add_paths(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        for path in paths {
            self.stage(attachments::from_path(path), cx);
        }
    }

    /// ⌘V with an image on the clipboard attaches it; anything else pastes as text. Returns whether it attached.
    pub(super) fn paste_image(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(item) = cx.read_from_clipboard() else { return false };
        let mut took = false;
        for entry in item.entries() {
            match entry {
                gpui::ClipboardEntry::Image(image) => {
                    let ext = match image.format {
                        gpui::ImageFormat::Png => "png",
                        gpui::ImageFormat::Jpeg => "jpg",
                        gpui::ImageFormat::Webp => "webp",
                        gpui::ImageFormat::Gif => "gif",
                        gpui::ImageFormat::Svg => "svg",
                        gpui::ImageFormat::Tiff => "tiff",
                        gpui::ImageFormat::Bmp => "bmp",
                        gpui::ImageFormat::Ico => "ico",
                        gpui::ImageFormat::Pnm => "pnm",
                    };
                    let name = format!("pasted-{}.{ext}", self.staged.len() + 1);
                    self.stage(attachments::clipboard_image(&name, image.format, &image.bytes), cx);
                    took = true;
                }
                gpui::ClipboardEntry::ExternalPaths(paths) => {
                    self.add_paths(paths.paths(), cx);
                    took = true;
                }
                _ => {}
            }
        }
        // Screenshots and Preview copies can put only TIFF/HEIC on the pasteboard, which GPUI does not surface.
        if !took
            && item.text().is_none_or(|t| t.is_empty())
            && let Some(png) = crate::platform::pasteboard_image_png()
        {
            let name = format!("pasted-{}.png", self.staged.len() + 1);
            self.stage(attachments::image(&name, "image/png", &png), cx);
            took = true;
        }
        took
    }

    /// The system's file panel, for the composer's +.
    pub(super) fn choose_attachments(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let answer = cx.prompt_for_paths(gpui::PathPromptOptions { files: true, directories: false, multiple: true, prompt: Some("Attach".into()) });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = answer.await {
                let _ = this.update(cx, |this, cx| this.add_paths(&paths, cx));
            }
        })
        .detach();
    }

    // -------------------------------------------------------------------------------------------- rename, archive, search

    pub(super) fn begin_worktree(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.renaming = Some(Naming::Worktree);
        self.rename_input.update(cx, |s, cx| s.set_value("", window, cx));
        self.open_overlay(Overlay::Rename, window, cx);
    }

    pub(super) fn finish_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let title = self.rename_input.read(cx).value().trim().to_owned();
        let Some(naming) = self.renaming.take() else { return };
        self.close_overlay(Overlay::Rename, window, cx);
        match naming {
            Naming::Worktree => self.new_worktree_conversation(&title, window, cx),
        }
    }

    /// The palette's query is remembered so a stale answer is never shown.
    pub(super) fn search_conversations(&mut self, cx: &mut Context<Self>) {
        self.search_for = self.palette_input.read(cx).value().trim().to_owned();
    }

    pub(super) fn rename_dialog(&self, cx: &mut Context<Self>) -> AnyElement {
        let tk = tk(cx);
        div()
            .size_full()
            .flex()
            .items_start()
            .justify_center()
            .pt(gpui::relative(0.2))
            .child(
                div()
                    .id("rename")
                    .role(gpui::Role::Dialog)
                    .aria_label("Rename conversation")
                    .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                        if event.keystroke.key == "escape" {
                            this.renaming = None;
                            this.close_overlay(Overlay::Rename, window, cx);
                            cx.stop_propagation();
                        }
                    }))
                    .w(px(420.))
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .p(px(20.))
                    .rounded(px(t::RADIUS_MODAL))
                    .bg(c(tk.bg_input))
                    .border_1()
                    .border_color(line(cx, t::LINE_CONTROL_STRONG))
                    .shadow(crate::theme::modal_shadow(cx))
                    .child(div().text_size(px(t::TEXT_SETTINGS_TITLE)).text_color(c(tk.text_primary)).child("New conversation in a worktree"))
                    .when(self.renaming == Some(Naming::Worktree), |d| d.child(div().text_size(px(t::TEXT_SMALL)).text_color(c(tk.text_muted)).child("A name for the task: it becomes branch cordata/<name> in a folder beside this repository.")))
                    .child(div().h(px(32.)).flex().items_center().px(px(10.)).rounded(px(t::RADIUS_CARD)).bg(c(tk.bg_window)).border_1().border_color(line(cx, t::LINE_CONTROL_STRONG)).text_size(px(t::TEXT_UI)).child(gpui_component::input::Input::new(&self.rename_input).appearance(false)))
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap(px(8.))
                            .child(ui::button("rename-cancel", "Cancel  esc", Kind::Ghost, cx).on_click(cx.listener(|this, _, window, cx| {
                                this.renaming = None;
                                this.close_overlay(Overlay::Rename, window, cx);
                            })))
                            .child(ui::button("rename-save", "Create  ↵", Kind::Primary, cx).on_click(cx.listener(|this, _, window, cx| this.finish_rename(window, cx)))),
                    ),
            )
            .into_any_element()
    }

    pub(super) fn copy_last_reply(&mut self, cx: &mut Context<Self>) {
        let last = self.session.read(cx).view.messages.iter().rev().find_map(|m| match m {
            cordata_view::app::Message::Agent(text) if !text.trim().is_empty() => Some(cordata_view::shown(text)),
            _ => None,
        });
        if let Some(text) = last {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    /// The send key from the preferences: ↵ (⇧↵ newline) or ⌘↵ (↵ newline).
    pub(super) fn apply_send_with(&mut self, cx: &mut Context<Self>) {
        let enter_sends = self.prefs.send_with != "cmd-enter";
        self.composer.update(cx, |s, cx| s.set_submit_on_enter(enter_sends, cx));
    }

    /// The status bar's "press esc again" hint, while the first press is fresh.
    pub(super) fn esc_hint(&self) -> Option<&'static str> {
        self.esc_at.filter(|at| at.elapsed() < DOUBLE_ESC).map(|_| "esc again stops the run")
    }

    pub(super) fn switch_slot(&mut self, n: usize, cx: &mut Context<Self>) {
        if n <= self.sessions.len() {
            self.switch(SwitchTarget::Slot(n), cx);
        }
    }

    pub(super) fn sound_and_notify(&mut self, session: &Entity<Session>, window: &mut Window, cx: &mut Context<Self>) {
        let id = session.entity_id();
        let (active, pending) = {
            let view = &session.read(cx).view;
            (view.turn_active, !view.pending.is_empty())
        };
        let was = self.turn_seen.insert(id, active).unwrap_or(false);
        let in_front = window.is_window_active();
        if !active && in_front && id == self.session.entity_id() {
            // Finished in front of the person: nothing to mark Done.
            session.update(cx, |s, _| s.view.mark_seen());
        }
        // What you can see: the window is in front and this is the thread on screen.
        let in_view = in_front && id == self.session.entity_id();
        if was && !active {
            let (unseen, title) = {
                let view = &session.read(cx).view;
                (view.unseen, view.title())
            };
            // `unseen` is false for a cancelled turn and for one that finished in front of you.
            if unseen && !pending && !in_view && self.prefs.sound_on_completion {
                self.sounds.play(crate::sound::Cue::Done);
            }
            if unseen && !in_front && self.prefs.notify_done && !pending {
                crate::platform::notify(crate::platform::Notice::Done, "Cordata finished", &title);
            }
        }
        if pending {
            let first = self.pending_seen.insert(id);
            if first && !in_view && self.prefs.sound_on_completion {
                self.sounds.play(crate::sound::Cue::NeedsYou);
            }
            if should_notify(first, self.prefs.notify_approval, window.is_window_active(), self.notified_away) {
                self.notified_away = true;
                crate::platform::notify(crate::platform::Notice::Approval, "Cordata needs you", "A command is waiting for your approval.");
            }
        } else {
            self.pending_seen.remove(&id);
        }
    }
}
