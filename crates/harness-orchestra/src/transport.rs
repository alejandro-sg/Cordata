//! Control, isolation, handle, and transport contracts for orchestrator runs (harness RFC `03-traits`, M7).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use futures::channel::mpsc;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use futures::{SinkExt, StreamExt};
use harness_protocol::{ControlCommand, Decision, Hello, Place, RunEvent, decode_ndjson_line, encode_ndjson_line};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

/// Longest frame a peer may send; a longer line is an error, never an ever-growing buffer.
pub const MAX_FRAME: usize = 1 << 20;
/// How long a peer has to send its `Hello`.
pub const HELLO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// One line of at most [`MAX_FRAME`] bytes; `Ok(0)` at end of stream.
async fn read_capped_line<R: AsyncRead + Unpin>(reader: &mut BufReader<R>, line: &mut String) -> std::io::Result<usize> {
    use tokio::io::AsyncReadExt as _;
    let n = (&mut *reader).take(MAX_FRAME as u64 + 1).read_line(line).await?;
    if n > MAX_FRAME {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, format!("frame over {MAX_FRAME} bytes")));
    }
    Ok(n)
}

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

/// Converts a typed [`ControlCommand`] into the kernel's [`ControlRequest`].
pub fn control_request_of(command: ControlCommand) -> ControlRequest {
    let kind = command.kind().to_owned();
    let (by, restore, step, text, allowed) = match command {
        ControlCommand::Pause { restore, by, .. } | ControlCommand::Cancel { restore, by, .. } => {
            (by, restore, None, None, None)
        }
        ControlCommand::Say { step, text, by } => (by, false, step, text, None),
        ControlCommand::Interrupt { step, text, by } => (by, false, step, text, None),
        ControlCommand::Answer { step, text, by } => (by, false, step, Some(text), None),
        ControlCommand::Permission { step, decision, by } => {
            (by, false, Some(step), None, Some(decision == Decision::Allow))
        }
    };
    ControlRequest { kind, by, restore, step, text, allowed }
}

impl From<ControlCommand> for ControlRequest {
    fn from(command: ControlCommand) -> Self {
        control_request_of(command)
    }
}

/// The person's pause/cancel/answer controls, polled at every safe point.
pub trait RunControls: Send + Sync {
    fn pending(&self) -> Option<ControlRequest>;
    fn clear(&self);
}

/// [`RunControls`] backed by [`RunHandle::control`] (`mpsc::Receiver<ControlCommand>`).
pub struct ChannelControls {
    rx: Mutex<mpsc::Receiver<ControlCommand>>,
    pending: Mutex<Option<ControlRequest>>,
}

impl ChannelControls {
    pub fn new(rx: mpsc::Receiver<ControlCommand>) -> Self {
        Self {
            rx: Mutex::new(rx),
            pending: Mutex::new(None),
        }
    }
}

impl RunControls for ChannelControls {
    fn pending(&self) -> Option<ControlRequest> {
        let mut pending = self.pending.lock().unwrap();
        if pending.is_none()
            && let Ok(cmd) = self.rx.lock().unwrap().try_recv()
        {
            *pending = Some(control_request_of(cmd));
        }
        pending.clone()
    }

    fn clear(&self) {
        *self.pending.lock().unwrap() = None;
    }
}

/// Combines a primary [`RunControls`] (e.g. [`ChannelControls`]) with a legacy fallback (e.g. `FileControls`).
pub struct CombinedControls {
    primary: Arc<dyn RunControls>,
    fallback: Arc<dyn RunControls>,
}

impl CombinedControls {
    pub fn new(primary: Arc<dyn RunControls>, fallback: Arc<dyn RunControls>) -> Self {
        Self { primary, fallback }
    }
}

impl RunControls for CombinedControls {
    fn pending(&self) -> Option<ControlRequest> {
        self.primary.pending().or_else(|| self.fallback.pending())
    }

    fn clear(&self) {
        self.primary.clear();
        self.fallback.clear();
    }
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

impl Channel {
    /// Performs the `Hello` versioned handshake over `(reader, writer)` and wraps the stream as an NDJSON [`Channel`].
    ///
    /// Both sides send their `Hello` frame first and flush before reading the peer's `Hello`, preventing deadlocks.
    /// Incompatible `schema_version`s or malformed `Hello` frames fail with [`TransportError::Handshake`].
    pub async fn handshake<R, W>(reader: R, mut writer: W, local_hello: Hello) -> Result<(Hello, Self), TransportError>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let hello_wire = local_hello.to_ndjson_line();
        writer
            .write_all(hello_wire.as_bytes())
            .await
            .map_err(|e| TransportError::Io(e.to_string()))?;
        writer
            .flush()
            .await
            .map_err(|e| TransportError::Io(e.to_string()))?;

        let mut buf_reader = BufReader::new(reader);
        let mut first_line = String::new();
        // A peer must send its Hello promptly and in one bounded line (M7 review: no unbounded buffer, no hang).
        let n = tokio::time::timeout(HELLO_TIMEOUT, read_capped_line(&mut buf_reader, &mut first_line))
            .await
            .map_err(|_| TransportError::Handshake(format!("no Hello within {}s", HELLO_TIMEOUT.as_secs())))?
            .map_err(|e| TransportError::Io(e.to_string()))?;
        if n == 0 {
            return Err(TransportError::Handshake("unexpected EOF waiting for Hello frame".into()));
        }
        let remote_hello = Hello::from_ndjson_line(&first_line)
            .map_err(|e| TransportError::Handshake(e.to_string()))?;
        local_hello
            .negotiate(&remote_hello)
            .map_err(|e| TransportError::Handshake(e.to_string()))?;

        let events = futures::stream::unfold(Some(buf_reader), |state| async move {
            let mut reader = state?;
            let mut line = String::new();
            loop {
                line.clear();
                match read_capped_line(&mut reader, &mut line).await {
                    Ok(0) => return None,
                    Ok(_) => {
                        let trimmed = line.trim_end_matches(['\r', '\n']);
                        if trimmed.is_empty() {
                            continue;
                        }
                        return Some((Ok(trimmed.to_owned()), Some(reader)));
                    }
                    Err(e) => return Some((Err(TransportError::Io(e.to_string())), None)),
                }
            }
        });

        let (cmd_tx, mut cmd_rx) = mpsc::channel::<String>(64);
        tokio::spawn(async move {
            while let Some(mut line) = cmd_rx.next().await {
                if !line.ends_with('\n') {
                    line.push('\n');
                }
                if writer.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                if writer.flush().await.is_err() {
                    break;
                }
            }
            let _ = writer.shutdown().await;
        });

        Ok((
            remote_hello,
            Self {
                events: Box::pin(events),
                commands: cmd_tx,
            },
        ))
    }

    /// Adapts this raw NDJSON [`Channel`] into a typed [`RunHandle`] parsing [`RunEvent`]s and serializing [`ControlCommand`]s.
    pub fn into_run_handle(self) -> RunHandle {
        let events = futures::stream::unfold(self.events, |mut stream| async move {
            match stream.next().await? {
                Ok(line) => match decode_ndjson_line::<RunEvent>(&line) {
                    Ok(ev) => Some((ev, stream)),
                    Err(_) => None,
                },
                Err(_) => None,
            }
        });

        let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<ControlCommand>(64);
        let mut raw_tx = self.commands;
        tokio::spawn(async move {
            while let Some(cmd) = ctrl_rx.next().await {
                if let Ok(line) = encode_ndjson_line(&cmd)
                    && raw_tx.send(line).await.is_err()
                {
                    break;
                }
            }
        });

        RunHandle {
            events: Box::pin(events),
            control: ctrl_tx,
        }
    }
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

/// Opens the byte stream to a place.
type Connector<R, W> = Arc<dyn Fn(&Place) -> BoxFuture<'static, Result<(R, W), TransportError>> + Send + Sync>;

/// NDJSON [`Transport`] over any async byte stream (`AsyncRead` + `AsyncWrite`) with a `Hello` handshake first.
pub struct StreamTransport<R, W> {
    hello: Hello,
    connector: Connector<R, W>,
    last_peer: Mutex<Option<Hello>>,
}

impl<R, W> StreamTransport<R, W>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    pub fn new<F>(hello: Hello, connector: F) -> Self
    where
        F: Fn(&Place) -> BoxFuture<'static, Result<(R, W), TransportError>> + Send + Sync + 'static,
    {
        Self {
            hello,
            connector: Arc::new(connector),
            last_peer: Mutex::new(None),
        }
    }

    /// Wraps an already-opened `(AsyncRead, AsyncWrite)` pair (e.g. a local pipe or child stdio) for a single `open` call.
    pub fn from_pair(hello: Hello, reader: R, writer: W) -> Self {
        let pair = Arc::new(Mutex::new(Some((reader, writer))));
        Self::new(hello, move |_place| {
            let pair = pair.clone();
            Box::pin(async move {
                pair.lock()
                    .unwrap()
                    .take()
                    .ok_or_else(|| TransportError::Unavailable("stream already opened".into()))
            })
        })
    }

    /// The remote peer's [`Hello`] from the most recent successful handshake.
    pub fn peer_hello(&self) -> Option<Hello> {
        self.last_peer.lock().unwrap().clone()
    }

    /// Opens the transport and adapts the resulting [`Channel`] directly into a typed [`RunHandle`].
    pub async fn connect_run(&self, place: &Place) -> Result<RunHandle, TransportError> {
        self.open(place).await.map(Channel::into_run_handle)
    }
}

impl<R, W> Transport for StreamTransport<R, W>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    fn open<'a>(&'a self, place: &'a Place) -> BoxFuture<'a, Result<Channel, TransportError>> {
        Box::pin(async move {
            let (reader, writer) = (self.connector)(place).await?;
            let (peer, channel) = Channel::handshake(reader, writer, self.hello.clone()).await?;
            *self.last_peer.lock().unwrap() = Some(peer);
            Ok(channel)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_protocol::{PeerKind, RunEventKind, SCHEMA_VERSION};
    use serde_json::json;

    #[tokio::test]
    async fn stream_transport_performs_hello_handshake_and_frames_ndjson() {
        let (client_io, server_io) = tokio::io::duplex(4096);
        let (client_r, client_w) = tokio::io::split(client_io);
        let (server_r, server_w) = tokio::io::split(server_io);

        let server_hello = Hello::new(PeerKind::Runner, "server", [2; 16]);
        let server_task = tokio::spawn(async move {
            let (peer, mut ch) = Channel::handshake(server_r, server_w, server_hello).await.unwrap();
            assert_eq!(peer.peer, PeerKind::Terminal);
            let ev = RunEvent::new(RunEventKind::State, "run-1", json!({"state": "plan"}));
            ch.commands.send(ev.to_line()).await.unwrap();
            let cmd_line = ch.events.next().await.unwrap().unwrap();
            let cmd: ControlCommand = decode_ndjson_line(&cmd_line).unwrap();
            assert_eq!(cmd, ControlCommand::Pause { now: false, restore: false, by: "test".into() });
        });

        let client_hello = Hello::new(PeerKind::Terminal, "client", [1; 16]);
        let transport = StreamTransport::from_pair(client_hello, client_r, client_w);
        let mut handle = transport.connect_run(&Place::Local).await.unwrap();
        assert_eq!(transport.peer_hello().unwrap().peer, PeerKind::Runner);

        let ev = handle.events.next().await.unwrap();
        assert_eq!(ev.kind, RunEventKind::State);
        assert_eq!(ev.fields.get("state").and_then(|v| v.as_str()), Some("plan"));

        handle
            .control
            .send(ControlCommand::Pause { now: false, restore: false, by: "test".into() })
            .await
            .unwrap();
        drop(handle.control);
        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn stream_transport_rejects_incompatible_hello_version() {
        let (client_io, server_io) = tokio::io::duplex(4096);
        let (client_r, client_w) = tokio::io::split(client_io);
        let (server_r, mut server_w) = tokio::io::split(server_io);

        tokio::spawn(async move {
            let bad = Hello {
                schema_version: SCHEMA_VERSION + 42,
                peer: PeerKind::Runner,
                host: "old".into(),
                nonce: [0; 16],
            };
            server_w.write_all(bad.to_ndjson_line().as_bytes()).await.unwrap();
            server_w.flush().await.unwrap();
            drop(server_r);
        });

        let transport = StreamTransport::from_pair(Hello::new(PeerKind::Terminal, "c", [1; 16]), client_r, client_w);
        let err = match transport.open(&Place::Local).await {
            Ok(_) => panic!("incompatible version must fail handshake"),
            Err(err) => err,
        };
        assert!(matches!(err, TransportError::Handshake(ref msg) if msg.contains("incompatible schema_version")), "{err:?}");
    }
}
