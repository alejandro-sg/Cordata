//! `harness-context`: L1 context economy, unified offloading, compaction, and cache/context metrics
//! (harness RFC M5).
//!
//! * [`offload`]     one content-addressed [`OffloadStore`] under `HarnessEnv.home/offloaded` (B2, T1).
//! * [`compactor`]   window-aware, pair-safe conversation compaction and old tool-result aging (B4, T2).
//! * [`metrics`]     [`ContextMetrics`] and [`ContextBreakdown`] surfacing prefix and cache metrics (B9, T3).
//! * [`cache_align`] byte-stable prefix prompt layout and [`PrefixTracker`] (T4).
//! * [`toolprune`]   dynamic tool pruning by [`harness_protocol::ToolKind`] and prompt/history intent (T5).
//! * [`microskills`] per-repository command lessons learned across sessions.
//! * [`loopguard`]   repeated identical tool-call and edit-reversion interception.
//! * [`profile`]     per-provider profiles and model context-window lookup.

pub mod cache_align;
pub mod compactor;
pub mod loopguard;
pub mod metrics;
pub mod microskills;
pub mod offload;
pub mod profile;
pub mod toolprune;

pub use cache_align::{Layout, PrefixTracker, layout};
pub use compactor::{
    COMPACT_THRESHOLD_RATIO, CompactionOutcome, age, age_history, compact, compact_history, compact_history_at,
    compaction_threshold, digest, force_compact_history, history_tokens, is_pair_safe_cut, msg_tokens,
};
pub use metrics::{ContextBreakdown, ContextMetrics, ContextObserver, NoopContextObserver, estimate_context_breakdown};
pub use offload::{DEFAULT_OFFLOAD_CHARS, OffloadOutcome, OffloadStore, offload_dir_for, offload_dir_in};
pub use profile::{Profile, ProviderKind, window_for_model};

/// Rough token count (4 characters per token), enough to compare payload sizes.
pub fn estimate_tokens(text: &str) -> usize {
    text.chars().count().div_ceil(4)
}

/// `$CORDATA_HOME/economizer`, else `~/.cordata/economizer`, or `None` with neither (B3: a relocated home keeps
/// context state with it).
pub fn default_state_dir() -> Option<std::path::PathBuf> {
    state_dir_in(harness_security::env::var_cordata_home(), harness_security::env::var_home())
}

/// [`default_state_dir`] from explicit `CORDATA_HOME` and `HOME` values (an empty one counts as unset).
pub fn state_dir_in(cordata_home: Option<std::ffi::OsString>, home: Option<std::ffi::OsString>) -> Option<std::path::PathBuf> {
    let cordata = cordata_home.filter(|h| !h.is_empty()).map(std::path::PathBuf::from);
    cordata
        .or_else(|| home.filter(|h| !h.is_empty()).map(|h| std::path::PathBuf::from(h).join(".cordata")))
        .map(|h| h.join("economizer"))
}

/// Writes `bytes` to `path` through a sibling temp file, so a crash never leaves a half-written store.
pub(crate) fn write_atomic(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

/// First 16 hex characters of the SHA-1 of `text`: a stable id for repository paths and offloaded files.
pub fn short_id(text: &str) -> String {
    use sha1::{Digest, Sha1};
    let digest = Sha1::digest(text.as_bytes());
    digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::state_dir_in;
    use std::path::PathBuf;

    /// B3: a relocated Cordata home keeps the context state with it.
    #[test]
    fn the_state_dir_follows_cordata_home() {
        assert_eq!(state_dir_in(Some("/h/cordata".into()), Some("/Users/x".into())), Some(PathBuf::from("/h/cordata/economizer")));
        assert_eq!(state_dir_in(None, Some("/Users/x".into())), Some(PathBuf::from("/Users/x/.cordata/economizer")));
        assert_eq!(state_dir_in(Some("".into()), Some("/Users/x".into())), Some(PathBuf::from("/Users/x/.cordata/economizer")));
        assert_eq!(state_dir_in(None, None), None);
    }
}
