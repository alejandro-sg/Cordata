//! The command palette (⌘K): the open threads and every window command, filtered fuzzily as you type; ↑/↓ move, ↵
//! runs, esc closes. Unfiltered it reads in groups under quiet headings. The `/` menu in the composer stays for the
//! harness's slash commands.

use cordata_theme::tokens as t;
use gpui::prelude::FluentBuilder as _;
use gpui::{AnyElement, Context, InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement, SharedString, StatefulInteractiveElement as _, Styled, Window, div, px, relative};
use gpui_component::input::Input;

use super::{DockTab, Overlay, Workspace};
use crate::theme::{c, line, mono, tk};
use crate::ui;

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    NewConversation,
    ToggleSidebar,
    TogglePanel,
    OpenTerminal,
    Tab(DockTab),
    SwitchProject,
    OpenFolder,
    Settings,
    StopRun,
    Attach,
    Worktree,
    SwitchWorktree(std::path::PathBuf),
    Review(bool),
    ToggleChangeSheet,
    ToggleRack,
    ShowBoard,
    OpenAgentsSettings,
    /// Show the open thread at this index.
    Thread(usize),
}

/// `⌘1`…`⌘9`: the first nine threads' keys.
const THREAD_KEYS: [&str; 9] = ["⌘1", "⌘2", "⌘3", "⌘4", "⌘5", "⌘6", "⌘7", "⌘8", "⌘9"];

#[derive(Debug, Clone)]
pub struct Item {
    pub group: &'static str,
    pub label: String,
    pub shortcut: &'static str,
    pub action: Action,
}

/// A subsequence match of `query` in `text` (case-insensitive), scored: consecutive letters and letters at word
/// starts count more, an earlier first match more. `None` when the letters are not all there in order.
pub fn fuzzy_score(query: &str, text: &str) -> Option<i32> {
    let query: Vec<char> = query.trim().to_lowercase().chars().filter(|c| !c.is_whitespace()).collect();
    if query.is_empty() {
        return Some(0);
    }
    let chars: Vec<char> = text.to_lowercase().chars().collect();
    let mut score = 0i32;
    let mut qi = 0usize;
    let mut last: Option<usize> = None;
    let mut first: Option<usize> = None;
    for (i, &ch) in chars.iter().enumerate() {
        if qi < query.len() && ch == query[qi] {
            first.get_or_insert(i);
            let at_word = i == 0 || !chars[i - 1].is_alphanumeric();
            score += 1 + if at_word { 6 } else { 0 } + if last == Some(i.wrapping_sub(1)) { 4 } else { 0 };
            last = Some(i);
            qi += 1;
        }
    }
    (qi == query.len()).then(|| score - first.unwrap_or(0) as i32 / 4)
}

impl Workspace {
    fn palette_items(&self, cx: &gpui::App) -> Vec<Item> {
        // The open threads first: the rail's search (⌘K) promises them.
        let mut items: Vec<Item> = self
            .sessions
            .iter()
            .enumerate()
            .map(|(index, entity)| Item {
                group: "Threads",
                label: cordata_view::shown(&entity.read(cx).view.title()),
                shortcut: THREAD_KEYS.get(index).copied().unwrap_or(""),
                action: Action::Thread(index),
            })
            .collect();
        items.extend([
            Item { group: "Conversation", label: "New conversation".into(), shortcut: "⌘N", action: Action::NewConversation },
            Item { group: "Conversation", label: "New conversation in a worktree…".into(), shortcut: "", action: Action::Worktree },
            Item { group: "Conversation", label: "Attach files…".into(), shortcut: "⇧⌘A", action: Action::Attach },
            Item { group: "Conversation", label: "Stop the run".into(), shortcut: "esc esc", action: Action::StopRun },
            Item { group: "Panels", label: "Toggle side panel".into(), shortcut: "⌘\\", action: Action::TogglePanel },
            Item { group: "Panels", label: "Show or hide project sidebar".into(), shortcut: "⌘B", action: Action::ToggleSidebar },
            Item { group: "Panels", label: "Files".into(), shortcut: "⌘P", action: Action::Tab(DockTab::Files) },
            Item { group: "Panels", label: "Editor".into(), shortcut: "⌘⌥3", action: Action::Tab(DockTab::Editor) },
            Item { group: "Panels", label: "Review changes".into(), shortcut: "⌘⌥4", action: Action::Tab(DockTab::Review) },
            Item { group: "Panels", label: "Open terminal".into(), shortcut: "⌃`", action: Action::OpenTerminal },
            Item { group: "Project", label: "Review uncommitted changes".into(), shortcut: "", action: Action::Review(false) },
            Item { group: "Project", label: "Review this branch".into(), shortcut: "", action: Action::Review(true) },
            Item { group: "Project", label: "Commit, push, pull request…".into(), shortcut: "", action: Action::Tab(DockTab::Review) },
            Item { group: "Project", label: "Switch project…".into(), shortcut: "⌘O", action: Action::SwitchProject },
            Item { group: "Project", label: "Open folder…".into(), shortcut: "", action: Action::OpenFolder },
            Item { group: "Desk", label: "Change sheet / Transcript".into(), shortcut: "⌘D", action: Action::ToggleChangeSheet },
            Item { group: "Desk", label: "Every thread at once".into(), shortcut: "⌘0", action: Action::ToggleRack },
            Item { group: "Desk", label: "Run board: the newest run as lanes".into(), shortcut: "⇧⌘B", action: Action::ShowBoard },
            Item { group: "App", label: "Agents & delegation…".into(), shortcut: "", action: Action::OpenAgentsSettings },
            Item { group: "App", label: "Settings".into(), shortcut: "⌘,", action: Action::Settings },
        ]);
        for wt in &self.git.worktrees {
            if !wt.is_current {
                let agent = wt.agent_label.as_deref().unwrap_or(if wt.is_main { "Main repo" } else { "Worktree" });
                let branch = wt.branch.as_deref().unwrap_or("HEAD");
                items.push(Item {
                    group: "Worktrees",
                    label: format!("Switch to {agent} worktree: {} ({branch})", wt.name),
                    shortcut: "",
                    action: Action::SwitchWorktree(wt.path.clone()),
                });
            }
        }
        items
    }

    /// The items for the current query, best first (ties keep their order).
    pub(super) fn palette_matches(&self, cx: &gpui::App) -> Vec<Item> {
        let query = self.palette_input.read(cx).value().to_string();
        let mut scored: Vec<(i32, usize, Item)> = self.palette_items(cx).into_iter().enumerate().filter_map(|(i, item)| fuzzy_score(&query, &item.label).map(|s| (s, i, item))).collect();
        if !query.trim().is_empty() {
            scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        }
        scored.into_iter().map(|(_, _, item)| item).collect()
    }

    pub(super) fn run_palette(&mut self, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        self.close_overlay(Overlay::Palette, window, cx);
        match action {
            Action::NewConversation => self.new_session(&super::NewSession, window, cx),
            Action::ToggleSidebar => self.toggle_sidebar(&super::ToggleSidebar, window, cx),
            Action::TogglePanel => self.toggle_panel(&super::TogglePanel, window, cx),
            Action::OpenTerminal => self.toggle_terminal(&super::ToggleTerminal, window, cx),
            Action::Tab(tab) => {
                self.set_panel(true, cx);
                self.switch_dock(tab, cx);
            }
            Action::SwitchProject => self.open_overlay(Overlay::Picker, window, cx),
            Action::OpenFolder => self.choose_folder(window, cx),
            Action::Settings => self.open_overlay(Overlay::Settings, window, cx),
            Action::StopRun => self.session.update(cx, |s, cx| s.cancel(cx)),
            Action::Attach => self.choose_attachments(window, cx),
            Action::Worktree => self.begin_worktree(window, cx),
            Action::SwitchWorktree(path) => self.switch_project(path, window, cx),
            Action::Review(branch) => self.request_review(branch, window, cx),
            Action::ToggleChangeSheet => self.toggle_change_sheet(cx),
            Action::ToggleRack => self.toggle_rack(cx),
            Action::ShowBoard => self.open_board(cx),
            Action::OpenAgentsSettings => {
                self.settings_section = super::settings_modal::Section::Agents;
                self.on_settings_section(cx);
                self.open_overlay(Overlay::Settings, window, cx);
            }
            Action::Thread(index) => {
                if let Some(entity) = self.sessions.get(index).cloned() {
                    if self.desk_mode == super::DeskMode::Rack {
                        self.desk_mode = super::DeskMode::Transcript;
                    }
                    self.show(entity, cx);
                }
            }
        }
    }

    pub(super) fn palette_keys(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let count = self.palette_matches(cx).len();
        match event.keystroke.key.as_str() {
            "down" => self.palette_ix = if count == 0 { 0 } else { (self.palette_ix + 1) % count },
            "up" => self.palette_ix = if count == 0 { 0 } else { (self.palette_ix + count - 1) % count },
            "enter" => {
                if let Some(item) = self.palette_matches(cx).into_iter().nth(self.palette_ix) {
                    self.run_palette(item.action, window, cx);
                }
            }
            "escape" => self.close_overlay(Overlay::Palette, window, cx),
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    pub(super) fn palette(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let tk = tk(cx);
        let items = self.palette_matches(cx);
        let selected = self.palette_ix.min(items.len().saturating_sub(1));
        // With nothing typed the list reads in groups under quiet headings; a query is one list, best first.
        let grouped = self.palette_input.read(cx).value().trim().is_empty();
        let mut rows: Vec<AnyElement> = Vec::with_capacity(items.len() + 6);
        let mut last_group = "";
        for (index, item) in items.into_iter().enumerate() {
            if grouped && item.group != last_group {
                last_group = item.group;
                rows.push(div().px(px(10.)).pt(px(if index == 0 { 4. } else { 12. })).pb(px(4.)).child(ui::quiet_label(item.group, cx)).into_any_element());
            }
            let action = item.action.clone();
            let is_selected = index == selected;
            rows.push(
                ui::row(("palette-row", index), is_selected, cx)
                    .h(px(32.))
                    .role(gpui::Role::ListBoxOption)
                    .aria_selected(is_selected)
                    .on_click(cx.listener(move |this, _, window, cx| this.run_palette(action.clone(), window, cx)))
                    .child(div().flex_1().min_w_0().truncate().text_size(px(t::TEXT_UI)).text_color(c(if is_selected { tk.text_primary } else { tk.text_secondary })).child(SharedString::from(item.label)))
                    .when(!item.shortcut.is_empty(), |r| r.child(ui::meta(item.shortcut, cx)))
                    .into_any_element(),
            );
        }
        let empty = rows.is_empty();
        let top = window.viewport_size().height.as_f32() * t::PALETTE_TOP_VH;
        div()
            .absolute()
            .top(px(top))
            .left_0()
            .right_0()
            .flex()
            .justify_center()
            .child(
                div()
                    .id("palette")
                    .role(gpui::Role::Dialog)
                    .aria_label("Command palette")
                    .key_context("Palette")
                    .capture_key_down(cx.listener(Self::palette_keys))
                    .on_mouse_down_out(cx.listener(|this, _, window, cx| this.close_overlay(Overlay::Palette, window, cx)))
                    .w(px(t::PALETTE_W))
                    .max_w(relative(0.9))
                    .flex()
                    .flex_col()
                    .rounded(px(t::RADIUS_POPOVER))
                    .bg(crate::theme::c(crate::theme::tk(cx).bg_input))
                    .border_1()
                    .border_color(line(cx, t::LINE_CONTROL_STRONG))
                    .shadow(crate::theme::modal_shadow(cx))
                    // The query line is the composer's form: the signal `›`, then your words. No keycap: esc closes.
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .h(px(48.))
                            .px(px(16.))
                            .border_b_1()
                            .border_color(line(cx, t::LINE_SUBTLE))
                            .child(div().w(px(12.)).mr(px(10.)).flex_shrink_0().font_family(mono(cx)).text_size(px(t::TEXT_BODY + 3.)).text_color(c(tk.amber)).child("›"))
                            .child(div().flex_1().text_size(px(t::TEXT_BODY)).child(Input::new(&self.palette_input).appearance(false))),
                    )
                    .child(
                        div()
                            .id("palette-list")
                            .role(gpui::Role::ListBox)
                            .max_h(px(400.))
                            .overflow_y_scroll()
                            .p(px(6.))
                            .children(rows)
                            .when(empty, |list| list.child(div().px(px(10.)).py(px(12.)).text_size(px(t::TEXT_UI)).text_color(c(tk.text_muted)).child("No matching command or thread."))),
                    ),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::fuzzy_score;

    #[test]
    fn fuzzy_matches_in_order_and_prefers_word_starts() {
        assert!(fuzzy_score("tsp", "Toggle side panel").is_some());
        assert!(fuzzy_score("pst", "Toggle side panel").is_none());
        assert!(fuzzy_score("", "anything").is_some());
        let word = fuzzy_score("set", "Settings").unwrap();
        let scattered = fuzzy_score("set", "Reset the test").unwrap();
        assert!(word > scattered, "{word} > {scattered}");
        assert!(fuzzy_score("NEW", "New conversation").is_some(), "case-insensitive");
    }
}
