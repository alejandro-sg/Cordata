use super::*;

impl App {
    /// Enter: send what is in the box (or queue it, or run it as a command).
    pub fn submit(&mut self) -> Option<Effect> {
        let text = self.input.take();
        let text = text.trim_end().to_owned();
        self.history_idx = None;
        self.menu = None;
        self.suggestion = None;
        if text.is_empty() {
            return None;
        }
        if self.history.last() != Some(&text) {
            self.history.push(text.clone());
        }
        self.run_line(text)
    }

    /// One line the person entered, from the box or from the queue: a `!command`, a slash command (built in or a
    /// file), or a prompt. While the agent is working, only what would start a turn waits; the rest happens now.
    pub fn run_line(&mut self, text: String) -> Option<Effect> {
        self.opening.get_or_insert(self.messages.len());
        if let Some(command) = text
            .strip_prefix('!')
            .map(str::trim)
            .filter(|c| !c.is_empty())
        {
            return Some(Effect::Shell {
                command: command.to_owned(),
                share: true,
                as_diff: false,
            });
        }
        let custom = self.custom_for(&text);
        let command = if custom.is_some() {
            None
        } else {
            commands::parse(&text)
        };
        let starts_a_turn = custom.is_some()
            || match &command {
                None => true,
                Some(c) => matches!(c, Command::Init),
            };
        if starts_a_turn && self.turn_active {
            self.queue.push_back(text);
            return None;
        }
        if let Some(custom) = custom {
            let args = text
                .trim()
                .split_once(char::is_whitespace)
                .map_or("", |(_, a)| a);
            let prompt = custom.render(args);
            return self.send_prompt(&text, prompt);
        }
        match command {
            Some(command) => self.run_command(command),
            None => self.send_prompt(&text.clone(), text),
        }
    }

    /// The custom command a typed line names, if it is one (a built-in of the same name wins).
    fn custom_for(&self, text: &str) -> Option<crate::custom::Custom> {
        let rest = text.trim().strip_prefix('/')?;
        let name = rest.split_whitespace().next()?;
        if !matches!(
            commands::parse(&format!("/{name}")),
            Some(Command::Unknown(_))
        ) {
            return None;
        }
        self.custom
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(name))
            .cloned()
    }

    /// Start a turn. `shown` is what the transcript echoes; `prompt` is what the model gets, with the files named by
    /// `@` and whatever `!commands` printed since the last turn put in front of it.
    fn send_prompt(&mut self, shown: &str, prompt: String) -> Option<Effect> {
        let expanded = crate::mentions::expand(&prompt, &self.project_dir());
        self.messages.push(Message::User(sanitize(shown)));
        if !expanded.attached.is_empty() {
            self.info(format!("attached {}", expanded.attached.join(", ")));
        }
        for (mention, why) in &expanded.skipped {
            self.info(format!("@{mention}: {why}"));
        }
        let mut prompt = expanded.prompt;
        if !self.shell_context.is_empty() {
            let context = std::mem::take(&mut self.shell_context).join("\n\n");
            prompt = format!("{context}\n\n{prompt}");
        }
        Some(self.begin_turn(prompt))
    }

    /// The result of a `!command`, shown to the person and kept for the agent's next turn.
    pub fn on_local(&mut self, event: LocalEvent) {
        let (command, outcome, share, as_diff) = match event {
            LocalEvent::ReviewDone(outcome) => {
                if let Some(overlay) = self.overlay.as_mut() {
                    overlay.review_loaded(&outcome);
                }
                return;
            }
            LocalEvent::BoardDone { upto, outcome } => {
                if let Some(overlay) = self.overlay.as_mut() {
                    overlay.board_loaded(upto, &outcome);
                }
                return;
            }
            LocalEvent::FloorDone(outcome) => {
                if let Some(overlay) = self.overlay.as_mut() {
                    overlay.floor_loaded(&outcome);
                }
                return;
            }
            LocalEvent::ShellDone {
                command,
                outcome,
                share,
                as_diff,
            } => (command, outcome, share, as_diff),
        };
        let status = match (outcome.timed_out, outcome.code) {
            (true, _) => "timed out after 60s".to_owned(),
            (_, Some(0)) => "exit 0".to_owned(),
            (_, Some(code)) => format!("exit {code}"),
            (_, None) => "killed".to_owned(),
        };
        let output = sanitize(outcome.output.trim_end());
        let shown_lines: Vec<&str> = output.lines().collect();
        let tail_start = shown_lines.len().saturating_sub(40);
        let mut text = format!("$ {command}\n");
        if tail_start > 0 {
            text.push_str(&format!("… {tail_start} earlier lines\n"));
        }
        text.push_str(&shown_lines[tail_start..].join("\n"));
        text.push_str(&format!("\n[{status}]"));
        if as_diff {
            self.messages
                .push(Message::Diff(if output.trim().is_empty() {
                    "no changes".to_owned()
                } else {
                    output.clone()
                }));
            return;
        }
        self.messages.push(Message::Info(text));
        if !share {
            return;
        }
        let cut = if outcome.cut {
            " (the start was cut)"
        } else {
            ""
        };
        self.shell_context.push(format!(
            "[The user ran `{command}` in their terminal ({status}){cut}. It printed:]\n{}",
            output
        ));
    }

    /// Esc: interrupt a running turn (like Ctrl+C), else clear what's typed.
    pub(super) fn on_escape(&mut self) -> Option<Effect> {
        // Text typed ahead is cleared first; a second Esc stops the turn. Throwing away a half-written message must
        // not cost the agent's work.
        if self.turn_active && self.can_type() && !self.input.is_empty() {
            self.input.clear();
            self.history_idx = None;
            self.refresh_menu();
            return None;
        }
        if self.turn_active {
            return self.on_ctrl_c();
        }
        if self.input_enabled() {
            self.input.clear();
            self.history_idx = None;
        }
        None
    }

    pub fn history_back(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let next = match self.history_idx {
            None => {
                self.draft = self.input.text().to_owned();
                self.history.len() - 1
            }
            Some(index) => index.saturating_sub(1),
        };
        self.history_idx = Some(next);
        self.input.set_text(&self.history[next]);
    }

    pub fn history_forward(&mut self) {
        let Some(index) = self.history_idx else {
            return;
        };
        if index + 1 < self.history.len() {
            self.history_idx = Some(index + 1);
            self.input.set_text(&self.history[index + 1]);
        } else {
            self.history_idx = None;
            let draft = std::mem::take(&mut self.draft);
            self.input.set_text(&draft);
        }
    }

    /// `/model`: list the known models (the current one marked), or switch to one between turns.
    fn run_model(&mut self, arg: Option<String>) -> Option<Effect> {
        let current = self
            .session
            .as_ref()
            .map(|s| s.model.clone())
            .unwrap_or_default();
        let Some(name) = arg else {
            let mut lines =
                vec!["models — /model <name> switches; any genai name works".to_owned()];
            let id_w = crate::models::CATALOG.iter().map(|m| m.id.len()).max().unwrap_or(0);
            let label_w = crate::models::CATALOG.iter().map(|m| m.label.len()).max().unwrap_or(0);
            for m in crate::models::CATALOG {
                let mark = if m.id == current { "›" } else { " " };
                lines.push(format!(
                    "{mark} {:<id_w$}  {:<label_w$}  {} ctx · {}",
                    m.id,
                    m.label,
                    crate::telemetry::tokens(m.window),
                    m.note
                ));
            }
            if !current.is_empty() && crate::models::find(&current).is_none() {
                lines.push(format!("› {current}"));
            }
            self.info(lines.join("\n"));
            return None;
        };
        if self.turn_active {
            self.info("a turn is running; switch the model when it ends");
            return None;
        }
        if name == current {
            self.info(format!("already answering with {name}"));
            return None;
        }
        Some(Effect::SetModel(name))
    }

    pub fn info(&mut self, text: impl Into<String>) {
        self.messages.push(Message::Info(text.into()));
    }

    /// Run a `/command` typed into the input box. Nothing here is sent to the
    /// model: commands change the client or the session's settings only.
    fn run_command(&mut self, command: Command) -> Option<Effect> {
        match command {
            Command::Help => self.messages.push(Message::Help),
            Command::Quit => return Some(Effect::Quit),
            Command::Clear => {
                self.messages.clear();
                self.committed = 0;
                self.committed_rows = 0;
                self.last_committed = None;
                return Some(Effect::ClearScreen);
            }
            Command::Thinking => {
                self.thoughts_expanded = !self.thoughts_expanded;
                self.info(if self.thoughts_expanded {
                    "reasoning expanded"
                } else {
                    "reasoning collapsed"
                });
            }
            Command::Tools => {
                self.expand_tools = !self.expand_tools;
                self.info(if self.expand_tools {
                    "tool results expanded"
                } else {
                    "tool results collapsed"
                });
            }
            Command::Memory => self.run_memory(),
            Command::Init => return self.run_init(),
            Command::Status => {
                self.run_status();
            }
            Command::Diff => return self.run_diff(),
            Command::Copy => return self.run_copy(),
            Command::Context => self.run_context(),
            Command::Run(arg) => return self.run_multiagent_run(arg),
            Command::Export(arg) => self.run_export(arg),
            Command::Palette => return self.open_overlay(crate::overlay::Kind::Palette),
            Command::Review => return self.open_overlay(crate::overlay::Kind::Review),
            Command::Floorplan(arg) => return self.run_floorplan(arg),
            Command::New => return Some(Effect::NewSession),
            Command::Switch(arg) => {
                return match arg.as_deref().map(str::parse::<usize>) {
                    Some(Ok(n)) if n > 0 => Some(Effect::SwitchSession(SwitchTarget::Slot(n))),
                    None => Some(Effect::SwitchSession(SwitchTarget::Next)),
                    _ => {
                        self.info("/switch takes a session number (Ctrl+K lists sessions)");
                        None
                    }
                };
            }
            Command::Close => return Some(Effect::CloseSession),
            Command::History => self.run_history(),
            Command::Resume(arg) => return self.run_resume(arg),
            Command::Forget(arg) => return self.run_forget(arg),
            Command::Permissions => self.run_permissions(),
            Command::Model(arg) => return self.run_model(arg),
            Command::Unknown(name) => self.info(format!("unknown command /{name} — try /help")),
        }
        None
    }

    pub fn on_key_permission(&mut self, key: KeyEvent) -> Option<Effect> {
        let offers_always = self
            .pending
            .front()
            .is_some_and(|pending| pending.info.always_label.is_some());
        if self.note.is_some() {
            return self.on_key_note(key);
        }
        let decision = match key.code {
            // The card offers it ("⇧Tab auto mode"): the mode flips for the calls after this one, which still needs
            // an answer here.
            KeyCode::BackTab => return Some(self.cycle_mode()),
            KeyCode::Char('d' | 'D') => {
                self.diff_expanded = !self.diff_expanded;
                return None;
            }
            // The person's own words: a reason for refusing.
            KeyCode::Char('w' | 'W') => {
                self.note = Some(Input::default());
                return None;
            }
            // `a`/`y` allow once, `s` allows the tool for the session, `r`/`n`/Esc reject.
            KeyCode::Char('a' | 'A' | 'y' | 'Y') => ApprovalDecision::Allow,
            KeyCode::Char('s' | 'S') if offers_always => ApprovalDecision::AllowAlways,
            KeyCode::Char('s' | 'S') => {
                self.hint = Some("no session-wide allow for this call (network or destructive): a allows it once".into());
                return None;
            }
            KeyCode::Char('r' | 'R' | 'n' | 'N') | KeyCode::Esc => ApprovalDecision::Reject,
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                // Documented, not a bug: a cancel is only checked between streamed events, and the engine is parked on
                // this very request, so cancelling now would do nothing.
                self.hint = Some(
                    "answer the permission request first — Ctrl+C can't cancel while it's open"
                        .into(),
                );
                return None;
            }
            _ => return None,
        };
        self.answer(decision);
        None
    }

    /// Answer the approval at the front of the queue — from a key above, or from a front end's button. An "always"
    /// says so in the transcript.
    pub fn answer(&mut self, decision: ApprovalDecision) {
        self.diff_expanded = false;
        if let Some(mut pending) = self.pending.pop_front() {
            if decision == ApprovalDecision::AllowAlways
                && let Some(label) = &pending.info.always_label
            {
                self.messages.push(Message::Info(sanitize(label)));
            }
            pending.answer(decision);
        }
        self.hint = None;
    }

    /// Type `text` into the composer and press Enter: what a front end without its own key handling calls to send.
    /// Slash commands, `!` shell, `@` mentions, custom commands and the type-ahead queue all apply exactly as typed.
    pub fn submit_text(&mut self, text: &str) -> Option<Effect> {
        self.input.set_text(text);
        self.submit()
    }

    /// Typing in the note box under an approval card: Enter sends it as the answer (or the reason), Esc goes back to the card.
    fn on_key_note(&mut self, key: KeyEvent) -> Option<Effect> {
        let note = self.note.as_mut()?;
        match key.code {
            KeyCode::Esc => self.note = None,
            KeyCode::Enter => {
                let text = note.take().trim().to_owned();
                self.note = None;
                if !text.is_empty()
                    && let Some(mut pending) = self.pending.pop_front()
                {
                    self.diff_expanded = false;
                    pending.answer(ApprovalDecision::Say(text));
                    self.hint = None;
                }
            }
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => self.note = None,
            KeyCode::Char(c) => note.insert(c),
            KeyCode::Backspace => note.backspace(),
            KeyCode::Delete => note.delete(),
            KeyCode::Left => note.left(),
            KeyCode::Right => note.right(),
            KeyCode::Home => note.home(),
            KeyCode::End => note.end(),
            _ => {}
        }
        None
    }

    pub(super) fn on_ctrl_c(&mut self) -> Option<Effect> {
        if self.turn_active && !self.cancelling {
            self.cancelling = true;
            self.hint = Some("cancelling…".into());
            return Some(Effect::Cancel);
        }
        if self.input_enabled() && !self.input.is_empty() {
            self.input.clear();
        } else if !self.turn_active {
            self.hint = Some("Ctrl+Q quits".into());
        }
        None
    }
}

pub(super) fn card_from(info: ToolCallInfo) -> ToolCard {
    ToolCard {
        id: info.id,
        name: sanitize(&info.name),
        kind: info.kind,
        status: info.status,
        raw_input: info.raw_input,
        content: sanitize(&info.content),
        diffs: info.diffs,
    }
}

/// Agent/tool text is untrusted input to *our terminal*: drop escape
/// sequences and control characters so a hostile web page or file can't
/// redraw the screen, retitle the window, or hide text. Tabs become spaces.
pub fn sanitize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => {
                // CSI: ESC [ params... final-byte(0x40..=0x7e); other escapes: drop ESC + next char.
                if chars.peek() == Some(&'[') {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&next) {
                            break;
                        }
                    }
                } else {
                    chars.next();
                }
            }
            '\t' => out.push_str("    "),
            '\n' => out.push('\n'),
            '\r' => {}
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}
