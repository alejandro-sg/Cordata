//! The run board (Ctrl+B; harness RFC M8c): one run as a team, as `cordata board RUN --json` prints it. The board is
//! the reducer's output (`harness-ui-model`); this overlay only draws it and asks for another seq. A post's text is
//! drawn as text, never as a key or a button.
//!
//! Keys: ←/→ one event back or forward (replay), [ ] the previous or next post, r replay from the start, l live,
//! Esc or q close. While live (not replaying) it reads the run again every [`REFRESH`].

use cordata_view::key::{KeyCode, KeyEvent, KeyModifiers, MouseEvent};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use serde_json::Value;

use super::{Kind, Outcome, chrome, dim, put};
use crate::app::{App, Effect};
use crate::ui::text::truncate;

enum State {
    Loading,
    Failed(String),
    Ready(Value),
}

/// How often a live board reads its run again.
pub const REFRESH: std::time::Duration = std::time::Duration::from_secs(3);

pub struct Board {
    state: State,
    run: Option<String>,
    upto: Option<u64>,
    /// When the last answer came back, and whether one is being read now.
    fetched_at: Option<std::time::Instant>,
    reading: bool,
}

fn s<'v>(v: &'v Value, key: &str) -> &'v str {
    v.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn n(v: &Value, key: &str) -> u64 {
    v.get(key).and_then(Value::as_u64).unwrap_or_default()
}

fn words(shown: &str) -> &str {
    match shown {
        "needs_you" => "needs you",
        "waiting_on" => "waiting on",
        "not_started" => "not started",
        other => other,
    }
}

fn shown_style(shown: &str) -> Style {
    match shown {
        "needs_you" => Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        "stalled" | "failed" => Style::new().fg(Color::Red),
        "moving" => Style::new().fg(Color::Cyan),
        "done" => Style::new().fg(Color::Green),
        _ => dim(),
    }
}

impl Board {
    pub fn loading() -> Self {
        Self { state: State::Loading, run: None, upto: None, fetched_at: None, reading: true }
    }

    /// A board came back for `upto`; one for a seq no longer asked for is dropped (answers can arrive out of order).
    pub fn loaded(&mut self, upto: Option<u64>, outcome: &crate::shell::Outcome) {
        if upto == self.upto {
            self.load(outcome);
        }
    }

    /// `cordata board --json` has come back.
    pub fn load(&mut self, outcome: &crate::shell::Outcome) {
        (self.fetched_at, self.reading) = (Some(std::time::Instant::now()), false);
        // A live re-read that fails keeps the board it had; the next one tries again.
        if matches!(self.state, State::Ready(_)) && self.upto.is_none() && (outcome.timed_out || outcome.code != Some(0)) {
            return;
        }
        if outcome.timed_out {
            self.state = State::Failed("cordata board timed out".into());
            return;
        }
        if outcome.code.is_some_and(|code| code != 0) {
            let why: String = outcome.output.trim().lines().take(2).collect::<Vec<_>>().join(" · ");
            self.state = State::Failed(if why.is_empty() { "no run in this project".into() } else { why });
            return;
        }
        match serde_json::from_str::<Value>(outcome.output.trim()) {
            Ok(board) if board.get("run_id").is_some() => {
                self.run = Some(s(&board, "run_id").to_owned());
                self.state = State::Ready(board);
            }
            _ => self.state = State::Failed("the board did not read".into()),
        }
    }

    /// The whole log's last seq (`total_seq`), whatever seq is shown.
    fn total(&self) -> u64 {
        match &self.state {
            State::Ready(b) => b.get("total_seq").and_then(Value::as_u64).unwrap_or_else(|| n(b, "head_seq")),
            _ => 0,
        }
    }

    /// The event seq of every post in the whole log (`post_index`), so stepping works from any replay.
    fn post_seqs(&self) -> Vec<u64> {
        match &self.state {
            State::Ready(b) => b["post_index"].as_array().into_iter().flatten().map(|p| n(p, "event_seq")).collect(),
            _ => Vec::new(),
        }
    }

    /// While live, ask for the run again once the last read is [`REFRESH`] old; a replay stays where it is.
    pub fn tick(&mut self) -> Option<Effect> {
        if self.reading || self.upto.is_some() || self.fetched_at.is_none_or(|at| at.elapsed() < REFRESH) {
            return None;
        }
        self.reading = true;
        Some(Effect::Board { run: self.run.clone(), upto: None })
    }

    fn ask(&mut self, upto: Option<u64>) -> Outcome {
        (self.upto, self.reading) = (upto, true);
        Outcome { close: false, effect: Some(Effect::Board { run: self.run.clone(), upto }), open: None }
    }

    pub fn on_key(&mut self, _app: &mut App, key: KeyEvent) -> Outcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let total = self.total();
        let at = self.upto.unwrap_or(total);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => Outcome::close(None),
            KeyCode::Char('c' | 'b') if ctrl => Outcome::close(None),
            KeyCode::Char('k') if ctrl => Outcome::switch(Kind::Palette),
            KeyCode::Char('l') => self.ask(None),
            KeyCode::Char('r') => self.ask(Some(0)),
            KeyCode::Left => self.ask(Some(at.saturating_sub(1))),
            // Forward to the end of what is recorded is live again.
            KeyCode::Right if self.upto.is_some() => self.ask(Some(at + 1).filter(|next| *next < total)),
            KeyCode::Char('[') => {
                let back = self.post_seqs().into_iter().filter(|s| *s < at).max().unwrap_or(0);
                self.ask(Some(back))
            }
            KeyCode::Char(']') if self.upto.is_some() => match self.post_seqs().into_iter().find(|s| *s > at) {
                Some(next) => self.ask(Some(next)),
                None => self.ask(None),
            },
            _ => Outcome::stay(),
        }
    }

    pub fn on_mouse(&mut self, _app: &mut App, _mouse: MouseEvent) -> Outcome {
        Outcome::stay()
    }

    pub fn render(&mut self, app: &App, buffer: &mut Buffer, area: Rect) {
        let body = chrome(buffer, area, app, "BOARD", "←→ event · [ ] post · r replay · l live · Ctrl+K deck · Esc close");
        let board = match &self.state {
            State::Loading => return put(buffer, body.x + 2, body.y + 1, vec![Span::styled("reading the run…", dim())], body.width),
            State::Failed(why) => return put(buffer, body.x + 2, body.y + 1, vec![Span::styled(format!("no board: {why}"), Style::new().fg(Color::Red))], body.width),
            State::Ready(b) => b,
        };
        let width = body.width.saturating_sub(4) as usize;
        let mut lines: Vec<Vec<Span<'static>>> = Vec::new();
        let steps: Vec<&Value> = board["steps"].as_array().into_iter().flatten().collect();
        let done = steps.iter().filter(|st| s(st, "status") == "done").count();
        let attention: Vec<&Value> = board["attention"].as_array().into_iter().flatten().collect();
        let needs = attention.iter().filter(|a| s(a, "attention") == "blocked").count();
        let mode = match self.upto {
            Some(n) => format!("replay #{n}"),
            None => "live".into(),
        };
        lines.push(vec![Span::styled(
            format!(
                "run {} · {done}/{} steps done · {needs} needs you · {} stalled · {} lanes · head #{} · {mode}",
                s(board, "run_id"),
                steps.len(),
                board["stalls"].as_array().map_or(0, Vec::len),
                board["lanes"].as_array().map_or(0, Vec::len),
                n(board, "head_seq")
            ),
            Style::new().add_modifier(Modifier::BOLD),
        )]);
        for (title, kind, style) in [("NEEDS YOU", "blocked", shown_style("needs_you")), ("STALLED", "escalated", shown_style("stalled"))] {
            let items: Vec<&&Value> = attention.iter().filter(|a| s(a, "attention") == kind).collect();
            if items.is_empty() {
                continue;
            }
            lines.push(vec![]);
            lines.push(vec![Span::styled(title, style)]);
            for a in items {
                let seq = a.get("seq").and_then(Value::as_u64).map(|q| format!("  #{q}")).unwrap_or_default();
                lines.push(vec![Span::raw(format!("  {}", truncate(s(a, "text"), width.saturating_sub(10)))), Span::styled(seq, dim())]);
                if kind == "blocked" {
                    lines.push(vec![Span::styled(format!("    answer: cordata answer {} \"…\"", s(board, "run_id")), dim())]);
                }
            }
        }
        lines.push(vec![]);
        lines.push(vec![Span::styled("LANES", dim())]);
        for lane in board["lanes"].as_array().into_iter().flatten() {
            let mut row = vec![Span::raw(format!("  {:<12} {}/{}  ", truncate(s(lane, "name"), 12), n(lane, "done"), n(lane, "total"))), Span::styled(format!("{:<11}", words(s(lane, "state"))), shown_style(s(lane, "state")))];
            for (i, id) in lane["steps"].as_array().into_iter().flatten().filter_map(Value::as_str).enumerate() {
                let shown = steps.iter().find(|st| s(st, "step_id") == id).map_or("unknown", |st| s(st, "shown"));
                row.push(Span::styled(if i == 0 { "  ".into() } else { " → ".to_owned() }, dim()));
                row.push(Span::styled(format!("{id} {}", words(shown)), shown_style(shown)));
            }
            lines.push(row);
        }
        let members: Vec<&&Value> = steps.iter().filter(|st| st.get("worker").is_some_and(|w| !w.is_null())).collect();
        if !members.is_empty() {
            lines.push(vec![]);
            lines.push(vec![Span::styled("MEMBERS", dim())]);
            for st in members {
                let sign = st.get("last_sign").filter(|v| !v.is_null()).map(|l| format!("last #{} {}", n(l, "seq"), s(l, "what"))).unwrap_or_default();
                let cost = st.get("cost_usd").and_then(Value::as_f64).unwrap_or_default();
                lines.push(vec![Span::raw(format!(
                    "  {:<4} {:<22} {}k in · {}k out · ${cost:.2}   ",
                    s(st, "step_id"),
                    truncate(s(st, "worker"), 22),
                    st["tokens_in"].as_i64().unwrap_or(0) / 1000,
                    st["tokens_out"].as_i64().unwrap_or(0) / 1000
                )), Span::styled(sign, dim())]);
            }
        }
        let posts: Vec<&Value> = board["posts"].as_array().into_iter().flatten().collect();
        if !posts.is_empty() {
            lines.push(vec![]);
            lines.push(vec![Span::styled("POSTS", dim())]);
            let room = (body.height as usize).saturating_sub(lines.len() + 1).max(1);
            for p in posts.iter().rev().take(room).rev() {
                let to = p.get("to").and_then(Value::as_str).map(|t| format!(" → {t}")).unwrap_or_default();
                let mine = if p["to_person"].as_bool() == Some(true) { " (to you)" } else { "" };
                lines.push(vec![
                    Span::styled(format!("  #{:<4} ", n(p, "event_seq")), dim()),
                    Span::raw(format!("{:<4} {:<11}{to}{mine}  ", s(p, "step"), s(p, "kind"))),
                    Span::raw(truncate(s(p, "line"), width.saturating_sub(30))),
                ]);
            }
        }
        for (i, spans) in lines.into_iter().take(body.height as usize).enumerate() {
            put(buffer, body.x + 2, body.y + i as u16, spans, body.width.saturating_sub(2));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay::testing::{app, key, text};

    const GOLDEN: &str = include_str!("../../../cordata-run/tests/golden/board.json");

    fn loaded() -> Board {
        let mut board = Board::loading();
        board.load(&crate::shell::Outcome { output: GOLDEN.into(), code: Some(0), timed_out: false, cut: false });
        board
    }

    fn screen(board: &mut Board) -> String {
        let app = app();
        let area = Rect::new(0, 0, 120, 40);
        let mut buffer = Buffer::empty(area);
        board.render(&app, &mut buffer, area);
        text(&buffer)
    }

    #[test]
    fn the_board_draws_lanes_attention_members_and_posts() {
        let shown = screen(&mut loaded());
        for want in ["run r-board · 1/4 steps done · 1 needs you", "NEEDS YOU", "s3 asks: keep the old field name?", "answer: cordata answer r-board \"…\"", "LANES", "core", "s1 done → s2 unknown", "remote", "MEMBERS", "POSTS", "[done] all good?", "(to you)"] {
            assert!(shown.contains(want), "{want}:\n{shown}");
        }
        let lower = shown.to_lowercase();
        for word in ["swarm", "hive", "bee", "coordinator"] {
            assert!(!lower.contains(word), "{word}");
        }
    }

    #[test]
    fn keys_ask_for_another_seq_and_never_act_on_a_post() {
        let mut board = loaded();
        let mut app = app();
        let seq = |o: Outcome| match o.effect {
            Some(Effect::Board { run, upto }) => (run, upto),
            _ => panic!("expected a board request"),
        };
        assert_eq!(seq(board.on_key(&mut app, key(KeyCode::Left))), (Some("r-board".into()), Some(11)));
        assert_eq!(seq(board.on_key(&mut app, key(KeyCode::Char('[')))), (Some("r-board".into()), Some(7)), "the previous post");
        assert_eq!(seq(board.on_key(&mut app, key(KeyCode::Char(']')))), (Some("r-board".into()), Some(11)), "the next post");
        assert_eq!(seq(board.on_key(&mut app, key(KeyCode::Char('r')))).1, Some(0));
        assert_eq!(seq(board.on_key(&mut app, key(KeyCode::Char('l')))).1, None);
        assert!(board.on_key(&mut app, key(KeyCode::Right)).effect.is_none(), "live has nothing ahead");
        assert!(board.on_key(&mut app, key(KeyCode::Char('a'))).effect.is_none(), "no key answers or acts from the board");
        assert!(board.on_key(&mut app, key(KeyCode::Esc)).close);
    }

    /// The golden board as `cordata board --upto N` prints it: the reducer's view at N, the whole log's index.
    fn at(n: u64) -> crate::shell::Outcome {
        let mut v: Value = serde_json::from_str(GOLDEN).unwrap();
        v["head_seq"] = n.into();
        let posts: Vec<Value> = v["posts"].as_array().unwrap().iter().filter(|p| p["event_seq"].as_u64() <= Some(n)).cloned().collect();
        v["posts"] = Value::Array(posts);
        crate::shell::Outcome { output: v.to_string(), code: Some(0), timed_out: false, cut: false }
    }

    /// Review finding: stepping from a replay must use the whole log's index, not the replayed board's posts, and an
    /// answer for a seq no longer asked for is dropped.
    #[test]
    fn replay_steps_by_the_whole_logs_index_and_drops_stale_answers() {
        let mut board = loaded();
        let mut app = app();
        let upto = |o: Outcome| match o.effect {
            Some(Effect::Board { upto, .. }) => upto,
            _ => panic!("expected a board request"),
        };
        assert_eq!(upto(board.on_key(&mut app, key(KeyCode::Char('r')))), Some(0));
        board.loaded(Some(0), &at(0));
        assert_eq!(upto(board.on_key(&mut app, key(KeyCode::Char(']')))), Some(3), "the brief, though the board at 0 has no post");
        board.loaded(Some(3), &at(3));
        assert_eq!(upto(board.on_key(&mut app, key(KeyCode::Char(']')))), Some(7));
        board.loaded(Some(5), &at(5));
        assert!(screen(&mut board).contains("replay #7") && !screen(&mut board).contains("head #5"), "a late answer for #5 is dropped");
        board.loaded(Some(7), &at(7));
        assert_eq!(upto(board.on_key(&mut app, key(KeyCode::Right))), Some(8));
        board.loaded(Some(8), &at(8));
        for _ in 0..4 {
            let next = upto(board.on_key(&mut app, key(KeyCode::Right)));
            board.loaded(next, &at(next.unwrap_or(12)));
        }
        assert_eq!(board.upto, None, "forward reaches the end and is live again, never past it");
    }

    /// A live board reads its run again on its own; a replay does not, and a failed re-read keeps the board.
    #[test]
    fn a_live_board_refreshes_and_a_replay_holds() {
        let mut board = loaded();
        assert!(board.tick().is_none(), "just read");
        board.fetched_at = Some(std::time::Instant::now() - REFRESH);
        assert!(matches!(board.tick(), Some(Effect::Board { upto: None, .. })));
        assert!(board.tick().is_none(), "one read at a time");
        board.load(&crate::shell::Outcome { output: "timed out".into(), code: None, timed_out: true, cut: false });
        assert!(screen(&mut board).contains("NEEDS YOU"), "the board stays");
        let mut app = app();
        board.on_key(&mut app, key(KeyCode::Char('r')));
        board.loaded(Some(0), &at(0));
        board.fetched_at = Some(std::time::Instant::now() - REFRESH);
        assert!(board.tick().is_none(), "a replay holds");
    }

    #[test]
    fn a_failed_board_says_why() {
        let mut board = Board::loading();
        board.load(&crate::shell::Outcome { output: "no run r-x".into(), code: Some(2), timed_out: false, cut: false });
        assert!(screen(&mut board).contains("no board: no run r-x"));
    }
}
