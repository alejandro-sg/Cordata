//! What the terminal around Cordata can show without anyone looking at the conversation: the window or tab title,
//! with a spinner while a session works (multiplexers such as herdr and tmux read it), a progress indicator in the
//! terminals that draw OSC 9;4, and a desktop notification when a session needs the person.
//!
//! Every sequence is written only when what it shows changes. `CORDATA_TITLE=off` keeps the title alone;
//! `CORDATA_NOTIFY=off` silences the bell and notifications.

use crate::app::TabState;

const SPINNER: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Notify {
    /// `OSC 9 ; text` (iTerm2, Ghostty, WezTerm).
    Osc9,
    /// `OSC 777 ; notify ; title ; body` (Ghostty, foot, urxvt).
    Osc777,
    Off,
}

/// What this terminal understands, read from the environment once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caps {
    pub title: bool,
    pub progress: bool,
    pub notify: Notify,
    pub bell: bool,
}

impl Caps {
    pub fn detect(env: impl Fn(&str) -> Option<String>) -> Self {
        let off = |name: &str| env(name).is_some_and(|v| v == "off");
        let program = env("TERM_PROGRAM").unwrap_or_default();
        // Inside tmux or screen these would need passthrough; inside herdr or Rex, the multiplexer notifies on its own
        // from the OSC 7501 reports (a notification of ours would come twice).
        let wrapped = env("TMUX").is_some() || env("STY").is_some() || env("HERDR_ENV").is_some_and(|v| v == "1") || program == "rex";
        let quiet = off("CORDATA_NOTIFY");
        let notify = match program.as_str() {
            _ if quiet || wrapped => Notify::Off,
            "iTerm.app" | "WezTerm" => Notify::Osc9,
            "ghostty" => Notify::Osc777,
            _ => Notify::Off,
        };
        Self {
            title: !off("CORDATA_TITLE"),
            progress: !wrapped && (program == "ghostty" || env("WT_SESSION").is_some()),
            notify,
            bell: !quiet,
        }
    }
}

/// The state to show for several sessions at once: an approval anywhere wins, then work, then something unseen.
pub fn overall(states: &[TabState]) -> TabState {
    [TabState::NeedsApproval, TabState::Working, TabState::Done]
        .into_iter()
        .find(|wanted| states.contains(wanted))
        .unwrap_or(TabState::Idle)
}

/// Control characters would end the sequence early or start another one.
fn clean(text: &str, max: usize) -> String {
    text.chars().map(|c| if c.is_control() { ' ' } else { c }).take(max).collect::<String>().trim().to_owned()
}

pub fn title_text(state: TabState, spinner: usize, thread: &str) -> String {
    let thread = clean(thread, 60);
    let glyph = match state {
        TabState::Working => Some(SPINNER[spinner % SPINNER.len()]),
        TabState::NeedsApproval => Some('⚠'),
        TabState::Done => Some('✓'),
        TabState::Connecting | TabState::Idle | TabState::Closed => None,
    };
    let name = if thread.is_empty() || thread == "New thread" { "cordata".to_owned() } else { format!("{thread} · cordata") };
    match glyph {
        Some(g) => format!("{g} {name}"),
        None => name,
    }
}

pub fn title_sequence(text: &str) -> String {
    format!("\x1b]2;{text}\x07")
}

/// Save and restore the title the terminal had before (xterm's title stack).
pub const PUSH_TITLE: &str = "\x1b[22;0t";
pub const POP_TITLE: &str = "\x1b[23;0t";

pub fn progress_sequence(state: TabState) -> &'static str {
    match state {
        TabState::Working => "\x1b]9;4;3\x07",
        // Paused/warning: the session waits on the person.
        TabState::NeedsApproval => "\x1b]9;4;4;100\x07",
        _ => "\x1b]9;4;0\x07",
    }
}

/// The Program Status Protocol report (OSC 7501, rev 0.4: Rex, herdr): pairs joined by `:`, `title` and `msg` in
/// base64. A report replaces its record, so each one repeats `app` and `title` ("Cordata"). A multiplexer that reads
/// it shows the state on Cordata's tab and notifies by its own settings.
pub fn osc_7501_sequence(state: TabState) -> &'static str {
    match state {
        // "Working"
        TabState::Working => "\x1b]7501;state=working:app=cordata:title=Q29yZGF0YQ==:msg=V29ya2luZw==\x07",
        // "Needs your approval"
        TabState::NeedsApproval => "\x1b]7501;state=blocked:kind=permission:app=cordata:title=Q29yZGF0YQ==:msg=TmVlZHMgeW91ciBhcHByb3ZhbA==\x07",
        // "Finished"
        TabState::Done => "\x1b]7501;state=done:app=cordata:title=Q29yZGF0YQ==:msg=RmluaXNoZWQ=\x07",
        TabState::Connecting | TabState::Idle | TabState::Closed => "\x1b]7501;state=idle:app=cordata:title=Q29yZGF0YQ==\x07",
    }
}

/// Removes every status record this terminal holds: Cordata is gone, so nothing of it should stay on the tab.
pub const OSC_7501_CLEAR: &str = "\x1b]7501;state=clear\x07";

pub fn notification(kind: Notify, title: &str, body: &str) -> Option<String> {
    // The sequences are `harness-notify`'s (one copy for every front end).
    match kind {
        Notify::Osc9 => Some(harness_notify::Osc::Nine.sequence(title, body)),
        Notify::Osc777 => Some(harness_notify::Osc::SevenSevenSeven.sequence(title, body)),
        Notify::Off => None,
    }
}

/// Remembers what was last written so each change is written once.
#[derive(Debug, Default)]
pub struct Shown {
    title: Option<String>,
    progress: Option<&'static str>,
    osc_7501: Option<&'static str>,
}

impl Shown {
    /// The bytes that bring the terminal up to date with `state`; empty when nothing changed.
    pub fn update(&mut self, caps: &Caps, state: TabState, spinner: usize, thread: &str) -> String {
        let mut out = String::new();
        if caps.title {
            let text = title_text(state, spinner, thread);
            if self.title.as_deref() != Some(text.as_str()) {
                out.push_str(&title_sequence(&text));
                self.title = Some(text);
            }
        }
        if caps.progress {
            let sequence = progress_sequence(state);
            if self.progress != Some(sequence) {
                out.push_str(sequence);
                self.progress = Some(sequence);
            }
        }
        let osc_7501 = osc_7501_sequence(state);
        if self.osc_7501 != Some(osc_7501) {
            out.push_str(osc_7501);
            self.osc_7501 = Some(osc_7501);
        }
        out
    }
}

/// What to write on the way in: the title the terminal had, saved.
pub fn enter(caps: &Caps) -> &'static str {
    if caps.title { PUSH_TITLE } else { "" }
}

/// What to write on the way out, a crash included: the progress bar cleared and the old title back.
pub fn restore(caps: &Caps) -> String {
    let mut out = String::new();
    out.push_str(OSC_7501_CLEAR);
    if caps.progress {
        out.push_str(progress_sequence(TabState::Idle));
    }
    if caps.title {
        out.push_str(POP_TITLE);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(vars: &[(&str, &str)]) -> Caps {
        let vars: Vec<(String, String)> = vars.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        Caps::detect(|name| vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()))
    }

    #[test]
    fn capabilities_follow_the_terminal_and_the_switches() {
        let ghostty = caps(&[("TERM_PROGRAM", "ghostty")]);
        assert!(ghostty.title && ghostty.progress && ghostty.bell);
        assert_eq!(ghostty.notify, Notify::Osc777);
        assert_eq!(caps(&[("TERM_PROGRAM", "iTerm.app")]).notify, Notify::Osc9);
        assert!(!caps(&[("TERM_PROGRAM", "iTerm.app")]).progress, "iTerm2 would show OSC 9;4 as a notification");
        let tmux = caps(&[("TERM_PROGRAM", "ghostty"), ("TMUX", "/tmp/x")]);
        assert!(!tmux.progress && tmux.notify == Notify::Off && tmux.title);
        assert_eq!(caps(&[("TERM_PROGRAM", "ghostty"), ("HERDR_ENV", "1")]).notify, Notify::Off);
        let quiet = caps(&[("TERM_PROGRAM", "iTerm.app"), ("CORDATA_NOTIFY", "off"), ("CORDATA_TITLE", "off")]);
        assert!(!quiet.bell && !quiet.title && quiet.notify == Notify::Off);
        assert!(caps(&[("WT_SESSION", "x")]).progress);
        let rex = caps(&[("TERM_PROGRAM", "rex")]);
        assert!(rex.notify == Notify::Off && !rex.progress && rex.title, "Rex notifies from OSC 7501 itself");
    }

    #[test]
    fn status_reports_follow_the_program_status_protocol() {
        use base64_free_decode as d;
        for state in [TabState::Working, TabState::NeedsApproval, TabState::Done, TabState::Idle] {
            let s = osc_7501_sequence(state);
            let body = s.strip_prefix("\x1b]7501;").and_then(|b| b.strip_suffix('\x07')).expect("one OSC 7501");
            // pairs := pair (":" pair)*, value := [A-Za-z0-9_.,+/=-]*
            for pair in body.split(':') {
                let (key, value) = pair.split_once('=').expect("key=value");
                assert!(!key.is_empty() && key.chars().all(|c| c.is_ascii_lowercase()), "{pair}");
                assert!(value.chars().all(|c| c.is_ascii_alphanumeric() || "_.,+/=-".contains(c)), "{pair}");
            }
            assert!(body.contains(":app=cordata:") && d(body, "title") == "Cordata", "{body}");
        }
        assert!(osc_7501_sequence(TabState::NeedsApproval).starts_with("\x1b]7501;state=blocked:kind=permission:"));
        assert_eq!(d(osc_7501_sequence(TabState::NeedsApproval), "msg"), "Needs your approval");
        assert_eq!(d(osc_7501_sequence(TabState::Done), "msg"), "Finished");
        assert!(restore(&caps(&[("TERM_PROGRAM", "rex")])).starts_with(OSC_7501_CLEAR));
    }

    /// The base64 value of `key` in a report, decoded (standard alphabet, test-only).
    fn base64_free_decode(report: &str, key: &str) -> String {
        let value = report.split([';', ':', '\x07']).find_map(|p| p.strip_prefix(&format!("{key}="))).expect(key);
        let table = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let bits: Vec<u8> = value.trim_end_matches('=').chars().map(|c| table.find(c).expect("base64") as u8).collect();
        let mut out = Vec::new();
        for chunk in bits.chunks(4) {
            let n = chunk.iter().enumerate().fold(0u32, |n, (i, b)| n | (u32::from(*b) << (18 - 6 * i)));
            out.extend(n.to_be_bytes()[1..chunk.len()].iter());
        }
        String::from_utf8(out).expect("utf-8")
    }

    #[test]
    fn the_overall_state_puts_an_approval_first() {
        use TabState::*;
        assert_eq!(overall(&[Idle, Working, NeedsApproval]), NeedsApproval);
        assert_eq!(overall(&[Done, Working]), Working);
        assert_eq!(overall(&[Idle, Done]), Done);
        assert_eq!(overall(&[Idle, Closed, Connecting]), Idle);
    }

    #[test]
    fn the_title_spins_while_working_and_says_why_otherwise() {
        assert_eq!(title_text(TabState::Working, 0, "fix the parser"), "⠋ fix the parser · cordata");
        assert_eq!(title_text(TabState::Working, 11, "x"), "⠙ x · cordata");
        assert_eq!(title_text(TabState::NeedsApproval, 0, "New thread"), "⚠ cordata");
        assert_eq!(title_text(TabState::Done, 0, ""), "✓ cordata");
        assert_eq!(title_text(TabState::Idle, 0, "a\x1b]0;evil\x07b"), "a ]0;evil b · cordata", "no escape gets through");
    }

    #[test]
    fn each_change_is_written_once() {
        let caps = caps(&[("TERM_PROGRAM", "ghostty")]);
        let mut shown = Shown::default();
        let first = shown.update(&caps, TabState::Working, 0, "t");
        assert!(first.contains("\x1b]2;⠋ t · cordata\x07") && first.contains("\x1b]9;4;3\x07") && first.contains(osc_7501_sequence(TabState::Working)));
        assert_eq!(shown.update(&caps, TabState::Working, 0, "t"), "");
        let next = shown.update(&caps, TabState::Working, 1, "t");
        assert!(next.contains('⠙') && !next.contains("9;4") && !next.contains("7501"), "the spinner moves, other sequences stay");
        assert!(shown.update(&caps, TabState::Idle, 1, "t").contains("\x1b]9;4;0\x07"));
        assert_eq!(restore(&caps), format!("{OSC_7501_CLEAR}\x1b]9;4;0\x07{POP_TITLE}"));
        assert_eq!(enter(&caps), PUSH_TITLE);
        let iterm = super::Caps { title: false, ..caps };
        assert_eq!(restore(&Caps { progress: false, ..iterm }), OSC_7501_CLEAR);
    }

    #[test]
    fn notifications_are_one_clean_sequence() {
        assert_eq!(notification(Notify::Osc9, "Cordata", "session 2 needs approval").unwrap(), "\x1b]9;Cordata: session 2 needs approval\x07");
        assert_eq!(notification(Notify::Osc777, "Cor;data", "a;b\x07c").unwrap(), "\x1b]777;notify;Cor,data;a,b c\x07");
        assert_eq!(notification(Notify::Off, "a", "b"), None);
    }
}
