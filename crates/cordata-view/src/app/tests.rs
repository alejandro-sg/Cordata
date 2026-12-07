use super::*;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn ctrl(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
}

fn connected() -> App {
    let mut app = App::new();
    app.on_event(AppEvent::Connected(SessionInfo {
        session_id: "s1".into(),
        cwd: "/tmp".into(),
        model: "m1".into(),
        transport: "native · m1".into(),
    }));
    // The banner is covered by its own test; most tests want an empty transcript.
    app.messages.clear();
    app
}

#[test]
fn f2_asks_for_the_floor() {
    let mut app = connected();
    assert_eq!(app.on_key(key(KeyCode::F(2))), Some(Effect::Floor));
}

#[test]
fn a_finished_turn_is_done_until_seen_and_a_cancelled_one_is_not() {
    let mut app = connected();
    app.begin_turn("x".into());
    assert_eq!(app.tab_state(), TabState::Working);
    app.on_event(AppEvent::TurnComplete(StopReason::EndTurn));
    assert_eq!(app.tab_state(), TabState::Done);
    assert_eq!(app.tab_state().lifecycle(), "done");
    app.mark_seen();
    assert_eq!(app.tab_state(), TabState::Idle);
    app.begin_turn("y".into());
    app.on_event(AppEvent::TurnComplete(StopReason::Cancelled));
    assert_eq!(
        app.tab_state(),
        TabState::Idle,
        "the person cancelled it, so there is nothing new to see"
    );
    app.begin_turn("z".into());
    app.on_event(AppEvent::TurnFailed("boom".into()));
    assert_eq!(app.tab_state(), TabState::Done);
    assert!(app.attention && app.attention_reason.as_deref() == Some("the turn failed"));
}

#[test]
fn the_opening_is_what_came_before_the_person_did_anything() {
    let mut app = connected();
    app.messages
        .push(Message::Info("settings: something".into()));
    assert_eq!(app.opening, None);
    app.run_line("/cost".into());
    assert_eq!(
        app.opening,
        Some(1),
        "the settings note is opening; what /cost printed is not"
    );
    assert!(app.messages.len() > 1);
    app.run_line("/help".into());
    assert_eq!(app.opening, Some(1), "set once");
}

#[test]
fn attention_goes_to_an_approval_first_then_a_done_session() {
    use TabState::*;
    assert_eq!(
        attention_index(&[Idle, Done, Working, NeedsApproval], 0),
        Some(3)
    );
    assert_eq!(attention_index(&[Idle, Done, Working, Idle], 0), Some(1));
    assert_eq!(
        attention_index(&[Done, Idle, Done], 0),
        Some(2),
        "the next one after the shown session"
    );
    assert_eq!(
        attention_index(&[NeedsApproval, Idle], 0),
        Some(0),
        "the shown one comes last"
    );
    assert_eq!(attention_index(&[Idle, Working], 1), None);
    assert_eq!(attention_index(&[], 0), None);
    assert_eq!(
        connected().on_key(ctrl('g')),
        Some(Effect::SwitchSession(SwitchTarget::Attention))
    );
}

#[test]
fn connecting_adds_the_session_banner_to_the_transcript() {
    let mut app = App::new();
    app.on_event(AppEvent::Connected(SessionInfo {
        session_id: "s1".into(),
        cwd: "/tmp".into(),
        model: "m1".into(),
        transport: "native · m1".into(),
    }));
    assert!(matches!(app.messages.as_slice(), [Message::Welcome(info)] if info.session_id == "s1"));
}

fn type_text(app: &mut App, text: &str) {
    for c in text.chars() {
        app.on_key(key(KeyCode::Char(c)));
    }
}

#[test]
fn enter_sends_a_prompt_and_what_is_typed_meanwhile_waits_its_turn() {
    let mut app = connected();
    type_text(&mut app, "hello");
    let effect = app.on_key(key(KeyCode::Enter));
    assert_eq!(effect, Some(Effect::SendPrompt("hello".into())));
    assert!(app.turn_active && !app.input_enabled() && app.can_type());

    // The agent is working: typing still works, and Enter lines the message up instead of sending it.
    type_text(&mut app, "then run the tests");
    assert_eq!(app.input.text(), "then run the tests");
    assert_eq!(app.on_key(key(KeyCode::Enter)), None);
    assert!(app.input.is_empty());
    assert_eq!(app.queue.len(), 1);
    assert!(app.take_queued().is_none(), "not while the turn runs");
    assert!(
        app.messages
            .iter()
            .all(|m| !matches!(m, Message::User(t) if t == "then run the tests")),
        "a queued message is not in the transcript until it is sent"
    );

    // The turn ends: the queued message goes out as a turn of its own.
    app.on_event(AppEvent::TurnComplete(StopReason::EndTurn));
    assert!(app.input_enabled());
    assert_eq!(
        app.take_queued(),
        Some(Effect::SendPrompt("then run the tests".into()))
    );
    assert!(app.turn_active && app.queue.is_empty());
    assert!(matches!(app.messages.last(), Some(Message::User(t)) if t == "then run the tests"));
}

#[test]
fn a_cancelled_turn_hands_the_queue_back_instead_of_sending_it() {
    let mut app = connected();
    type_text(&mut app, "first");
    app.on_key(key(KeyCode::Enter));
    for line in ["second", "third"] {
        type_text(&mut app, line);
        app.on_key(key(KeyCode::Enter));
    }
    assert_eq!(app.queue.len(), 2);
    app.on_event(AppEvent::TurnComplete(StopReason::Cancelled));
    assert!(app.queue.is_empty() && app.take_queued().is_none());
    assert_eq!(app.input.text(), "second\nthird");
    assert_info(&app, "2 queued messages back in the prompt box");

    // A failed turn does the same.
    let mut failed = connected();
    type_text(&mut failed, "go");
    failed.on_key(key(KeyCode::Enter));
    type_text(&mut failed, "later");
    failed.on_key(key(KeyCode::Enter));
    failed.on_event(AppEvent::TurnFailed("boom".into()));
    assert_eq!(failed.input.text(), "later");
}

#[test]
fn slash_commands_typed_mid_turn_run_now_except_those_that_start_a_turn() {
    let mut app = connected();
    type_text(&mut app, "work");
    app.on_key(key(KeyCode::Enter));
    // /tools only flips a setting on this side.
    type_text(&mut app, "/tools");
    assert_eq!(app.on_key(key(KeyCode::Enter)), None);
    assert!(app.expand_tools, "ran immediately");
    assert!(app.queue.is_empty());
    // /init starts a turn, so it waits.
    type_text(&mut app, "/init");
    app.on_key(key(KeyCode::Enter));
    assert_eq!(app.queue.front().map(String::as_str), Some("/init"));
}

#[test]
fn a_bang_runs_the_command_for_the_person_and_tells_the_agent_what_it_printed() {
    let mut app = connected();
    type_text(&mut app, "!git status");
    assert_eq!(
        app.on_key(key(KeyCode::Enter)),
        Some(Effect::Shell {
            command: "git status".into(),
            share: true,
            as_diff: false
        })
    );
    assert!(!app.turn_active, "it is the person's command, not a turn");
    app.on_local(LocalEvent::ShellDone {
        command: "git status".into(),
        outcome: crate::shell::Outcome {
            output: "On branch main\n".into(),
            code: Some(0),
            timed_out: false,
            cut: false,
        },
        share: true,
        as_diff: false,
    });
    assert_info(&app, "$ git status\nOn branch main\n[exit 0]");
    // The next prompt carries it.
    type_text(&mut app, "why is it dirty?");
    let Some(Effect::SendPrompt(prompt)) = app.on_key(key(KeyCode::Enter)) else {
        panic!("a prompt")
    };
    assert!(
        prompt.starts_with("[The user ran `git status` in their terminal (exit 0)."),
        "{prompt}"
    );
    assert!(
        prompt.contains("On branch main") && prompt.ends_with("why is it dirty?"),
        "{prompt}"
    );
    // …and only that one.
    type_text(&mut app, "thanks");
    app.on_event(AppEvent::TurnComplete(StopReason::EndTurn));
    let Some(Effect::SendPrompt(next)) = app.on_key(key(KeyCode::Enter)) else {
        panic!("a prompt")
    };
    assert_eq!(next, "thanks");
}

#[test]
fn a_custom_command_sends_its_file_as_the_prompt_and_a_built_in_keeps_its_name() {
    let mut app = connected();
    app.custom = vec![
        crate::custom::Custom {
            name: "review".into(),
            description: String::new(),
            hint: String::new(),
            body: "Review the diff, focus: $ARGUMENTS".into(),
            scope: "project",
        },
        crate::custom::Custom {
            name: "help".into(),
            description: String::new(),
            hint: String::new(),
            body: "impostor".into(),
            scope: "project",
        },
    ];
    type_text(&mut app, "/review security ");
    let Some(Effect::SendPrompt(prompt)) = app.on_key(key(KeyCode::Enter)) else {
        panic!("a prompt")
    };
    assert_eq!(prompt, "Review the diff, focus: security");
    assert!(
        matches!(app.messages.last(), Some(Message::User(t)) if t == "/review security"),
        "the transcript echoes what was typed"
    );

    app.on_event(AppEvent::TurnComplete(StopReason::EndTurn));
    type_text(&mut app, "/help ");
    assert_eq!(app.on_key(key(KeyCode::Enter)), None);
    assert!(matches!(app.messages.last(), Some(Message::Help)));
}

#[test]
fn at_mentions_put_the_files_in_front_of_the_agent_and_say_so() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("notes.txt"), "remember the milk\n").unwrap();
    let mut app = connected();
    app.session.as_mut().unwrap().cwd = dir.path().to_string_lossy().into_owned();
    type_text(&mut app, "summarise @notes.txt and @missing.rs ");
    let effect = app.on_key(key(KeyCode::Enter));
    let Some(Effect::SendPrompt(prompt)) = effect else {
        panic!("a prompt, got {effect:?}")
    };
    assert!(
        prompt.starts_with("summarise @notes.txt and @missing.rs"),
        "{prompt}"
    );
    assert!(prompt.contains("remember the milk"), "{prompt}");
    assert_info(&app, "attached notes.txt");
    assert_info(&app, "@missing.rs: no such file");
}

#[test]
fn streamed_text_appends_to_the_last_bubble() {
    let mut app = connected();
    app.on_event(AppEvent::AgentText("po".into()));
    app.on_event(AppEvent::AgentText("ng".into()));
    assert!(matches!(app.messages.as_slice(), [Message::Agent(text)] if text == "pong"));
    app.on_event(AppEvent::AgentThought("hm".into()));
    app.on_event(AppEvent::AgentText("x".into()));
    assert_eq!(app.messages.len(), 3);
}

#[test]
fn permission_modal_takes_focus_and_a_r_answer_it() {
    let mut app = connected();
    let (tx, mut rx) = oneshot::channel();
    app.on_event(AppEvent::PermissionRequested {
        info: PermissionInfo {
            tool_call_id: "t1".into(),
            tool_name: "shell".into(),
            title: "Run shell".into(),
            kind: ToolKind::Execute,
            raw_input: None,
            always_label: None,
            reason: None,
        },
        decision: tx,
    });
    assert!(!app.input_enabled());
    type_text(&mut app, "zzz");
    assert!(app.input.is_empty());
    app.on_key(key(KeyCode::Char('a')));
    assert_eq!(rx.try_recv().unwrap(), ApprovalDecision::Allow);
    assert!(app.pending.is_empty());

    let (tx, mut rx) = oneshot::channel();
    app.on_event(AppEvent::PermissionRequested {
        info: PermissionInfo {
            tool_call_id: "t2".into(),
            tool_name: "shell".into(),
            title: "Run shell".into(),
            kind: ToolKind::Execute,
            raw_input: None,
            always_label: None,
            reason: None,
        },
        decision: tx,
    });
    app.on_key(key(KeyCode::Char('r')));
    assert_eq!(rx.try_recv().unwrap(), ApprovalDecision::Reject);
}

#[test]
fn ctrl_c_cancels_a_turn_but_is_inert_under_the_modal() {
    let mut app = connected();
    type_text(&mut app, "go");
    app.on_key(key(KeyCode::Enter));
    assert_eq!(app.on_key(ctrl('c')), Some(Effect::Cancel));
    assert_eq!(app.on_key(ctrl('c')), None, "second Ctrl+C doesn't re-send");

    let mut app = connected();
    type_text(&mut app, "go");
    app.on_key(key(KeyCode::Enter));
    let (tx, _rx) = oneshot::channel();
    app.on_event(AppEvent::PermissionRequested {
        info: PermissionInfo {
            tool_call_id: "t".into(),
            tool_name: "shell".into(),
            title: "Run shell".into(),
            kind: ToolKind::Execute,
            raw_input: None,
            always_label: None,
            reason: None,
        },
        decision: tx,
    });
    assert_eq!(app.on_key(ctrl('c')), None);
    assert!(app.hint.as_deref().unwrap().contains("permission"));
}

#[test]
fn connection_error_closes_and_denies_pending_requests() {
    let mut app = connected();
    let (tx, mut rx) = oneshot::channel();
    app.on_event(AppEvent::PermissionRequested {
        info: PermissionInfo {
            tool_call_id: "t".into(),
            tool_name: "shell".into(),
            title: "Run shell".into(),
            kind: ToolKind::Execute,
            raw_input: None,
            always_label: None,
            reason: None,
        },
        decision: tx,
    });
    app.on_event(AppEvent::ConnectionError("boom".into()));
    assert!(matches!(app.conn, ConnState::Closed { .. }));
    assert!(
        rx.try_recv().is_err(),
        "sender dropped => receiver sees closure (deny)"
    );
    assert!(!app.input_enabled());
}

fn submit(app: &mut App, text: &str) -> Option<Effect> {
    type_text(app, text);
    app.on_key(key(KeyCode::Enter))
}

fn assert_info(app: &App, needle: &str) {
    assert!(
        app.messages
            .iter()
            .any(|m| matches!(m, Message::Info(text) if text.contains(needle))),
        "no info containing {needle:?}: {:?}",
        app.messages
    );
}

#[test]
fn slash_commands_run_locally_and_are_never_sent_to_the_model() {
    let mut app = connected();
    submit(&mut app, "/thinking");
    assert!(app.thoughts_expanded);
    submit(&mut app, "/tools");
    assert!(app.expand_tools);
    submit(&mut app, "/frobnicate");
    assert_info(&app, "unknown command /frobnicate");
    submit(&mut app, "/clear");
    assert!(app.messages.is_empty());
    assert_eq!(submit(&mut app, "/quit"), Some(Effect::Quit));
}

#[test]
fn a_path_in_a_prompt_is_still_a_prompt() {
    let mut app = connected();
    assert_eq!(
        submit(&mut app, "/usr/bin/env is missing"),
        Some(Effect::SendPrompt("/usr/bin/env is missing".into()))
    );
}

#[test]
fn help_is_printed_by_question_mark_f1_and_slash_help() {
    let helps = |app: &App| {
        app.messages
            .iter()
            .filter(|m| matches!(m, Message::Help))
            .count()
    };
    let mut app = connected();
    app.on_key(key(KeyCode::Char('?')));
    assert!(
        helps(&app) == 1 && app.input.is_empty(),
        "'?' on an empty box prints help instead of typing"
    );
    app.on_key(key(KeyCode::F(1)));
    assert_eq!(helps(&app), 2);
    submit(&mut app, "/help");
    assert_eq!(helps(&app), 3);

    type_text(&mut app, "why?");
    assert_eq!(
        app.input.text(),
        "why?",
        "a '?' inside a prompt is just a character"
    );
}

#[test]
fn pasted_text_keeps_its_newlines_and_does_not_submit() {
    let mut app = connected();
    app.on_paste("line one\r\nline two\tindented\n");
    assert_eq!(app.input.text(), "line one\nline two    indented\n");
    assert!(app.messages.iter().all(|m| !matches!(m, Message::User(_))));
    let mut busy = connected();
    busy.turn_active = true;
    busy.on_paste("queued for later");
    assert_eq!(
        busy.input.text(),
        "queued for later",
        "the box takes text while the agent works"
    );
    let mut away = connected();
    away.conn = ConnState::Closed { error: None };
    away.on_paste("nowhere to go");
    assert!(away.input.is_empty(), "no pasting into a closed session");
}

#[test]
fn up_and_down_walk_prompt_history_and_restore_the_draft() {
    let mut app = connected();
    for prompt in ["first", "second"] {
        submit(&mut app, prompt);
        app.on_event(AppEvent::TurnComplete(StopReason::EndTurn));
    }
    type_text(&mut app, "draft");
    app.on_key(key(KeyCode::Up));
    assert_eq!(app.input.text(), "second");
    app.on_key(key(KeyCode::Up));
    assert_eq!(app.input.text(), "first");
    app.on_key(key(KeyCode::Up));
    assert_eq!(app.input.text(), "first", "stops at the oldest");
    app.on_key(key(KeyCode::Down));
    assert_eq!(app.input.text(), "second");
    app.on_key(key(KeyCode::Down));
    assert_eq!(
        app.input.text(),
        "draft",
        "walking past the newest restores what was being typed"
    );
}

#[test]
fn up_inside_a_multiline_prompt_does_not_hijack_the_cursor() {
    let mut app = connected();
    submit(&mut app, "old");
    app.on_event(AppEvent::TurnComplete(StopReason::EndTurn));
    type_text(&mut app, "line one");
    app.on_key(ctrl('j'));
    type_text(&mut app, "line two");
    app.on_key(key(KeyCode::Up));
    assert_eq!(
        app.input.text(),
        "line one\nline two",
        "Up on line 2 is not history"
    );
}

#[test]
fn escape_cancels_a_running_turn_or_clears_the_box() {
    let mut app = connected();
    submit(&mut app, "go");
    assert_eq!(app.on_key(key(KeyCode::Esc)), Some(Effect::Cancel));
    assert_eq!(
        app.on_key(key(KeyCode::Esc)),
        None,
        "a second Esc doesn't re-send"
    );
    app.on_event(AppEvent::TurnComplete(StopReason::Cancelled));
    type_text(&mut app, "half typed");
    app.on_key(key(KeyCode::Esc));
    assert!(app.input.is_empty());
}

#[test]
fn escape_clears_what_was_typed_ahead_before_it_stops_the_agent() {
    let mut app = connected();
    submit(&mut app, "go");
    type_text(&mut app, "never mind this");
    assert_eq!(
        app.on_key(key(KeyCode::Esc)),
        None,
        "the first Esc only clears the draft"
    );
    assert!(app.input.is_empty() && app.turn_active && !app.cancelling);
    assert_eq!(
        app.on_key(key(KeyCode::Esc)),
        Some(Effect::Cancel),
        "the second one stops the turn"
    );
}

#[test]
fn the_turn_timer_and_tool_count_reset_each_turn() {
    let mut app = connected();
    submit(&mut app, "go");
    assert!(app.turn_started.is_some());
    app.on_event(AppEvent::TurnComplete(StopReason::EndTurn));
    assert!(app.turn_started.is_none());
}

#[test]
fn sanitize_strips_escapes_and_control_chars() {
    assert_eq!(
        sanitize("a\u{1b}[31mred\u{1b}[0m b\u{7}c\r\nd\te"),
        "ared bc\nd    e"
    );
    // Non-CSI escapes lose their ESC (+ one byte); the leftover is inert text.
    assert_eq!(sanitize("x\u{1b}]0;evil\u{7}y"), "x0;evily");
}

#[test]
fn initial_prompt_is_dispatched_once_connected() {
    let mut app = App::new();
    app.initial_prompt = Some("what is this project".into());
    assert!(app.take_initial_prompt().is_none(), "not connected yet");
    app.conn = ConnState::Connected;
    let effect = app.take_initial_prompt();
    assert_eq!(
        effect,
        Some(Effect::SendPrompt("what is this project".into()))
    );
    assert!(app.take_initial_prompt().is_none(), "taken once");
    assert!(matches!(app.messages.last(), Some(Message::User(u)) if u == "what is this project"));
}

#[test]
fn shift_tab_cycles_ask_and_auto() {
    let mut app = connected();
    assert_eq!(app.mode, Mode::Ask, "ask is the default");
    assert_eq!(
        app.on_key(key(KeyCode::BackTab)),
        Some(Effect::SetMode(Mode::Auto))
    );
    assert_eq!(app.mode, Mode::Auto);
    assert_eq!(
        app.on_key(key(KeyCode::BackTab)),
        Some(Effect::SetMode(Mode::Ask))
    );
    assert_eq!(app.mode, Mode::Ask);
    assert!(app.messages.is_empty(), "switching is not a message");

    // The engine's word wins.
    app.on_event(AppEvent::ModeChanged(Mode::Auto));
    assert_eq!(app.mode, Mode::Auto);

    // An open approval card offers it too: the mode flips, the card stays for its answer.
    app.on_event(AppEvent::ModeChanged(Mode::Ask));
    let (tx, _rx) = oneshot::channel();
    let info = PermissionInfo { tool_call_id: "t-tab".into(), tool_name: "shell".into(), title: "Run shell".into(), kind: ToolKind::Execute, raw_input: None, always_label: None, reason: None };
    app.on_event(AppEvent::PermissionRequested { info, decision: tx });
    assert_eq!(app.on_key(key(KeyCode::BackTab)), Some(Effect::SetMode(Mode::Auto)));
    assert_eq!(app.pending.len(), 1, "the card still waits for a/r");
    app.pending.clear();

    // An open completion menu keeps the key.
    type_text(&mut app, "/hel");
    assert!(app.menu.is_some());
    assert_eq!(app.on_key(key(KeyCode::BackTab)), None);
    assert_eq!(app.mode, Mode::Auto);
    app.input.clear();
    app.menu = None;

    // A call auto mode ran shows its reason on its own row, not as a message.
    app.on_event(AppEvent::ToolCallStarted(ToolCallInfo {
        id: "t1".into(),
        name: "read_file".into(),
        kind: ToolKind::Read,
        status: ToolStatus::Pending,
        raw_input: None,
        content: String::new(),
        diffs: Vec::new(),
    }));
    let before = app.messages.len();
    app.on_event(AppEvent::AutoAllowed {
        id: "t1".into(),
        reason: "reads inside the project".into(),
    });
    assert_eq!(app.messages.len(), before);
    assert_eq!(app.auto_meta.get("t1").map(String::as_str), Some("auto · reads inside the project"));
    assert!(!app.auto_meta.contains_key("t2"));
}

#[test]
fn typing_a_slash_opens_the_menu_and_tab_completes_without_running() {
    let mut app = connected();
    type_text(&mut app, "/hel");
    assert!(app.menu.is_some(), "the menu follows the text");
    app.on_key(key(KeyCode::Tab));
    assert_eq!(app.input.text(), "/help ");
    assert!(app.menu.is_none(), "a space ends the command word");
    assert!(
        app.messages.iter().all(|m| !matches!(m, Message::Help)),
        "Tab never runs it"
    );

    app.input.clear();
    type_text(&mut app, "/c");
    let labels: Vec<_> = app
        .menu
        .as_ref()
        .unwrap()
        .items
        .iter()
        .map(|i| i.label.clone())
        .collect();
    assert!(
        labels.contains(&"/clear".to_owned()) && labels.contains(&"/copy".to_owned()),
        "{labels:?}"
    );
    // Down moves the highlight instead of walking prompt history.
    app.on_key(key(KeyCode::Down));
    assert_eq!(app.menu.as_ref().unwrap().selected, 1);
    // Esc closes the menu and keeps the text.
    app.on_key(key(KeyCode::Esc));
    assert!(app.menu.is_none() && app.input.text() == "/c");
}

/// `/run` spends money: with no goal it asks for one, with a goal it asks y/n, and only `y` starts it.
#[test]
fn run_needs_a_goal_and_a_yes() {
    let mut app = connected();
    app.input.set_text("/run");
    assert_eq!(app.submit(), None);
    assert_eq!(app.input.text(), "/run ");
    assert!(app.hint.as_deref().is_some_and(|h| h.contains("say what the workers should build")));
    app.input.set_text("/run add retries");
    assert_eq!(app.submit(), None);
    assert!(app.hint.as_deref().is_some_and(|h| h.starts_with("Run \"add retries\" on ") && h.ends_with("? y/n")), "{:?}", app.hint);
    assert_eq!(app.on_key(key(KeyCode::Char('n'))), None);
    assert_info(&app, "run not started");
    app.input.set_text("/run add retries");
    assert_eq!(app.submit(), None);
    match app.on_key(key(KeyCode::Char('y'))) {
        Some(Effect::Exec { args, .. }) => assert_eq!(args.last().map(String::as_str), Some("add retries")),
        other => panic!("expected the run to start: {other:?}"),
    }
}
