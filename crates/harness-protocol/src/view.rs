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

impl Hello {
    pub fn compatible(&self) -> bool {
        self.schema_version == crate::SCHEMA_VERSION
    }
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
