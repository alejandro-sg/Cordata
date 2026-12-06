//! `harness-store`: where the harness keeps what must outlive a process (harness RFC M3b, L1). Traits and plain types,
//! plus [`json::JsonStore`], a files-on-disk implementation every trait has. A SQLite one follows (`store-sqlite`,
//! M6a); today's ledger and session history keep their own files until they move onto these traits.
//!
//! * [`SessionStore`]  saved conversations.
//! * [`RunStore`]      run records, saved with a version precondition (a stale writer gets [`StoreError::Conflict`]).
//! * [`EventLog`]      append-only event streams.
//! * [`UsageMeter`]    what each quota pool has spent.
//! * [`ReceiptStore`]  approval receipts: durable and single-use (H-06); a replay is [`StoreError::Conflict`].

pub mod fsio;
pub mod json;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use json::JsonStore;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    /// Someone else got there first: a newer version, an id already used, a receipt already consumed.
    Conflict(String),
    NotFound(String),
    /// The thing exists but is not for this request (a receipt bound to another call).
    Mismatch(String),
    /// An id or a record the store refuses (a path in an id, a record that does not parse).
    Invalid(String),
    Io(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Conflict(m) => write!(f, "conflict: {m}"),
            Self::NotFound(m) => write!(f, "not found: {m}"),
            Self::Mismatch(m) => write!(f, "mismatch: {m}"),
            Self::Invalid(m) => write!(f, "invalid: {m}"),
            Self::Io(m) => write!(f, "i/o: {m}"),
        }
    }
}

impl std::error::Error for StoreError {}

pub type Result<T> = std::result::Result<T, StoreError>;

/// Ids name files: letters, digits, `-` and `_`, 1 to 128 of them, so no id can point outside its folder.
pub fn valid_id(id: &str) -> Result<&str> {
    let ok = !id.is_empty() && id.len() <= 128 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if ok { Ok(id) } else { Err(StoreError::Invalid(format!("not an id: {id:?}"))) }
}

pub trait SessionStore: Send + Sync {
    fn save_session(&self, id: &str, session: &Value) -> Result<()>;
    fn load_session(&self, id: &str) -> Result<Value>;
    /// Ids, newest first.
    fn list_sessions(&self) -> Result<Vec<String>>;
    fn delete_session(&self, id: &str) -> Result<()>;
}

/// A record and the version it was read at.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Versioned {
    pub version: u64,
    pub record: Value,
}

pub trait RunStore: Send + Sync {
    fn load_run(&self, run_id: &str) -> Result<Versioned>;
    /// Saves `record` if the stored version is `expected` (`None`: the run must not exist yet); returns the new version.
    /// Anything else is [`StoreError::Conflict`], so a writer holding a stale copy cannot overwrite a newer one.
    fn save_run(&self, run_id: &str, record: &Value, expected: Option<u64>) -> Result<u64>;
    fn list_runs(&self) -> Result<Vec<String>>;
}

pub trait EventLog: Send + Sync {
    /// Appends one event to `stream`; returns its 0-based position.
    fn append(&self, stream: &str, event: &Value) -> Result<u64>;
    /// Events from position `from` on.
    fn read(&self, stream: &str, from: u64) -> Result<Vec<Value>>;
}

pub trait UsageMeter: Send + Sync {
    fn record_usage(&self, pool: &str, amount: f64) -> Result<()>;
    fn total_usage(&self, pool: &str) -> Result<f64>;
}

/// A person's approval of one exact call, redeemable once (H-06). The hashes bind it to the tool, its arguments and
/// the content it would write or run (`harness_security::policy::receipts` computes them).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Receipt {
    pub id: String,
    pub tool: String,
    pub args_sha256: String,
    pub content_sha256: String,
    /// Who approved it (`window`, `terminal`, `phone`…).
    pub by: String,
    /// Unix seconds.
    pub issued_at: f64,
}

pub trait ReceiptStore: Send + Sync {
    /// Stores a new receipt; an id already issued (used or not) is [`StoreError::Conflict`].
    fn put(&self, receipt: &Receipt) -> Result<()>;
    /// Consumes the receipt `id` if it is bound to exactly this call. Consumed is final and durable: a second consume is
    /// [`StoreError::Conflict`], a receipt for another call is [`StoreError::Mismatch`] (and stays unused).
    fn consume(&self, id: &str, tool: &str, args_sha256: &str, content_sha256: &str) -> Result<Receipt>;
}
