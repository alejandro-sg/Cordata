//! A run's control file: how a front door that did not start this process pauses or
//! cancels it. One JSON line per request appended to `<run>/control.ndjson`; the machine polls it at every safe point.
//! Lines are `harness_protocol::ControlLine`s, written and read through the same types (harness RFC M1b), so a field
//! one side spells differently is refused instead of ignored (B1).
//!
//! A request with `"now": true` also asks to stop the worker call in flight; this binary treats it as an ordinary
//! request (honoured at the next safe point).

use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::Mutex;

use cordata_orchestrator::machine::{ControlRequest, RunControls};
use harness_protocol::{ControlCommand, ControlLine, Decision};

pub struct FileControls {
    path: Option<PathBuf>,
    state: Mutex<(u64, Option<ControlRequest>)>,
}

impl FileControls {
    pub fn new(path: Option<PathBuf>) -> Self {
        Self { path, state: Mutex::new((0, None)) }
    }

    fn poll(&self) {
        let Some(path) = &self.path else { return };
        let mut state = self.state.lock().unwrap();
        let Ok(size) = std::fs::metadata(path).map(|m| m.len()) else { return };
        if size <= state.0 {
            return;
        }
        let Ok(mut file) = std::fs::File::open(path) else { return };
        if file.seek(SeekFrom::Start(state.0)).is_err() {
            return;
        }
        let mut data = Vec::new();
        if file.read_to_end(&mut data).is_err() {
            return;
        }
        let complete = data.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        state.0 += complete as u64;
        for line in data[..complete].split(|b| *b == b'\n') {
            // Only a known, well-formed request counts; anything else is skipped, as it always was.
            if let Some(line) = ControlLine::parse(line) {
                state.1 = Some(request_of(line.command));
            }
        }
    }
}

/// The orchestrator's view of a request (its `ControlRequest` keeps string kinds until the run kernel moves, M6a).
fn request_of(command: ControlCommand) -> ControlRequest {
    let kind = command.kind().to_owned();
    let (by, restore, step, text, allowed) = match command {
        ControlCommand::Pause { restore, by, .. } | ControlCommand::Cancel { restore, by, .. } => (by, restore, None, None, None),
        ControlCommand::Say { step, text, by } => (by, false, step, text, None),
        ControlCommand::Interrupt { step, text, by } => (by, false, step, text, None),
        ControlCommand::Answer { step, text, by } => (by, false, step, Some(text), None),
        ControlCommand::Permission { step, decision, by } => (by, false, Some(step), None, Some(decision == Decision::Allow)),
    };
    ControlRequest { kind, by, restore, step, text, allowed }
}

impl RunControls for FileControls {
    fn pending(&self) -> Option<ControlRequest> {
        self.poll();
        self.state.lock().unwrap().1.clone()
    }

    fn clear(&self) {
        self.state.lock().unwrap().1 = None;
    }
}

fn append(run_dir: &std::path::Path, command: ControlCommand) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::create_dir_all(run_dir)?;
    let mut out = std::fs::OpenOptions::new().append(true).create(true).mode(0o600).open(run_dir.join("control.ndjson"))?;
    writeln!(out, "{}", ControlLine { command, at: cordata_checkpoints::now() }.to_line())
}

/// Appends one request line to a run's control file (what `cordata pause|cancel` and front doors do). `kind` is
/// `pause` or `cancel`.
pub fn request(run_dir: &std::path::Path, kind: &str, now: bool, restore: bool, by: &str) -> std::io::Result<()> {
    let by = by.to_owned();
    let command = match kind {
        "pause" => ControlCommand::Pause { now, restore, by },
        "cancel" => ControlCommand::Cancel { now, restore, by },
        other => return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("not a pause or cancel: {other}"))),
    };
    append(run_dir, command)
}

/// Answers a parked step on a run that is still going: one `answer` line, which the run's executor picks up. The text is
/// the person's own, so it rides the step's task as their direction.
pub fn answer(run_dir: &std::path::Path, step: &str, text: &str, by: &str) -> std::io::Result<()> {
    append(run_dir, ControlCommand::Answer { step: Some(step.to_owned()), text: text.to_owned(), by: by.to_owned() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_arrive_whole_lines_at_a_time_and_clear() {
        let dir = tempfile::tempdir().unwrap();
        let controls = FileControls::new(Some(dir.path().join("control.ndjson")));
        assert!(controls.pending().is_none(), "no file yet");
        request(dir.path(), "pause", false, false, "me").unwrap();
        let r = controls.pending().unwrap();
        assert_eq!((r.kind.as_str(), r.by.as_str(), r.restore), ("pause", "me", false));
        controls.clear();
        assert!(controls.pending().is_none(), "consumed");
        // A half-written line is not read until it is complete.
        std::fs::OpenOptions::new().append(true).open(dir.path().join("control.ndjson")).unwrap().write_all_at_end(b"{\"cmd\":\"cancel\",\"restore\":true");
        assert!(controls.pending().is_none());
        std::fs::OpenOptions::new().append(true).open(dir.path().join("control.ndjson")).unwrap().write_all_at_end(b"}\ngarbage\n");
        let r = controls.pending().unwrap();
        assert_eq!((r.kind.as_str(), r.restore), ("cancel", true));
        assert!(FileControls::new(None).pending().is_none());
    }

    /// B1: the window's old `allow` line was never read; a permission arrives only with a typed decision.
    #[test]
    fn a_permission_needs_a_typed_decision() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("control.ndjson");
        let controls = FileControls::new(Some(path.clone()));
        std::fs::write(&path, "{\"cmd\":\"permission\",\"step\":\"s1\",\"allow\":true}\n").unwrap();
        assert!(controls.pending().is_none(), "the misspelled line is refused");
        std::fs::OpenOptions::new().append(true).open(&path).unwrap().write_all_at_end(b"{\"cmd\":\"permission\",\"step\":\"s1\",\"decision\":\"deny\"}\n");
        let r = controls.pending().unwrap();
        assert_eq!((r.kind.as_str(), r.step.as_deref(), r.allowed), ("permission", Some("s1"), Some(false)));
        assert!(request(dir.path(), "permission", false, false, "me").is_err(), "request writes only pause and cancel");
    }

    trait AppendExt {
        fn write_all_at_end(self, bytes: &[u8]);
    }
    impl AppendExt for std::fs::File {
        fn write_all_at_end(mut self, bytes: &[u8]) {
            use std::io::Write;
            self.write_all(bytes).unwrap();
        }
    }
}
