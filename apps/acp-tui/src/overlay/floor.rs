//! The supervisor floor (F2; shunt milestone S10): what needs the person, and how much each quota pool has left.
//!
//! Chat stays in the terminal scrollback. This overlay draws the existing attention ranks (chat sessions and
//! orchestrator runs, one queue) beside the pool rows of `cordata status --json --live`, which reads `agy usage` and
//! the Ollama balance first. A pool with no limit and no provider reading is unreported, except `ollama_local`, which
//! has no cap. A stored `0` with no limit is never drawn as empty or full.
//!
//! Keys: Tab or ←→ pane, ↑↓ select, Enter open (a session, a run's board, a pool's detail), r refresh, Esc close.
//! The mouse hovers, clicks to select, clicks again to open, and the wheel moves the selection. The floor refreshes
//! itself every [`REFRESH`] while open; what changed since the last read flashes once.

use std::collections::{BTreeSet, HashMap};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cordata_view::app::{SwitchTarget, TabState};
use cordata_view::key::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use harness_ui_model::attention::{self, Item, Link};
use harness_ui_model::{Attention, Place};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use serde_json::Value;

use super::{Kind, Outcome, chrome, contains, dim, panel, put};
use crate::app::{App, Effect};
use crate::ui::text::{display_width, truncate};

/// How often an open floor reads the runs again (the pools' live read is at most once a minute; `status_json`).
pub const REFRESH: Duration = Duration::from_secs(5);
/// How long a change stays lit after a read.
const FLASH: Duration = Duration::from_millis(2400);
/// An open run that has not moved for this long is drawn as quiet rather than working.
const QUIET: f64 = 6.0 * 3600.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Pane {
    Attention,
    Pools,
}

#[derive(Clone, Debug, PartialEq)]
enum Target {
    Session(usize),
    Run(String),
}

struct AttnRow {
    key: String,
    label: String,
    word: String,
    detail: String,
    attention: Attention,
    target: Target,
    /// A run still open but silent for this many seconds: shown as quiet, not as working.
    quiet: Option<f64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hit {
    Attention(usize),
    Pool(usize),
}

pub struct Floor {
    data: Option<Value>,
    error: Option<String>,
    loading: bool,
    fetched_at: Option<Instant>,
    pane: Pane,
    attn_sel: usize,
    pool_sel: usize,
    hover: Option<Hit>,
    expanded: BTreeSet<String>,
    /// What changed at the last read, by row key, with the change in percent points (0 for "new" or "moved").
    flashes: HashMap<String, (Instant, f64)>,
    last_attention: HashMap<String, Attention>,
    hits: Vec<(Rect, Hit)>,
    refresh_every: Duration,
    /// What the shunt ledger gained at the last read.
    shunt_moved: Option<(Instant, super::shunt_card::Moved)>,
}

impl Floor {
    pub fn loading() -> Self {
        Self {
            data: None,
            error: None,
            loading: true,
            fetched_at: None,
            pane: Pane::Attention,
            attn_sel: 0,
            pool_sel: 0,
            hover: None,
            expanded: BTreeSet::new(),
            flashes: HashMap::new(),
            last_attention: HashMap::new(),
            hits: Vec::new(),
            refresh_every: REFRESH,
            shunt_moved: None,
        }
    }

    pub fn loaded(&mut self, outcome: &cordata_view::shell::Outcome) {
        self.loading = false;
        self.fetched_at = Some(Instant::now());
        if outcome.timed_out {
            self.error = Some("status timed out".into());
            return;
        }
        if outcome.code != Some(0) {
            let why = outcome.output.lines().next().unwrap_or("").trim();
            self.error = Some(if why.is_empty() { "status failed".into() } else { why.to_owned() });
            return;
        }
        match serde_json::from_str::<Value>(outcome.output.trim()) {
            Ok(mut value) => {
                // A read without `--live` keeps what the last live read said about each pool.
                if value.get("live").is_none()
                    && let Some(live) = self.data.as_ref().and_then(|d| d.get("live")).cloned()
                {
                    value["live"] = live;
                }
                self.note_changes(&value);
                self.data = Some(value);
                self.error = None;
            }
            Err(_) => self.error = Some("status did not read".into()),
        }
    }

    /// Light up what moved since the last read: a pool reading, a new or changed window.
    fn note_changes(&mut self, next: &Value) {
        let Some(before) = &self.data else {
            return;
        };
        let now = Instant::now();
        let readings = |v: &Value| -> HashMap<String, f64> {
            pools(v).iter().flat_map(|p| bars(p).into_iter().map(move |b| (format!("{}/{}", id(p), b.name), b.fraction))).collect()
        };
        let (was, is) = (super::shunt_card::counts(&before["shunt"]), super::shunt_card::counts(&next["shunt"]));
        if is != was {
            let moved = super::shunt_card::Moved { blocked: is.0.saturating_sub(was.0), answered: is.1.saturating_sub(was.1) };
            self.shunt_moved = Some((now, moved));
        }
        let (old, new) = (readings(before), readings(next));
        for (key, value) in &new {
            let delta = old.get(key).map_or(0.0, |was| value - was);
            if !old.contains_key(key) || delta.abs() >= 0.005 {
                let pool = key.split('/').next().unwrap_or_default().to_owned();
                self.flashes.insert(pool, (now, delta * 100.0));
            }
        }
    }

    fn refresh(&mut self) -> Outcome {
        if self.loading {
            return Outcome::stay();
        }
        self.loading = true;
        Outcome { close: false, effect: Some(Effect::Floor), open: None }
    }

    /// Ask for a fresh read when the last one is [`REFRESH`] old.
    pub fn tick(&mut self) -> Option<Effect> {
        if self.loading || self.fetched_at.is_none_or(|at| at.elapsed() < self.refresh_every) {
            return None;
        }
        self.loading = true;
        Some(Effect::Floor)
    }

    pub fn on_key(&mut self, app: &mut App, key: KeyEvent) -> Outcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::F(2) => Outcome::close(None),
            KeyCode::Char('c') if ctrl => Outcome::close(None),
            KeyCode::Char('k') if ctrl => Outcome::switch(Kind::Palette),
            KeyCode::Char('r') => self.refresh(),
            KeyCode::Tab | KeyCode::BackTab | KeyCode::Left | KeyCode::Right | KeyCode::Char('h' | 'l') => {
                self.pane = match self.pane {
                    Pane::Attention => Pane::Pools,
                    Pane::Pools => Pane::Attention,
                };
                Outcome::stay()
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.step(app, -1);
                Outcome::stay()
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.step(app, 1);
                Outcome::stay()
            }
            KeyCode::Enter | KeyCode::Char(' ') => self.activate(app),
            _ => Outcome::stay(),
        }
    }

    fn step(&mut self, app: &App, by: isize) {
        let (sel, len) = match self.pane {
            Pane::Attention => (&mut self.attn_sel, attention_rows(app, self.data.as_ref()).len()),
            Pane::Pools => (&mut self.pool_sel, self.data.as_ref().map_or(0, |d| pools(d).len())),
        };
        if len == 0 {
            *sel = 0;
            return;
        }
        *sel = (*sel as isize + by).clamp(0, len as isize - 1) as usize;
    }

    fn activate(&mut self, app: &App) -> Outcome {
        match self.pane {
            Pane::Attention => {
                let rows = attention_rows(app, self.data.as_ref());
                match rows.get(self.attn_sel).map(|r| r.target.clone()) {
                    Some(Target::Session(n)) => Outcome::close(Some(Effect::SwitchSession(SwitchTarget::Slot(n)))),
                    Some(Target::Run(run)) => Outcome {
                        close: true,
                        effect: Some(Effect::Board { run: Some(run), upto: None }),
                        open: Some(Kind::Board),
                    },
                    None => Outcome::stay(),
                }
            }
            Pane::Pools => {
                if let Some(pool) = self.data.as_ref().and_then(|d| pools(d).get(self.pool_sel).map(|p| id(p).to_owned()))
                    && !self.expanded.remove(&pool)
                {
                    self.expanded.insert(pool);
                }
                Outcome::stay()
            }
        }
    }

    pub fn on_mouse(&mut self, app: &mut App, mouse: MouseEvent) -> Outcome {
        let hit = self.hits.iter().find(|(rect, _)| contains(*rect, mouse.column, mouse.row)).map(|(_, hit)| *hit);
        match mouse.kind {
            MouseEventKind::Moved => self.hover = hit,
            MouseEventKind::ScrollUp => self.step(app, -1),
            MouseEventKind::ScrollDown => self.step(app, 1),
            MouseEventKind::Down(MouseButton::Left) => {
                let again = match hit {
                    Some(Hit::Attention(i)) => {
                        let again = self.pane == Pane::Attention && self.attn_sel == i;
                        (self.pane, self.attn_sel) = (Pane::Attention, i);
                        again
                    }
                    Some(Hit::Pool(i)) => {
                        let again = self.pane == Pane::Pools && self.pool_sel == i;
                        (self.pane, self.pool_sel) = (Pane::Pools, i);
                        again
                    }
                    None => false,
                };
                if again {
                    return self.activate(app);
                }
            }
            _ => {}
        }
        Outcome::stay()
    }

    pub fn render(&mut self, app: &App, buffer: &mut Buffer, area: Rect) {
        let hints = "Tab pane · ↑↓ select · ⏎ open · r refresh · Ctrl+K deck · Esc close";
        let body = chrome(buffer, area, app, "FLOOR", hints);
        self.hits.clear();
        self.flashes.retain(|_, (at, _)| at.elapsed() < FLASH);
        if body.height < 6 || body.width < 30 {
            let why = format!("floor needs 30×8; this terminal is {}×{}", area.width, area.height);
            put(buffer, body.x, body.y, vec![Span::styled(why, Style::new().fg(Color::Yellow))], body.width);
            return;
        }
        let rows = attention_rows(app, self.data.as_ref());
        self.attn_sel = self.attn_sel.min(rows.len().saturating_sub(1));
        for row in &rows {
            if self.last_attention.get(&row.key).is_some_and(|a| *a != row.attention) {
                self.flashes.insert(row.key.clone(), (Instant::now(), 0.0));
            }
        }
        self.last_attention = rows.iter().map(|r| (r.key.clone(), r.attention)).collect();

        self.strip(&rows, buffer, Rect::new(body.x, body.y, body.width, 1));
        let shunt_h = if body.height >= 18 { 5 } else { 0 };
        let main = Rect::new(body.x, body.y + 2, body.width, body.height.saturating_sub(2 + shunt_h));
        let (left, right) = if body.width >= 104 {
            let lw = (body.width * 2 / 5).max(40);
            (Rect::new(main.x, main.y, lw, main.height), Rect::new(main.x + lw + 1, main.y, main.width - lw - 1, main.height))
        } else {
            let lh = (rows.len() as u16 + 2).clamp(4, main.height / 3 + 1);
            (Rect::new(main.x, main.y, main.width, lh), Rect::new(main.x, main.y + lh, main.width, main.height - lh))
        };
        self.attention_panel(&rows, buffer, left);
        self.pools_panel(buffer, right);
        if shunt_h > 0 {
            let moved = self.shunt_moved.filter(|(at, _)| at.elapsed() < FLASH).map(|(_, m)| m);
            let rect = Rect::new(body.x, body.y + body.height - shunt_h, body.width, shunt_h);
            let inner = panel(buffer, rect, "SHUNT", moved.is_some());
            let shunt = self.data.as_ref().and_then(|d| d.get("shunt"));
            for (i, line) in super::shunt_card::lines(shunt, moved).into_iter().enumerate().take(inner.height as usize) {
                put(buffer, inner.x, inner.y + i as u16, line, inner.width);
            }
        }
    }

    /// The top strip: counts as chips, and when the pools were read.
    fn strip(&self, rows: &[AttnRow], buffer: &mut Buffer, area: Rect) {
        let need = rows.iter().filter(|r| attention::wants_person(r.attention) && r.attention != Attention::DoneUnseen).count();
        let working = rows.iter().filter(|r| r.attention == Attention::Working && r.quiet.is_none()).count();
        let quiet = rows.iter().filter(|r| r.quiet.is_some()).count();
        let all = self.data.as_ref().map(pools).unwrap_or_default();
        let live = all.iter().filter(|p| !bars(p).is_empty() && source(p) == Source::Provider).count();
        let chip = |text: String, style: Style| vec![Span::styled("▌", style), Span::styled(format!("{text}  "), style)];
        let mut spans = vec![Span::raw(" ")];
        let need_style = if need > 0 { Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD) } else { dim() };
        spans.extend(chip(format!(" {need} NEED YOU"), need_style));
        let work_style = if working > 0 { Style::new().fg(Color::Cyan) } else { dim() };
        spans.extend(chip(format!(" {working} WORKING"), work_style));
        if quiet > 0 {
            spans.extend(chip(format!(" {quiet} QUIET"), dim()));
        }
        spans.extend(chip(format!(" {live}/{} POOLS LIVE", all.len()), Style::new().fg(Color::Magenta)));
        let clock = if self.loading {
            "reading…".to_owned()
        } else if let Some(why) = &self.error {
            format!("⚠ {why}")
        } else {
            match self.fetched_at {
                Some(at) => format!("⟳ {} ago · every {}s", short(at.elapsed().as_secs_f64()), self.refresh_every.as_secs()),
                None => String::new(),
            }
        };
        let used: usize = spans.iter().map(|s| display_width(&s.content)).sum();
        let width = area.width as usize;
        let clock_style = if self.error.is_some() { Style::new().fg(Color::Red) } else { dim() };
        if used + display_width(&clock) + 1 < width {
            spans.push(Span::raw(" ".repeat(width - used - display_width(&clock) - 1)));
            spans.push(Span::styled(clock, clock_style));
        }
        put(buffer, area.x, area.y, spans, area.width);
    }

    fn attention_panel(&mut self, rows: &[AttnRow], buffer: &mut Buffer, area: Rect) {
        let inner = panel(buffer, area, "ATTENTION", self.pane == Pane::Attention);
        if inner.height == 0 {
            return;
        }
        let height = inner.height as usize;
        let first = self.attn_sel.saturating_sub(height.saturating_sub(1));
        for (i, row) in rows.iter().enumerate().skip(first).take(height) {
            let y = inner.y + (i - first) as u16;
            let selected = self.pane == Pane::Attention && i == self.attn_sel;
            let hovered = self.hover == Some(Hit::Attention(i));
            let lit = self.flashes.contains_key(&row.key);
            let (glyph, tone) = if row.quiet.is_some() { ("◌", dim()) } else { badge(row.attention) };
            let mut spans = vec![
                Span::styled(if selected { "▶ " } else { "  " }, Style::new().fg(Color::Cyan)),
                Span::styled(format!("{glyph} "), tone),
            ];
            let mut label = Style::new().fg(Color::White);
            if selected || lit {
                label = label.add_modifier(Modifier::BOLD);
            }
            spans.push(Span::styled(format!("{:<16}", truncate(&row.label, 16)), label));
            spans.push(Span::styled(format!(" {:<16}", truncate(&row.word, 16)), tone));
            if !row.detail.is_empty() {
                spans.push(Span::styled(format!("  {}", row.detail), dim()));
            }
            put(buffer, inner.x, y, spans, inner.width);
            if selected || hovered || lit {
                highlight(buffer, Rect::new(inner.x, y, inner.width, 1), selected, lit);
            }
            self.hits.push((Rect::new(inner.x, y, inner.width, 1), Hit::Attention(i)));
        }
        if rows.len() > height {
            let more = format!(" {}/{} ", self.attn_sel + 1, rows.len());
            buffer.set_string(area.x + area.width - 2 - more.len() as u16, area.y + area.height - 1, more, dim());
        }
    }

    fn pools_panel(&mut self, buffer: &mut Buffer, area: Rect) {
        let inner = panel(buffer, area, "POOLS", self.pane == Pane::Pools);
        if inner.height == 0 {
            return;
        }
        let Some(data) = self.data.clone() else {
            let text = match &self.error {
                Some(why) => Span::styled(format!("no pools: {why}"), Style::new().fg(Color::Red)),
                None => Span::styled("reading…", dim()),
            };
            put(buffer, inner.x, inner.y, vec![text], inner.width);
            return;
        };
        let all = pools(&data);
        if all.is_empty() {
            put(buffer, inner.x, inner.y, vec![Span::styled("no pools in status", dim())], inner.width);
            return;
        }
        self.pool_sel = self.pool_sel.min(all.len() - 1);
        let live = data.get("live");
        let cards: Vec<Vec<Vec<Span<'static>>>> = all
            .iter()
            .enumerate()
            .map(|(i, pool)| self.card(pool, live, i, inner.width))
            .collect();
        // Keep the selected card on screen: drop whole cards from the top until it fits.
        let mut first = 0;
        let height_from = |from: usize| cards[from..=self.pool_sel.max(from)].iter().map(|c| c.len() + 1).sum::<usize>();
        while first < self.pool_sel && height_from(first) > inner.height as usize {
            first += 1;
        }
        let mut y = inner.y;
        let bottom = inner.y + inner.height;
        for (i, card) in cards.iter().enumerate().skip(first) {
            if y >= bottom {
                break;
            }
            let top = y;
            for line in card {
                if y >= bottom {
                    break;
                }
                put(buffer, inner.x, y, line.clone(), inner.width);
                y += 1;
            }
            let rect = Rect::new(inner.x, top, inner.width, y - top);
            let selected = self.pane == Pane::Pools && i == self.pool_sel;
            if selected || self.hover == Some(Hit::Pool(i)) {
                highlight(buffer, Rect::new(inner.x, top, inner.width, 1), selected, false);
            }
            self.hits.push((rect, Hit::Pool(i)));
            y += 1;
        }
    }

    /// One pool: a title row with its source, then a bar per window (or the reason there is none).
    fn card(&self, pool: &Value, live: Option<&Value>, index: usize, width: u16) -> Vec<Vec<Span<'static>>> {
        let pool_id = id(pool);
        let selected = self.pane == Pane::Pools && index == self.pool_sel;
        let flash = self.flashes.get(pool_id).copied();
        let src = source(pool);
        let level = pool.get("level").and_then(Value::as_str).unwrap_or("ok");
        let limited = pool.get("limited_until").and_then(Value::as_f64).filter(|t| *t > now());
        let (name, default_plan) = names(pool_id);
        let plan = match grok_plan(live) {
            Some(p) if pool_id == "grok_build" => format!("x {}", p.to_lowercase()),
            _ => default_plan.to_owned(),
        };
        let mut title = vec![
            Span::styled(if selected { "▌" } else { " " }, Style::new().fg(Color::Cyan)),
            Span::styled(name.to_owned(), Style::new().fg(Color::White).add_modifier(Modifier::BOLD)),
            Span::styled(format!("  {plan}"), dim()),
        ];
        let mut tag = match src {
            Source::Provider => ("LIVE".to_owned(), Style::new().fg(Color::Green)),
            Source::Meter => ("METER".to_owned(), Style::new().fg(Color::Blue)),
            Source::NoCap => ("NO CAP".to_owned(), dim()),
            Source::Unreported => ("UNREPORTED".to_owned(), dim()),
        };
        if limited.is_some() {
            tag = ("LIMITED".into(), Style::new().fg(Color::Red).add_modifier(Modifier::BOLD));
        } else if level != "ok" && src != Source::Unreported {
            tag = (level.to_uppercase(), level_style(level).add_modifier(Modifier::BOLD));
        }
        if let Some((at, delta)) = flash {
            let fresh = at.elapsed() < FLASH;
            if fresh && delta.abs() >= 0.5 {
                let arrow = if delta > 0.0 { "▲" } else { "▼" };
                title.push(Span::styled(format!("  {arrow}{:.0}%", delta.abs()), Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD)));
            } else if fresh {
                title.push(Span::styled("  ◉ read", Style::new().fg(Color::Yellow)));
            }
        }
        let used: usize = title.iter().map(|s| display_width(&s.content)).sum();
        let tag_w = display_width(&tag.0) + 2;
        if used + tag_w < width as usize {
            title.push(Span::raw(" ".repeat(width as usize - used - tag_w)));
            title.push(Span::styled(format!("[{}]", tag.0), tag.1));
        }
        let mut lines = vec![title];
        let cells = (width as usize).saturating_sub(44).clamp(10, 36);
        let windows = bars(pool);
        if windows.is_empty() {
            let text = match src {
                Source::NoCap => "  ∞   local models, no cap".to_owned(),
                _ if pool_id == "grok_build" => "  ·   weekly pool, size unpublished: no remaining-pool signal".to_owned(),
                _ if pool_id == "claude_code" => "  ·   windows arrive from a run or `cordata relay install`; none yet".to_owned(),
                _ => "  ·   no remaining-quota signal yet".to_owned(),
            };
            lines.push(vec![Span::styled(text, dim())]);
        }
        for bar in &windows {
            let mut line = vec![Span::styled(format!("  {:<6}", bar.name), Style::new().fg(Color::Gray))];
            line.extend(gauge(bar.fraction, cells));
            line.push(Span::styled(format!(" {:>4}", format!("{:.0}%", bar.fraction * 100.0)), level_style(bar_level(bar.fraction)).add_modifier(Modifier::BOLD)));
            if let Some(text) = &bar.note {
                line.push(Span::styled(format!("  {text}"), dim()));
            }
            if let Some(reset) = bar.resets_at.filter(|t| *t > now()) {
                line.push(Span::styled(format!("  ↺ {}", short(reset - now())), Style::new().fg(Color::Magenta)));
            }
            lines.push(line);
        }
        if let Some(until) = limited {
            lines.push(vec![Span::styled(format!("  ⛔ limited for {}", short(until - now())), Style::new().fg(Color::Red))]);
        }
        if let Some(warning) = live.and_then(|l| l.get(pool_id)).and_then(|r| r.get("warning")).and_then(Value::as_str).filter(|w| !w.is_empty()) {
            lines.push(vec![Span::styled(format!("  ⚠ {warning}"), Style::new().fg(Color::Red))]);
        }
        if self.expanded.contains(pool_id) {
            for text in detail(pool, live) {
                lines.push(vec![Span::styled(format!("    {text}"), Style::new().fg(Color::Gray))]);
            }
        }
        lines
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Source {
    Provider,
    Meter,
    NoCap,
    Unreported,
}

fn source(pool: &Value) -> Source {
    let has_windows = pool.get("windows").and_then(Value::as_array).is_some_and(|w| !w.is_empty());
    if has_windows || pool.get("provider_pct").and_then(Value::as_f64).is_some() {
        Source::Provider
    } else if pool.get("limit").and_then(Value::as_f64).is_some() {
        Source::Meter
    } else if id(pool) == "ollama_local" {
        Source::NoCap
    } else {
        Source::Unreported
    }
}

struct Bar {
    name: String,
    fraction: f64,
    resets_at: Option<f64>,
    note: Option<String>,
}

/// The bars a pool draws: one per provider window when the vendor reported them, else the ledger's own meter when the
/// pool has a limit, else none (unreported).
fn bars(pool: &Value) -> Vec<Bar> {
    let windows: Vec<Bar> = pool
        .get("windows")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|w| {
            let fraction = w.get("utilization").and_then(Value::as_f64)?;
            let name = match w.get("window").and_then(Value::as_str).unwrap_or("") {
                "five_hour" => "5h",
                "seven_day" => "week",
                "seven_day_opus" => "opus",
                "seven_day_sonnet" => "snnt",
                "month" => "month",
                other => other,
            };
            let note = match w.get("forecast").and_then(Value::as_str) {
                Some(f) if f.starts_with('~') => Some(format!("{f} to limit")),
                Some("resets first") => Some("resets first".to_owned()),
                _ => None,
            };
            Some(Bar { name: name.to_owned(), fraction: fraction.clamp(0.0, 1.0), resets_at: w.get("resets_at").and_then(Value::as_f64), note })
        })
        .collect();
    if !windows.is_empty() {
        return windows;
    }
    if let Some(p) = pool.get("provider_pct").and_then(Value::as_f64) {
        return vec![Bar { name: "used".into(), fraction: p, resets_at: pool.get("resets_at").and_then(Value::as_f64), note: None }];
    }
    let Some(limit) = pool.get("limit").and_then(Value::as_f64) else {
        return Vec::new();
    };
    let used = pool.get("used").and_then(Value::as_f64).unwrap_or(0.0);
    let unit = pool.get("unit").and_then(Value::as_str).unwrap_or("");
    let money = |n: f64| if unit == "usd" { format!("${}", amount(n)) } else { amount(n) };
    let notional = if id(pool) == "claude_code" { " notional" } else { "" };
    let window = pool.get("window_seconds").and_then(Value::as_f64).map(span).unwrap_or_default();
    let mut out = vec![Bar {
        name: window,
        fraction: if limit > 0.0 { (used / limit).clamp(0.0, 1.0) } else { 0.0 },
        resets_at: pool.get("resets_at").and_then(Value::as_f64),
        note: Some(format!("{} of {}{notional}", money(used), money(limit))),
    }];
    if let Some(cap) = pool.get("weekly_limit").and_then(Value::as_f64).filter(|c| *c > 0.0) {
        let week = pool.get("weekly_used").and_then(Value::as_f64).unwrap_or(0.0);
        out.push(Bar { name: "week".into(), fraction: (week / cap).clamp(0.0, 1.0), resets_at: None, note: Some(format!("{} of {}{notional}", money(week), money(cap))) });
    }
    out
}

/// What Enter on a pool shows: its meter, its plan facts, and what the live read said.
fn detail(pool: &Value, live: Option<&Value>) -> Vec<String> {
    let pool_id = id(pool);
    let mut out = Vec::new();
    let unit = pool.get("unit").and_then(Value::as_str).unwrap_or("?");
    let window = pool.get("window_seconds").and_then(Value::as_f64).map(span).unwrap_or_else(|| "?".into());
    out.push(format!("meter: {unit} over {window} · family {}", pool.get("family").and_then(Value::as_str).unwrap_or("?")));
    if let Some(n) = pool.get("concurrency").and_then(Value::as_u64) {
        out.push(format!("concurrency {n}"));
    }
    if let Some(n) = pool.get("steps_left").and_then(Value::as_i64) {
        out.push(format!("about {n} typical steps before the hard line"));
    }
    // Only what the settings and the live reads say: no plan is assumed.
    if let Some(limit) = pool.get("limit").and_then(Value::as_f64) {
        out.push(format!("limit {} {unit} (orchestrator.pools, or the built-in cap)", amount(limit)));
    }
    if let Some(plan) = grok_plan(live).filter(|_| pool_id == "grok_build") {
        out.push(format!("plan {plan} (from grok usage)"));
    }
    let family = if pool_id.starts_with("antigravity") { "antigravity" } else { pool_id };
    if let Some(report) = live.and_then(|l| l.get(family)) {
        let ok = report.get("ok").and_then(Value::as_bool).unwrap_or(false);
        let note = report.get("note").and_then(Value::as_str).unwrap_or("");
        out.push(format!("live read: {} {note}", if ok { "✓" } else { "·" }));
    }
    out.retain(|line| !line.is_empty());
    out
}

/// Grok's plan as `grok usage --json` reported it (live.grok_build.plan), when non-empty.
fn grok_plan(live: Option<&Value>) -> Option<&str> {
    live?.get("grok_build")?.get("plan")?.as_str().map(str::trim).filter(|p| !p.is_empty())
}

fn names(pool_id: &str) -> (&'static str, &'static str) {
    match pool_id {
        "claude_code" => ("CLAUDE", "claude_code"),
        "antigravity" => ("AGY · GEMINI", "antigravity"),
        "antigravity_claude" => ("AGY · CLAUDE", "antigravity_claude"),
        "ollama_local" => ("OLLAMA LOCAL", "ollama_local"),
        "ollama_cloud" => ("OLLAMA CLOUD", "ollama_cloud"),
        "grok_build" => ("GROK", "grok_build"),
        _ => ("POOL", ""),
    }
}

fn pools(data: &Value) -> Vec<Value> {
    data.get("pools").and_then(Value::as_array).cloned().unwrap_or_default()
}

fn id(pool: &Value) -> &str {
    pool.get("pool_id").and_then(Value::as_str).unwrap_or("pool")
}

fn bar_level(fraction: f64) -> &'static str {
    if fraction >= 1.0 {
        "exhausted"
    } else if fraction >= 0.95 {
        "hard"
    } else if fraction >= 0.80 {
        "soft"
    } else {
        "ok"
    }
}

fn level_style(level: &str) -> Style {
    match level {
        "soft" => Style::new().fg(Color::Yellow),
        "hard" | "exhausted" => Style::new().fg(Color::Red),
        _ => Style::new().fg(Color::Green),
    }
}

/// A segmented bar: each filled cell takes the colour of the level at its position, so the bar warms as it fills.
fn gauge(fraction: f64, cells: usize) -> Vec<Span<'static>> {
    let filled = (fraction.clamp(0.0, 1.0) * cells as f64).round() as usize;
    let mut spans = Vec::new();
    for i in 0..cells {
        if i < filled {
            let at = (i as f64 + 1.0) / cells as f64;
            spans.push(Span::styled("▰", level_style(bar_level(at))));
        } else {
            spans.push(Span::styled("▱", dim()));
        }
    }
    spans
}

fn highlight(buffer: &mut Buffer, rect: Rect, selected: bool, lit: bool) {
    for x in rect.x..rect.x + rect.width {
        let cell = &mut buffer[(x, rect.y)];
        if lit {
            cell.set_style(Style::new().add_modifier(Modifier::BOLD));
        }
        if selected || lit {
            cell.set_bg(Color::Indexed(236));
        } else {
            cell.set_bg(Color::Indexed(234));
        }
    }
}

fn badge(attention: Attention) -> (&'static str, Style) {
    match attention {
        Attention::NeedsApproval => ("◆", Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD)),
        Attention::Blocked => ("◆", Style::new().fg(Color::Yellow)),
        Attention::PlanAwaits => ("◇", Style::new().fg(Color::Yellow)),
        Attention::Escalated => ("▲", Style::new().fg(Color::Red)),
        Attention::DoneUnseen => ("●", Style::new().fg(Color::Green)),
        Attention::Working => ("▶", Style::new().fg(Color::Cyan)),
        Attention::Idle => ("○", dim()),
    }
}

fn word(attention: Attention) -> &'static str {
    match attention {
        Attention::NeedsApproval => "needs approval",
        Attention::Blocked => "has a question",
        Attention::PlanAwaits => "plan to approve",
        Attention::Escalated => "needs a decision",
        Attention::DoneUnseen => "done, unseen",
        Attention::Working => "working",
        Attention::Idle => "idle",
    }
}

/// Chat sessions and orchestrator runs, in the one attention order. Finished runs past the newest three are left
/// out; every open run stays.
fn attention_rows(app: &App, data: Option<&Value>) -> Vec<AttnRow> {
    let mut items: Vec<(Item, AttnRow)> = Vec::new();
    let mut push = |item: Item, label: String, detail: String, target: Target, quiet: Option<f64>, said: Option<&str>| {
        let word = said.unwrap_or_default().to_owned();
        let row = AttnRow { key: item.id.clone(), label, word, detail, attention: item.attention, target, quiet };
        items.push((item, row));
    };
    let sessions: Vec<(usize, Attention, &str)> = if app.tabs.is_empty() {
        vec![(1, attention::of_thread(!app.pending.is_empty(), app.turn_active, false), "")]
    } else {
        app.tabs
            .iter()
            .map(|tab| {
                let attention = attention::of_thread(tab.state == TabState::NeedsApproval, tab.state == TabState::Working, tab.state == TabState::Done);
                let note = match tab.state {
                    TabState::Connecting => "connecting",
                    TabState::Closed => "closed",
                    _ => "",
                };
                (tab.number, attention, note)
            })
            .collect()
    };
    for (number, attention, note) in sessions {
        let item = Item { id: format!("session {number}"), title: note.into(), attention, place: Place::Local, link: Link::Live, since: number as f64 };
        push(item, format!("session {number}"), note.into(), Target::Session(number), None, None);
    }
    let now = now();
    let recent: Vec<Value> = data.and_then(|d| d.get("runs")).and_then(Value::as_array).cloned().unwrap_or_default();
    let open: Vec<Value> = data.and_then(|d| d.get("open_runs")).and_then(Value::as_array).cloned().unwrap_or_default();
    let mut seen = BTreeSet::new();
    let mut finished = 0;
    for run in recent.iter().chain(open.iter()) {
        let run_id = run.get("run_id").and_then(Value::as_str).unwrap_or_default().to_owned();
        if run_id.is_empty() || !seen.insert(run_id.clone()) {
            continue;
        }
        let state = run.get("state").and_then(Value::as_str).unwrap_or("");
        let waits: Vec<&Value> = run.get("needs_you").and_then(Value::as_array).into_iter().flatten().collect();
        // A step's question has a step id; a held plan or a result to review is the run's own (no step id).
        let asks = waits.iter().any(|n| n.get("step_id").and_then(Value::as_str).is_some_and(|s| !s.is_empty()));
        let plan_review = state == "paused" && !asks && !waits.is_empty();
        let dead = run.get("runner_alive").and_then(Value::as_bool) == Some(false);
        let mut attention = attention::of_run(state, asks, plan_review, false);
        if dead && attention == Attention::Working {
            attention = Attention::Escalated;
        }
        if attention == Attention::Idle {
            finished += 1;
            if finished > 3 {
                continue;
            }
        }
        let updated = run.get("updated").and_then(Value::as_f64);
        let goal = run.get("goal").and_then(Value::as_str).unwrap_or("");
        let said = match state {
            _ if dead => Some("stopped"),
            "usage_low" => Some("waiting: quota"),
            "awaiting_secrets" => Some("waiting: secrets"),
            "to_review" => Some("ready to review"),
            _ => None,
        };
        let detail = if dead { format!("its process is gone · cordata resume {run_id}") } else { run_detail(run, state, updated.map(|t| now - t), goal) };
        let label = run_id.strip_prefix("run-").unwrap_or(&run_id).to_owned();
        let quiet = updated.map(|t| now - t).filter(|age| attention == Attention::Working && *age > QUIET);
        let link = match updated {
            Some(last_seen) if quiet.is_some() => Link::Stale { last_seen },
            _ => Link::Live,
        };
        let item = Item { id: run_id.clone(), title: goal.into(), attention, place: Place::Local, link, since: updated.unwrap_or(now) };
        push(item, format!("run {label}"), detail, Target::Run(run_id), quiet, said);
    }
    let order: Vec<String> = attention::queue(items.iter().map(|(item, _)| item.clone()).collect()).into_iter().map(|i| i.id).collect();
    let mut rows: HashMap<String, AttnRow> = items.into_iter().map(|(item, row)| (item.id, row)).collect();
    order
        .into_iter()
        .filter_map(|key| rows.remove(&key))
        .map(|mut row| {
            row.word = match row.quiet {
                Some(age) => format!("quiet {}", short(age)),
                None if !row.word.is_empty() => row.word,
                None => word(row.attention).to_owned(),
            };
            row
        })
        .collect()
}

/// A run row's detail: `s2/5 antigravity · $0.31 · 4m · goal`, or the state when no plan exists yet.
fn run_detail(run: &Value, state: &str, age: Option<f64>, goal: &str) -> String {
    let progress = run.get("progress");
    let mut parts: Vec<String> = Vec::new();
    match progress.and_then(|p| p.get("total")).and_then(Value::as_u64).filter(|n| *n > 0) {
        Some(total) => {
            let done = progress.and_then(|p| p.get("done")).and_then(Value::as_u64).unwrap_or(0);
            let text = |k: &str| progress.and_then(|p| p.get(k)).and_then(Value::as_str).unwrap_or("");
            let at = if text("step").is_empty() { format!("{done}/{total} done") } else { format!("{} {}/{total}", text("step"), done + 1) };
            let worker = text("worker").split(':').next().unwrap_or("").to_owned();
            parts.push(if worker.is_empty() { at } else { format!("{at} {worker}") });
        }
        None => parts.push(state.to_owned()),
    }
    if let Some(cost) = run.get("usage").and_then(|u| u.get("cost_usd")).and_then(Value::as_f64).filter(|c| *c > 0.0) {
        parts.push(format!("${cost:.2}"));
    }
    if let Some(age) = age {
        parts.push(short(age));
    }
    if !goal.is_empty() {
        parts.push(truncate(goal, 60));
    }
    parts.join(" · ")
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

/// A meter's window: `5h`, `7d`, `30d`.
fn span(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    if s >= 86_400 && s.is_multiple_of(86_400) {
        format!("{}d", s / 86_400)
    } else if s >= 3600 && s.is_multiple_of(3600) {
        format!("{}h", s / 3600)
    } else {
        short(seconds)
    }
}

/// `42s`, `7m`, `3h12m`, `6d19h`.
fn short(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        3600..86_400 => format!("{}h{:02}m", s / 3600, s % 3600 / 60),
        _ => format!("{}d{}h", s / 86_400, s % 86_400 / 3600),
    }
}

fn amount(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e12 {
        format!("{}", n as i64)
    } else {
        format!("{n:.2}").trim_end_matches('0').trim_end_matches('.').to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay::Overlay;
    use crate::overlay::testing::{self, text};

    fn status() -> Value {
        serde_json::json!({
            "pools": [
                {"pool_id": "claude_code", "family": "claude_code", "unit": "usd", "used": 0.0, "limit": 20.0, "pct": 0.0, "level": "ok", "weekly_used": 0.0, "weekly_limit": 150.0, "window_seconds": 18000},
                {"pool_id": "antigravity", "unit": "tokens", "used": 0.0, "limit": null, "pct": 0.0, "level": "ok", "provider_pct": null},
                {"pool_id": "ollama_local", "unit": "requests", "limit": null, "pct": 0.0},
                {"pool_id": "ollama_cloud", "unit": "usd", "used": 12.5, "limit": 60.0, "pct": 0.2, "level": "ok", "window_seconds": 2592000},
                {"pool_id": "grok_build", "unit": "usd", "used": 0.0, "limit": null, "pct": 0.0, "provider_pct": null},
                {"pool_id": "antigravity_claude", "unit": "tokens", "limit": null, "provider_pct": 0.4, "level": "ok",
                 "windows": [{"window": "five_hour", "utilization": 0.4, "resets_at": 4.0e9}, {"window": "seven_day", "utilization": 0.1, "resets_at": null}]}
            ],
            "runs": [
                {"run_id": "run-aaa", "state": "paused", "goal": "fix the parser", "updated": 1.0, "needs_you": [{"step_id": "s2"}]},
                {"run_id": "run-bbb", "state": "done", "goal": "old", "updated": 1.0, "needs_you": []}
            ],
            "open_runs": [{"run_id": "run-aaa", "state": "paused"}, {"run_id": "run-ccc", "state": "execute", "updated": 1.0}, {"run_id": "run-ddd", "state": "execute"}],
            "live": {"antigravity": {"ok": true, "note": "2 groups"}},
            "shunt": {"hooks": {"claude": "project", "grok": "off"}, "mcp": true, "orchestrated": false,
                      "backend": "ollama_cloud::deepseek-v4.1-flash",
                      "ledger": {"entries": 1, "denies": 1, "worker_input": 0, "worker_output": 0, "avoided_est": 900, "recent": []}}
        })
    }

    fn ready() -> Floor {
        let mut floor = Floor::loading();
        floor.loaded(&cordata_view::shell::Outcome { output: status().to_string(), code: Some(0), timed_out: false, cut: false });
        floor
    }

    use crate::overlay::testing::key;

    fn shown(floor: Floor, app: &App, width: u16) -> String {
        text(&Overlay::Floor(floor).render(app, width, 40))
    }

    #[test]
    fn a_missing_limit_is_unreported_and_a_real_reading_is_a_bar() {
        let out = shown(ready(), &testing::app(), 130);
        for needle in ["CLAUDE  claude_code", "$0 of $20 notional", "[METER]", "OLLAMA CLOUD", "$12.5 of $60", "[NO CAP]", "AGY · CLAUDE", "[LIVE]", "40%", "↺"] {
            assert!(out.contains(needle), "missing {needle} in\n{out}");
        }
        let grok = out.lines().find(|l| l.contains("GROK")).unwrap();
        assert!(grok.contains("[UNREPORTED]"), "{grok}");
        let gemini = out.lines().find(|l| l.contains("AGY · GEMINI")).unwrap();
        assert!(gemini.contains("[UNREPORTED]") && !gemini.contains('%'), "a stored zero with no limit is not a meter: {gemini}");
    }

    #[test]
    fn sessions_and_runs_share_one_queue() {
        let mut app = testing::app();
        app.tabs = vec![
            cordata_view::app::TabBadge { number: 1, active: true, state: TabState::Working },
            cordata_view::app::TabBadge { number: 2, active: false, state: TabState::NeedsApproval },
        ];
        let out = shown(ready(), &app, 130);
        let approval = out.find("needs approval").unwrap();
        let blocked = out.find("has a question").unwrap();
        let working = out.find("session 1").unwrap();
        assert!(approval < blocked && blocked < working, "{out}");
        assert!(out.contains("run ccc") && out.contains("run bbb"), "{out}");
        let ghost = out.lines().find(|l| l.contains("run ccc")).unwrap();
        assert!(ghost.contains("quiet") && !ghost.contains("working"), "an open run silent for weeks is not working: {ghost}");
        assert!(out.lines().find(|l| l.contains("run ddd")).unwrap().contains("working"), "{out}");
        assert!(out.contains("1 NEED YOU") || out.contains("2 NEED YOU"), "{out}");
        for needle in ["FLOOR", "SHUNT", "BLOCKED 1"] {
            assert!(out.contains(needle), "missing {needle} in\n{out}");
        }
    }

    /// A run held for quota or a secret, or whose process is gone, is not drawn as working; a working run's row says
    /// which step, which worker, the cost and the age.
    #[test]
    fn held_and_dead_runs_are_not_working() {
        let now = now();
        let data = serde_json::json!({"pools": [], "runs": [
            {"run_id": "run-q", "state": "usage_low", "goal": "g", "updated": now, "needs_you": []},
            {"run_id": "run-s", "state": "awaiting_secrets", "goal": "g", "updated": now, "needs_you": []},
            {"run_id": "run-x", "state": "execute", "goal": "g", "updated": now, "needs_you": [], "runner_alive": false},
            {"run_id": "run-p", "state": "paused", "goal": "g", "updated": now, "needs_you": [{"step_id": "", "question": "plan ready to read"}]},
            {"run_id": "run-w", "state": "execute", "goal": "ship it", "updated": now - 240.0, "needs_you": [], "runner_alive": true,
             "usage": {"cost_usd": 0.31}, "progress": {"done": 1, "total": 5, "step": "s2", "worker": "antigravity:gemini-4-neon-high"}}
        ]});
        let mut floor = Floor::loading();
        floor.loaded(&cordata_view::shell::Outcome { output: data.to_string(), code: Some(0), timed_out: false, cut: false });
        let out = shown(floor, &testing::app(), 240);
        let line = |id: &str| out.lines().find(|l| l.contains(id)).unwrap_or_default().to_owned();
        assert!(line("run q").contains("waiting: quota"), "{out}");
        assert!(line("run s").contains("waiting: secrets"), "{out}");
        assert!(line("run x").contains("stopped") && line("run x").contains("cordata resume run-x"), "{out}");
        assert!(line("run p").contains("plan to approve"), "{out}");
        let working = line("run w");
        assert!(working.contains("▶") && working.contains("s2 2/5 antigravity · $0.31 · 4m"), "{working}");
        for id in ["run q", "run s", "run x"] {
            assert!(!line(id).contains("working"), "{out}");
        }
    }

    #[test]
    fn a_tiny_terminal_says_why_the_floor_is_empty() {
        let out = text(&Overlay::Floor(ready()).render(&testing::app(), 28, 6));
        assert!(out.contains("floor needs 30×8"), "{out}");
    }

    #[test]
    fn enter_opens_a_session_or_a_runs_board_and_a_pool_expands() {
        let mut app = testing::app();
        app.tabs = vec![cordata_view::app::TabBadge { number: 2, active: false, state: TabState::NeedsApproval }];
        let mut floor = ready();
        let outcome = floor.on_key(&mut app, key(KeyCode::Enter));
        assert!(outcome.close);
        assert!(matches!(outcome.effect, Some(Effect::SwitchSession(SwitchTarget::Slot(2)))));

        let mut floor = ready();
        floor.on_key(&mut app, key(KeyCode::Down));
        let outcome = floor.on_key(&mut app, key(KeyCode::Enter));
        assert_eq!(outcome.open, Some(Kind::Board));
        assert!(matches!(outcome.effect, Some(Effect::Board { run: Some(ref r), .. }) if r == "run-aaa"));

        let mut floor = ready();
        floor.on_key(&mut app, key(KeyCode::Tab));
        floor.on_key(&mut app, key(KeyCode::Enter));
        let out = shown(floor, &app, 130);
        assert!(out.contains("limit 20 usd"), "{out}");

        let mut floor = ready();
        floor.on_key(&mut app, key(KeyCode::Tab));
        floor.on_key(&mut app, key(KeyCode::Down));
        floor.on_key(&mut app, key(KeyCode::Enter));
        let out = shown(floor, &app, 130);
        assert!(out.contains("live read: ✓ 2 groups"), "{out}");
    }

    #[test]
    fn the_floor_reads_itself_again_and_lights_what_moved() {
        let mut floor = ready();
        assert!(floor.tick().is_none(), "fresh data is not read again");
        floor.refresh_every = Duration::ZERO;
        assert!(matches!(floor.tick(), Some(Effect::Floor)));
        assert!(floor.tick().is_none(), "one read at a time");
        let mut moved = status();
        moved["pools"][5]["windows"][0]["utilization"] = serde_json::json!(0.55);
        floor.loaded(&cordata_view::shell::Outcome { output: moved.to_string(), code: Some(0), timed_out: false, cut: false });
        let out = shown(floor, &testing::app(), 130);
        assert!(out.contains("▲15%"), "{out}");
    }

    #[test]
    fn a_narrow_terminal_stacks_the_panes() {
        let out = shown(ready(), &testing::app(), 80);
        let attention = out.find("// ATTENTION").unwrap();
        let pools = out.find("// POOLS").unwrap();
        assert!(attention < pools, "{out}");
        assert!(out.contains("CLAUDE  claude_code"), "{out}");
    }

    #[test]
    fn a_second_click_on_a_run_opens_its_board() {
        let mut app = testing::app();
        let mut overlay = Overlay::Floor(ready());
        let buffer = overlay.render(&app, 130, 40);
        let (x, y) = testing::find(&buffer, "run ccc").unwrap();
        let Overlay::Floor(floor) = &mut overlay else { unreachable!() };
        let first = floor.on_mouse(&mut app, testing::click(x, y));
        assert!(!first.close);
        let second = floor.on_mouse(&mut app, testing::click(x, y));
        assert_eq!(second.open, Some(Kind::Board));
        assert!(matches!(second.effect, Some(Effect::Board { run: Some(ref r), .. }) if r == "run-ccc"));
    }

    #[test]
    fn grok_weekly_window_and_payg_warning_show_on_card() {
        let data = serde_json::json!({
            "pools": [
                {
                    "pool_id": "grok_build",
                    "unit": "usd",
                    "limit": null,
                    "provider_pct": 0.0838,
                    "level": "ok",
                    "windows": [{"window": "seven_day", "utilization": 0.0838, "resets_at": 4.0e9}]
                }
            ],
            "runs": [],
            "open_runs": [],
            "live": {
                "grok_build": {
                    "ok": true,
                    "note": "plus usage read",
                    "warning": "pay-as-you-go is auto: grok can bill past the plan; overage cap is 0"
                }
            }
        });
        let mut floor = Floor::loading();
        floor.loaded(&cordata_view::shell::Outcome { output: data.to_string(), code: Some(0), timed_out: false, cut: false });
        let out = shown(floor, &testing::app(), 130);
        for needle in ["GROK", "[LIVE]", "week", "8%", "⚠", "grok can bill past the plan"] {
            assert!(out.contains(needle), "missing {needle} in\n{out}");
        }
    }

    fn grok_floor(plan: Option<&str>) -> Floor {
        let mut live = serde_json::json!({"ok": true, "note": "usage read"});
        if let Some(plan) = plan {
            live["plan"] = plan.into();
        }
        let data = serde_json::json!({
            "pools": [{"pool_id": "grok_build", "unit": "usd", "limit": null, "level": "ok"}],
            "runs": [],
            "open_runs": [],
            "live": {"grok_build": live}
        });
        let mut floor = Floor::loading();
        floor.loaded(&cordata_view::shell::Outcome { output: data.to_string(), code: Some(0), timed_out: false, cut: false });
        floor
    }

    #[test]
    fn grok_card_shows_the_live_plan() {
        let mut floor = grok_floor(Some("Premium"));
        floor.expanded.insert("grok_build".into());
        let out = shown(floor, &testing::app(), 130);
        assert!(out.contains("x premium"), "{out}");
        assert!(out.contains("plan Premium (from grok usage)"), "{out}");
        assert!(!out.contains("routed as Plus"), "{out}");
    }

    /// The floor states only what the settings and the live reads say: no plan, credit or policy is assumed.
    #[test]
    fn grok_card_falls_back_without_a_plan() {
        let mut floor = grok_floor(None);
        floor.expanded.insert("grok_build".into());
        let out = shown(floor, &testing::app(), 130);
        assert!(out.contains("grok_build"), "{out}");
        for assumed in ["x subscription", "x premium", "POLICY", "overage cap 0", "XAI_API_KEY", "$60 monthly", "CLAUDE PRO", "Pro: a five-hour"] {
            assert!(!out.contains(assumed), "{assumed} in\n{out}");
        }
    }

    #[test]
    fn a_window_shows_its_time_to_the_limit() {
        let pool = serde_json::json!({"windows": [
            {"window": "five_hour", "utilization": 0.8, "resets_at": null, "forecast": "~38m"},
            {"window": "seven_day", "utilization": 0.3, "resets_at": null, "forecast": "steady"}]});
        let b = bars(&pool);
        assert_eq!((b[0].note.as_deref(), b[1].note.as_deref()), (Some("~38m to limit"), None));
    }
}
