//! `harness-notify`: how a notification reaches the person (harness RFC M8a, L3). When to notify is decided once, in
//! `harness-ui-model`; this crate holds the backends that were copied in four places (the terminal's OSC sequences,
//! the app's and the detached run's `osascript`).
//!
//! A system notification (Notification Center) is posted only from a real build: a debug or test binary (under cargo's
//! `target/`, not a release profile) stays silent unless `CORDATA_NOTIFY=on`, so test runs never fill
//! Notification Center. `CORDATA_NOTIFY=off` silences every backend here (the packaged app's own Notification Center
//! path is the app's, and follows its Settings).

pub mod ntfy;

use harness_ui_model::Notification;

/// What a backend did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Posted,
    Silenced(&'static str),
}

pub trait Notifier: Send + Sync {
    fn notify(&self, notification: &Notification) -> Outcome;
}

/// `CORDATA_NOTIFY=off`.
pub fn quiet() -> bool {
    std::env::var_os("CORDATA_NOTIFY").is_some_and(|v| v == "off")
}

/// A debug or test binary cargo built in place (under `target/`, not in a release profile). `make tui-build`'s
/// `target/release` binaries, which `bin/cordata` runs, are the person's real build and do notify.
pub fn dev_build(exe: &std::path::Path) -> bool {
    let has = |name: &str| exe.components().any(|c| c.as_os_str() == name);
    // `deps/` holds test binaries, in every profile (`cargo test --release` included).
    has("target") && (has("deps") || (!has("release") && !has("app-release")))
}

/// Whether a system notification may be posted from this process.
pub fn system_allowed() -> Result<(), &'static str> {
    if quiet() {
        return Err("CORDATA_NOTIFY=off");
    }
    // `CORDATA_APP_NOTIFY=1` is the window's older opt-in for development builds; it still counts.
    let opted_in = std::env::var_os("CORDATA_NOTIFY").is_some_and(|v| v == "on") || std::env::var_os("CORDATA_APP_NOTIFY").is_some_and(|v| v == "1");
    if !opted_in && std::env::current_exe().is_ok_and(|exe| dev_build(&exe)) {
        return Err("a development or test build (CORDATA_NOTIFY=on posts anyway)");
    }
    Ok(())
}

/// Posts nothing.
#[derive(Debug, Default, Clone, Copy)]
pub struct Silent;

impl Notifier for Silent {
    fn notify(&self, _notification: &Notification) -> Outcome {
        Outcome::Silenced("silent backend")
    }
}

/// A macOS notification through `/usr/bin/osascript`. The text goes in as arguments to AppleScript's `on run`, never
/// into the script, so it cannot be read as AppleScript.
#[derive(Debug, Default, Clone, Copy)]
pub struct Osascript;

impl Notifier for Osascript {
    fn notify(&self, n: &Notification) -> Outcome {
        if !cfg!(target_os = "macos") {
            return Outcome::Silenced("not macOS");
        }
        if let Err(why) = system_allowed() {
            return Outcome::Silenced(why);
        }
        let spawned = std::process::Command::new("/usr/bin/osascript")
            .args(["-e", "on run argv", "-e", "display notification (item 2 of argv) with title (item 1 of argv)", "-e", "end run", &n.title, &n.body])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        if spawned.is_ok() { Outcome::Posted } else { Outcome::Silenced("osascript did not start") }
    }
}

/// Through Rex when this process runs in a Rex terminal (`REX_BLOCK` set), else [`Osascript`]. Rex shows an OSC 777
/// notification with its own title ("Cordata"), where `osascript` posts as Script Editor. A command Claude Code runs,
/// such as its status line, has no controlling terminal and a captured stdout, so the sequence goes to the nearest
/// ancestor's terminal: a pty of this user that the process descends from.
#[derive(Debug, Default, Clone, Copy)]
pub struct Auto;

impl Notifier for Auto {
    fn notify(&self, n: &Notification) -> Outcome {
        if std::env::var_os("REX_BLOCK").is_none() {
            return Osascript.notify(n);
        }
        if let Err(why) = system_allowed() {
            return Outcome::Silenced(why);
        }
        let Some(tty) = ancestor_tty() else { return Osascript.notify(n) };
        // Write only to an existing terminal device: never create or truncate a file.
        let written = std::fs::OpenOptions::new().write(true).open(&tty).and_then(|mut f| {
            use std::io::Write as _;
            f.write_all(Osc::SevenSevenSeven.sequence(&n.title, &n.body).as_bytes())
        });
        if written.is_ok() { Outcome::Posted } else { Osascript.notify(n) }
    }
}

/// The terminal device of this process or its nearest ancestor that has one (`ps`, at most 8 levels).
pub fn ancestor_tty() -> Option<std::path::PathBuf> {
    let mut pid = std::process::id();
    for _ in 0..8 {
        let out = std::process::Command::new("/bin/ps").args(["-o", "ppid=,tty=", "-p", &pid.to_string()]).stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null()).output().ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        let mut fields = text.split_whitespace();
        let (ppid, tty) = (fields.next()?.parse::<u32>().ok()?, fields.next().unwrap_or("??"));
        if let Some(device) = tty_device(tty) {
            return Some(device);
        }
        if ppid <= 1 {
            return None;
        }
        pid = ppid;
    }
    None
}

/// `ps`'s tty column as a device path: `ttys003` → `/dev/ttys003`; `??` (none) and anything else → `None`.
fn tty_device(column: &str) -> Option<std::path::PathBuf> {
    let name = if column.starts_with("tty") { column.to_owned() } else { format!("tty{column}") };
    let plain = column != "??" && !column.is_empty() && name.len() <= 16 && name.chars().all(|c| c.is_ascii_alphanumeric());
    plain.then(|| std::path::Path::new("/dev").join(name))
}

/// A terminal's notification sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Osc {
    /// `OSC 9 ; text` (iTerm2, Ghostty, WezTerm).
    Nine,
    /// `OSC 777 ; notify ; title ; body` (Ghostty, foot, urxvt).
    SevenSevenSeven,
}

/// Control characters would end the sequence early or start another one.
fn clean(text: &str, max: usize) -> String {
    text.chars().map(|c| if c.is_control() { ' ' } else { c }).take(max).collect::<String>().trim().to_owned()
}

impl Osc {
    /// The bytes that show `n` in this terminal.
    pub fn sequence(self, title: &str, body: &str) -> String {
        let (title, body) = (clean(title, 60), clean(body, 200));
        match self {
            Osc::Nine => format!("\x1b]9;{title}: {body}\x07"),
            Osc::SevenSevenSeven => format!("\x1b]777;notify;{};{}\x07", title.replace(';', ","), body.replace(';', ",")),
        }
    }
}

impl Notifier for Osc {
    fn notify(&self, n: &Notification) -> Outcome {
        use std::io::Write as _;
        if quiet() {
            return Outcome::Silenced("CORDATA_NOTIFY=off");
        }
        let mut out = std::io::stdout();
        if out.write_all(self.sequence(&n.title, &n.body).as_bytes()).and_then(|()| out.flush()).is_ok() { Outcome::Posted } else { Outcome::Silenced("stdout closed") }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test binaries live under `target/`: a system notification from one is never posted (the M8a gate).
    #[test]
    fn silent_under_test() {
        let exe = std::env::current_exe().unwrap();
        let opted_in = std::env::var_os("CORDATA_NOTIFY").is_some_and(|v| v == "on") || std::env::var_os("CORDATA_APP_NOTIFY").is_some_and(|v| v == "1");
        // A custom CARGO_TARGET_DIR may not be called `target`; the path checks below still cover the rule.
        if dev_build(&exe) && !opted_in {
            assert!(system_allowed().is_err());
            let n = Notification { title: "Cordata".into(), body: "test".into() };
            assert!(matches!(Osascript.notify(&n), Outcome::Silenced(_)), "nothing reached Notification Center");
        }
        assert!(!dev_build(std::path::Path::new("/Applications/Cordata.app/Contents/MacOS/cordata-app")));
        assert!(!dev_build(std::path::Path::new("/r/Cordata/target/release/cordata-run")), "make tui-build output notifies");
        assert!(dev_build(std::path::Path::new("/r/Cordata/target/debug/deps/cordata_run-1a2b")));
        assert!(dev_build(std::path::Path::new("/r/Cordata/target/release/deps/harness_notify-9f")), "release test binaries too");
        assert_eq!(Silent.notify(&Notification { title: String::new(), body: String::new() }), Outcome::Silenced("silent backend"));
    }

    #[test]
    fn a_ps_tty_column_becomes_a_device_or_nothing() {
        assert_eq!(tty_device("ttys003"), Some(std::path::PathBuf::from("/dev/ttys003")));
        assert_eq!(tty_device("s003"), Some(std::path::PathBuf::from("/dev/ttys003")), "the short form some ps print");
        for none in ["??", "", "../x", "ttys0/../../etc", "ttyreallyreallylongname"] {
            assert_eq!(tty_device(none), None, "{none}");
        }
    }

    #[test]
    fn osc_sequences_carry_no_control_characters() {
        assert_eq!(Osc::Nine.sequence("Cordata", "run 7f3a\x07 needs you"), "\x1b]9;Cordata: run 7f3a  needs you\x07");
        assert_eq!(Osc::SevenSevenSeven.sequence("a;b", "c"), "\x1b]777;notify;a,b;c\x07");
    }
}
