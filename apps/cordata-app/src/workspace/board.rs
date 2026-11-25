//! The Board sheet (harness RFC M8c): one run as a team, beside the field. Lanes are cords; a step that needs you
//! sits in an ochre gap; the newest post hangs as mono marginalia; a scrubber replays the run, evenly or in time.
//!
//! The window decides nothing: `cordata-run board RUN [--upto N] --json` folds the run with the one reducer in
//! `harness-ui-model`, and this sheet draws it. A post's text is drawn as text, never as a button. Playback is
//! started by you and stops at the head; nothing moves on its own.

use std::path::Path;
use std::time::Duration;

use cordata_theme::tokens as t;
use gpui::{AnyElement, ClickEvent, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement, SharedString, StatefulInteractiveElement as _, Styled, div, px, relative};
use harness_ui_model::replay::{Pacing, pause};
use serde_json::Value;

use super::{DeskMode, Workspace};
use crate::theme::{amber, c, line, mono, tk, voice};

#[derive(Default)]
pub(crate) enum BoardState {
    #[default]
    Idle,
    Loading,
    Failed(String),
    Ready(Value),
}

pub(crate) struct BoardSheet {
    pub state: BoardState,
    pub run: Option<String>,
    pub upto: Option<u64>,
    pub pacing: Pacing,
    pub playing: bool,
    busy: bool,
    /// Bumped whenever playback stops or is stepped by hand: a timer from an older playback does nothing.
    generation: u64,
    /// The newest request made while a read was in flight, run when it ends.
    pending: Option<Option<u64>>,
}

impl BoardSheet {
    pub(super) fn stop(&mut self) {
        self.playing = false;
        self.generation += 1;
    }
}

impl Default for BoardSheet {
    fn default() -> Self {
        Self { state: BoardState::Idle, run: None, upto: None, pacing: Pacing::Even, playing: false, busy: false, generation: 0, pending: None }
    }
}

/// One lane, as the sheet draws it.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Cord {
    pub name: String,
    pub state: String,
    pub done: u64,
    pub total: u64,
    /// (step id, shown state) along the cord.
    pub knots: Vec<(String, String)>,
    /// The lane's newest post: (event seq, kind, first line).
    pub marginalia: Option<(u64, String, String)>,
}

fn s<'v>(v: &'v Value, key: &str) -> &'v str {
    v.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn n(v: &Value, key: &str) -> u64 {
    v.get(key).and_then(Value::as_u64).unwrap_or_default()
}

/// The cords of a board, in lane order.
pub(super) fn cords(board: &Value) -> Vec<Cord> {
    let steps: Vec<&Value> = board["steps"].as_array().into_iter().flatten().collect();
    let posts: Vec<&Value> = board["posts"].as_array().into_iter().flatten().collect();
    board["lanes"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|lane| {
            let ids: Vec<&str> = lane["steps"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            let knots = ids.iter().map(|id| (id.to_string(), steps.iter().find(|st| s(st, "step_id") == *id).map_or("unknown", |st| s(st, "shown")).to_owned())).collect();
            let marginalia = posts.iter().filter(|p| ids.contains(&s(p, "step"))).max_by_key(|p| n(p, "event_seq")).map(|p| (n(p, "event_seq"), s(p, "kind").to_owned(), s(p, "line").to_owned()));
            Cord { name: s(lane, "name").to_owned(), state: s(lane, "state").to_owned(), done: n(lane, "done"), total: n(lane, "total"), knots, marginalia }
        })
        .collect()
}

/// The next seq to show while playing, and how long to wait first: the next post after `at`, paced by the gap in
/// run time between the two (`None` at the head).
pub(super) fn next_beat(board: &Value, at: u64, pacing: Pacing) -> Option<(u64, f64)> {
    // The whole log's index: a board replayed to N holds no post after N.
    let posts: Vec<&Value> = board["post_index"].as_array().into_iter().flatten().collect();
    let next = posts.iter().filter(|p| n(p, "event_seq") > at).min_by_key(|p| n(p, "event_seq"))?;
    let last_ts = posts.iter().filter(|p| n(p, "event_seq") <= at).filter_map(|p| p["ts"].as_f64()).fold(None, |m: Option<f64>, t| Some(m.map_or(t, |m| m.max(t))));
    let gap = match (last_ts, next["ts"].as_f64()) {
        (Some(a), Some(b)) => b - a,
        _ => 0.0,
    };
    Some((n(next, "event_seq"), pause(pacing, gap)))
}

/// The whole log's last seq, whatever seq is shown.
fn total_seq(board: &Value) -> u64 {
    board.get("total_seq").and_then(Value::as_u64).unwrap_or_else(|| n(board, "head_seq"))
}

fn read_board(cwd: &Path, run: Option<String>, upto: Option<u64>) -> Result<Value, String> {
    let Some(bin) = super::agents::cordata_run() else { return Err("the board needs cordata-run: make tui-build".into()) };
    let call = |args: &[String]| -> Result<Value, String> {
        let out = harness_security::env::for_child(&mut std::process::Command::new(&bin)).args(args).current_dir(cwd).stdin(std::process::Stdio::null()).output().map_err(|e| format!("could not run cordata-run: {e}"))?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).lines().next().unwrap_or("cordata-run failed").to_owned());
        }
        serde_json::from_slice(&out.stdout).map_err(|e| format!("could not read cordata-run {}: {e}", args[0]))
    };
    let run = match run {
        Some(run) => run,
        None => {
            let project = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
            let status = call(&["status".into(), "--json".into()])?;
            cordata_view::runs::pick(&status, &project).into_iter().next().ok_or_else(|| "no run in this project".to_owned())?
        }
    };
    let mut args = vec!["board".to_owned(), run];
    if let Some(n) = upto {
        args.extend(["--upto".to_owned(), n.to_string()]);
    }
    args.push("--json".into());
    call(&args)
}

impl Workspace {
    pub(super) fn open_board(&mut self, cx: &mut Context<Self>) {
        self.desk_mode = DeskMode::Board;
        self.board.stop();
        self.load_board(None, cx);
    }

    /// Ask for the board at `upto` (`None`: live), off the UI thread; one read at a time.
    pub(super) fn load_board(&mut self, upto: Option<u64>, cx: &mut Context<Self>) {
        if self.board.busy {
            self.board.pending = Some(upto);
            return;
        }
        self.board.busy = true;
        self.board.upto = upto;
        if matches!(self.board.state, BoardState::Idle | BoardState::Failed(_)) {
            self.board.state = BoardState::Loading;
        }
        let (cwd, run) = (self.cwd.clone(), self.board.run.clone());
        cx.spawn(async move |this, cx| {
            let result = cx.background_executor().spawn(async move { read_board(&cwd, run, upto) }).await;
            let _ = this.update(cx, |this, cx| {
                this.board.busy = false;
                match result {
                    Ok(board) => {
                        this.board.run = board.get("run_id").and_then(Value::as_str).map(str::to_owned);
                        this.board.state = BoardState::Ready(board);
                    }
                    Err(why) => {
                        this.board.playing = false;
                        this.board.state = BoardState::Failed(why);
                    }
                }
                cx.notify();
                if let Some(next) = this.board.pending.take() {
                    this.load_board(next, cx);
                } else if this.board.playing {
                    this.play_next(cx);
                }
            });
        })
        .detach();
    }

    fn play_next(&mut self, cx: &mut Context<Self>) {
        let BoardState::Ready(board) = &self.board.state else { return };
        let at = self.board.upto.unwrap_or_else(|| total_seq(board));
        let generation = self.board.generation;
        let Some((next, wait)) = next_beat(board, at, self.board.pacing) else {
            self.board.playing = false;
            return;
        };
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs_f64(wait)).await;
            let _ = this.update(cx, |this, cx| {
                if this.board.playing && this.board.generation == generation && this.desk_mode == DeskMode::Board {
                    this.load_board(Some(next), cx);
                }
            });
        })
        .detach();
    }

    fn board_button(&self, id: &'static str, label: &'static str, cx: &mut Context<Self>, on: impl Fn(&mut Self, &mut Context<Self>) + 'static) -> AnyElement {
        let tk = tk(cx);
        div()
            .id(id)
            .px(px(8.))
            .py(px(2.))
            .rounded(px(4.))
            .border_1()
            .border_color(line(cx, 0.12))
            .font_family(mono(cx))
            .text_size(px(t::TEXT_META))
            .text_color(c(tk.text_secondary))
            .cursor_pointer()
            .child(SharedString::from(label))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| on(this, cx)))
            .into_any_element()
    }

    pub(super) fn board_sheet(&self, cx: &mut Context<Self>) -> AnyElement {
        let tk = tk(cx);
        let mut sheet = div().id("board-sheet").overflow_y_scroll().flex().flex_col().gap(px(14.)).p(px(24.)).size_full();
        let board = match &self.board.state {
            BoardState::Idle | BoardState::Loading => return sheet.child(div().font_family(mono(cx)).text_color(c(tk.text_muted)).child("reading the run…")).into_any_element(),
            BoardState::Failed(why) => return sheet.child(div().font_family(mono(cx)).text_color(c(tk.danger)).child(SharedString::from(format!("no board: {why}")))).into_any_element(),
            BoardState::Ready(board) => board,
        };
        let steps: Vec<&Value> = board["steps"].as_array().into_iter().flatten().collect();
        let done = steps.iter().filter(|st| s(st, "status") == "done").count();
        let attention: Vec<&Value> = board["attention"].as_array().into_iter().flatten().collect();
        let needs = attention.iter().filter(|a| s(a, "attention") == "blocked").count();
        let stalled = board["stalls"].as_array().map_or(0, Vec::len);
        sheet = sheet.child(
            div()
                .flex()
                .justify_between()
                .child(div().text_size(px(t::TEXT_TITLE)).font_weight(FontWeight::MEDIUM).text_color(c(tk.text_primary)).child(SharedString::from(format!("Board · {}", s(board, "run_id")))))
                .child(div().font_family(mono(cx)).text_size(px(t::TEXT_META)).text_color(c(tk.text_muted)).child(SharedString::from(format!("{done}/{} done · {needs} needs you · {stalled} stalled", steps.len())))),
        );
        for cord in cords(board) {
            let mut knots = div().flex().flex_1().items_center().gap(px(6.)).border_b_1().border_color(line(cx, 0.18)).pb(px(4.));
            for (id, shown) in &cord.knots {
                let knot = div().font_family(mono(cx)).text_size(px(t::TEXT_META)).px(px(6.)).child(SharedString::from(match shown.as_str() {
                    "done" => format!("● {id} ✓"),
                    "needs_you" => format!("{id} asks"),
                    "stalled" => format!("● {id} stalled"),
                    "failed" => format!("● {id} failed"),
                    "moving" => format!("● {id}"),
                    other => format!("○ {id} {}", other.replace('_', " ")),
                }));
                knots = knots.child(match shown.as_str() {
                    // The step that needs you sits in an ochre gap in the cord.
                    "needs_you" => knot.rounded(px(3.)).bg(amber(cx, t::AMBER_FILL_MID)).border_1().border_color(amber(cx, t::AMBER_BORDER_STRONG)).text_color(c(tk.amber)),
                    "stalled" | "failed" => knot.text_color(c(tk.danger)),
                    "done" => knot.text_color(c(tk.text_muted)),
                    _ => knot.text_color(c(tk.text_secondary)),
                });
            }
            let margin = cord.marginalia.map(|(seq, kind, text)| format!("#{seq} {kind} \u{201c}{text}\u{201d}")).unwrap_or_default();
            sheet = sheet.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .child(div().w(px(96.)).text_size(px(t::TEXT_UI)).text_color(c(tk.text_label)).child(SharedString::from(format!("{} {}/{}", cord.name, cord.done, cord.total))))
                    .child(knots)
                    .child(div().w(px(260.)).truncate().font_family(mono(cx)).text_size(px(t::TEXT_STATUS)).text_color(c(tk.text_faint)).child(SharedString::from(margin))),
            );
        }
        for item in attention.iter().filter(|a| s(a, "attention") == "blocked") {
            // The question in Charter, as the gate shows one; answering stays where it is (the thread's gate or `cordata resume`).
            sheet = sheet.child(div().font_family(voice(cx)).text_size(px(17.)).text_color(c(tk.text_body)).child(SharedString::from(s(item, "text").to_owned())));
        }
        let stalls: Vec<&Value> = board["stalls"].as_array().into_iter().flatten().collect();
        if !stalls.is_empty() {
            let mut stall_box = div().flex().flex_col().gap(px(4.)).pt(px(4.)).border_t_1().border_color(line(cx, 0.12));
            stall_box = stall_box.child(div().font_family(mono(cx)).text_size(px(t::TEXT_META)).text_color(c(tk.danger)).child("STALLS"));
            for st in stalls {
                let kind = s(st, "kind");
                let who = s(st, "step_id");
                let reason = s(st, "reason");
                let seq = st["evidence_seq"].as_u64().or_else(|| st["seq"].as_u64()).map(|n| format!(" #{n}")).unwrap_or_default();
                let line_text = if who.is_empty() { format!("{kind}{seq}: {reason}") } else { format!("{who} · {kind}{seq}: {reason}") };
                stall_box = stall_box.child(div().font_family(mono(cx)).text_size(px(t::TEXT_STATUS)).text_color(c(tk.danger)).child(SharedString::from(line_text)));
            }
            sheet = sheet.child(stall_box);
        }
        let members: Vec<&Value> = board["members"].as_array().into_iter().flatten().collect();
        if !members.is_empty() {
            let mut mem_box = div().flex().flex_col().gap(px(3.)).pt(px(4.)).border_t_1().border_color(line(cx, 0.12));
            mem_box = mem_box.child(div().font_family(mono(cx)).text_size(px(t::TEXT_META)).text_color(c(tk.text_muted)).child("MEMBERS"));
            for m in members {
                let id = s(m, "id");
                let role = s(m, "role");
                let cost = m["cost_usd"].as_f64().map(|v| format!(" · ${v:.3}")).unwrap_or_default();
                let tokens = m["tokens"].as_u64().filter(|&n| n > 0).map(|n| format!(" · {n} tok")).unwrap_or_default();
                mem_box = mem_box.child(
                    div().font_family(mono(cx)).text_size(px(t::TEXT_STATUS)).text_color(c(tk.text_secondary)).child(SharedString::from(format!("{id} ({role}){tokens}{cost}"))),
                );
            }
            sheet = sheet.child(mem_box);
        }
        let posts: Vec<&Value> = board["posts"].as_array().into_iter().flatten().collect();
        if !posts.is_empty() {
            let mut post_box = div().flex().flex_col().gap(px(3.)).pt(px(4.)).border_t_1().border_color(line(cx, 0.12));
            post_box = post_box.child(div().font_family(mono(cx)).text_size(px(t::TEXT_META)).text_color(c(tk.text_muted)).child("POSTS"));
            for p in posts.iter().rev().take(6).rev() {
                let seq = p["seq"].as_u64().unwrap_or(0);
                let kind = s(p, "kind");
                let text = s(p, "text");
                post_box = post_box.child(
                    div().truncate().font_family(mono(cx)).text_size(px(t::TEXT_STATUS)).text_color(c(tk.text_faint)).child(SharedString::from(format!("#{seq} {kind} {text}"))),
                );
            }
            sheet = sheet.child(post_box);
        }
        let head = total_seq(board).max(1);
        let at = self.board.upto.unwrap_or(head);
        let pacing = match self.board.pacing {
            Pacing::Even => "even",
            Pacing::Time => "time",
        };
        let scrub = div().flex_1().h(px(2.)).bg(line(cx, 0.15)).child(div().h(px(2.)).w(relative(at as f32 / head as f32)).bg(c(tk.amber)));
        sheet
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(self.board_button("board-back", "◀", cx, move |this, cx| {
                        this.board.stop();
                        this.load_board(Some(at.saturating_sub(1)), cx);
                    }))
                    .child(self.board_button("board-play", if self.board.playing { "▮▮" } else { "▶ play" }, cx, |this, cx| {
                        if this.board.playing {
                            this.board.stop();
                        } else {
                            this.board.playing = true;
                        }
                        if this.board.playing {
                            if this.board.upto.is_none() {
                                this.load_board(Some(0), cx);
                            } else {
                                this.play_next(cx);
                            }
                        }
                        cx.notify();
                    }))
                    .child(self.board_button("board-forward", "▶", cx, move |this, cx| {
                        this.board.stop();
                        // The end of the log is live again, never past it.
                        this.load_board(Some(at + 1).filter(|next| *next < head), cx);
                    }))
                    .child(scrub)
                    .child(div().font_family(mono(cx)).text_size(px(t::TEXT_META)).text_color(c(tk.text_muted)).child(SharedString::from(format!("#{at} of #{head} · {pacing}"))))
                    .child(self.board_button("board-pacing", "pacing", cx, |this, cx| {
                        this.board.pacing = if this.board.pacing == Pacing::Even { Pacing::Time } else { Pacing::Even };
                        cx.notify();
                    }))
                    .child(self.board_button("board-live", "Live", cx, |this, cx| {
                        this.board.stop();
                        this.load_board(None, cx);
                    })),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOLDEN: &str = include_str!("../../../cordata-run/tests/golden/board.json");

    fn golden() -> Value {
        serde_json::from_str(GOLDEN).unwrap()
    }

    #[test]
    fn lanes_become_cords_with_their_knots_and_newest_post() {
        let cords = cords(&golden());
        assert_eq!(cords.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["core", "remote", "lane 3"]);
        assert_eq!(cords[0].knots, [("s1".to_owned(), "done".to_owned()), ("s2".to_owned(), "unknown".to_owned())]);
        assert_eq!(cords[1].knots[0].1, "needs_you");
        assert_eq!(cords[0].marginalia.as_ref().map(|(seq, kind, text)| (*seq, kind.as_str(), text.as_str())), Some((7, "note", "[done] all good?")));
        assert_eq!((cords[0].done, cords[0].total), (1, 2));
    }

    #[test]
    fn playback_steps_post_by_post_paced_even_or_in_time() {
        let board = golden();
        assert_eq!(next_beat(&board, 0, Pacing::Even), Some((3, 1.4)));
        // From the brief (ts …11) to the first post that arrived with event 7 (ts …118): 107 s of run time.
        let (seq, wait) = next_beat(&board, 3, Pacing::Time).unwrap();
        assert_eq!(seq, 7);
        assert!((wait - 107.0 / 60.0).abs() < 1e-9, "{wait}");
        assert_eq!(next_beat(&board, 11, Pacing::Even), None, "the head ends playback");
    }
}
