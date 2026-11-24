//! What front ends agree on about where a run is and how urgently it needs the person. Defined now so the attention
//! model (harness RFC M8a) and the transport handshake (M7) build on settled types; nothing sends them yet.

use serde::{Deserialize, Serialize};

/// Where a run executes.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "place", rename_all = "snake_case")]
pub enum Place {
    Local,
    Remote { host: String },
}

/// How urgently something needs the person, most urgent first: the derived order is the rank.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Attention {
    NeedsApproval,
    Blocked,
    PlanAwaits,
    Escalated,
    DoneUnseen,
    Working,
    Idle,
}

/// Who opened a channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerKind {
    Terminal,
    App,
    Runner,
    Phone,
}

/// The first frame on any channel; a peer whose `schema_version` differs is refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub schema_version: u32,
    pub peer: PeerKind,
    pub host: String,
    pub nonce: [u8; 16],
}

/// Errors produced when reading or negotiating a [`Hello`] handshake frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandshakeError {
    VersionMismatch { expected: u32, got: u32 },
    InvalidFrame(String),
    UnexpectedEof,
}

impl std::fmt::Display for HandshakeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::VersionMismatch { expected, got } => {
                write!(f, "incompatible schema_version: expected {expected}, got {got}")
            }
            Self::InvalidFrame(msg) => write!(f, "invalid Hello frame: {msg}"),
            Self::UnexpectedEof => write!(f, "unexpected EOF waiting for Hello frame"),
        }
    }
}

impl std::error::Error for HandshakeError {}

impl Hello {
    pub fn new(peer: PeerKind, host: impl Into<String>, nonce: [u8; 16]) -> Self {
        Self {
            schema_version: crate::SCHEMA_VERSION,
            peer,
            host: host.into(),
            nonce,
        }
    }

    pub fn compatible(&self) -> bool {
        self.schema_version == crate::SCHEMA_VERSION
    }

    /// Validates that `remote` speaks the exact same [`SCHEMA_VERSION`](crate::SCHEMA_VERSION) as `self`.
    pub fn negotiate(&self, remote: &Hello) -> Result<(), HandshakeError> {
        if !self.compatible() {
            return Err(HandshakeError::VersionMismatch {
                expected: crate::SCHEMA_VERSION,
                got: self.schema_version,
            });
        }
        if remote.schema_version != self.schema_version {
            return Err(HandshakeError::VersionMismatch {
                expected: self.schema_version,
                got: remote.schema_version,
            });
        }
        Ok(())
    }

    /// Serializes this `Hello` as one NDJSON frame (with trailing `\n`).
    pub fn to_ndjson_line(&self) -> String {
        encode_ndjson_line(self).expect("Hello always serializes")
    }

    /// Parses one NDJSON line as a `Hello` frame.
    pub fn from_ndjson_line(line: &str) -> Result<Self, HandshakeError> {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            return Err(HandshakeError::UnexpectedEof);
        }
        serde_json::from_str(trimmed).map_err(|e| HandshakeError::InvalidFrame(e.to_string()))
    }
}

/// Encodes any serializable protocol frame as one NDJSON line ending with `\n`.
pub fn encode_ndjson_line<T: Serialize>(frame: &T) -> Result<String, serde_json::Error> {
    let mut line = serde_json::to_string(frame)?;
    line.push('\n');
    Ok(line)
}

/// Decodes one NDJSON line (with or without trailing `\r\n`) into a typed protocol frame.
pub fn decode_ndjson_line<T: serde::de::DeserializeOwned>(line: &str) -> Result<T, serde_json::Error> {
    serde_json::from_str(line.trim_end_matches(['\r', '\n']))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attention_ranks_by_urgency_and_places_round_trip() {
        let mut all = vec![Attention::Idle, Attention::DoneUnseen, Attention::NeedsApproval, Attention::Working, Attention::Blocked];
        all.sort();
        assert_eq!(all, [Attention::NeedsApproval, Attention::Blocked, Attention::DoneUnseen, Attention::Working, Attention::Idle]);
        let remote = Place::Remote { host: "box".into() };
        let text = serde_json::to_string(&remote).unwrap();
        assert_eq!(text, r#"{"place":"remote","host":"box"}"#);
        assert_eq!(serde_json::from_str::<Place>(&text).unwrap(), remote);
        let hello = Hello { schema_version: crate::SCHEMA_VERSION, peer: PeerKind::App, host: "mac".into(), nonce: [7; 16] };
        assert!(hello.compatible() && !Hello { schema_version: 0, ..hello.clone() }.compatible());
    }
}
