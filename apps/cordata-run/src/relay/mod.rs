//! The relay (shunt plan S13, decisions 11–14): when an interactive `claude` session nears its usage limit, carry the
//! work to `agy` or `grok` in the same terminal.
//!
//! * [`statusline`]: Claude's `statusLine` command. Records `rate_limits` as `claude_code` signals, keeps a session
//!   file, notifies at 80 % and 95 %, prints a segment after the chained command's output.
//! * [`handoff`]: `cordata relay`: a `HandoffPacket` from the session's diff and transcript extract, fenced, and the
//!   next CLI started with it.
//! * [`install`]: puts the status line into `~/.claude/settings.json`, keeping what was there as the chained command.
//!
//! State lives in `<cordata home>/relay/`: `sessions/<id>.json`, `notified.json`, `chain.json`.

pub mod handoff;
pub mod install;
pub mod statusline;
pub mod transcript;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// What the status line learned about one Claude session.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Session {
    pub session_id: String,
    pub cwd: String,
    #[serde(default)]
    pub project_dir: String,
    #[serde(default)]
    pub transcript_path: String,
    #[serde(default)]
    pub model: String,
    /// `HEAD` when the status line first saw the session: the diff base for the relay.
    #[serde(default)]
    pub base_head: Option<String>,
    pub first_seen: f64,
    pub last_seen: f64,
}

pub fn relay_dir(home: &Path) -> PathBuf {
    home.join("relay")
}

/// A session id safe to use as a file name, or `None`.
pub fn safe_id(id: &str) -> Option<&str> {
    (!id.is_empty() && id.len() <= 128 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')).then_some(id)
}

pub fn session_path(home: &Path, id: &str) -> Option<PathBuf> {
    safe_id(id).map(|id| relay_dir(home).join("sessions").join(format!("{id}.json")))
}

pub fn load_session(home: &Path, id: &str) -> Option<Session> {
    serde_json::from_str(&std::fs::read_to_string(session_path(home, id)?).ok()?).ok()
}

pub fn save_session(home: &Path, session: &Session) -> std::io::Result<()> {
    let path = session_path(home, &session.session_id).ok_or_else(|| std::io::Error::other("unsafe session id"))?;
    write_atomic(&path, &serde_json::to_vec_pretty(session).expect("serializes"))
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

/// Session files untouched this long are removed by [`prune_sessions`].
pub const SESSION_KEEP: Duration = Duration::from_secs(30 * 86_400);

/// Remove session files whose mtime is older than `max_age`. Called when a session is first seen, so it runs once
/// per new session, not on every status-line update.
pub fn prune_sessions(home: &Path, max_age: Duration) {
    let Some(cutoff) = std::time::SystemTime::now().checked_sub(max_age) else { return };
    for e in std::fs::read_dir(relay_dir(home).join("sessions")).into_iter().flatten().flatten() {
        let old = e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t < cutoff);
        if old && e.path().extension().is_some_and(|x| x == "json") {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// Every recorded session, newest `last_seen` first.
pub fn sessions(home: &Path) -> Vec<Session> {
    let mut out: Vec<Session> = std::fs::read_dir(relay_dir(home).join("sessions"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| serde_json::from_str(&std::fs::read_to_string(e.path()).ok()?).ok())
        .collect();
    out.sort_by(|a: &Session, b: &Session| b.last_seen.total_cmp(&a.last_seen));
    out
}

/// The newest session that ran in `cwd` (its `cwd` or `project_dir`, or a folder inside it).
pub fn session_for(home: &Path, cwd: &Path) -> Option<Session> {
    let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    sessions(home).into_iter().find(|s| {
        [&s.cwd, &s.project_dir].iter().filter(|d| !d.is_empty()).any(|d| {
            let d = Path::new(d.as_str());
            let d = d.canonicalize().unwrap_or_else(|_| d.to_path_buf());
            d == cwd || d.starts_with(&cwd)
        })
    })
}

/// Decision 11: the relay reads a transcript only when it is the file Claude named for this session, under
/// `~/.claude/projects/`, ending `<session_id>.jsonl`. Returns the resolved path. No home folder, no transcript: a
/// relative `.claude/projects` would be the repository's own.
pub fn transcript_allowed(path: &str, session_id: &str, user_home: Option<&Path>) -> Option<PathBuf> {
    let user_home = user_home.filter(|h| h.is_absolute())?;
    let id = safe_id(session_id)?;
    let resolved = Path::new(path).canonicalize().ok()?;
    let root = user_home.join(".claude").join("projects").canonicalize().ok()?;
    let named = resolved.file_name().is_some_and(|n| n == format!("{id}.jsonl").as_str());
    (resolved.starts_with(&root) && named && resolved.is_file()).then_some(resolved)
}

/// The last `max` bytes of a file, from the first whole line.
pub fn read_tail(path: &Path, max: u64) -> std::io::Result<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    let start = len.saturating_sub(max);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    Ok(if start > 0 { text.split_once('\n').map_or(String::new(), |(_, rest)| rest.to_owned()) } else { text })
}

/// The most of a `git` answer the relay keeps: a patch past this is cut anyway (`handoff::MAX_PATCH_CHARS`).
pub const GIT_MAX_BYTES: u64 = 4 << 20;

/// `git -C cwd args…` stdout within `timeout`, or `None` when git fails or is slow.
pub fn git(cwd: &Path, args: &[&str], timeout: Duration) -> Option<String> {
    crate::proc::run(Command::new("git").arg("-C").arg(cwd).args(args), None, timeout, GIT_MAX_BYTES).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_session_files_are_pruned_by_mtime() {
        let home = tempfile::tempdir().unwrap();
        for id in ["old", "new"] {
            save_session(home.path(), &Session { session_id: id.into(), ..Default::default() }).unwrap();
        }
        let old = std::fs::File::options().write(true).open(session_path(home.path(), "old").unwrap()).unwrap();
        old.set_modified(std::time::SystemTime::now() - Duration::from_secs(31 * 86_400)).unwrap();
        prune_sessions(home.path(), SESSION_KEEP);
        assert!(load_session(home.path(), "old").is_none());
        assert!(load_session(home.path(), "new").is_some());
    }

    #[test]
    fn session_ids_must_be_plain_names() {
        assert_eq!(safe_id("d103d343-bfd6_45ec"), Some("d103d343-bfd6_45ec"));
        for bad in ["", "../x", "a/b", "a.json", &"x".repeat(129)] {
            assert_eq!(safe_id(bad), None, "{bad}");
        }
    }

    #[test]
    fn only_the_named_transcript_under_claude_projects_is_read() {
        let home = tempfile::tempdir().unwrap();
        let projects = home.path().join(".claude/projects/-repo");
        std::fs::create_dir_all(&projects).unwrap();
        let good = projects.join("abc.jsonl");
        std::fs::write(&good, "{}").unwrap();
        let elsewhere = home.path().join("abc.jsonl");
        std::fs::write(&elsewhere, "{}").unwrap();
        std::fs::write(projects.join("other.jsonl"), "{}").unwrap();
        let h = Some(home.path());
        assert!(transcript_allowed(good.to_str().unwrap(), "abc", h).is_some());
        assert!(transcript_allowed(elsewhere.to_str().unwrap(), "abc", h).is_none(), "outside ~/.claude/projects");
        assert!(transcript_allowed(projects.join("other.jsonl").to_str().unwrap(), "abc", h).is_none(), "another session");
        let sneaky = projects.join("../../../abc.jsonl");
        assert!(transcript_allowed(sneaky.to_str().unwrap(), "abc", h).is_none(), "`..` out");
        assert!(transcript_allowed(good.to_str().unwrap(), "../abc", h).is_none());
        assert!(transcript_allowed(good.to_str().unwrap(), "abc", None).is_none(), "no home, no transcript");
        assert!(transcript_allowed(good.to_str().unwrap(), "abc", Some(Path::new("relative"))).is_none());
    }

    #[test]
    fn the_newest_session_in_a_folder_wins() {
        let home = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let cwd = repo.path().to_string_lossy().into_owned();
        for (id, seen, dir) in [("old", 1.0, cwd.clone()), ("new", 2.0, cwd.clone()), ("away", 3.0, "/elsewhere".to_owned())] {
            save_session(home.path(), &Session { session_id: id.into(), cwd: dir, last_seen: seen, ..Default::default() }).unwrap();
        }
        assert_eq!(session_for(home.path(), repo.path()).map(|s| s.session_id), Some("new".into()));
        assert!(load_session(home.path(), "../old").is_none());
    }

    #[test]
    fn a_tail_starts_at_a_whole_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        std::fs::write(&path, "first line\nsecond\nthird\n").unwrap();
        assert_eq!(read_tail(&path, 9).unwrap(), "third\n");
        assert_eq!(read_tail(&path, 1000).unwrap(), "first line\nsecond\nthird\n");
    }
}
