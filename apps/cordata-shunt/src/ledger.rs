//! The shunt's own measured-token ledger: one JSON line per deny or answer, under `<cordata home>/shunt/`.
//!
//! Two numbers are kept apart on purpose. `worker_*` are what the Ollama model was sent and returned (measured when the
//! provider reports it, else estimated and marked so). `avoided_est` is the estimate of subscription tokens the deny or
//! the answer kept out of a subscription context: the files' size over four. It is never added to the measured ones.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub ts: f64,
    /// `deny`, or the mode id that answered.
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    pub worker_input: u64,
    pub worker_output: u64,
    /// The worker numbers came from the provider (`true`) or from text length (`false`).
    pub measured: bool,
    pub avoided_est: u64,
}

pub fn path(home: &Path) -> PathBuf {
    home.join("shunt").join("ledger.jsonl")
}

/// The variable naming another file to append to. The orchestrator sets it for a confined worker, which cannot write
/// the Cordata home, and moves the lines into the ledger itself after the call.
pub const SPOOL_ENV: &str = "CORDATA_SHUNT_LEDGER";

/// Where this process records: the spool when one is named, else the ledger under `home`.
pub fn target(home: Option<&Path>) -> Option<PathBuf> {
    std::env::var_os(SPOOL_ENV).filter(|v| !v.is_empty()).map(PathBuf::from).or_else(|| home.map(path))
}

pub fn append(home: &Path, entry: &Entry) -> std::io::Result<()> {
    append_at(&path(home), entry)
}

pub fn append_at(p: &Path, entry: &Entry) -> std::io::Result<()> {
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(p)?;
    writeln!(file, "{}", serde_json::to_string(entry).map_err(std::io::Error::other)?)
}

/// Totals of every entry: `{entries, denies, worker_input, worker_output, avoided_est}`. `avoided_est` sums the denies
/// only: an answer after a deny is about the same file, so adding its estimate too would count those tokens twice.
pub fn totals(home: &Path) -> serde_json::Value {
    let text = std::fs::read_to_string(path(home)).unwrap_or_default();
    let entries: Vec<Entry> = text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    serde_json::json!({
        "entries": entries.len(),
        "denies": entries.iter().filter(|e| e.kind == "deny").count(),
        "worker_input": entries.iter().map(|e| e.worker_input).sum::<u64>(),
        "worker_output": entries.iter().map(|e| e.worker_output).sum::<u64>(),
        "avoided_est": entries.iter().filter(|e| e.kind == "deny").map(|e| e.avoided_est).sum::<u64>(),
    })
}

/// The last `n` entries, newest first.
pub fn recent(home: &Path, n: usize) -> Vec<Entry> {
    let text = std::fs::read_to_string(path(home)).unwrap_or_default();
    let mut entries: Vec<Entry> = text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    entries.reverse();
    entries.truncate(n);
    entries
}

pub fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn totals_keep_measured_and_avoided_apart() {
        let dir = tempfile::tempdir().unwrap();
        append(dir.path(), &Entry { kind: "deny".into(), avoided_est: 900, ..Default::default() }).unwrap();
        append(dir.path(), &Entry { kind: "reader".into(), worker_input: 1000, worker_output: 50, measured: true, avoided_est: 1000, ..Default::default() })
            .unwrap();
        let t = totals(dir.path());
        assert_eq!((t["entries"].as_u64(), t["denies"].as_u64()), (Some(2), Some(1)));
        assert_eq!((t["worker_input"].as_u64(), t["avoided_est"].as_u64()), (Some(1000), Some(900)), "the answer's file is not counted twice");
    }
}
