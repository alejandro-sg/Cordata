//! Control, isolation, handle, and transport contracts for orchestrator runs (harness RFC `03-traits`).

use std::path::{Path, PathBuf};

use futures::channel::mpsc;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use harness_protocol::{ControlCommand, Place, RunEvent};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ControlRequest {
    /// `pause` | `cancel` | `say` | `interrupt` | `answer` | `permission`
    pub kind: String,
    pub by: String,
    /// A cancel that also puts the project back to the plan-start checkpoint.
    pub restore: bool,
    pub step: Option<String>,
    pub text: Option<String>,
    pub allowed: Option<bool>,
}

/// The person's pause/cancel/answer controls, polled at every safe point.
pub trait RunControls: Send + Sync {
    fn pending(&self) -> Option<ControlRequest>;
    fn clear(&self);
}

#[derive(Debug, Clone)]
pub struct SandboxHandle {
    pub root: PathBuf,
    pub id: String,
}

#[derive(Debug, Clone, Default)]
pub struct Harvest {
    pub written: Vec<String>,
    pub deleted: Vec<String>,
    pub conflicts: Vec<String>,
    pub skipped: Vec<String>,
}

/// Per-step copy-on-write isolation backend (`isolation-cow` in M6d).
pub trait Isolation: Send + Sync {
    fn create(&self, project: &Path, label: &str, scope: &[String]) -> Result<SandboxHandle, String>;
    fn harvest(&self, sandbox: &SandboxHandle, changed: &[String], scope: &[String]) -> Harvest;
    fn discard(&self, sandbox: &SandboxHandle);
}

/// Front-end handle to a running orchestrator run.
pub struct RunHandle {
    pub events: BoxStream<'static, RunEvent>,
    pub control: mpsc::Sender<ControlCommand>,
}

/// Bidirectional NDJSON-framed channel over a local pipe, Unix socket, or SSH stdio stream.
pub struct Channel {
    pub events: BoxStream<'static, Result<String, TransportError>>,
    pub commands: mpsc::Sender<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TransportError {
    #[error("transport unavailable: {0}")]
    Unavailable(String),
    #[error("transport i/o: {0}")]
    Io(String),
    #[error("handshake failed: {0}")]
    Handshake(String),
}

pub trait Transport: Send + Sync {
    fn open<'a>(&'a self, place: &'a Place) -> BoxFuture<'a, Result<Channel, TransportError>>;
}
