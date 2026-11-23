//! Token economizer: an in-process, offline engine that keeps the tokens of a native agent session down.
//!
//! * [`toolprune`]   sends only the tool schemas a prompt is likely to need.
//! * [`microskills`] remembers per-repository quirks across sessions and injects a few of them.
//! * [`loopguard`]   nudges, then refuses, repeated identical tool calls and edit reversions.
//! * [`cache_align`] lays the prompt out so the prefix stays byte-identical between rounds.
//! * [`compactor`]   keeps the head and tail of long outputs and ages old ones into digests.
//!
//! Nothing here touches the network or a model; everything is a pure function of its inputs plus the
//! small JSON files under `~/.cordata/economizer/`.

pub mod cache_align;
pub mod compactor;
pub mod loopguard;
pub mod microskills;
pub mod profile;
pub mod toolprune;

pub use profile::{Profile, ProviderKind};

/// Rough token count (4 characters per token), enough to compare payload sizes.
pub fn estimate_tokens(text: &str) -> usize {
    text.chars().count().div_ceil(4)
}

/// `$CORDATA_HOME/economizer`, else `~/.cordata/economizer`, or `None` with neither (B3: a relocated home keeps the
/// economizer's state with it).
pub fn default_state_dir() -> Option<std::path::PathBuf> {
    state_dir_in(harness_security::env::var_cordata_home(), harness_security::env::var_home())
}

/// [`default_state_dir`] from explicit `CORDATA_HOME` and `HOME` values (an empty one counts as unset).
pub fn state_dir_in(cordata_home: Option<std::ffi::OsString>, home: Option<std::ffi::OsString>) -> Option<std::path::PathBuf> {
    let cordata = cordata_home.filter(|h| !h.is_empty()).map(std::path::PathBuf::from);
    cordata.or_else(|| home.filter(|h| !h.is_empty()).map(|h| std::path::PathBuf::from(h).join(".cordata"))).map(|h| h.join("economizer"))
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
pub(crate) fn short_id(text: &str) -> String {
    use sha1::{Digest, Sha1};
    let digest = Sha1::digest(text.as_bytes());
    digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::state_dir_in;
    use std::path::PathBuf;

    /// B3: a relocated Cordata home keeps the economizer's state with it.
    #[test]
    fn the_state_dir_follows_cordata_home() {
        assert_eq!(state_dir_in(Some("/h/cordata".into()), Some("/Users/x".into())), Some(PathBuf::from("/h/cordata/economizer")));
        assert_eq!(state_dir_in(None, Some("/Users/x".into())), Some(PathBuf::from("/Users/x/.cordata/economizer")));
        assert_eq!(state_dir_in(Some("".into()), Some("/Users/x".into())), Some(PathBuf::from("/Users/x/.cordata/economizer")));
        assert_eq!(state_dir_in(None, None), None);
    }
}
