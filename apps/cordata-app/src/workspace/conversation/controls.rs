use super::*;

impl Workspace {
    /// Whether the frontmost pending approval is a high-risk gate that has not yet been unlocked via its risk token.
    pub(in crate::workspace) fn active_gate_locked(&self, cx: &App) -> bool {
        let ses = self.session.read(cx);
        let Some(pending) = ses.view.pending.front() else {
            return false;
        };
        let info = &pending.info;
        if info.tool_name == "ask_question" {
            return false;
        }
        let analysis = harness::auto::gate_analysis(
            &info.tool_name,
            info.raw_input.as_ref(),
            &ses.cwd,
            info.reason.as_deref(),
        );
        analysis.high_risk && self.gate_unlocked.as_deref() != Some(info.tool_call_id.as_str())
    }

    pub(in crate::workspace) fn answer_gate(&mut self, decision: ApprovalDecision, cx: &mut Context<Self>) {
        let (tool, high_risk) = {
            let ses = self.session.read(cx);
            ses.view
                .pending
                .front()
                .map(|pending| {
                    let info = &pending.info;
                    let a = harness::auto::gate_analysis(
                        &info.tool_name,
                        info.raw_input.as_ref(),
                        &ses.cwd,
                        info.reason.as_deref(),
                    );
                    (info.tool_name.clone(), a.high_risk)
                })
                .unwrap_or_default()
        };
        let decision_tag = match &decision {
            ApprovalDecision::Allow => "allow",
            ApprovalDecision::AllowAlways => "always",
            ApprovalDecision::Reject => "deny",
            ApprovalDecision::Say(_) => "reply",
        };
        crate::workspace::sheet::record_ux_event(
            "gate_decision",
            serde_json::json!({ "tool": tool, "high_risk": high_risk, "decision": decision_tag }),
        );
        self.gate_unlocked = None;
        self.gate_hint = None;
        self.saying = false;
        self.session.update(cx, |session, cx| session.answer(decision, cx));
        cx.notify();
    }

    pub(in crate::workspace) fn approval_card(&self, info: &PermissionInfo, cx: &mut Context<Self>) -> AnyElement {
        let tk = tk(cx);
        let input = info.raw_input.as_ref();
        let command = input
            .and_then(|i| i.get("cmd").or_else(|| i.get("command")))
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        let summary = input.and_then(cordata_view::view::summarize_input).unwrap_or_default();
        let cwd = self.session.read(cx).cwd.clone();
        let place = tilde(&cwd);
        // Display only: the target is shortened as the transcript shows it; `raw_input` stays whole.
        let fold = cordata_view::fold::Context::here(cwd.clone());
        let diffs = self.session.read(cx).view.card(&info.tool_call_id).map(|card| card.diffs.clone()).filter(|d| !d.is_empty());
        let has_diff = diffs.is_some();
        let tool = info.tool_name.as_str();
        let is_ask_question = info.tool_name == "ask_question";
        let analysis = harness::auto::gate_analysis(tool, input, &cwd, info.reason.as_deref());
        let locked = !is_ask_question && analysis.high_risk && self.gate_unlocked.as_deref() != Some(info.tool_call_id.as_str());
        let risk_token = analysis.risk_token.clone().unwrap_or_else(|| "high-risk call".to_owned());
        // What saying yes means, in one line: an edit can be taken back, a command's effects cannot.
        let consequence: Option<&'static str> = match (is_ask_question, info.kind, command.is_some()) {
            (true, ..) => None,
            (_, harness::ToolKind::Edit, _) => Some("An edit: you can revert it afterwards in Changes."),
            (_, _, true) => Some("A command: it runs inside the sandbox, and what it does is not undone automatically."),
            _ => None,
        };
        let (_, sentence, block, buttons): (&str, String, Option<String>, Vec<AnyElement>) = {
            if is_ask_question {
                let questions_arr = input.and_then(|i| i.get("questions")).and_then(|q| q.as_array());
                let mut q_prompts = Vec::new();
                let mut buttons = Vec::new();
                if let Some(questions) = questions_arr {
                    for (q_ix, q) in questions.iter().enumerate() {
                        if let Some(text) = q.get("question").and_then(|v| v.as_str()) {
                            q_prompts.push(text.to_string());
                        }
                        if let Some(opts) = q.get("options").and_then(|v| v.as_array()) {
                            for (ix, opt) in opts.iter().enumerate() {
                                if let Some(opt_str) = opt.as_str() {
                                    let choice = opt_str.to_string();
                                    let is_rec = choice.starts_with("(Recommended)");
                                    buttons.push(
                                        ui::button(
                                            ("opt", q_ix * 100 + ix),
                                            SharedString::from(choice.clone()),
                                            if is_rec { Kind::Primary } else { Kind::Ghost },
                                            cx,
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| this.answer_gate(ApprovalDecision::Say(choice.clone()), cx)))
                                        .into_any_element(),
                                    );
                                }
                            }
                        }
                    }
                }
                let q_prompt = if q_prompts.is_empty() {
                    "Clarification requested by agent:".to_string()
                } else {
                    q_prompts.join(" · ")
                };
                buttons.push(
                    ui::button("say-why", "Other Answer...", Kind::Ghost, cx)
                        .tooltip(ui::tip("Type your own answer in the composer  W"))
                        .on_click(cx.listener(|this, _, window, cx| this.begin_saying(window, cx)))
                        .into_any_element(),
                );
                buttons.push(div().flex_1().into_any_element());
                buttons.push(
                    ui::button("reject", "Dismiss", Kind::Ghost, cx)
                        .tooltip(ui::tip("Dismiss  esc"))
                        .on_click(cx.listener(|this, _, _, cx| this.answer_gate(ApprovalDecision::Reject, cx)))
                        .into_any_element(),
                );
                ("", q_prompt, None, buttons)
            } else {
                let sentence = match (&info.reason, &command, info.kind) {
                    // Auto mode let everything else through: say why this one still needs a person.
                    (Some(reason), ..) => format!("Auto mode asks: {}", shown(reason)),
                    (None, Some(_), _) => "Run this command?".to_owned(),
                    (None, None, harness::ToolKind::Edit) => "Make this change?".to_owned(),
                    _ => format!("Allow {tool}?"),
                };
                // Program-scoped session grant ("Always allow run_command (cargo) this session") surfaces "(cargo)" right on the button.
                let always_short = info.always_label.as_deref().and_then(|lbl| {
                    let start = lbl.find('(')?;
                    let end = lbl[start..].find(')')? + start;
                    Some(format!("Always {}", &lbl[start..=end]))
                });
                let always = (!locked).then_some(info.always_label.as_ref()).flatten().map(|label| {
                    let text: SharedString = always_short.clone().unwrap_or_else(|| "Always".to_owned()).into();
                    ui::button("always", text, Kind::Ghost, cx)
                        .tooltip(ui::tip(SharedString::from(shown(label))))
                        .on_click(cx.listener(|this, _, _, cx| this.answer_gate(ApprovalDecision::AllowAlways, cx)))
                        .into_any_element()
                });
                let allow_btn = if locked {
                    let hint_tok = risk_token.clone();
                    ui::button("allow", "Allow", Kind::Outline, cx)
                        .tooltip(ui::tip("Confirm the risk token first, or press ⌘Y"))
                        .child(div().text_color(c(tk.text_faint)).font_family(mono(cx)).text_size(px(t::TEXT_META)).child("⌘Y"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.gate_hint = Some(format!("High-risk gate: click Confirm {hint_tok} or press ⌘Y to allow."));
                            cx.notify();
                        }))
                        .into_any_element()
                } else {
                    ui::button("allow", "Allow", Kind::Primary, cx)
                        .child(div().text_color(c(tk.amber_dim_2)).font_family(mono(cx)).text_size(px(t::TEXT_META)).child("↵"))
                        .on_click(cx.listener(|this, _, _, cx| this.answer_gate(ApprovalDecision::Allow, cx)))
                        .into_any_element()
                };
                let mut buttons = vec![allow_btn];
                buttons.extend(always);
                buttons.push(
                    ui::button("say-why", "Reply", Kind::Ghost, cx)
                        .tooltip(ui::tip("Answer in your own words instead  W"))
                        .child(div().text_color(c(tk.text_faint)).font_family(mono(cx)).text_size(px(t::TEXT_META)).child("W"))
                        .on_click(cx.listener(|this, _, window, cx| this.begin_saying(window, cx)))
                        .into_any_element(),
                );
                buttons.push(div().flex_1().into_any_element());
                buttons.push(
                    ui::button("reject", "Deny", Kind::Ghost, cx)
                        .tooltip(ui::tip("Deny  esc"))
                        .child(div().text_color(c(tk.text_faint)).font_family(mono(cx)).text_size(px(t::TEXT_META)).child("esc"))
                        .on_click(cx.listener(|this, _, _, cx| this.answer_gate(ApprovalDecision::Reject, cx)))
                        .into_any_element(),
                );
                ("", sentence, command.clone().map(|cmd| fold.shorten(&format!("$ {cmd}"))).or_else(|| (!summary.is_empty()).then(|| fold.shorten(&summary))), buttons)
            }
        };
        let counterfactual = (!is_ask_question).then(|| {
            let allowed = shown(&fold.shorten(&analysis.if_allowed));
            let denied = shown(&analysis.if_denied);
            div()
                .w_full()
                .flex()
                .gap(px(16.))
                .pt(px(2.))
                .font_family(mono(cx))
                .text_size(px(t::TEXT_META))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(div().text_color(c(tk.text_faint)).child("IF ALLOWED ↵"))
                        .child(div().min_w_0().text_color(c(tk.text_secondary)).child(SharedString::from(allowed))),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(div().text_color(c(tk.text_faint)).child("IF DENIED esc"))
                        .child(div().min_w_0().text_color(c(tk.text_muted)).child(SharedString::from(denied))),
                )
                .into_any_element()
        });
        let challenge = (!is_ask_question && analysis.high_risk).then(|| {
            let call_id = info.tool_call_id.clone();
            let tok_log = risk_token.clone();
            if locked {
                let hover = ca(tk.attention, 0.18);
                div()
                    .id("gate-risk-token")
                    .role(gpui::Role::Button)
                    .aria_label(SharedString::from(format!("Confirm high-risk token {risk_token}")))
                    .tooltip(ui::tip("Click to unlock Allow, or press ⌘Y"))
                    .self_start()
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .px(px(9.))
                    .py(px(4.))
                    .rounded(px(t::RADIUS_CONTROL))
                    .bg(ca(tk.attention, 0.10))
                    .border_1()
                    .border_color(ca(tk.attention, 0.40))
                    .hover(move |s| s.bg(hover))
                    .font_family(mono(cx))
                    .text_size(px(t::TEXT_SMALL))
                    .text_color(c(tk.attention))
                    .child(SharedString::from(format!("Confirm {}", shown(&risk_token))))
                    .child(div().text_size(px(t::TEXT_META)).text_color(c(tk.text_faint)).child("unlocks ↵ · or ⌘Y"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.gate_unlocked = Some(call_id.clone());
                        this.gate_hint = None;
                        crate::workspace::sheet::record_ux_event("gate_token_confirmed", serde_json::json!({ "token": tok_log }));
                        cx.notify();
                    }))
                    .into_any_element()
            } else {
                div()
                    .id("gate-risk-token")
                    .self_start()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .px(px(8.))
                    .py(px(3.))
                    .rounded(px(t::RADIUS_CONTROL))
                    .bg(ca(tk.amber, 0.12))
                    .font_family(mono(cx))
                    .text_size(px(t::TEXT_META))
                    .text_color(c(tk.amber))
                    .child(SharedString::from(format!("Confirmed {} · press ↵ to allow", shown(&risk_token))))
                    .into_any_element()
            }
        });
        // Not a box: a 2px attention rule down the left, the question, the command, the counterfactual, the answers.
        div()
            .id("approval")
            .role(gpui::Role::AlertDialog)
            .aria_label("Approval needed")
            .relative()
            .w_full()
            .mb(px(12.))
            .pl(px(14.))
            .py(px(4.))
            .flex()
            .flex_col()
            .gap(px(9.))
            .child(attention_rule(&info.tool_call_id, cx))
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap(px(10.))
                    .child(div().pt(px(4.)).child(ui::mark("gate-mark", ui::MarkState::NeedsYou, 14., cx)))
                    // Question in 22 px Charter (voice), editorial pull-quote style
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .font_family(crate::theme::voice(cx))
                            .text_size(px(t::TEXT_GATE))
                            .line_height(relative(1.25))
                            .text_color(c(tk.text_primary))
                            .child(SharedString::from(shown(&sentence))),
                    )
                    .when(self.saying, |row| row.child(ui::badge("type below · ↵ sends", Tone::Amber, cx))),
            )
            // Where it would happen: a fact, so it is a quiet line, not the question.
            .child(div().min_w_0().truncate().font_family(mono(cx)).text_size(px(t::TEXT_META)).text_color(c(tk.text_muted)).child(SharedString::from(format!("in {place}"))))
            // An edit shows the change it asks about; anything else, its command or input in a ruled mono block (top and bottom rules only).
            .when_some(diffs, |card, diffs| card.child(transcript::diff_preview(&diffs, cx)))
            .when(!has_diff, |card| {
                card.when_some(block, |card, text| {
                    card.child(
                        div()
                            .w_full()
                            .py(px(6.))
                            .border_t_1()
                            .border_b_1()
                            .border_color(line(cx, t::LINE_DEFAULT))
                            .font_family(mono(cx))
                            .text_size(px(t::TEXT_CODE))
                            .text_color(c(tk.text_body))
                            .child(SharedString::from(shown(&text))),
                    )
                })
            })
            .children(counterfactual)
            .children(challenge)
            .child(div().flex().flex_wrap().items_center().gap(px(6.)).children(buttons))
            .when_some(self.gate_hint.clone(), |card, hint| {
                card.child(div().font_family(mono(cx)).text_size(px(t::TEXT_META)).text_color(c(tk.attention)).child(SharedString::from(hint)))
            })
            .when_some(consequence, |card, said| card.child(div().text_size(px(t::TEXT_META)).text_color(c(tk.text_faint)).child(said)))
            .into_any_element()
    }

    /// The `/` and `@` menu, above the composer.
    pub(in crate::workspace) fn slash_menu(&self, cx: &App) -> Option<AnyElement> {
        let tk = tk(cx);
        let menu = self.session.read(cx).view.menu.as_ref()?;
        let rows = menu.items.iter().enumerate().take(cordata_view::menu::MAX_ROWS + 3).map(|(index, item)| {
            let selected = index == menu.selected;
            div()
                .flex()
                .items_center()
                .gap(px(10.))
                .px(px(10.))
                .py(px(6.))
                .rounded(px(t::RADIUS_ROW))
                .when(selected, |row| row.bg(amber(cx, t::AMBER_FILL_MID)).shadow(inset_ring(amber(cx, t::AMBER_BORDER))))
                .child(div().w(px(160.)).flex_shrink_0().truncate().font_family(mono(cx)).text_size(px(t::TEXT_SMALL)).font_weight(if selected { FontWeight::MEDIUM } else { FontWeight::NORMAL }).text_color(c(if selected { tk.amber } else { tk.amber_soft })).child(SharedString::from(item.label.clone())))
                .child(div().flex_shrink_0().text_size(px(t::TEXT_META)).text_color(c(tk.text_faint)).child(SharedString::from(item.hint.clone())))
                .child(div().flex_1().min_w_0().truncate().text_size(px(t::TEXT_SMALL)).text_color(c(tk.text_muted)).child(SharedString::from(item.detail.clone())))
        });
        Some(
            ui::popover(cx)
                .id("composer-menu")
                .role(gpui::Role::ListBox)
                .aria_label("Suggestions")
                .mb(px(8.))
                .p(px(5.))
                .children(rows)
                .child(
                    div()
                        .px(px(10.))
                        .pt(px(5.))
                        .pb(px(2.))
                        .border_t_1()
                        .border_color(line(cx, t::LINE_SUBTLE))
                        .child(ui::meta("↑↓ navigate · Tab complete · ↵ run · esc dismiss", cx)),
                )
                .into_any_element(),
        )
    }

    pub(in crate::workspace) fn composer(&self, cx: &mut Context<Self>) -> AnyElement {
        let tk = tk(cx);
        let view = &self.session.read(cx).view;
        let busy = view.turn_active || !view.pending.is_empty();
        let typed = !self.composer.read(cx).value().trim().is_empty();
        let ready = typed || !self.staged.is_empty();
        let active_border = ready || busy || self.saying;

        if self.desk_mode == crate::workspace::DeskMode::Rack {
            let sel_slot = self.shown_slot();
            let send_key = if self.prefs.send_with == "cmd-enter" { "⌘↵" } else { "↵" };
            return div()
                .id("composer")
                .role(gpui::Role::Group)
                .aria_label("Directive bar")
                .capture_key_down(cx.listener(Self::composer_keys))
                .w_full()
                .flex()
                .justify_center()
                .pt(px(4.))
                .child(
                    div()
                        .w_full()
                        .max_w(px(880.))
                        .h(px(40.))
                        .px(px(12.))
                        .rounded_full()
                        .border_1()
                        .border_color(ca(tk.amber, if typed { 0.55 } else { 0.25 }))
                        .bg(ca(tk.bg_panel, 0.90))
                        .flex()
                        .items_center()
                        .gap(px(10.))
                        .child(
                            div().flex().items_center().gap(px(6.))
                                .child(ui::mark_live("hud-mark", if busy { MarkState::Working } else { MarkState::Idle }, 9., self.session.read(cx).version, cx))
                                .child(div().id("hud-target").px(px(5.)).py(px(1.)).rounded(px(3.)).bg(ca(tk.amber, 0.15))
                                    .font_family(mono(cx)).text_size(px(t::TEXT_MIN)).font_weight(FontWeight::BOLD).text_color(c(tk.amber))
                                    .tooltip(ui::tip(format!("{send_key} sends this to thread #{sel_slot} · ⌘N starts a new thread")))
                                    .child(SharedString::from(format!("→ #{sel_slot}"))))
                        )
                        .child(
                            div().flex_1().min_w_0().text_size(px(t::TEXT_SMALL))
                                .child(Textarea::new(&self.composer).appearance(false).aria_label("Directive"))
                        )
                        .child(
                            div().flex_shrink_0().flex().items_center().gap(px(6.))
                                .when(busy, |row| {
                                    row.child(ui::button("hud-stop", "Stop", Kind::Ghost, cx).on_click(cx.listener(|this, _, _, cx| this.session.update(cx, |s, cx| s.cancel(cx)))))
                                })
                                .child(ui::button("hud-spawn", "+ Thread", Kind::Ghost, cx).on_click(cx.listener(|this, _, window, cx| this.open_new(window, cx))))
                                .child(ui::button("hud-sheet", "Diffs ⌘D", Kind::Ghost, cx).on_click(cx.listener(|this, _, _, cx| {
                                    this.load_review(cx);
                                    this.desk_mode = crate::workspace::DeskMode::ChangeSheet;
                                    cx.notify();
                                })))
                        )
                )
                .into_any_element();
        }

        let chips: Vec<AnyElement> = self
            .staged
            .iter()
            .enumerate()
            .map(|(index, item)| {
                let hover = c(tk.danger);
                let thumb = item.preview.clone();
                let tall = thumb.is_some();
                let icon = match thumb {
                    // A live GPU thumbnail of the staged image.
                    Some(image) => div()
                        .flex_shrink_0()
                        .size(px(40.))
                        .rounded(px(t::RADIUS_CONTROL))
                        .overflow_hidden()
                        .border_1()
                        .border_color(line(cx, t::LINE_CONTROL_STRONG))
                        .child(gpui::img(image).size_full().object_fit(gpui::ObjectFit::Cover))
                        .into_any_element(),
                    None => div()
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .child(div().text_color(c(if item.image { tk.teal } else { tk.amber_soft })).text_size(px(t::TEXT_META)).child(item.kind.glyph()))
                        .child(div().font_family(mono(cx)).text_size(px(t::TEXT_META)).text_color(c(tk.text_faint)).child(item.kind.tag()))
                        .into_any_element(),
                };
                div()
                    .id(("attachment", index))
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap(px(8.))
                    .h(px(if tall { 52. } else { 26. }))
                    .pl(px(if tall { 6. } else { 8. }))
                    .pr(px(8.))
                    .rounded(px(t::RADIUS_CONTROL))
                    .border_1()
                    .border_color(line(cx, t::LINE_CONTROL_STRONG))
                    .bg(line(cx, t::FILL_FAINT))
                    .child(icon)
                    .child(
                        div()
                            .flex()
                            .when(tall, |d| d.flex_col().gap(px(2.)))
                            .when(!tall, |d| d.items_center().gap(px(6.)))
                            .child(div().max_w(px(180.)).truncate().font_family(mono(cx)).text_size(px(t::TEXT_META)).text_color(c(tk.text_secondary)).child(SharedString::from(item.name.clone())))
                            .child(ui::meta(SharedString::from(crate::workspace::attachments::size_label(item.size)), cx)),
                    )
                    .child(
                        div()
                            .id(("attachment-remove", index))
                            .role(gpui::Role::Button)
                            .aria_label(SharedString::from(format!("Remove {}", item.name)))
                            .cursor_pointer()
                            .text_color(c(tk.text_faint))
                            .hover(move |s| s.text_color(hover))
                            .child("✕")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if index < this.staged.len() {
                                    this.staged.remove(index);
                                }
                                cx.notify();
                            })),
                    )
                    .into_any_element()
            })
            .collect();

        let queued: Vec<AnyElement> = view
            .queue
            .iter()
            .enumerate()
            .map(|(index, text)| {
                div()
                    .id(("queued", index))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .px(px(12.))
                    .py(px(5.))
                    .child(ui::badge("Queued", Tone::Neutral, cx))
                    .child(div().flex_1().min_w_0().truncate().text_size(px(t::TEXT_SMALL)).text_color(c(tk.text_secondary)).child(SharedString::from(shown(text))))
                    .child(ui::icon_button(("queued-remove", index), "✕", cx).size(px(18.)).aria_label("Remove from the queue").on_click(cx.listener(move |this, _, _, cx| {
                        this.session.update(cx, |s, cx| {
                            if index < s.view.queue.len() {
                                s.view.queue.remove(index);
                            }
                            s.version += 1;
                            cx.notify();
                        });
                    })))
                    .into_any_element()
            })
            .collect();

        let note = self.attach_note.clone();
        let send_key = if self.prefs.send_with == "cmd-enter" { "⌘↵" } else { "↵" };
        let model = view.session.as_ref().map(|s| short_model(&s.model)).filter(|m| !m.is_empty());
        let esc = self.esc_hint();
        let action: Option<AnyElement> = if busy && !self.saying {
            Some(
                ui::button("stop-turn", "Stop", Kind::Ghost, cx)
                    .h(px(24.))
                    .px(px(8.))
                    .text_size(px(t::TEXT_SMALL))
                    .aria_label("Stop (esc esc)")
                    .tooltip(ui::tip("Stop the run  esc esc"))
                    .on_click(cx.listener(|this, _, _, cx| this.session.update(cx, |s, cx| s.cancel(cx))))
                    .into_any_element(),
            )
        } else if ready {
            let hover = c(tk.amber_hover);
            Some(
                div()
                    .id("send")
                    .role(gpui::Role::Button)
                    .aria_label(SharedString::from(format!("Send ({send_key})")))
                    .flex_shrink_0()
                    .cursor_pointer()
                    .text_size(px(t::TEXT_SMALL))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(c(tk.amber))
                    .hover(move |s| s.text_color(hover))
                    .on_click(cx.listener(|this, _, window, cx| this.send_composer(window, cx)))
                    .child(SharedString::from(format!("send {send_key}")))
                    .into_any_element(),
            )
        } else {
            None
        };
        // The prompt mark: the signal colour once there is something to send or the agent is busy.
        let mark = if active_border { c(tk.amber) } else { c(tk.text_faint) };
        let is_rack = self.desk_mode == crate::workspace::DeskMode::Rack;
        let left_w = if is_rack { 24. } else { t::ROPE_MARGIN };

        div()
            .id("composer")
            .role(gpui::Role::Group)
            .aria_label("Composer")
            .capture_key_down(cx.listener(Self::composer_keys))
            .w_full()
            .flex()
            .flex_row()
            // In manuscript mode: 120px left margin with cord + prompt mark ›
            // In canvas/rack mode: compact 24px prompt mark without 120px indent
            .child(
                div()
                    .w(px(left_w))
                    .flex_shrink_0()
                    .relative()
                    .flex()
                    .justify_end()
                    .items_start()
                    .pr(px(if is_rack { 6. } else { 14. }))
                    .pt(px(10.))
                    // The cord coming from above to the caret node (only on manuscript page)
                    .when(!is_rack, |d| {
                        d.child(
                            div()
                                .absolute()
                                .top_0()
                                .h(px(18.))
                                .right(px(10.))
                                .w(px(1.))
                                .bg(line(cx, t::LINE_DEFAULT)),
                        )
                    })
                    // The prompt mark › hanging on the cord: centred on it, on a patch of ground so the cord ends at
                    // the mark and does not run through it.
                    .child(
                        div()
                            .absolute()
                            .top(px(8.))
                            .right(px(if is_rack { 4. } else { 2.25 }))
                            .w(px(16.))
                            .text_center()
                            // The patch runs to the composer's foot: the cord stops at the mark, with no stub under it.
                            .when(!is_rack, |d| d.bottom_0().bg(c(tk.bg_main)))
                            .font_family(mono(cx))
                            .text_size(px(20.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(mark)
                            .child("›"),
                    ),
            )
            // 680px manuscript column: queued, attachments, textarea, hairline, footer
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .when(!queued.is_empty(), |col| col.child(div().flex().flex_col().pb(px(6.)).children(queued)))
                    .when(!chips.is_empty(), |col| col.child(div().flex().flex_wrap().gap(px(6.)).pb(px(8.)).children(chips)))
                    .when_some(note, |col, note| col.child(div().pb(px(6.)).text_size(px(t::TEXT_SMALL)).text_color(c(tk.attention)).child(SharedString::from(note))))
                    // The Textarea
                    .child(
                        div()
                            .w_full()
                            .pt(px(10.))
                            .text_size(px(t::TEXT_BODY))
                            .child(Textarea::new(&self.composer).appearance(false).aria_label("Message")),
                    )
                    // Hairline UNDER the textarea
                    .child(div().w_full().h(px(1.)).bg(line(cx, t::LINE_DEFAULT)).mt(px(8.)).mb(px(6.)))
                    // Footer line: attach left, metadata & controls right
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .justify_between()
                            .h(px(28.))
                            .text_size(px(t::TEXT_META))
                            .text_color(c(tk.text_faint))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(
                                        ui::icon_action("attach", gpui_kit_assets::IconName::Paperclip, cx)
                                            .size(px(22.))
                                            .aria_label("Attach files or images (Shift+Command+A, or paste / drop them)")
                                            .tooltip(ui::tip("Attach files or images  ⇧⌘A — or paste / drop them"))
                                            .on_click(cx.listener(|this, _, window, cx| this.choose_attachments(window, cx))),
                                    )
                                    .child(
                                        ui::icon_action("dictate", gpui_kit_assets::IconName::Mic, cx)
                                            .size(px(22.))
                                            .aria_label("Dictate (system dictation)")
                                            .tooltip(ui::tip("Dictate"))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.composer.update(cx, |s, cx| s.focus(window, cx));
                                                cx.defer(|_| crate::platform::start_dictation());
                                            })),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(10.))
                                    .child(div().flex_1().min_w_0().truncate().children(view.hint.clone().map(|hint| SharedString::from(shown(&hint)))))
                                    .when_some(esc, |row, hint| row.child(div().flex_shrink_0().text_color(c(tk.attention)).child(hint)))
                                    .children(self.meter(cx))
                                    .child(self.mode_chip(cx))
                                    .when_some(model, |row, model| row.child(self.model_trigger(model, cx)))
                                    .children(action),
                            ),
                    ),
            )
            .into_any_element()
    }

    /// The approval mode, next to the model: `ask` muted, `auto` in amber. A click (or Shift+Tab) switches it.
    pub(in crate::workspace) fn mode_chip(&self, cx: &mut Context<Self>) -> AnyElement {
        let tk = tk(cx);
        let auto = self.session.read(cx).view.mode == harness::Mode::Auto;
        let hover = line(cx, t::HOVER);
        div()
            .id("mode-chip")
            .role(gpui::Role::Button)
            .aria_label(SharedString::from(if auto { "Approval mode: auto — switch to ask" } else { "Approval mode: ask — switch to auto" }))
            .tooltip(ui::tip(if auto { "Auto: safe calls run without asking  ⇧⇥" } else { "Ask: every edit and command asks first  ⇧⇥" }))
            .flex_shrink_0()
            .flex()
            .items_center()
            .px(px(6.))
            .h(px(22.))
            .rounded(px(t::RADIUS_ROW))
            .cursor_pointer()
            .font_family(mono(cx))
            .text_color(c(if auto { tk.amber } else { tk.text_muted }))
            .when(auto, |el| el.bg(ca(tk.amber, 0.12)))
            .hover(move |s| s.bg(hover))
            .child(if auto { "auto" } else { "ask" })
            .on_click(cx.listener(|this, _, _, cx| this.cycle_mode(cx)))
            .into_any_element()
    }

    pub(in crate::workspace) fn cycle_mode(&mut self, cx: &mut Context<Self>) {
        self.session.update(cx, |session, cx| session.cycle_mode(cx));
        cx.notify();
    }

    /// The composer's placeholder for the session's state.
    pub(in crate::workspace) fn placeholder(&self, cx: &App) -> &'static str {
        let view = &self.session.read(cx).view;
        if self.desk_mode == crate::workspace::DeskMode::Rack {
            "Steer this thread…"
        } else if self.saying {
            "Reply in your own words — ↵ sends, esc returns to approval"
        } else if !view.pending.is_empty() {
            if self.active_gate_locked(cx) {
                "High-risk gate above — confirm token (⌘Y) to allow, esc denies, W redirects…"
            } else {
                "Approve above (↵), or press W to redirect in your own words…"
            }
        } else if view.turn_active {
            "Queue a follow-up (↵)…"
        } else if view.messages.iter().any(transcript::is_conversation) {
            "Steer, ask, or add to the brief — @ files, / commands…"
        } else {
            "Describe the change you want — @ files, / commands…"
        }
    }
}

/// `opus-4` from `claude-opus-4-20250514`; names that are already short stay.
fn short_model(name: &str) -> String {
    let name = name.trim();
    // `ollama_cloud::kimi-k3` is `kimi-k3`: the provider is not the person's concern here.
    let name = name.rsplit_once("::").map_or(name, |(_, model)| model);
    let name = name.strip_prefix("claude-").unwrap_or(name);
    // Drop a trailing date stamp (`-20250514`).
    let name = match name.rsplit_once('-') {
        Some((head, tail)) if tail.len() == 8 && tail.chars().all(|c| c.is_ascii_digit()) => head,
        _ => name,
    };
    name.chars().take(28).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn models_read_short() {
        assert_eq!(short_model("claude-opus-4-20250514"), "opus-4");
        assert_eq!(short_model("kimi-k2.7-code"), "kimi-k2.7-code");
        assert_eq!(short_model("ollama_cloud::kimi-k3"), "kimi-k3");
    }
}
