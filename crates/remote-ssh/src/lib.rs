//! `remote-ssh` (L3): reaching a Cordata box (harness RFC R2; R-08).
//!
//! * [`SshStdio`]: the harness-protocol NDJSON stream over `ssh -T box -- cordata-run …` stdio, with the `Hello`
//!   handshake of the M7 transport. No new listener on the box, no TLS, no auth code: SSH over the tailnet is the
//!   channel, and the box's login shell is the `serve-ssh` allowlist.
//! * [`bundle`]: code goes in as a git bundle (history plus a WIP snapshot of tracked edits, secrets left behind) and
//!   comes back as `refs/cordata/runs/<id>`. No git credential on the box.
//! * [`units`] and [`notify`]: each run is a lingering systemd user unit that restarts as a resume and tells systemd
//!   when it is ready and alive.
//! * [`lifecycle`]: after a restart a run whose in-memory secrets are gone waits in `AwaitingSecrets`.

pub mod bundle;
pub mod lifecycle;
pub mod notify;
pub mod units;

use std::path::PathBuf;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use harness_orchestra::transport::{StreamTransport, TransportError};
use harness_protocol::{Hello, Place};
use tokio::io::{AsyncRead, AsyncReadExt as _, ReadBuf};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

/// The far side's output, owning its process: when the channel drops this, the process is killed.
pub struct ChildOut {
    out: ChildStdout,
    _child: Child,
}

impl AsyncRead for ChildOut {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.out).poll_read(cx, buf)
    }
}

/// How much of the far side's stderr is kept (its tail), for a refusal or a failed handshake.
const STDERR_TAIL: usize = 2048;

/// A host name or tailnet name: letters, digits, `.`, `_`, `-`, not starting with `-` (so it is never an option).
pub fn valid_host(host: &str) -> bool {
    (1..=253).contains(&host.len()) && !host.starts_with('-') && host.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// One word of the remote command. ssh joins the words into one string for the far side, so nothing a shell would
/// read specially may be in them: the far side (`serve-ssh`) splits on spaces and checks every word again.
pub fn valid_word(word: &str) -> bool {
    (1..=256).contains(&word.len()) && word.bytes().all(|b| b.is_ascii_alphanumeric() || b"._:/=-@".contains(&b))
}

/// The NDJSON channel over SSH stdio.
#[derive(Debug, Clone)]
pub struct SshStdio {
    program: PathBuf,
    options: Vec<String>,
    stderr: Arc<Mutex<String>>,
}

impl SshStdio {
    /// The system `ssh`, no pseudo-terminal, never prompting.
    pub fn ssh() -> Self {
        Self { program: "ssh".into(), options: vec!["-T".into(), "-o".into(), "BatchMode=yes".into()], stderr: Arc::default() }
    }

    /// Another program in `ssh`'s place (the tests' local pipe).
    pub fn with_program(program: impl Into<PathBuf>, options: Vec<String>) -> Self {
        Self { program: program.into(), options, stderr: Arc::default() }
    }

    /// `[options…, host, "--", remote…]`, or why not.
    pub fn argv(&self, place: &Place, remote: &[String]) -> Result<Vec<String>, TransportError> {
        let Place::Remote { host } = place else { return Err(TransportError::Unavailable("SSH stdio is for a remote place; a local run uses a pipe".into())) };
        if !valid_host(host) {
            return Err(TransportError::Unavailable(format!("not a host name: {host:?}")));
        }
        if let Some(bad) = remote.iter().find(|w| !valid_word(w)) {
            return Err(TransportError::Unavailable(format!("not a plain word for the remote command: {bad:?}")));
        }
        let mut argv = self.options.clone();
        argv.push(host.clone());
        argv.push("--".into());
        argv.extend(remote.iter().cloned());
        Ok(argv)
    }

    /// The tail of the far side's stderr (`Permission denied (publickey)` and the like), shared with every channel this
    /// transport opened.
    pub fn stderr_tail(&self) -> String {
        self.stderr.lock().unwrap().clone()
    }

    pub fn transport(self, hello: Hello, remote: Vec<String>) -> StreamTransport<ChildOut, ChildStdin> {
        StreamTransport::new(hello, move |place: &Place| {
            let argv = self.argv(place, &remote);
            let program = self.program.clone();
            let tail = self.stderr.clone();
            Box::pin(async move {
                let argv = argv?;
                let mut child = Command::new(&program)
                    .args(&argv)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true)
                    .spawn()
                    .map_err(|e| TransportError::Unavailable(format!("{}: {e}", program.display())))?;
                let (stdout, stdin) = (child.stdout.take().expect("piped"), child.stdin.take().expect("piped"));
                if let Some(mut err) = child.stderr.take() {
                    tokio::spawn(async move {
                        let mut buf = [0u8; 512];
                        while let Ok(n) = err.read(&mut buf).await {
                            if n == 0 {
                                break;
                            }
                            let mut kept = tail.lock().unwrap();
                            kept.push_str(&String::from_utf8_lossy(&buf[..n]));
                            let excess = kept.len().saturating_sub(STDERR_TAIL);
                            if excess > 0 {
                                let cut = (excess..kept.len()).find(|i| kept.is_char_boundary(*i)).unwrap_or(kept.len());
                                kept.drain(..cut);
                            }
                        }
                    });
                }
                // The process lives exactly as long as the channel's reader (kill_on_drop).
                Ok((ChildOut { out: stdout, _child: child }, stdin))
            })
        })
    }
}
