//! The conversation column: the header (title, a word only when something is wrong, the dock toggle) whose bottom
//! edge is the live line; the empty state (the project and three starters, as text); the approval (an attention rule,
//! the question, the answers); the after-reply links; the `/` and `@` menu; and the composer — a command line under
//! a hairline, with the `›` hanging in the margin so your words share one edge with the transcript's.

mod controls;

use harness::{ApprovalDecision, PermissionInfo};
use cordata_theme::tokens as t;
use cordata_view::app::{ConnState, Message};
use cordata_view::shown;

use gpui::prelude::FluentBuilder as _;
use gpui::{Animation, AnimationExt as _};
use gpui::{AnyElement, App, Context, FontWeight, InteractiveElement as _, IntoElement, MouseButton, ParentElement, SharedString, StatefulInteractiveElement as _, Styled, StyledImage as _, div, px, relative};
use gpui_component::input::Textarea;

use super::{Overlay, TogglePanel, ToggleSidebar, Workspace, tilde};
use crate::theme::{amber, c, ca, inset_ring, line, mono, tk};
use crate::transcript;
use crate::ui::{self, Kind, MarkState, Tone};

/// What the header says about the shown session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Connecting,
    Idle,
    Running,
    Waiting,
    Closed,
}

pub fn status_of(view: &cordata_view::app::App) -> Status {
    match (&view.conn, view.turn_active, view.pending.is_empty()) {
        (ConnState::Connecting, ..) => Status::Connecting,
        (ConnState::Closed { .. }, ..) => Status::Closed,
        (_, _, false) => Status::Waiting,
        (_, true, _) => Status::Running,
        _ => Status::Idle,
    }
}

/// The approval's 2px attention rule. A new question draws it top to bottom (240 ms): the eye goes to the decision.
fn attention_rule(id: &str, cx: &App) -> AnyElement {
    let bar = div().absolute().left(px(0.)).top(px(0.)).w(px(2.)).rounded_full().bg(c(tk(cx).attention));
    if !ui::motion(cx) {
        return bar.bottom(px(0.)).into_any_element();
    }
    bar.with_animation(SharedString::from(format!("rule-{id}")), Animation::new(crate::motion::ARRIVE).with_easing(gpui::ease_out_quint()), |el, t| el.h(relative(t)))
        .into_any_element()
}

/// The prompt mark `›`, set in the margin before your words — in the composer and on each of your lines in the
/// transcript. A 12px column, centred on the first line of body text.
pub fn prompt_mark(ink: gpui::Hsla, cx: &App) -> AnyElement {
    div()
        .w(px(12.))
        .flex_shrink_0()
        .h(relative(1.))
        .text_size(px(t::TEXT_BODY + 3.))
        .line_height(px(t::TEXT_BODY * t::LINE_HEIGHT_BODY))
        .font_family(mono(cx))
        .text_color(ink)
        .child("›")
        .into_any_element()
}

/// The header's bottom edge, Cordata's one moving part: a hairline at rest, a short signal segment sweeping across it
/// while the agent works, the attention colour from end to end when it needs you, the danger colour when the engine
/// stopped. Everything else on screen stays still.
/// The header's bottom edge is the cord. While the agent works it is drawn in the signal colour, and its events send
/// a pulse along it (`tug`, from `motion::Tugs`): one pass per burst, none while the agent is silent.
pub fn live_line(status: Status, tug: u64, cx: &App) -> AnyElement {
    let tk = tk(cx);
    let base = div().absolute().left(px(0.)).right(px(0.)).bottom(px(0.)).h(px(1.));
    match status {
        Status::Waiting => base.bg(c(tk.attention)).into_any_element(),
        Status::Closed => base.bg(c(tk.danger)).into_any_element(),
        Status::Running if !ui::motion(cx) => base.bg(c(tk.amber)).into_any_element(),
        Status::Running => {
            // The cord holds 3:1 at rest; the pulse is the same colour at full strength and twice as thick, so it is
            // told apart by size as well as brightness.
            let pulse = div().absolute().bottom(px(0.)).h(px(2.)).w(relative(crate::motion::TUG_LEN)).bg(c(tk.amber));
            div().absolute().left(px(0.)).right(px(0.)).bottom(px(0.)).h(px(2.)).overflow_hidden()
                .child(base.bg(ca(tk.amber, t::LIVE_REST)))
                .child(crate::motion::tug(pulse, "live-line", tug))
                .into_any_element()
        }
        Status::Idle | Status::Connecting => base.bg(line(cx, t::LINE_SUBTLE)).into_any_element(),
    }
}

impl Workspace {
    pub(super) fn header(&self, column_w: f32, cx: &mut Context<Self>) -> AnyElement {
        let tk = tk(cx);
        let view = &self.session.read(cx).view;
        let status = status_of(view);
        // Said only when it is not the ordinary case; the live line below says the rest.
        let word = match status {
            Status::Connecting => Some(("connecting", tk.text_faint)),
            Status::Waiting => Some(("needs you", tk.attention)),
            Status::Closed => Some(("engine stopped", tk.danger)),
            Status::Idle | Status::Running => None,
        };
        // Under this column width the three view tabs drop their key hints so they all fit; the tooltips keep them.
        let tight = column_w < 760.;
        let panel_on = self.panel_open;
        let _ = self.sidebar_open;

        // The Rope bar: a hairline across the top with each open thread as a mark node on it.
        // Active thread set in serif; thread needing you sits in a gap in the rope.
        let active_id = self.session.entity_id();
        let sessions = self.sessions.clone();
        let rope_nodes: Vec<AnyElement> = sessions
            .into_iter()
            .enumerate()
            .map(|(slot_ix, s)| {
                let (s_title, s_status) = {
                    let ses = s.read(cx);
                    (ses.view.title(), status_of(&ses.view))
                };
                let is_active = s.entity_id() == active_id;
                let needs_you = s_status == Status::Waiting;
                let is_running = s_status == Status::Running;
                let slot = slot_ix + 1;

                if needs_you {
                    // Sits in a GAP in the rope: line stops, ochre node in gap
                    div()
                        .id(("rope-node", slot_ix))
                        .role(gpui::Role::Button)
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .px(px(8.))
                        .py(px(2.))
                        .rounded(px(t::RADIUS_BADGE))
                        .bg(ca(tk.attention, 0.14))
                        .border_1()
                        .border_color(ca(tk.attention, 0.45))
                        .tooltip(ui::tip(SharedString::from(format!("{} (needs you) · ⌘{}", s_title, slot))))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.switch_slot(slot, cx);
                        }))
                        .child(div().size(px(t::DOT)).rounded_full().bg(c(tk.attention)))
                        .child(
                            div()
                                .font_family(crate::theme::voice(cx))
                                .text_size(px(t::TEXT_SMALL))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(c(tk.attention))
                                .child(SharedString::from(format!("{} (needs you)", shown(&s_title)))),
                        )
                        .into_any_element()
                } else if is_active {
                    // Active thread node on the cord: distinct node + serif title
                    div()
                        .id(("rope-node", slot_ix))
                        .role(gpui::Role::Button)
                        .cursor_pointer()
                        .flex()
                        .min_w_0()
                        .items_center()
                        .gap(px(6.))
                        .px(px(6.))
                        .py(px(2.))
                        .rounded(px(t::RADIUS_BADGE))
                        .bg(ca(tk.amber, 0.10))
                        .border_1()
                        .border_color(ca(tk.amber, 0.35))
                        .tooltip(ui::tip(SharedString::from(format!("{} · ⌘{}", s_title, slot))))
                        .child(div().size(px(t::DOT)).rounded_full().bg(c(tk.amber)))
                        .child(
                            div()
                                .min_w_0()
                                .max_w(px(220.))
                                .truncate()
                                .font_family(crate::theme::voice(cx))
                                .text_size(px(t::TEXT_SMALL))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(c(tk.text_primary))
                                .child(SharedString::from(shown(&s_title))),
                        )
                        .into_any_element()
                } else {
                    // Other open thread: clean bead on the cord (no cluttered text label!)
                    div()
                        .id(("rope-node", slot_ix))
                        .role(gpui::Role::Button)
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(20.))
                        .tooltip(ui::tip(SharedString::from(format!("⌘{} · {}", slot, s_title))))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.switch_slot(slot, cx);
                        }))
                        .child(
                            div()
                                .size(px(7.))
                                .rounded_full()
                                .border_1()
                                .border_color(if is_running { c(tk.amber) } else { line(cx, t::LINE_CONTROL_STRONG) })
                                .bg(if is_running { ca(tk.amber, 0.5) } else { c(tk.bg_main) })
                                .hover(|s| s.border_color(c(tk.amber)).bg(ca(tk.amber, 0.3)))
                        )
                        .into_any_element()
                }
            })
            .collect();

        let mut rope_bar_items: Vec<AnyElement> = Vec::new();
        rope_bar_items.push(div().w(px(14.)).h(px(1.)).bg(line(cx, t::LINE_DEFAULT)).into_any_element());
        for (i, node) in rope_nodes.into_iter().enumerate() {
            if i > 0 {
                rope_bar_items.push(div().w(px(10.)).h(px(1.)).bg(line(cx, t::LINE_DEFAULT)).into_any_element());
            }
            rope_bar_items.push(node);
        }
        rope_bar_items.push(div().w(px(14.)).h(px(1.)).bg(line(cx, t::LINE_DEFAULT)).into_any_element());

        div()
            .id("conversation-header")
            .relative()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(10.))
            .h(px(t::HEADER_H))
            // Reserve space for macOS traffic lights (Logbook is an overlay drawer).
            .pl(px(78.))
            .pr(px(12.))
            .overflow_hidden()
            .child(live_line(status, self.tugs.at(self.session.read(cx).version, std::time::Instant::now()), cx))
            .child(
                ui::icon_action("show-sidebar", gpui_kit_assets::IconName::PanelLeft, cx)
                    .aria_label("Show Logbook (⌘B)")
                    .tooltip(ui::tip("Logbook  ⌘B"))
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_sidebar(&ToggleSidebar, window, cx))),
            )
            .child(
                ui::chip("header-project", SharedString::from(format!("{} ⌄", self.project_name())), cx)
                    .role(gpui::Role::Button)
                    .aria_label("Switch project (⌘O)")
                    .tooltip(ui::tip("Switch project  ⌘O"))
                    .on_click(cx.listener(|this, _, window, cx| this.open_overlay(Overlay::Picker, window, cx))),
            )
            // The Rope track with all open thread nodes
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(0.))
                    // The thread chips give way first: the view tabs always fit.
                    .min_w_0()
                    .overflow_hidden()
                    .children(rope_bar_items),
            )
            .when_some(word, |row, (word, ink)| row.child(div().flex_shrink_0().whitespace_nowrap().text_size(px(t::TEXT_META)).text_color(c(ink)).child(word)))
            // The empty middle drags the window.
            .child(div().flex_1().h_full().min_w(px(8.)).on_mouse_down(MouseButton::Left, |_, window, _| window.start_window_move()))
            .child(
                div()
                    .id("workspace-mode-selector")
                    .flex_shrink_0()
                    .mr(px(10.))
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .p(px(2.))
                    .rounded(px(t::RADIUS_ROW))
                    .bg(ca(tk.bg_panel, 0.7))
                    .border_1()
                    .border_color(line(cx, t::LINE_DEFAULT))
                    .child(
                        div()
                            .id("mode-canvas-pill")
                            .role(gpui::Role::Button)
                            .cursor_pointer()
                            .px(px(7.))
                            .py(px(2.))
                            .rounded(px(t::RADIUS_BADGE))
                            .font_family(mono(cx))
                            .text_size(px(t::TEXT_META))
                            .border_1()
                            .border_color(if self.desk_mode == super::DeskMode::Rack { ca(tk.amber, 0.6) } else { gpui::transparent_black() })
                            .bg(if self.desk_mode == super::DeskMode::Rack { ca(tk.amber, 0.16) } else { gpui::transparent_black() })
                            .text_color(c(if self.desk_mode == super::DeskMode::Rack { tk.amber } else { tk.text_muted }))
                            .hover(|s| s.text_color(c(tk.text_primary)))
                            .tooltip(ui::tip("Every thread at once  ⌘0"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.desk_mode = super::DeskMode::Rack;
                                super::sheet::record_ux_event("mode_switch", serde_json::json!({ "mode": "rack" }));
                                cx.notify();
                            }))
                            .child(if tight { "Canvas" } else { "Canvas ⌘0" })
                    )
                    .child(
                        div()
                            .id("mode-transcript-pill")
                            .role(gpui::Role::Button)
                            .cursor_pointer()
                            .px(px(7.))
                            .py(px(2.))
                            .rounded(px(t::RADIUS_BADGE))
                            .font_family(mono(cx))
                            .text_size(px(t::TEXT_META))
                            .border_1()
                            .border_color(if self.desk_mode == super::DeskMode::Transcript { ca(tk.amber, 0.6) } else { gpui::transparent_black() })
                            .bg(if self.desk_mode == super::DeskMode::Transcript { ca(tk.amber, 0.16) } else { gpui::transparent_black() })
                            .text_color(c(if self.desk_mode == super::DeskMode::Transcript { tk.amber } else { tk.text_muted }))
                            .hover(|s| s.text_color(c(tk.text_primary)))
                            .tooltip(ui::tip("Conversational steering transcript  ⌘1"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.desk_mode = super::DeskMode::Transcript;
                                super::sheet::record_ux_event("mode_switch", serde_json::json!({ "mode": "transcript" }));
                                cx.notify();
                            }))
                            .child(if tight { "Transcript" } else { "Transcript ⌘1" })
                    )
                    .child(
                        div()
                            .id("mode-sheet-pill")
                            .role(gpui::Role::Button)
                            .cursor_pointer()
                            .px(px(7.))
                            .py(px(2.))
                            .rounded(px(t::RADIUS_BADGE))
                            .font_family(mono(cx))
                            .text_size(px(t::TEXT_META))
                            .border_1()
                            .border_color(if self.desk_mode == super::DeskMode::ChangeSheet { ca(tk.amber, 0.6) } else { gpui::transparent_black() })
                            .bg(if self.desk_mode == super::DeskMode::ChangeSheet { ca(tk.amber, 0.16) } else { gpui::transparent_black() })
                            .text_color(c(if self.desk_mode == super::DeskMode::ChangeSheet { tk.amber } else { tk.text_muted }))
                            .hover(|s| s.text_color(c(tk.text_primary)))
                            .tooltip(ui::tip("Review what changed  ⌘D"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.load_review(cx);
                                this.desk_mode = super::DeskMode::ChangeSheet;
                                super::sheet::record_ux_event("mode_switch", serde_json::json!({ "mode": "sheet" }));
                                cx.notify();
                            }))
                            .child(if tight { "Sheet" } else { "Sheet ⌘D" })
                    )
            )
            .children(self.branch_chip(cx))
            .children(self.pr_chip(cx))
            .child(
                ui::icon_action("panel-toggle", gpui_kit_assets::IconName::PanelRight, cx)
                    .aria_label("Toggle tool sheet (⌘\\)")
                    .aria_toggled(panel_on.into())
                    .tooltip(ui::tip("Files, changes and terminal  ⌘\\"))
                    .when(panel_on, |b| b.text_color(c(tk.text_primary)))
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_panel(&TogglePanel, window, cx))),
            )
            .into_any_element()
    }

    /// The column when there is nothing said yet: the project's name and three things to start from, as plain text
    /// on the left of the reading column. No logo, no cards, no keycaps; errors, if any, under them.
    pub(super) fn empty_state(&self, composer: AnyElement, menu: Option<AnyElement>, cx: &mut Context<Self>) -> AnyElement {
        let tk = tk(cx);
        let project = self.project_name();
        let dirty_count = self.review.file_count();
        // The notes the session started with (settings warnings, instructions read): small, under the starters.
        let notes = transcript::opening_notes(&self.session.read(cx).view);
        let notices: Vec<AnyElement> = self
            .session
            .read(cx)
            .view
            .messages
            .iter()
            .filter_map(|m| match m {
                Message::Error(e) => Some(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .child(
                            div()
                                .w(px(t::ROPE_MARGIN))
                                .flex_shrink_0()
                                .relative()
                                .child(
                                    div()
                                        .absolute()
                                        .top_0()
                                        .bottom_0()
                                        .right(px(10.))
                                        .w(px(1.))
                                        .bg(line(cx, t::LINE_DEFAULT)),
                                )
                                .child(
                                    div()
                                        .absolute()
                                        .top(px(6.))
                                        .right(px(8.5))
                                        .size(px(4.))
                                        .rounded_full()
                                        .bg(c(tk.danger)),
                                ),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .pl(px(12.))
                                .border_l_2()
                                .border_color(c(tk.danger))
                                .text_size(px(t::TEXT_SMALL))
                                .text_color(c(tk.danger))
                                .child(SharedString::from(shown(e))),
                        )
                        .into_any_element(),
                ),
                _ => None,
            })
            .collect();

        let starter = |id: &'static str, num: &'static str, text: SharedString| {
            div()
                .id(id)
                .role(gpui::Role::Button)
                .group(id)
                .cursor_pointer()
                .w_full()
                .flex()
                .flex_row()
                // 120px left margin: cord knot node + mono number
                .child(
                    div()
                        .w(px(t::ROPE_MARGIN))
                        .flex_shrink_0()
                        .relative()
                        .flex()
                        .justify_end()
                        .items_center()
                        .pr(px(20.))
                        // The knot node on the continuous cord
                        // Centred on the row, whatever its height: the knot sits level with its number.
                        .child(
                            div().absolute().top_0().bottom_0().right(px(8.)).flex().items_center().child(
                                div()
                                    .size(px(5.))
                                    .rounded_full()
                                    .bg(c(tk.text_muted))
                                    .group_hover(id, move |s| s.bg(c(tk.amber))),
                            ),
                        )
                        // The number in mono
                        .child(
                            div()
                                .font_family(mono(cx))
                                .text_size(px(t::TEXT_META))
                                .text_color(c(tk.text_faint))
                                .group_hover(id, move |s| s.text_color(c(tk.amber)))
                                .child(num),
                        ),
                )
                // 680px manuscript column: starter card
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .py(px(3.))
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .items_center()
                                .justify_between()
                                .px(px(14.))
                                .py(px(9.))
                                .rounded(px(t::RADIUS_CONTROL))
                                .border_1()
                                .border_color(line(cx, t::LINE_DEFAULT))
                                .bg(line(cx, t::FILL_FAINT))
                                .hover(move |s| s.bg(ca(tk.amber, 0.08)).border_color(ca(tk.amber, 0.4)))
                                .child(
                                    // Wraps inside the card; a long suggestion never runs past it on a narrow window.
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_size(px(t::TEXT_BODY))
                                        .text_color(c(tk.text_secondary))
                                        .group_hover(id, move |s| s.text_color(c(tk.text_primary)))
                                        .child(text),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .pl(px(8.))
                                        .font_family(mono(cx))
                                        .text_size(px(t::TEXT_META))
                                        .text_color(c(tk.text_faint))
                                        .group_hover(id, move |s| s.text_color(c(tk.amber)))
                                        .child("→"),
                                ),
                        ),
                )
        };
        let review_text = if dirty_count > 0 {
            SharedString::from(format!("Review the {dirty_count} uncommitted file{}", if dirty_count == 1 { "" } else { "s" }))
        } else {
            SharedString::from("Review the latest changes")
        };
        let explore = starter("starter-explore", "01", "Map how this project fits together".into()).on_click(cx.listener(|this, _, window, cx| {
            this.apply_starter("Map out the architecture, key modules, and main entry points of this repository.", false, window, cx);
        }));
        let review = starter("starter-review", "02", review_text).on_click(cx.listener(move |this, _, window, cx| {
            if dirty_count > 0 {
                this.request_review(false, window, cx);
            } else {
                this.apply_starter("Review the most recent changes in this repository for bugs, edge cases, and test coverage gaps.", false, window, cx);
            }
        }));
        let fix = starter("starter-fix", "03", "Run the checks and fix what fails".into()).on_click(cx.listener(|this, _, window, cx| {
            this.apply_starter("Run the project's test suite and build checks, diagnose any failures, and propose clean fixes.", false, window, cx);
        }));
        let open_canvas = starter("starter-canvas", "04", "See every thread at once  ⌘0".into()).on_click(cx.listener(|this, _, _, cx| {
            this.toggle_rack(cx);
        }));
        let open_sheet = starter(
            "starter-sheet",
            "05",
            // 02 asks the agent to review; this one opens the changes for you to read.
            SharedString::from("Read the changes yourself  ⌘D"),
        )
        .on_click(cx.listener(|this, _, _, cx| this.toggle_change_sheet(cx)));

        let startup_notes = (!notes.is_empty()).then(|| {
            let failed = notes.iter().filter(|n| n.contains("did not start") || n.contains("error")).count();
            let said = match failed {
                0 => format!("{} startup note{}", notes.len(), if notes.len() == 1 { "" } else { "s" }),
                f => format!("{} startup notes · {f} need a look", notes.len()),
            };
            let list: Vec<String> = notes.iter().map(|n| shown(n)).collect();
            div()
                .id("startup-notes")
                .w_full()
                .flex()
                .flex_row()
                .child(
                    div()
                        .w(px(t::ROPE_MARGIN))
                        .flex_shrink_0()
                        .relative()
                        .child(
                            div()
                                .absolute()
                                .top(px(8.))
                                .right(px(8.5))
                                .size(px(5.))
                                .rounded_full()
                                .bg(c(if failed > 0 { tk.attention } else { tk.text_muted })),
                        ),
                )
                .child(
                    div()
                        .id("startup-notes-label")
                        .flex_1()
                        .min_w_0()
                        .pt(px(4.))
                        .pb(px(8.))
                        .font_family(mono(cx))
                        .text_size(px(t::TEXT_META))
                        .text_color(c(if failed > 0 { tk.attention } else { tk.text_faint }))
                        .tooltip(ui::tip(SharedString::from(list.join("\n"))))
                        .child(SharedString::from(said)),
                )
                .into_any_element()
        });

        div()
            .id("empty-state-scroll")
            .size_full()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .items_center()
            .px(px(24.))
            .pt(px(48.))
            .pb(px(40.))
            .child(
                div()
                    .w_full()
                    .max_w(px(t::PAGE_WIDTH + t::ROPE_MARGIN))
                    .flex()
                    .flex_col()
                    .relative()
                    // The continuous vertical cord line spanning the manuscript page
                    .child(
                        div()
                            .absolute()
                            .left(px(t::ROPE_MARGIN - 11.))
                            .top(px(16.))
                            .bottom(px(32.))
                            .w(px(1.5))
                            .bg(ca(tk.amber, 0.45)),
                    )
                    // Top headline row with cord knot
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .child(
                                // 120px left margin: top anchor knot
                                div()
                                    .w(px(t::ROPE_MARGIN))
                                    .flex_shrink_0()
                                    .relative()
                                    .flex()
                                    .justify_end()
                                    .pr(px(20.))
                                    .child(
                                        div()
                                            .absolute()
                                            .top(px(10.))
                                            .right(px(7.5))
                                            .size(px(7.))
                                            .rounded_full()
                                            .bg(c(tk.amber)),
                                    ),
                            )
                            .child(
                                // 680px manuscript column
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(12.))
                                    .pb(px(20.))
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(8.))
                                            .font_family(mono(cx))
                                            .text_size(px(t::TEXT_META))
                                            .text_color(c(tk.text_faint))
                                            .child(ui::cordata_logo(18., cx))
                                            .child(SharedString::from(project)),
                                    )
                                    .child(
                                        div()
                                            .font_family(crate::theme::voice(cx))
                                            .text_size(px(t::TEXT_EMPTY))
                                            .line_height(relative(1.15))
                                            .text_color(c(tk.text_primary))
                                            .child("What should change?"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(t::TEXT_SMALL))
                                            .text_color(c(tk.text_muted))
                                            .child(SharedString::from(match self.check_command() {
                                                Some(check) => format!("Say it in your own words. Here, done means {check} passes; you decide at every gate."),
                                                None => "Say it in your own words; you decide at every gate.".to_owned(),
                                            })),
                                    ),
                            ),
                    )
                    // The 5 starters along the cord
                    .child(explore)
                    .child(review)
                    .child(fix)
                    .child(open_canvas)
                    // Offered only when there is something to review: a starter must lead somewhere.
                    .when(dirty_count > 0, |d| d.child(open_sheet))
                    .children(notices)
                    .children(startup_notes)
                    // The Next-Line Composer, seamlessly continuing the cord
                    .child(
                        div()
                            .pt(px(16.))
                            .children(menu)
                            .child(composer),
                    ),
            )
            .into_any_element()
    }
}
