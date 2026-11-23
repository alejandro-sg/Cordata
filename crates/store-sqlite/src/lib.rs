//! `store-sqlite`: L3 generic SQLite WAL implementation of [`harness_store`] traits (`RunStore`, `EventLog`,
//! `UsageMeter`, `SessionStore`, `ReceiptStore`) and [`harness_orchestra::HandoffStore`] (harness RFC M6a).
//!
//! Keeps the `orch_runs`, `events`, and `handoff_packets` tables compatible with existing `~/.cordata/state.db` files,
//! adding a `version` column to `orch_runs` when absent so optimistic concurrency preconditions work across restarts.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use harness_orchestra::HandoffStore;
use harness_store::{
    EventLog, Receipt, ReceiptStore, Result, RunStore, SessionStore, StoreError, UsageMeter, Versioned, valid_id,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

const BUSY_TIMEOUT_MS: u64 = 5000;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS orch_runs (
    run_id      TEXT PRIMARY KEY,
    created_ts  REAL NOT NULL,
    updated_ts  REAL NOT NULL,
    cwd         TEXT NOT NULL,
    goal        TEXT NOT NULL,
    state       TEXT NOT NULL,
    record_json TEXT NOT NULL,
    version     INTEGER NOT NULL DEFAULT 1
);
CREATE INDEX IF NOT EXISTS orch_runs_updated ON orch_runs(updated_ts);
CREATE TABLE IF NOT EXISTS events (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    ts         REAL NOT NULL,
    session_id TEXT,
    kind       TEXT NOT NULL,
    payload    TEXT NOT NULL,
    source     TEXT
);
CREATE INDEX IF NOT EXISTS events_session_ts ON events(session_id, ts);
CREATE INDEX IF NOT EXISTS events_kind_ts    ON events(kind, ts);
CREATE TRIGGER IF NOT EXISTS events_no_update
BEFORE UPDATE ON events BEGIN
    SELECT RAISE(ABORT, 'events is append-only');
END;
CREATE TABLE IF NOT EXISTS handoff_packets (
    handoff_id  TEXT PRIMARY KEY,
    session_id  TEXT NOT NULL,
    ts          REAL NOT NULL,
    step_id     TEXT NOT NULL,
    from_worker TEXT NOT NULL,
    to_worker   TEXT,
    reason      TEXT NOT NULL,
    packet_json TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS handoff_packets_session ON handoff_packets(session_id, ts);
CREATE TABLE IF NOT EXISTS sessions (
    id           TEXT PRIMARY KEY,
    updated_ts   REAL NOT NULL,
    session_json TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS usage_meter (
    id     INTEGER PRIMARY KEY AUTOINCREMENT,
    ts     REAL NOT NULL,
    pool   TEXT NOT NULL,
    amount REAL NOT NULL
);
CREATE INDEX IF NOT EXISTS usage_meter_pool ON usage_meter(pool);
CREATE TABLE IF NOT EXISTS receipts (
    id             TEXT PRIMARY KEY,
    tool           TEXT NOT NULL,
    args_sha256    TEXT NOT NULL,
    content_sha256 TEXT NOT NULL,
    issued_by      TEXT NOT NULL,
    issued_at      REAL NOT NULL,
    consumed       INTEGER NOT NULL DEFAULT 0
);
";

fn db_err(e: rusqlite::Error) -> StoreError {
    StoreError::Io(format!("sqlite: {e}"))
}

fn io_err(e: std::io::Error) -> StoreError {
    StoreError::Io(e.to_string())
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// `$CORDATA_STATE_DB`, else `$CORDATA_HOME/state.db`, else `~/.cordata/state.db`.
pub fn default_path() -> PathBuf {
    if let Some(path) = std::env::var_os("CORDATA_STATE_DB") {
        return PathBuf::from(path);
    }
    let home = harness_security::env::var_cordata_home()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(harness_security::env::var_home().unwrap_or_default()).join(".cordata"));
    home.join("state.db")
}

/// Keep the SQLite database and its WAL/SHM sidecars owner-only (`0600`).
pub fn make_private(path: &Path) -> Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(io_err)?;
    }
    if !path.exists() {
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)
            .map_err(io_err)?;
    }
    for suffix in ["", "-wal", "-shm"] {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        let candidate = PathBuf::from(name);
        if candidate.exists() {
            std::fs::set_permissions(&candidate, std::fs::Permissions::from_mode(0o600)).map_err(io_err)?;
        }
    }
    Ok(())
}

fn migrate_orch_runs(conn: &Connection) -> std::result::Result<(), rusqlite::Error> {
    let have: Vec<String> = conn
        .prepare("PRAGMA table_info(orch_runs)")?
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<std::result::Result<_, _>>()?;
    if !have.iter().any(|c| c == "version") {
        let _ = conn.execute("ALTER TABLE orch_runs ADD COLUMN version INTEGER NOT NULL DEFAULT 1", []);
    }
    Ok(())
}

#[derive(Clone)]
pub struct SqliteStore {
    conn: Arc<Mutex<Connection>>,
    clock: Arc<dyn Fn() -> f64 + Send + Sync>,
}

impl std::fmt::Debug for SqliteStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteStore").finish_non_exhaustive()
    }
}

impl SqliteStore {
    pub fn open_default() -> Result<Self> {
        Self::open(&default_path())
    }

    pub fn open(path: &Path) -> Result<Self> {
        make_private(path)?;
        let conn = Connection::open(path).map_err(db_err)?;
        conn.busy_timeout(std::time::Duration::from_millis(BUSY_TIMEOUT_MS)).map_err(db_err)?;
        conn.pragma_update(None, "journal_mode", "WAL").map_err(db_err)?;
        conn.pragma_update(None, "foreign_keys", "ON").map_err(db_err)?;
        conn.pragma_update(None, "synchronous", "NORMAL").map_err(db_err)?;
        conn.execute_batch(SCHEMA).map_err(db_err)?;
        migrate_orch_runs(&conn).map_err(db_err)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            clock: Arc::new(now),
        })
    }

    pub fn with_clock(mut self, clock: impl Fn() -> f64 + Send + Sync + 'static) -> Self {
        self.clock = Arc::new(clock);
        self
    }

    pub fn clock(&self) -> f64 {
        (self.clock)()
    }

    /// Runs a closure against the underlying SQLite connection (used by `cordata-quota` to share `state.db`).
    pub fn with_conn<R>(&self, f: impl FnOnce(&Connection) -> R) -> R {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        f(&conn)
    }

    pub fn append_event(
        &self,
        kind: &str,
        payload: &Value,
        session_id: Option<&str>,
        source: Option<&str>,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            "INSERT INTO events (ts, session_id, kind, payload, source) VALUES (?,?,?,?,?)",
            params![(self.clock)(), session_id, kind, payload.to_string(), source],
        )
        .map_err(db_err)?;
        Ok(())
    }

    /// Events of one kind, newest first.
    pub fn recent_events(&self, kind: &str, limit: usize) -> Vec<Value> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(mut stmt) = conn.prepare("SELECT payload FROM events WHERE kind = ? ORDER BY ts DESC, id DESC LIMIT ?") else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map(params![kind, limit as i64], |r| r.get::<_, String>(0)) else {
            return Vec::new();
        };
        rows.flatten().filter_map(|text| serde_json::from_str(&text).ok()).collect()
    }

    /// Run records, most recently updated first.
    pub fn recent_runs(&self, limit: usize) -> Vec<Value> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(mut stmt) = conn.prepare("SELECT record_json FROM orch_runs ORDER BY updated_ts DESC LIMIT ?") else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map(params![limit as i64], |r| r.get::<_, String>(0)) else {
            return Vec::new();
        };
        rows.flatten().filter_map(|t| serde_json::from_str(&t).ok()).collect()
    }
}

impl RunStore for SqliteStore {
    fn load_run(&self, run_id: &str) -> Result<Versioned> {
        valid_id(run_id)?;
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let row: Option<(i64, String)> = conn
            .query_row(
                "SELECT version, record_json FROM orch_runs WHERE run_id = ?",
                params![run_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(db_err)?;
        let Some((version, text)) = row else {
            return Err(StoreError::NotFound(run_id.to_owned()));
        };
        let record: Value = serde_json::from_str(&text).map_err(|e| StoreError::Invalid(format!("{run_id}: {e}")))?;
        Ok(Versioned {
            version: version.max(1) as u64,
            record,
        })
    }

    fn save_run(&self, run_id: &str, record: &Value, expected: Option<u64>) -> Result<u64> {
        valid_id(run_id)?;
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let current: Option<u64> = tx
            .query_row("SELECT version FROM orch_runs WHERE run_id = ?", params![run_id], |r| r.get::<_, i64>(0))
            .optional()
            .map_err(db_err)?
            .map(|v| v.max(1) as u64);
        if current != expected {
            return Err(StoreError::Conflict(format!(
                "{run_id} is at version {current:?}, not {expected:?}"
            )));
        }
        let version = current.map_or(1, |v| v + 1);
        let now_ts = (self.clock)();
        let text = |k: &str| record.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
        let created = record.get("created").and_then(Value::as_f64).unwrap_or(now_ts);
        let updated = record.get("updated").and_then(Value::as_f64).unwrap_or(now_ts);
        let cwd = text("cwd");
        let goal = text("goal");
        let state = text("state");
        let serialized = record.to_string();
        tx.execute(
            "INSERT OR REPLACE INTO orch_runs (run_id, created_ts, updated_ts, cwd, goal, state, record_json, version) VALUES (?,?,?,?,?,?,?,?)",
            params![run_id, created, updated, cwd, goal, state, serialized, version as i64],
        )
        .map_err(db_err)?;
        tx.commit().map_err(db_err)?;
        Ok(version)
    }

    fn list_runs(&self) -> Result<Vec<String>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = conn
            .prepare("SELECT run_id FROM orch_runs ORDER BY updated_ts DESC, rowid DESC")
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(db_err)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(db_err)?;
        Ok(rows)
    }
}

impl EventLog for SqliteStore {
    fn append(&self, stream: &str, event: &Value) -> Result<u64> {
        valid_id(stream)?;
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let count: i64 = tx
            .query_row("SELECT COUNT(*) FROM events WHERE kind = ?", params![stream], |r| r.get(0))
            .map_err(db_err)?;
        let session_id = event
            .get("run_id")
            .or_else(|| event.get("session_id"))
            .and_then(Value::as_str);
        tx.execute(
            "INSERT INTO events (ts, session_id, kind, payload, source) VALUES (?,?,?,?,?)",
            params![(self.clock)(), session_id, stream, event.to_string(), "orchestrator"],
        )
        .map_err(db_err)?;
        tx.commit().map_err(db_err)?;
        Ok(count.max(0) as u64)
    }

    fn read(&self, stream: &str, from: u64) -> Result<Vec<Value>> {
        valid_id(stream)?;
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = conn
            .prepare("SELECT payload FROM events WHERE kind = ? ORDER BY id ASC LIMIT -1 OFFSET ?")
            .map_err(db_err)?;
        let rows = stmt
            .query_map(params![stream, from as i64], |r| r.get::<_, String>(0))
            .map_err(db_err)?;
        Ok(rows.flatten().filter_map(|t| serde_json::from_str(&t).ok()).collect())
    }
}

impl UsageMeter for SqliteStore {
    fn record_usage(&self, pool: &str, amount: f64) -> Result<()> {
        valid_id(pool)?;
        if !amount.is_finite() {
            return Err(StoreError::Invalid(format!("usage {amount}")));
        }
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            "INSERT INTO usage_meter (ts, pool, amount) VALUES (?,?,?)",
            params![(self.clock)(), pool, amount],
        )
        .map_err(db_err)?;
        Ok(())
    }

    fn total_usage(&self, pool: &str) -> Result<f64> {
        valid_id(pool)?;
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let total: f64 = conn
            .query_row(
                "SELECT COALESCE(SUM(amount), 0.0) FROM usage_meter WHERE pool = ?",
                params![pool],
                |r| r.get(0),
            )
            .map_err(db_err)?;
        Ok(total)
    }
}

impl SessionStore for SqliteStore {
    fn save_session(&self, id: &str, session: &Value) -> Result<()> {
        valid_id(id)?;
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            "INSERT OR REPLACE INTO sessions (id, updated_ts, session_json) VALUES (?,?,?)",
            params![id, (self.clock)(), session.to_string()],
        )
        .map_err(db_err)?;
        Ok(())
    }

    fn load_session(&self, id: &str) -> Result<Value> {
        valid_id(id)?;
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let text: Option<String> = conn
            .query_row("SELECT session_json FROM sessions WHERE id = ?", params![id], |r| r.get(0))
            .optional()
            .map_err(db_err)?;
        let Some(text) = text else {
            return Err(StoreError::NotFound(id.to_owned()));
        };
        serde_json::from_str(&text).map_err(|e| StoreError::Invalid(format!("{id}: {e}")))
    }

    fn list_sessions(&self) -> Result<Vec<String>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = conn
            .prepare("SELECT id FROM sessions ORDER BY updated_ts DESC, rowid DESC")
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(db_err)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(db_err)?;
        Ok(rows)
    }

    fn delete_session(&self, id: &str) -> Result<()> {
        valid_id(id)?;
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let deleted = conn
            .execute("DELETE FROM sessions WHERE id = ?", params![id])
            .map_err(db_err)?;
        if deleted == 0 {
            return Err(StoreError::NotFound(id.to_owned()));
        }
        Ok(())
    }
}

impl ReceiptStore for SqliteStore {
    fn put(&self, receipt: &Receipt) -> Result<()> {
        valid_id(&receipt.id)?;
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let exists: Option<i64> = tx
            .query_row("SELECT consumed FROM receipts WHERE id = ?", params![receipt.id], |r| r.get(0))
            .optional()
            .map_err(db_err)?;
        if exists.is_some() {
            return Err(StoreError::Conflict(format!("receipt {} already issued", receipt.id)));
        }
        tx.execute(
            "INSERT INTO receipts (id, tool, args_sha256, content_sha256, issued_by, issued_at, consumed) VALUES (?,?,?,?,?,?,0)",
            params![receipt.id, receipt.tool, receipt.args_sha256, receipt.content_sha256, receipt.by, receipt.issued_at],
        )
        .map_err(db_err)?;
        tx.commit().map_err(db_err)?;
        Ok(())
    }

    fn consume(&self, id: &str, tool: &str, args_sha256: &str, content_sha256: &str) -> Result<Receipt> {
        valid_id(id)?;
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let row: Option<(String, String, String, String, f64, i64)> = tx
            .query_row(
                "SELECT tool, args_sha256, content_sha256, issued_by, issued_at, consumed FROM receipts WHERE id = ?",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )
            .optional()
            .map_err(db_err)?;
        let Some((r_tool, r_args, r_content, by, issued_at, consumed)) = row else {
            return Err(StoreError::NotFound(id.to_owned()));
        };
        if consumed != 0 {
            return Err(StoreError::Conflict(format!("receipt {id} was already used")));
        }
        if r_tool != tool || r_args != args_sha256 || r_content != content_sha256 {
            return Err(StoreError::Mismatch(format!("receipt {id} approves another call")));
        }
        let changed = tx
            .execute("UPDATE receipts SET consumed = 1 WHERE id = ? AND consumed = 0", params![id])
            .map_err(db_err)?;
        if changed != 1 {
            return Err(StoreError::Conflict(format!("receipt {id} was already used")));
        }
        tx.commit().map_err(db_err)?;
        Ok(Receipt {
            id: id.to_owned(),
            tool: r_tool,
            args_sha256: r_args,
            content_sha256: r_content,
            by,
            issued_at,
        })
    }
}

impl HandoffStore for SqliteStore {
    fn save_handoff(&self, packet: &Value) -> Result<()> {
        let field = |k: &str| packet.get(k).and_then(Value::as_str).map(str::to_owned);
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            "INSERT OR REPLACE INTO handoff_packets (handoff_id, session_id, ts, step_id, from_worker, to_worker, reason, packet_json) VALUES (?,?,?,?,?,?,?,?)",
            params![
                field("handoff_id"),
                field("session_id"),
                packet.get("timestamp").and_then(Value::as_f64),
                field("step_id"),
                field("from_worker"),
                field("to_worker"),
                field("reason"),
                packet.to_string(),
            ],
        )
        .map_err(db_err)?;
        Ok(())
    }

    fn load_handoff(&self, handoff_id: &str) -> Option<Value> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let text: String = conn
            .query_row(
                "SELECT packet_json FROM handoff_packets WHERE handoff_id = ?",
                params![handoff_id],
                |r| r.get(0),
            )
            .ok()?;
        serde_json::from_str(&text).ok()
    }

    fn handoffs_for_session(&self, session_id: &str) -> Vec<Value> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(mut stmt) = conn.prepare("SELECT packet_json FROM handoff_packets WHERE session_id = ? ORDER BY ts") else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map(params![session_id], |r| r.get::<_, String>(0)) else {
            return Vec::new();
        };
        rows.flatten().filter_map(|text| serde_json::from_str(&text).ok()).collect()
    }

    fn recent_handoffs(&self, limit: usize) -> Vec<Value> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(mut stmt) = conn.prepare("SELECT packet_json FROM handoff_packets ORDER BY ts DESC LIMIT ?") else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map(params![limit as i64], |r| r.get::<_, String>(0)) else {
            return Vec::new();
        };
        rows.flatten().filter_map(|t| serde_json::from_str(&t).ok()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn store() -> (tempfile::TempDir, SqliteStore) {
        let dir = tempfile::tempdir().unwrap();
        let s = SqliteStore::open(&dir.path().join("state.db")).unwrap();
        (dir, s)
    }

    #[test]
    fn run_store_enforces_version_preconditions_and_lists_runs() {
        let (_dir, s) = store();
        assert_eq!(s.save_run("run-1", &json!({"state": "plan"}), None).unwrap(), 1);
        assert!(matches!(s.save_run("run-1", &json!({}), None), Err(StoreError::Conflict(_))));
        assert_eq!(s.save_run("run-1", &json!({"state": "execute"}), Some(1)).unwrap(), 2);
        assert!(matches!(s.save_run("run-1", &json!({"state": "stale"}), Some(1)), Err(StoreError::Conflict(_))));
        assert_eq!(
            s.load_run("run-1").unwrap(),
            Versioned {
                version: 2,
                record: json!({"state": "execute"}),
            }
        );
        assert_eq!(s.list_runs().unwrap(), ["run-1"]);
        assert!(matches!(s.load_run("../bad"), Err(StoreError::Invalid(_))));
    }

    #[test]
    fn pre_m6a_orch_runs_table_without_version_migrates_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("legacy.db");
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE orch_runs (run_id TEXT PRIMARY KEY, created_ts REAL NOT NULL, updated_ts REAL NOT NULL, cwd TEXT NOT NULL, goal TEXT NOT NULL, state TEXT NOT NULL, record_json TEXT NOT NULL);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO orch_runs VALUES ('run-old', 1.0, 2.0, '/p', 'goal', 'paused', ?)",
                params![json!({"run_id": "run-old", "goal": "goal", "cwd": "/p", "state": "paused"}).to_string()],
            )
            .unwrap();
        }
        let s = SqliteStore::open(&db).unwrap();
        let loaded = s.load_run("run-old").unwrap();
        assert_eq!(loaded.version, 1);
        assert_eq!(loaded.record["state"], "paused");
        assert_eq!(s.save_run("run-old", &json!({"run_id": "run-old", "goal": "goal", "cwd": "/p", "state": "execute"}), Some(1)).unwrap(), 2);
    }

    #[test]
    fn events_append_only_and_usage_sessions_receipts_work() {
        let (_dir, s) = store();
        assert_eq!(s.append("run-1", &json!({"kind": "state"})).unwrap(), 0);
        assert_eq!(s.append("run-1", &json!({"kind": "usage"})).unwrap(), 1);
        assert_eq!(s.read("run-1", 1).unwrap(), [json!({"kind": "usage"})]);
        // Append-only trigger rejects updates.
        assert!(s.with_conn(|c| c.execute("UPDATE events SET kind = 'x'", [])).is_err());

        s.record_usage("claude_code", 0.5).unwrap();
        s.record_usage("claude_code", 0.25).unwrap();
        assert_eq!(s.total_usage("claude_code").unwrap(), 0.75);
        assert!(s.record_usage("x", f64::NAN).is_err());

        s.save_session("s1", &json!({"m": 1})).unwrap();
        assert_eq!(s.load_session("s1").unwrap(), json!({"m": 1}));
        assert_eq!(s.list_sessions().unwrap(), ["s1"]);
        s.delete_session("s1").unwrap();
        assert!(matches!(s.load_session("s1"), Err(StoreError::NotFound(_))));

        let r = Receipt {
            id: "rcpt-1".into(),
            tool: "run_command".into(),
            args_sha256: "a".into(),
            content_sha256: "c".into(),
            by: "terminal".into(),
            issued_at: 100.0,
        };
        s.put(&r).unwrap();
        assert!(matches!(s.put(&r), Err(StoreError::Conflict(_))));
        assert!(matches!(s.consume("rcpt-1", "edit_file", "a", "c"), Err(StoreError::Mismatch(_))));
        assert_eq!(s.consume("rcpt-1", "run_command", "a", "c").unwrap(), r);
        assert!(matches!(s.consume("rcpt-1", "run_command", "a", "c"), Err(StoreError::Conflict(_))));
    }

    #[test]
    fn database_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.db");
        let _s = SqliteStore::open(&path).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }
}
