//! Every store trait on plain files under one root:
//!
//! ```text
//! <root>/sessions/<id>.json
//! <root>/runs/<id>.json              {"version": n, "record": {...}}
//! <root>/events/<stream>.ndjson
//! <root>/usage.ndjson                {"pool": "...", "amount": n}
//! <root>/receipts/<id>.json          issued; renamed to <id>.used.json when consumed
//! ```
//!
//! Writes go through a sibling temporary file and a rename, so a crash never leaves half a file. Folders and files are
//! owner-only. Receipts rely on two atomic filesystem operations: an exclusive create to issue (an id is issued once)
//! and a rename to consume (two processes racing to redeem one receipt: exactly one rename succeeds). Run records assume
//! one writer per run (the runner), which the version precondition checks rather than locks.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::{EventLog, Receipt, ReceiptStore, Result, RunStore, SessionStore, StoreError, UsageMeter, Versioned, valid_id};

#[derive(Debug, Clone)]
pub struct JsonStore {
    root: PathBuf,
}

fn io(e: std::io::Error) -> StoreError {
    StoreError::Io(e.to_string())
}

fn private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(io)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).map_err(io)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = path.parent().ok_or_else(|| StoreError::Invalid(path.display().to_string()))?;
    private_dir(dir)?;
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    let mut file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp).map_err(io)?;
    file.write_all(bytes).and_then(|()| file.sync_all()).map_err(io)?;
    std::fs::rename(&tmp, path).map_err(io)
}

fn read_json(path: &Path, what: &str) -> Result<Value> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(StoreError::NotFound(what.to_owned())),
        Err(e) => return Err(io(e)),
    };
    serde_json::from_str(&text).map_err(|e| StoreError::Invalid(format!("{what}: {e}")))
}

/// The ids of `dir/*.json`, newest first (by modification time, then name).
fn ids_in(dir: &Path, skip_suffix: Option<&str>) -> Result<Vec<String>> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Ok(Vec::new()) };
    let mut found: Vec<(std::time::SystemTime, String)> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let id = name.strip_suffix(".json")?;
            if skip_suffix.is_some_and(|s| id.ends_with(s)) || valid_id(id).is_err() {
                return None;
            }
            Some((e.metadata().and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH), id.to_owned()))
        })
        .collect();
    found.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    Ok(found.into_iter().map(|(_, id)| id).collect())
}

impl JsonStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn file(&self, folder: &str, id: &str) -> Result<PathBuf> {
        Ok(self.root.join(folder).join(format!("{}.json", valid_id(id)?)))
    }

    /// Where a consumed receipt lies: `<id>.used.json` (the id itself is checked first).
    fn used_receipt(&self, id: &str) -> Result<PathBuf> {
        Ok(self.root.join("receipts").join(format!("{}.used.json", valid_id(id)?)))
    }

    fn append_line(&self, path: &Path, value: &Value) -> Result<()> {
        use std::os::unix::fs::OpenOptionsExt;
        private_dir(path.parent().expect("a file under the root"))?;
        let mut file = std::fs::OpenOptions::new().append(true).create(true).mode(0o600).open(path).map_err(io)?;
        writeln!(file, "{value}").map_err(io)
    }

    fn lines(path: &Path) -> Result<Vec<Value>> {
        match std::fs::read_to_string(path) {
            // A torn last line (a crash mid-append) is not an event yet.
            Ok(text) => Ok(text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(io(e)),
        }
    }
}

impl SessionStore for JsonStore {
    fn save_session(&self, id: &str, session: &Value) -> Result<()> {
        write_atomic(&self.file("sessions", id)?, session.to_string().as_bytes())
    }

    fn load_session(&self, id: &str) -> Result<Value> {
        read_json(&self.file("sessions", id)?, id)
    }

    fn list_sessions(&self) -> Result<Vec<String>> {
        ids_in(&self.root.join("sessions"), None)
    }

    fn delete_session(&self, id: &str) -> Result<()> {
        match std::fs::remove_file(self.file("sessions", id)?) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(StoreError::NotFound(id.to_owned())),
            other => other.map_err(io),
        }
    }
}

impl RunStore for JsonStore {
    fn load_run(&self, run_id: &str) -> Result<Versioned> {
        serde_json::from_value(read_json(&self.file("runs", run_id)?, run_id)?).map_err(|e| StoreError::Invalid(format!("{run_id}: {e}")))
    }

    fn save_run(&self, run_id: &str, record: &Value, expected: Option<u64>) -> Result<u64> {
        let current = match self.load_run(run_id) {
            Ok(v) => Some(v.version),
            Err(StoreError::NotFound(_)) => None,
            Err(e) => return Err(e),
        };
        if current != expected {
            return Err(StoreError::Conflict(format!("{run_id} is at version {current:?}, not {expected:?}")));
        }
        let version = current.map_or(1, |v| v + 1);
        write_atomic(&self.file("runs", run_id)?, json!({"version": version, "record": record}).to_string().as_bytes())?;
        Ok(version)
    }

    fn list_runs(&self) -> Result<Vec<String>> {
        ids_in(&self.root.join("runs"), None)
    }
}

impl EventLog for JsonStore {
    fn append(&self, stream: &str, event: &Value) -> Result<u64> {
        let path = self.root.join("events").join(format!("{}.ndjson", valid_id(stream)?));
        let at = Self::lines(&path)?.len() as u64;
        self.append_line(&path, event)?;
        Ok(at)
    }

    fn read(&self, stream: &str, from: u64) -> Result<Vec<Value>> {
        let path = self.root.join("events").join(format!("{}.ndjson", valid_id(stream)?));
        Ok(Self::lines(&path)?.into_iter().skip(from as usize).collect())
    }
}

impl UsageMeter for JsonStore {
    fn record_usage(&self, pool: &str, amount: f64) -> Result<()> {
        if !amount.is_finite() {
            return Err(StoreError::Invalid(format!("usage {amount}")));
        }
        self.append_line(&self.root.join("usage.ndjson"), &json!({"pool": valid_id(pool)?, "amount": amount}))
    }

    fn total_usage(&self, pool: &str) -> Result<f64> {
        let rows = Self::lines(&self.root.join("usage.ndjson"))?;
        Ok(rows.iter().filter(|r| r["pool"] == pool).filter_map(|r| r["amount"].as_f64()).sum())
    }
}

impl ReceiptStore for JsonStore {
    fn put(&self, receipt: &Receipt) -> Result<()> {
        use std::os::unix::fs::OpenOptionsExt;
        let issued = self.file("receipts", &receipt.id)?;
        let used = self.used_receipt(&receipt.id)?;
        private_dir(issued.parent().expect("a file under the root"))?;
        if used.exists() {
            return Err(StoreError::Conflict(format!("receipt {} was already issued and used", receipt.id)));
        }
        let text = serde_json::to_string(receipt).map_err(|e| StoreError::Invalid(e.to_string()))?;
        // Exclusive create: an id is issued once, whoever races for it.
        let mut file = match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&issued) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Err(StoreError::Conflict(format!("receipt {} already issued", receipt.id))),
            Err(e) => return Err(io(e)),
        };
        file.write_all(text.as_bytes()).and_then(|()| file.sync_all()).map_err(io)
    }

    fn consume(&self, id: &str, tool: &str, args_sha256: &str, content_sha256: &str) -> Result<Receipt> {
        let issued = self.file("receipts", id)?;
        let used = self.used_receipt(id)?;
        let receipt: Receipt = match read_json(&issued, id) {
            Ok(value) => serde_json::from_value(value).map_err(|e| StoreError::Invalid(format!("{id}: {e}")))?,
            Err(StoreError::NotFound(_)) if used.exists() => return Err(StoreError::Conflict(format!("receipt {id} was already used"))),
            Err(e) => return Err(e),
        };
        if receipt.id != id || receipt.tool != tool || receipt.args_sha256 != args_sha256 || receipt.content_sha256 != content_sha256 {
            return Err(StoreError::Mismatch(format!("receipt {id} approves another call")));
        }
        // The rename is the consume: of two redeemers, exactly one moves the file.
        match std::fs::rename(&issued, &used) {
            Ok(()) => Ok(receipt),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(StoreError::Conflict(format!("receipt {id} was already used"))),
            Err(e) => Err(io(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, JsonStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonStore::new(dir.path().join("store"));
        (dir, store)
    }

    #[test]
    fn sessions_round_trip_and_ids_cannot_escape() {
        let (_dir, s) = store();
        s.save_session("s1", &json!({"m": 1})).unwrap();
        assert_eq!(s.load_session("s1").unwrap(), json!({"m": 1}));
        assert_eq!(s.list_sessions().unwrap(), ["s1"]);
        s.delete_session("s1").unwrap();
        assert!(matches!(s.load_session("s1"), Err(StoreError::NotFound(_))));
        for bad in ["../x", "a/b", "", ".hidden"] {
            assert!(matches!(s.save_session(bad, &json!({})), Err(StoreError::Invalid(_))), "{bad}");
        }
    }

    #[test]
    fn a_stale_run_writer_conflicts() {
        let (_dir, s) = store();
        assert_eq!(s.save_run("run-1", &json!({"state": "plan"}), None).unwrap(), 1);
        assert!(matches!(s.save_run("run-1", &json!({}), None), Err(StoreError::Conflict(_))), "it exists now");
        assert_eq!(s.save_run("run-1", &json!({"state": "execute"}), Some(1)).unwrap(), 2);
        assert!(matches!(s.save_run("run-1", &json!({"state": "stale"}), Some(1)), Err(StoreError::Conflict(_))));
        assert_eq!(s.load_run("run-1").unwrap(), Versioned { version: 2, record: json!({"state": "execute"}) });
        assert_eq!(s.list_runs().unwrap(), ["run-1"]);
    }

    #[test]
    fn events_append_in_order_and_usage_sums_per_pool() {
        let (_dir, s) = store();
        assert_eq!(s.append("run-1", &json!({"kind": "state"})).unwrap(), 0);
        assert_eq!(s.append("run-1", &json!({"kind": "usage"})).unwrap(), 1);
        assert_eq!(s.read("run-1", 1).unwrap(), [json!({"kind": "usage"})]);
        s.record_usage("claude_code", 0.5).unwrap();
        s.record_usage("claude_code", 0.25).unwrap();
        s.record_usage("ollama", 1.0).unwrap();
        assert_eq!(s.total_usage("claude_code").unwrap(), 0.75);
        assert!(s.record_usage("x", f64::NAN).is_err());
    }
}
