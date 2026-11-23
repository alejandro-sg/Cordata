//! What a tool call does, as policy sees it.

use serde::{Deserialize, Serialize};

/// The seven kinds the guard, the policy and approvals reason about. `Unknown` always asks first.
///
/// The chat engine's nine-variant display enum (`acp_core::ToolKind`) maps onto this by the fixed C-2 table, applied in
/// `acp_core::ToolKind::protocol` and tested there (`toolkind_mapping`):
/// Read→Read, Search→Search, Edit/Delete/Move→Edit, Execute→Execute, Think→Read, Fetch→Network, Other→Unknown.
/// The window keeps the nine labels for display.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    Read,
    Search,
    Edit,
    Execute,
    Network,
    Ask,
    Unknown,
}

impl ToolKind {
    /// Kinds that change nothing outside the conversation.
    pub fn is_read_only(self) -> bool {
        matches!(self, Self::Read | Self::Search | Self::Ask)
    }
}

#[cfg(test)]
mod tests {
    use super::ToolKind;

    #[test]
    fn only_reads_searches_and_asks_are_read_only() {
        let read_only: Vec<_> = [ToolKind::Read, ToolKind::Search, ToolKind::Edit, ToolKind::Execute, ToolKind::Network, ToolKind::Ask, ToolKind::Unknown]
            .into_iter()
            .filter(|k| k.is_read_only())
            .collect();
        assert_eq!(read_only, [ToolKind::Read, ToolKind::Search, ToolKind::Ask]);
        assert_eq!(serde_json::to_value(ToolKind::Network).unwrap(), "network");
    }
}
