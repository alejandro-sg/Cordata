#[cfg(test)]
mod unit_tests {
    use crate::workspace::age;
    use crate::workspace::render::should_notify;

    #[test]
    fn one_banner_per_absence() {
        assert!(should_notify(true, true, false, false));
        assert!(!should_notify(true, true, false, true), "a second approval while away is silent");
        assert!(!should_notify(false, true, false, false), "a held approval is not a new one");
        assert!(!should_notify(true, true, true, false), "no banner over a window in front");
        assert!(!should_notify(true, false, false, false), "the setting wins");
    }

    #[test]
    fn ages_read_at_a_glance() {
        assert_eq!(age(5.0), "now");
        assert_eq!(age(150.0), "2m");
        assert_eq!(age(7200.0), "2h");
        assert_eq!(age(3.0 * 86_400.0), "3d");
    }
}

#[cfg(test)]
mod window_tests {
    use crate::workspace::{DeskMode, Workspace};
    use crate::session::Connection;
    use gpui::{AppContext as _, TestAppContext, VisualTestContext};

    fn offline() -> Connection {
        // No way to connect: every session says why and spawns nothing — the window's own behaviour, in isolation.
        Connection { problem: Some("offline for a test".into()) }
    }

    fn workspace(cx: &mut TestAppContext) -> (gpui::Entity<Workspace>, &mut VisualTestContext) {
        workspace_with(cx, crate::workspace::Launch::default())
    }

    fn workspace_with(cx: &mut TestAppContext, launch: crate::workspace::Launch) -> (gpui::Entity<Workspace>, &mut VisualTestContext) {
        // Never the person's own preferences file.
        let prefs_dir = crate::test_dir("prefs-test");
        // SAFETY: set before any thread of this test reads it; every test sets the same value.
        unsafe { std::env::set_var("CORDATA_APP_PREFS_DIR", &prefs_dir) };
        cx.update(|cx| {
            gpui_component::init(cx);
            crate::theme::install(false, "2049", cx);
            cx.set_global(crate::prefs::Prefs::default());
            crate::workspace::bind_keys(cx);
        });
        let (view, cx) = cx.add_window_view(|window, cx| Workspace::new(offline(), std::env::temp_dir(), launch, window, cx));
        cx.run_until_parked();
        (view, cx)
    }

    #[gpui::test]
    fn panes_follow_the_thread_and_a_folder_reuses_its_open_thread(cx: &mut TestAppContext) {
        let (view, cx) = workspace(cx);
        let a = view.read_with(cx, |this, cx| this.session.read(cx).cwd.clone());
        let b = crate::test_dir("proj-b");
        std::fs::create_dir_all(&b).unwrap();
        let b = std::fs::canonicalize(b).unwrap();
        view.update_in(cx, |this, window, cx| this.switch_project(b.clone(), window, cx));
        cx.run_until_parked();
        let (cwd, threads) = view.read_with(cx, |this, _| (this.cwd.clone(), this.sessions.len()));
        assert_eq!((cwd, threads), (b.clone(), 2), "a new folder gets a new thread");
        // Pick the first thread (folder A): the tree, review and branch follow it.
        view.update(cx, |this, cx| {
            let first = this.sessions[0].clone();
            this.show(first, cx);
        });
        assert_eq!(view.read_with(cx, |this, _| this.cwd.clone()), a);
        // Back to B: its thread is still open, so no third one.
        view.update_in(cx, |this, window, cx| this.switch_project(b.clone(), window, cx));
        cx.run_until_parked();
        let (cwd, threads, shown_in) = view.read_with(cx, |this, cx| (this.cwd.clone(), this.sessions.len(), this.session.read(cx).cwd.clone()));
        assert_eq!((cwd, threads, shown_in), (b.clone(), 2, b));
    }

    #[gpui::test]
    fn an_earlier_conversation_opens_as_its_own_thread_and_leaves_the_shown_one_alone(cx: &mut TestAppContext) {
        let (view, cx) = workspace(cx);
        let before = view.read_with(cx, |this, cx| (this.sessions.len(), this.session.entity_id(), this.session.read(cx).cwd.clone()));
        view.update_in(cx, |this, window, cx| this.open_saved("19ab-000001".into(), window, cx));
        cx.run_until_parked();
        let after = view.read_with(cx, |this, cx| (this.sessions.len(), this.session.read(cx).cwd.clone()));
        assert_eq!((after.0, after.1), (before.0 + 1, before.2), "one more thread, in the same folder");
    }

    fn project(name: &str) -> std::path::PathBuf {
        let dir = crate::test_dir(&format!("restore-{name}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::canonicalize(dir).unwrap()
    }

    #[gpui::test]
    fn a_relaunch_brings_back_the_open_threads_in_order_and_shows_the_one_that_was_shown(cx: &mut TestAppContext) {
        let (a, b) = (project("a"), project("b"));
        let restore = crate::threads::Layout::new(
            Some("2-bb".into()),
            vec![crate::threads::Open { id: "1-aa".into(), cwd: a.clone() }, crate::threads::Open { id: "2-bb".into(), cwd: b.clone() }, crate::threads::Open { id: "3-cc".into(), cwd: a.clone() }],
        );
        let (view, cx) = workspace_with(cx, crate::workspace::Launch { restore, ..Default::default() });
        let (ids, shown, cwd) = view.read_with(cx, |this, cx| {
            let ids: Vec<_> = this.sessions.iter().map(|s| s.read(cx).saved_id().map(str::to_owned)).collect();
            (ids, this.session.read(cx).saved_id().map(str::to_owned), this.cwd.clone())
        });
        assert_eq!(ids, vec![Some("1-aa".into()), Some("2-bb".into()), Some("3-cc".into())], "the old order");
        assert_eq!((shown.as_deref(), cwd), (Some("2-bb"), b), "the shown thread's folder is the window's");
    }

    #[gpui::test]
    fn no_saved_threads_means_one_fresh_thread_and_the_old_list_is_left_alone(cx: &mut TestAppContext) {
        let (view, cx) = workspace(cx);
        // Nothing to list yet: an empty list is not written over what the last run left.
        assert_eq!((view.read_with(cx, |this, _| this.sessions.len()), view.read_with(cx, |this, _| this.threads_armed)), (1, false));
    }

    #[gpui::test]
    fn a_folder_named_at_launch_is_shown_on_top_of_the_restored_threads(cx: &mut TestAppContext) {
        let a = project("named-a");
        let restore = crate::threads::Layout::new(Some("1-aa".into()), vec![crate::threads::Open { id: "1-aa".into(), cwd: a }]);
        let (view, cx) = workspace_with(cx, crate::workspace::Launch { restore, open_folder: true, ..Default::default() });
        let named = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        let (threads, shown) = view.read_with(cx, |this, cx| (this.sessions.len(), this.session.read(cx).cwd.clone()));
        assert_eq!((threads, shown), (2, named), "the restored thread, plus one in the folder that was named");
    }

    #[gpui::test]
    fn open_threads_are_written_when_they_change_and_not_before_they_exist_on_disk(cx: &mut TestAppContext) {
        let (view, cx) = workspace(cx);
        let listed = |view: &gpui::Entity<Workspace>, cx: &mut VisualTestContext| view.read_with(cx, |this, _| this.threads.last().open.iter().map(|o| o.id.clone()).collect::<Vec<_>>());
        // A conversation with no file on disk (a thread that has not finished a turn) is not listed.
        view.update_in(cx, |this, window, cx| this.open_saved("19ab-000001".into(), window, cx));
        assert!(listed(&view, cx).is_empty(), "nothing on disk, nothing to come back to");
        // Once its file exists, the next change lists it, and the thread shown is remembered.
        view.update(cx, |this, _| this.session_exists = |_, _| true);
        view.update_in(cx, |this, window, cx| this.open_saved("19ab-000002".into(), window, cx));
        assert_eq!(listed(&view, cx), vec!["19ab-000001".to_owned(), "19ab-000002".to_owned()]);
        assert_eq!(view.read_with(cx, |this, _| this.threads.last().active.clone()).as_deref(), Some("19ab-000002"));
        // Closing a thread takes it off the list.
        view.update(cx, |this, cx| this.close_session_at(1, cx));
        assert_eq!(listed(&view, cx), vec!["19ab-000002".to_owned()]);
    }

    #[gpui::test]
    fn with_reopen_turned_off_no_list_is_kept_and_turning_it_on_keeps_it_again(cx: &mut TestAppContext) {
        let (view, cx) = workspace(cx);
        view.update(cx, |this, _| {
            this.prefs.restore_threads = false;
            this.session_exists = |_, _| true;
        });
        view.update_in(cx, |this, window, cx| this.open_saved("19ab-000003".into(), window, cx));
        assert!(view.read_with(cx, |this, _| this.threads.last().is_empty()), "off: nothing is remembered");
        view.update(cx, |this, cx| {
            this.prefs.restore_threads = true;
            this.persist_threads(cx);
        });
        assert_eq!(view.read_with(cx, |this, _| this.threads.last().open.len()), 1, "on again: the open thread is listed");
    }

    #[gpui::test]
    fn a_slash_opens_the_command_menu_and_enter_runs_the_choice(cx: &mut TestAppContext) {
        let (view, cx) = workspace(cx);
        // Menus open only while the session can take input (as in the terminal): pretend it connected.
        view.update(cx, |this, cx| this.session.update(cx, |s, _| s.view.conn = cordata_view::app::ConnState::Connected));
        cx.simulate_input("/hel");
        cx.run_until_parked();
        let first = view.read_with(cx, |this, cx| this.session.read(cx).view.menu.as_ref().and_then(|m| m.current()).map(|i| i.label.clone()));
        assert_eq!(first.as_deref(), Some("/help"), "typing narrows the commands");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let (menu, help_shown) = view.read_with(cx, |this, cx| {
            let v = &this.session.read(cx).view;
            (v.menu.is_some(), v.messages.iter().any(|m| matches!(m, cordata_view::app::Message::Help)))
        });
        assert!(!menu && help_shown, "Enter runs /help locally (never sent to a model)");
    }

    #[gpui::test]
    fn arrow_keys_navigate_the_menu(cx: &mut TestAppContext) {
        let (view, cx) = workspace(cx);
        view.update(cx, |this, cx| this.session.update(cx, |s, _| s.view.conn = cordata_view::app::ConnState::Connected));
        cx.simulate_input("/");
        cx.run_until_parked();
        let selected_0 = view.read_with(cx, |this, cx| this.session.read(cx).view.menu.as_ref().map(|m| m.selected));
        assert_eq!(selected_0, Some(0));
        cx.simulate_keystrokes("down");
        cx.run_until_parked();
        let selected_1 = view.read_with(cx, |this, cx| this.session.read(cx).view.menu.as_ref().map(|m| m.selected));
        assert_eq!(selected_1, Some(1));
        cx.simulate_keystrokes("down");
        cx.run_until_parked();
        let selected_2 = view.read_with(cx, |this, cx| this.session.read(cx).view.menu.as_ref().map(|m| m.selected));
        assert_eq!(selected_2, Some(2));
        cx.simulate_keystrokes("up");
        cx.run_until_parked();
        let selected_back = view.read_with(cx, |this, cx| this.session.read(cx).view.menu.as_ref().map(|m| m.selected));
        assert_eq!(selected_back, Some(1));
        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        let text = view.read_with(cx, |this, cx| this.composer.read(cx).value().to_string());
        assert_eq!(text, "/thinking ");
        assert!(view.read_with(cx, |this, cx| this.session.read(cx).view.menu.is_none()));
    }

    #[gpui::test]
    fn history_navigates_with_up_and_down_arrows(cx: &mut TestAppContext) {
        let (view, cx) = workspace(cx);
        view.update(cx, |this, cx| {
            this.session.update(cx, |s, _| {
                s.view.conn = cordata_view::app::ConnState::Connected;
                s.view.submit_text("first prompt");
                s.view.submit_text("second prompt");
            });
        });
        cx.simulate_keystrokes("up");
        cx.run_until_parked();
        let text1 = view.read_with(cx, |this, cx| this.composer.read(cx).value().to_string());
        assert_eq!(text1, "second prompt");
        cx.simulate_keystrokes("up");
        cx.run_until_parked();
        let text2 = view.read_with(cx, |this, cx| this.composer.read(cx).value().to_string());
        assert_eq!(text2, "first prompt");
        cx.simulate_keystrokes("down");
        cx.run_until_parked();
        let text3 = view.read_with(cx, |this, cx| this.composer.read(cx).value().to_string());
        assert_eq!(text3, "second prompt");
    }

    #[gpui::test]
    fn sessions_open_switch_and_close_from_the_keyboard(cx: &mut TestAppContext) {
        let (view, cx) = workspace(cx);
        cx.simulate_keystrokes("cmd-n");
        cx.run_until_parked();
        let (count, shown_is_last) = view.read_with(cx, |this, _| (this.sessions.len(), this.session.entity_id() == this.sessions[1].entity_id()));
        assert_eq!(count, 2, "⌘N opens a session");
        assert!(shown_is_last, "…and shows it");
        cx.simulate_keystrokes("cmd-]");
        cx.run_until_parked();
        assert!(view.read_with(cx, |this, _| this.session.entity_id() == this.sessions[0].entity_id()), "⌘] switches (and wraps)");
        cx.simulate_keystrokes("cmd-w");
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |this, _| this.sessions.len()), 1, "⌘W closes the shown session");
        cx.simulate_keystrokes("cmd-w");
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |this, _| this.sessions.len()), 1, "…but never the last one");
    }

    #[gpui::test]
    fn cmd_j_goes_to_the_thread_that_finished_unseen_and_showing_it_clears_done(cx: &mut TestAppContext) {
        use cordata_view::app::TabState;
        let (view, cx) = workspace(cx);
        cx.simulate_keystrokes("cmd-n");
        cx.run_until_parked();
        // The first thread finished while the second was shown.
        view.update(cx, |this, cx| {
            this.sessions[0].update(cx, |s, _| {
                s.view.conn = cordata_view::app::ConnState::Connected;
                s.view.unseen = true;
            });
        });
        assert_eq!(view.read_with(cx, |this, cx| this.sessions[0].read(cx).view.tab_state()), TabState::Done);
        cx.simulate_keystrokes("cmd-j");
        cx.run_until_parked();
        let (shown_first, state) = view.read_with(cx, |this, cx| {
            (this.session.entity_id() == this.sessions[0].entity_id(), this.sessions[0].read(cx).view.tab_state())
        });
        assert!(shown_first, "⌘J shows the thread that wants you");
        assert_eq!(state, TabState::Idle, "…and once shown it is seen");
        cx.simulate_keystrokes("cmd-j");
        cx.run_until_parked();
        assert!(view.read_with(cx, |this, _| this.session.entity_id() == this.sessions[0].entity_id()), "nothing else waits: ⌘J stays");
    }

    #[gpui::test]
    fn cmd_j_opens_the_terminal_when_its_agent_waits_but_an_approval_comes_first(cx: &mut TestAppContext) {
        let (view, cx) = workspace(cx);
        let waiting = crate::detect::Detection { id: "claude".into(), name: "Claude Code".into(), state: crate::detect::State::Blocked, declared: false };
        view.update(cx, |this, cx| {
            this.set_panel(false, cx);
            this.terminal.detection = Some(waiting);
        });
        cx.simulate_keystrokes("cmd-j");
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |this, _| (this.panel_open, this.dock_tab)), (true, crate::workspace::DockTab::Terminal), "⌘J shows the waiting agent");

        // A thread waiting on an approval outranks it.
        cx.simulate_keystrokes("cmd-n");
        cx.run_until_parked();
        let rx = view.update(cx, |this, cx| {
            let first = this.sessions[0].clone();
            let (tx, rx) = tokio::sync::oneshot::channel();
            let info = harness::PermissionInfo { tool_call_id: "c".into(), tool_name: "run_command".into(), title: "Run run_command".into(), kind: harness::ToolKind::Execute, raw_input: None, always_label: None, reason: None };
            first.update(cx, |s, _| {
                s.view.conn = cordata_view::app::ConnState::Connected;
                s.view.on_event(harness::AppEvent::PermissionRequested { info, decision: tx });
            });
            this.set_panel(false, cx);
            rx
        });
        cx.simulate_keystrokes("cmd-j");
        cx.run_until_parked();
        let (shown_first, panel) = view.read_with(cx, |this, _| (this.session.entity_id() == this.sessions[0].entity_id(), this.panel_open));
        assert!(shown_first && !panel, "the approval first, the terminal next time");
        drop(rx);
    }

    fn ask(view: &gpui::Entity<Workspace>, cx: &mut VisualTestContext, tool: &str) -> tokio::sync::oneshot::Receiver<harness::ApprovalDecision> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let info = harness::PermissionInfo {
            tool_call_id: "call-1".into(),
            tool_name: tool.into(),
            title: format!("Run {tool}"),
            kind: harness::ToolKind::Execute,
            raw_input: Some(serde_json::json!({"command": "make deploy"})),
            always_label: Some("shell(make deploy)".into()),
            reason: None,
        };
        view.update(cx, |this, cx| {
            this.session.update(cx, |s, cx| {
                s.view.conn = cordata_view::app::ConnState::Connected;
                s.view.on_event(harness::AppEvent::PermissionRequested { info, decision: tx });
                cx.notify();
            })
        });
        cx.run_until_parked();
        rx
    }

    #[gpui::test]
    fn an_approval_card_answers_to_its_keys(cx: &mut TestAppContext) {
        let (view, cx) = workspace(cx);
        let mut rx = ask(&view, cx, "shell");
        cx.simulate_keystrokes("a");
        cx.run_until_parked();
        assert_eq!(rx.try_recv().ok(), Some(harness::ApprovalDecision::Allow), "a allows");
        assert!(view.read_with(cx, |this, app| this.composer.read(app).value().is_empty()), "…and is not typed into the composer");

        let mut rx = ask(&view, cx, "shell");
        cx.simulate_keystrokes("w");
        cx.simulate_input("not on a Friday");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(rx.try_recv().ok(), Some(harness::ApprovalDecision::Say("not on a Friday".into())), "w then Enter rejects in your own words");

        let mut rx = ask(&view, cx, "shell");
        cx.simulate_keystrokes("r");
        cx.run_until_parked();
        assert_eq!(rx.try_recv().ok(), Some(harness::ApprovalDecision::Reject), "r rejects");
    }

    #[gpui::test]
    fn an_offline_session_says_why_instead_of_an_empty_window(cx: &mut TestAppContext) {
        let (view, cx) = workspace(cx);
        let said = view.read_with(cx, |this, cx| this.session.read(cx).view.messages.iter().any(|m| matches!(m, cordata_view::app::Message::Error(e) if e.contains("offline for a test"))));
        assert!(said);
        let _ = cx.new(|_| ()); // the context stays usable
    }

    #[gpui::test]
    fn side_panel_tabs_and_keys(cx: &mut TestAppContext) {
        let (view, cx) = workspace(cx);
        assert_eq!(view.read_with(cx, |this, _| this.dock_tab), crate::workspace::DockTab::Files);
        for (keys, tab) in [
            ("cmd-alt-2", crate::workspace::DockTab::Files),
            ("cmd-alt-3", crate::workspace::DockTab::Editor),
            ("cmd-alt-4", crate::workspace::DockTab::Review),
            ("cmd-p", crate::workspace::DockTab::Files),
        ] {
            cx.simulate_keystrokes(keys);
            cx.run_until_parked();
            assert_eq!(view.read_with(cx, |this, _| this.dock_tab), tab, "{keys}");
            assert!(view.read_with(cx, |this, _| this.panel_open), "{keys} opens the panel");
        }
        cx.simulate_keystrokes("cmd-\\");
        cx.run_until_parked();
        assert!(!view.read_with(cx, |this, _| this.panel_open), "⌘\\ hides the panel");
        assert_eq!(view.read_with(cx, |this, _| this.prefs.panel_open), Some(false), "…and the choice is kept");
        cx.simulate_keystrokes("ctrl-`");
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |this, _| (this.panel_open, this.dock_tab)), (true, crate::workspace::DockTab::Terminal), "⌃` shows the terminal");
        cx.simulate_keystrokes("ctrl-`");
        cx.run_until_parked();
        assert!(!view.read_with(cx, |this, _| this.panel_open), "…and again hides it");
    }

    #[gpui::test]
    fn the_about_box_opens_from_the_menu_action_and_esc_closes_it(cx: &mut TestAppContext) {
        let (view, cx) = workspace(cx);
        cx.dispatch_action(crate::workspace::About);
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |this, _| this.overlays.clone()), vec![crate::workspace::Overlay::About], "Cordata ▸ About opens the about box");
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(view.read_with(cx, |this, _| this.overlays.is_empty()), "esc closes it");
    }

    #[gpui::test]
    fn the_menu_bar_names_every_menu(cx: &mut TestAppContext) {
        cx.update(|cx| {
            crate::workspace::bind_keys(cx);
            crate::workspace::install_menus(cx);
        });
        let names: Vec<String> = cx.update(|cx| cx.get_menus()).unwrap_or_default().iter().map(|m| m.name.to_string()).collect();
        assert_eq!(names, ["Cordata", "File", "Edit", "View", "Go", "Window", "Help"]);
    }

    #[gpui::test]
    fn settings_search_narrows_the_sections_and_jumps_to_a_match(cx: &mut TestAppContext) {
        let (view, cx) = workspace(cx);
        cx.simulate_keystrokes("cmd-,");
        cx.run_until_parked();
        view.update_in(cx, |this, window, cx| this.settings_search.update(cx, |s, cx| s.focus(window, cx)));
        cx.simulate_input("theme");
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |this, _| this.settings_section), crate::workspace::settings_modal::Section::Appearance, "“theme” finds the Appearance section");
        assert!(crate::workspace::settings_modal::Section::Appearance.matches("dark theme") && !crate::workspace::settings_modal::Section::Account.matches("theme"));
    }

    #[gpui::test]
    fn overlays_open_from_keys_and_esc_closes_the_top_one_first(cx: &mut TestAppContext) {
        let (view, cx) = workspace(cx);
        cx.simulate_keystrokes("cmd-,");
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |this, _| this.overlays.clone()), vec![crate::workspace::Overlay::Settings]);
        view.update_in(cx, |this, window, cx| this.open_overlay(crate::workspace::Overlay::Palette, window, cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |this, _| this.overlays.clone()), vec![crate::workspace::Overlay::Settings], "esc closes the palette, not settings");
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(view.read_with(cx, |this, _| this.overlays.is_empty()));
        cx.simulate_keystrokes("cmd-o");
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |this, _| this.overlays.clone()), vec![crate::workspace::Overlay::Picker], "⌘O opens the project picker");
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        cx.simulate_keystrokes("cmd-k");
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |this, _| this.overlays.clone()), vec![crate::workspace::Overlay::Palette], "⌘K opens the palette");
    }

    #[gpui::test]
    fn the_palette_filters_and_runs_with_the_keyboard(cx: &mut TestAppContext) {
        let (view, cx) = workspace(cx);
        cx.simulate_keystrokes("cmd-k");
        cx.run_until_parked();
        let total = view.read_with(cx, |this, cx| this.palette_matches(cx).len());
        assert!(total > 1);
        cx.simulate_keystrokes("down");
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |this, _| this.palette_ix), 1, "down arrow navigates palette");
        cx.simulate_keystrokes("up");
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |this, _| this.palette_ix), 0, "up arrow navigates palette back");
        cx.simulate_input("toggle side");
        cx.run_until_parked();
        let first = view.read_with(cx, |this, cx| this.palette_matches(cx).first().map(|i| i.label.clone()));
        assert_eq!(first.as_deref(), Some("Toggle side panel"));
        let before = view.read_with(cx, |this, _| this.panel_open);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |this, _| this.panel_open), !before, "↵ runs the first match");
        assert!(view.read_with(cx, |this, _| this.overlays.is_empty()), "…and closes the palette");
    }

    #[gpui::test]
    fn the_picker_opens_a_pasted_path_as_the_project(cx: &mut TestAppContext) {
        let (view, cx) = workspace(cx);
        let dir = tempfile_dir().join("picked");
        std::fs::create_dir_all(&dir).unwrap();
        cx.simulate_keystrokes("cmd-o");
        cx.run_until_parked();
        cx.simulate_input(&dir.display().to_string());
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let (cwd, recent, sessions) = view.read_with(cx, |this, _| (this.cwd.clone(), this.prefs.recents.first().map(|r| r.path.clone()), this.sessions.len()));
        assert_eq!(cwd, dir.canonicalize().unwrap());
        assert_eq!(recent, Some(cwd.clone()), "first in the recents");
        assert_eq!(sessions, 2, "a conversation opens in the new project");
        assert!(view.read_with(cx, |this, _| this.overlays.is_empty()));
    }

    #[gpui::test]
    fn attachments_stage_and_refuse_what_they_must(cx: &mut TestAppContext) {
        let (view, cx) = workspace(cx);
        let dir = tempfile_dir();
        std::fs::write(dir.join("notes.md"), "hello").unwrap();
        std::fs::write(dir.join(".env"), "KEY=1").unwrap();
        view.update(cx, |this, cx| this.add_paths(&[dir.join("notes.md"), dir.join(".env")], cx));
        let (count, note) = view.read_with(cx, |this, _| (this.staged.len(), this.attach_note.clone()));
        assert_eq!(count, 1, "the text file is staged");
        assert!(note.unwrap_or_default().contains("credentials"), "the .env is refused, and says why");
        // A running turn: attachments wait instead of being dropped.
        view.update_in(cx, |this, window, cx| {
            this.session.update(cx, |s, _| {
                s.view.conn = cordata_view::app::ConnState::Connected;
                s.view.turn_active = true;
            });
            this.composer.update(cx, |c, cx| c.set_value("look at this", window, cx));
            this.send_composer(window, cx);
        });
        let (count, note) = view.read_with(cx, |this, _| (this.staged.len(), this.attach_note.clone()));
        assert_eq!(count, 1, "still staged while the turn runs");
        assert!(note.unwrap_or_default().contains("wait for this run"), "…and the window says so");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn a_review_sends_the_diff_as_an_attachment(cx: &mut TestAppContext) {
        let (view, cx) = workspace(cx);
        let dir = tempfile_dir().join("repo");
        std::fs::create_dir_all(&dir).unwrap();
        let g = |args: &[&str]| crate::workspace::git_ops::run("git", &[&["-c", "user.email=t@t", "-c", "user.name=t"], args].concat(), &dir, None, std::time::Duration::from_secs(20)).unwrap();
        g(&["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("a.rs"), "fn a() {}\n").unwrap();
        g(&["add", "-A"]);
        g(&["commit", "-qm", "init"]);
        std::fs::write(dir.join("a.rs"), "fn a() { todo!() }\n").unwrap();
        view.update_in(cx, |this, window, cx| {
            this.cwd = dir.clone();
            this.session.update(cx, |s, _| s.view.conn = cordata_view::app::ConnState::Connected);
            this.request_review(false, window, cx);
        });
        cx.run_until_parked();
        let (staged, said) = view.read_with(cx, |this, cx| {
            let said = this.session.read(cx).view.messages.iter().any(|m| matches!(m, cordata_view::app::Message::User(t) if t.contains("Review the uncommitted changes") && t.contains("[attached: uncommitted.diff]")));
            (this.staged.len(), said)
        });
        assert!(said, "the review prompt went out, naming its attachment");
        assert_eq!(staged, 0, "the diff left with it");
    }

    #[gpui::test]
    fn conversations_switch_with_cmd_digits(cx: &mut TestAppContext) {
        let (view, cx) = workspace(cx);
        cx.simulate_keystrokes("cmd-n");
        cx.run_until_parked();
        cx.simulate_keystrokes("cmd-1");
        cx.run_until_parked();
        assert!(view.read_with(cx, |this, _| this.session.entity_id() == this.sessions[0].entity_id()));
        cx.simulate_keystrokes("cmd-2");
        cx.run_until_parked();
        assert!(view.read_with(cx, |this, _| this.session.entity_id() == this.sessions[1].entity_id()));
        cx.simulate_keystrokes("cmd-9");
        cx.run_until_parked();
        assert!(view.read_with(cx, |this, _| this.session.entity_id() == this.sessions[1].entity_id()), "a slot with no conversation does nothing");
    }

    #[gpui::test]
    fn enter_allows_and_esc_denies_an_approval(cx: &mut TestAppContext) {
        let (view, cx) = workspace(cx);
        let mut rx = ask(&view, cx, "shell");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(rx.try_recv().ok(), Some(harness::ApprovalDecision::Allow), "↵ on an empty composer allows once");
        let mut rx = ask(&view, cx, "shell");
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(rx.try_recv().ok(), Some(harness::ApprovalDecision::Reject), "esc denies");
    }

    #[gpui::test]
    fn cmd_w_closes_editor_tab_first(cx: &mut TestAppContext) {
        let (view, cx) = workspace(cx);
        view.update(cx, |this, _| {
            // The dock starts closed; ⌘W closes a buffer only when the editor is in view.
            this.panel_open = true;
            this.dock_tab = crate::workspace::DockTab::Editor;
        });
        let dir = tempfile_dir();
        let file_path = dir.join("foo.rs");
        std::fs::write(&file_path, "fn foo() {}\n").unwrap();
        let rel = "foo.rs".to_string();
        let buffer_state = cx.update(|window, cx| cx.new(|cx| gpui_component::input::EditorState::new(window, cx)));
        view.update(cx, |this, _| {
            this.add_test_buffer(&rel, file_path.clone(), buffer_state);
        });

        assert_eq!(view.read_with(cx, |this, _| this.files.buffers.len()), 1);
        cx.simulate_keystrokes("cmd-w");
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |this, _| this.files.buffers.len()), 0, "⌘W closed the editor buffer");
        assert_eq!(view.read_with(cx, |this, _| this.sessions.len()), 1, "session remains open");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn sidebar_toggles_and_starter_cards_prepare_the_composer(cx: &mut TestAppContext) {
        let (view, cx) = workspace(cx);
        assert!(!view.read_with(cx, |this, _| this.sidebar_open), "sidebar starts closed as drawer");
        cx.simulate_keystrokes("cmd-b");
        cx.run_until_parked();
        assert!(view.read_with(cx, |this, _| this.sidebar_open), "⌘B opens the Logbook drawer");
        assert_eq!(view.read_with(cx, |this, _| this.prefs.sidebar_open), Some(true), "…and remembers it");
        cx.simulate_keystrokes("cmd-b");
        cx.run_until_parked();
        assert!(!view.read_with(cx, |this, _| this.sidebar_open), "⌘B closes the drawer");

        view.update_in(cx, |this, window, cx| {
            this.apply_starter("Explore key modules", false, window, cx);
        });
        assert_eq!(view.read_with(cx, |this, app| this.composer.read(app).value().to_string()), "Explore key modules");
    }

    #[gpui::test]
    fn high_risk_gate_blocks_reflex_enter_until_token_confirmed_or_cmd_y(cx: &mut TestAppContext) {
        let (view, cx) = workspace(cx);
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        let info = harness::PermissionInfo {
            tool_call_id: "risk-1".into(),
            tool_name: "run_command".into(),
            title: "Run run_command with network access".into(),
            kind: harness::ToolKind::Execute,
            raw_input: Some(serde_json::json!({ "cmd": "curl -X POST https://api.example.com/hook", "network": true })),
            always_label: None,
            reason: Some("network access requested".into()),
        };
        view.update(cx, |this, cx| {
            this.session.update(cx, |s, cx| {
                s.view.conn = cordata_view::app::ConnState::Connected;
                s.view.on_event(harness::AppEvent::PermissionRequested { info, decision: tx });
                cx.notify();
            });
        });
        cx.run_until_parked();
        assert!(view.read_with(cx, |this, app| this.active_gate_locked(app)), "high-risk gate starts locked");

        // Reflex Enter and plain `a` must NOT approve a locked high-risk gate.
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(rx.try_recv().is_err(), "reflex Enter is blocked while locked");
        assert!(view.read_with(cx, |this, _| this.gate_hint.is_some()), "inline hint explains why");

        cx.simulate_keystrokes("a");
        cx.run_until_parked();
        assert!(rx.try_recv().is_err(), "reflex 'a' is also blocked while locked");

        // Confirming the risk token unlocks Enter, or ⌘Y allows explicitly.
        cx.simulate_keystrokes("cmd-y");
        cx.run_until_parked();
        assert_eq!(rx.try_recv().ok(), Some(harness::ApprovalDecision::Allow), "⌘Y unlocks and approves high-risk gate");
    }

    #[gpui::test]
    fn change_sheet_cmd_d_and_triage_rack_cmd_0_batch_gate(cx: &mut TestAppContext) {
        let (view, cx) = workspace(cx);
        cx.simulate_keystrokes("cmd-n");
        cx.run_until_parked();

        // Both threads wait on the identical safe check command.
        let mut rxs = Vec::new();
        view.update(cx, |this, cx| {
            for (ix, ses) in this.sessions.iter().enumerate() {
                let (tx, rx) = tokio::sync::oneshot::channel();
                rxs.push(rx);
                let info = harness::PermissionInfo {
                    tool_call_id: format!("chk-{ix}"),
                    tool_name: "run_command".into(),
                    title: "Run run_command".into(),
                    kind: harness::ToolKind::Execute,
                    raw_input: Some(serde_json::json!({ "cmd": "cargo test" })),
                    always_label: Some("Always allow run_command (cargo) this session".into()),
                    reason: None,
                };
                ses.update(cx, |s, cx| {
                    s.view.conn = cordata_view::app::ConnState::Connected;
                    s.view.messages.push(cordata_view::app::Message::User(format!("Task {}", ix + 1)));
                    s.view.on_event(harness::AppEvent::PermissionRequested { info, decision: tx });
                    cx.notify();
                });
            }
        });
        cx.run_until_parked();

        assert_eq!(view.read_with(cx, |this, _| this.desk_mode), DeskMode::Transcript);
        cx.simulate_keystrokes("cmd-d");
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |this, _| this.desk_mode), DeskMode::ChangeSheet, "⌘D switches to proof-first Change Sheet");

        cx.simulate_keystrokes("cmd-0");
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |this, _| this.desk_mode), DeskMode::Rack, "⌘0 opens Supervisory Triage Rack");

        // While the Rack is open, plain `a` does not silently approve a hidden single-session gate, and `esc` closes the Rack.
        cx.simulate_keystrokes("a");
        cx.run_until_parked();
        for rx in &mut rxs {
            assert!(rx.try_recv().is_err(), "hidden single-session gate is not answered from the Rack");
        }
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |this, _| this.desk_mode), DeskMode::Transcript, "esc exits the Triage Rack");
        for rx in &mut rxs {
            assert!(rx.try_recv().is_err(), "esc exited the Rack without rejecting pending gates");
        }

        cx.simulate_keystrokes("cmd-0");
        cx.run_until_parked();
        let sig = view.read_with(cx, |this, app| {
            let cwd = this.sessions[0].read(app).cwd.clone();
            format!("{}|run_command|{{\"cmd\":\"cargo test\"}}|", cwd.display())
        });
        // Batch-approving by canonical signature answers both matching threads in a single decision.
        view.update(cx, |this, cx| {
            this.answer_batch_gate(&sig, harness::ApprovalDecision::Allow, cx);
        });
        cx.run_until_parked();
        for rx in &mut rxs {
            assert_eq!(rx.try_recv().ok(), Some(harness::ApprovalDecision::Allow));
        }
    }

    #[gpui::test]
    fn control_room_graph_mode_node_selection_and_inspector(cx: &mut TestAppContext) {
        let (view, cx) = workspace(cx);
        cx.simulate_keystrokes("cmd-n");
        cx.run_until_parked();

        // Slot 1: Supervisor, Slot 2: Invariant Probe
        view.update(cx, |this, cx| {
            this.sessions[0].update(cx, |s, cx| {
                s.view.conn = cordata_view::app::ConnState::Connected;
                s.view.messages.push(cordata_view::app::Message::User("Supervisor planning wave 1".into()));
                cx.notify();
            });
            this.sessions[1].update(cx, |s, cx| {
                s.view.conn = cordata_view::app::ConnState::Connected;
                s.view.messages.push(cordata_view::app::Message::User("invariant probe: check invariants".into()));
                cx.notify();
            });
        });
        cx.run_until_parked();

        cx.simulate_keystrokes("cmd-0");
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |this, _| this.desk_mode), DeskMode::Rack);
        assert_eq!(view.read_with(cx, |this, _| this.rack_view_mode), cordata_view::flight::RackViewMode::Field, "opens on the field");
        assert_eq!(view.read_with(cx, |this, _| this.rack_selected_slot), None);

        // Select Node Slot 2 (Probe)
        view.update(cx, |this, cx| {
            this.rack_selected_slot = Some(2);
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |this, _| this.rack_selected_slot), Some(2));

        // Ground and back
        view.update(cx, |this, cx| {
            this.rack_view_mode = cordata_view::flight::RackViewMode::Ground;
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |this, _| this.rack_view_mode), cordata_view::flight::RackViewMode::Ground);

        // The field: draws both threads as nodes, zooms from the buttons, and a reset puts the camera back.
        view.update(cx, |this, cx| {
            this.rack_view_mode = cordata_view::flight::RackViewMode::Field;
            cx.notify();
        });
        cx.run_until_parked();
        view.update(cx, |this, cx| this.field_zoom_step(0.5, cx));
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |this, _| cordata_view::field::altitude(this.field_cam.zoom)), cordata_view::field::Altitude::Fleet);
        view.update(cx, |this, cx| this.field_reset(cx));
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |this, _| this.field_cam), cordata_view::field::Camera::default());

        // An orchestrated run with a fan-out plan: it draws with its cords, a second read that differs counts as
        // an event for the step that changed, and fitting never magnifies.
        let plan = |b: &str| {
            use cordata_view::runs::{Run, Step};
            let step = |id: &str, status: &str, deps: &[&str]| Step { id: id.into(), name: id.into(), status: status.into(), worker: Some("w".into()), attempts: 1, scope: Vec::new(), deps: deps.iter().map(|d| (*d).to_owned()).collect(), last_event_at: None, blocked_reason: None, behavior: String::new(), because: String::new() };
            vec![Run { run_id: "run-t".into(), goal: "g".into(), state: "execute".into(), reason: String::new(), steps: vec![step("a", "completed", &[]), step("b", b, &["a"]), step("c", "pending", &["a"]), step("d", "pending", &["b", "c"])], handoffs: Vec::new(), history: Vec::new(), awaits_approval: false }]
        };
        for status in ["pending", "running"] {
            view.update(cx, |this, cx| {
                this.field_runs = plan(status);
                this.field_pulse.observe(&this.field_runs, std::time::Instant::now());
                cx.notify();
            });
            cx.run_until_parked();
        }
        view.read_with(cx, |this, _| {
            assert_eq!(this.field_pulse.count("run-t", "b"), 1, "b was seen to start");
            assert_eq!(this.field_pulse.count("run-t", "c"), 0, "c did not change");
        });
        view.update(cx, |this, cx| this.field_fit(cx));
        cx.run_until_parked();
        assert!(view.read_with(cx, |this, _| this.field_cam.zoom) <= 1.0);
    }

    #[gpui::test]
    fn tape_scrubber_reverts_post_turn_edits_and_forks_clean_thread(cx: &mut TestAppContext) {
        let (view, cx) = workspace(cx);
        let dir = tempfile_dir();
        let file_a = dir.join("lib.rs");
        std::fs::write(&file_a, "pub fn answer() -> i32 { 42 }\n").unwrap();

        // Simulate Turn 1 (good edit) followed by Turn 2 (bad edit to lib.rs + unwanted extra.rs + edit to pre-existing empty mod.rs).
        std::fs::write(&file_a, "pub fn answer() -> i32 { 0 }\n").unwrap();
        let file_b = dir.join("extra.rs");
        std::fs::write(&file_b, "// unwanted\n").unwrap();
        let file_empty = dir.join("mod.rs");
        std::fs::write(&file_empty, "pub mod extra;\n").unwrap();

        view.update(cx, |this, cx| {
            this.cwd = dir.clone();
            this.session.update(cx, |s, _| {
                s.cwd = dir.clone();
                s.view.conn = cordata_view::app::ConnState::Connected;
                s.view.messages = vec![
                    cordata_view::app::Message::User("Turn 1: implement answer()".into()),
                    cordata_view::app::Message::Tool(cordata_view::app::ToolCard {
                        id: "t1".into(),
                        name: "edit_file".into(),
                        kind: harness::ToolKind::Edit,
                        status: harness::ToolStatus::Completed,
                        raw_input: None,
                        content: "edited lib.rs".into(),
                        diffs: vec![harness::FileDiff {
                            path: "lib.rs".into(),
                            old_text: Some("pub fn answer() -> i32 { 0 }\n".into()),
                            new_text: "pub fn answer() -> i32 { 42 }\n".into(),
                        }],
                    }),
                    cordata_view::app::Message::Agent("Implemented answer = 42.".into()),
                    cordata_view::app::Message::User("Turn 2: experimental refactor".into()),
                    cordata_view::app::Message::Tool(cordata_view::app::ToolCard {
                        id: "t2".into(),
                        name: "edit_file".into(),
                        kind: harness::ToolKind::Edit,
                        status: harness::ToolStatus::Completed,
                        raw_input: None,
                        content: "edited lib.rs and extra.rs".into(),
                        diffs: vec![
                            harness::FileDiff {
                                path: "lib.rs".into(),
                                old_text: Some("pub fn answer() -> i32 { 42 }\n".into()),
                                new_text: "pub fn answer() -> i32 { 0 }\n".into(),
                            },
                            harness::FileDiff {
                                path: "extra.rs".into(),
                                old_text: None,
                                new_text: "// unwanted\n".into(),
                            },
                            harness::FileDiff {
                                path: "mod.rs".into(),
                                old_text: Some(String::new()),
                                new_text: "pub mod extra;\n".into(),
                            },
                        ],
                    }),
                    cordata_view::app::Message::Agent("Broke answer.".into()),
                ];
            });
        });

        let reverted = view.update_in(cx, |this, window, cx| this.revert_edits_after_turn(0, window, cx));
        assert_eq!(reverted, 3, "rolled back all 3 post-turn-1 file diffs");
        assert_eq!(std::fs::read_to_string(&file_a).unwrap(), "pub fn answer() -> i32 { 42 }\n", "Turn 1 state restored");
        assert!(!file_b.exists(), "newly created file in Turn 2 removed");
        assert_eq!(std::fs::read_to_string(&file_empty).unwrap(), "", "pre-existing empty file restored without deletion");

        // Forking from Turn 1 opens a clean 2nd session containing only Turn 1's messages.
        view.update_in(cx, |this, window, cx| this.fork_from_turn(0, window, cx));
        cx.run_until_parked();
        let (session_count, forked_turns) = view.read_with(cx, |this, app| {
            let turns = cordata_view::desk::turns(&this.session.read(app).view.messages).len();
            (this.sessions.len(), turns)
        });
        assert_eq!(session_count, 2, "forked into a new open thread");
        assert_eq!(forked_turns, 1, "forked thread holds only Turn 1, dropping Turn 2");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn empty_thread_change_sheet_esc_send_new_and_slash_review(cx: &mut TestAppContext) {
        let (view, cx) = workspace(cx);
        view.update(cx, |this, cx| {
            this.session.update(cx, |s, _| {
                s.view.conn = cordata_view::app::ConnState::Connected;
                s.view.messages.clear();
            });
            let patch = "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1 +1,2 @@\n fn a() {}\n+fn b() {}\n";
            let files = cordata_view::review::parse(patch);
            this.review.display = crate::workspace::review::SharedFile::from_diffs(&files);
            this.review.files = files;
        });
        cx.run_until_parked();

        // 1. ⌘D opens Change Sheet even on a brand-new empty thread, and esc returns to Transcript.
        cx.simulate_keystrokes("cmd-d");
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |this, _| this.desk_mode), DeskMode::ChangeSheet, "⌘D opens Change Sheet on empty thread");
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |this, _| this.desk_mode), DeskMode::Transcript, "esc exits Change Sheet back to Transcript");

        // 2. Typing `/review` opens the Proof-First Change Sheet instead of printing a placeholder message.
        cx.simulate_input("/review");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |this, _| this.desk_mode), DeskMode::ChangeSheet, "/review opens Change Sheet");

        // 3. Sending a prompt while in Change Sheet switches back to Transcript so streaming replies are visible.
        view.update_in(cx, |this, window, cx| {
            this.composer.update(cx, |c, cx| c.set_value("fix src/a.rs", window, cx));
            this.send_composer(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |this, _| this.desk_mode), DeskMode::Transcript, "sending a prompt switches to Transcript");

        // 4. Opening a new thread (⌘N) while in Supervisory Rack resets to Transcript for the new thread.
        cx.simulate_keystrokes("cmd-0");
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |this, _| this.desk_mode), DeskMode::Rack);
        cx.simulate_keystrokes("cmd-n");
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |this, _| this.desk_mode), DeskMode::Transcript, "⌘N exits Rack and shows the new thread");
    }

    #[gpui::test]
    #[ignore]
    fn bench_gpui_window_render_sheet_and_rack(cx: &mut TestAppContext) {
        let (view, cx) = workspace(cx);
        for _ in 0..3 {
            cx.simulate_keystrokes("cmd-n");
            cx.run_until_parked();
        }
        let mut patch = String::new();
        for f in 0..22 {
            patch.push_str(&format!(
                "diff --git a/src/file_{f}.rs b/src/file_{f}.rs\n--- a/src/file_{f}.rs\n+++ b/src/file_{f}.rs\n@@ -1,30 +1,110 @@\n"
            ));
            for l in 0..30 {
                patch.push_str(&format!(" fn ctx_{f}_{l}(s: &Workspace) -> usize {{ s.sessions.len() }}\n"));
            }
            for l in 0..80 {
                patch.push_str(&format!("+    let val_{l} = fast_frame_metric(s, {l});\n"));
            }
        }
        let parsed = cordata_view::review::parse(&patch);
        let shared = crate::workspace::review::SharedFile::from_diffs(&parsed);
        view.update(cx, |this, cx| {
            let first = this.sessions[0].clone();
            this.show(first, cx);
            this.session.update(cx, |s, cx| {
                s.view.conn = cordata_view::app::ConnState::Connected;
                for t in 0..25 {
                    s.view.messages.push(cordata_view::app::Message::User(format!("Turn {t}: optimize rendering path")));
                    s.view.messages.push(cordata_view::app::Message::Agent(format!("Updated rendering path in turn {t}.")));
                }
                s.version += 1;
                cx.notify();
            });
            this.review.files = parsed;
            this.review.display = shared;
            cx.notify();
        });
        cx.run_until_parked();

        let measure_mode = |mode: DeskMode, view: &gpui::Entity<Workspace>, cx: &mut VisualTestContext| -> f64 {
            view.update(cx, |this, cx| {
                this.desk_mode = mode;
                cx.notify();
            });
            cx.run_until_parked();
            let mut samples: Vec<f64> = (0..21)
                .map(|_| {
                    let s = std::time::Instant::now();
                    view.update(cx, |_, cx| cx.notify());
                    cx.run_until_parked();
                    s.elapsed().as_secs_f64() * 1e3
                })
                .collect();
            samples.sort_by(f64::total_cmp);
            samples[10]
        };

        let transcript_ms = measure_mode(DeskMode::Transcript, &view, cx);
        let sheet_ms = measure_mode(DeskMode::ChangeSheet, &view, cx);
        let rack_ms = measure_mode(DeskMode::Rack, &view, cx);
        println!(
            "BENCH gpui window layout+draw (25 turns, 22 files / 2420 diff lines, 4 threads): transcript {transcript_ms:.2}ms | change_sheet {sheet_ms:.2}ms | triage_rack {rack_ms:.2}ms | 120Hz budget 8.33ms"
        );
        assert!(sheet_ms < 8.33, "ChangeSheet GPUI window frame ({sheet_ms:.2}ms) exceeded 8.33ms 120Hz budget");
        assert!(rack_ms < 8.33, "TriageRack GPUI window frame ({rack_ms:.2}ms) exceeded 8.33ms 120Hz budget");
    }

    fn tempfile_dir() -> std::path::PathBuf {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = crate::test_dir(&format!("test-{n}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }
}
