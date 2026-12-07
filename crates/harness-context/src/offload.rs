//! Unified content-addressed [`OffloadStore`] (harness RFC M5, B2, T1).
//!
//! Replaces the two prior offload stores (`harness-core`/`tools` `~/.cordata/offloaded` and `cordata-economizer`'s
//! `state_dir/offloaded`) with one sandbox-readable store under `HarnessEnv.home/offloaded`.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

use harness_security::HarnessEnv;

/// Default tool-output character threshold when no provider profile overrides it.
pub const DEFAULT_OFFLOAD_CHARS: usize = 6_000;

/// Share of kept characters taken from the start; the rest comes from the end (1,500 + 2,500 at 6,000 limit).
const HEAD_SHARE: (usize, usize) = (3, 8);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OffloadOutcome {
    /// Compacted text (head + pointer + tail) if over `limit_chars`, else the original output untouched.
    pub text: String,
    /// Content-addressed id (`short_id`) when offloaded and written to disk.
    pub id: Option<String>,
    /// File path where the full output was written, when offloaded and write succeeded.
    pub path: Option<PathBuf>,
}

fn take_head(text: &str, chars: usize) -> &str {
    text.char_indices().nth(chars).map_or(text, |(i, _)| &text[..i])
}

fn take_tail(text: &str, chars: usize) -> &str {
    let total = text.chars().count();
    text.char_indices().nth(total.saturating_sub(chars)).map_or("", |(i, _)| &text[i..])
}

/// Content-addressed offload directory for large tool outputs under `HarnessEnv.home/offloaded`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OffloadStore {
    root: PathBuf,
}

impl OffloadStore {
    /// Creates an [`OffloadStore`] backed by `root`.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Creates the sandbox-readable [`OffloadStore`] under `env.home/offloaded` (B2, T1).
    pub fn for_env(env: &HarnessEnv) -> Self {
        Self::new(offload_dir_for(env))
    }

    /// Default [`OffloadStore`] resolved from `CORDATA_HOME` / `HOME` via `harness_security::env`.
    pub fn default_store() -> Self {
        Self::new(offload_dir_in(
            harness_security::env::var_cordata_home(),
            harness_security::env::var_home(),
            ".cordata",
        ))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Path for a content-addressed offload id (`<root>/<id>.txt`).
    pub fn path_for(&self, id: &str) -> PathBuf {
        self.root.join(format!("{id}.txt"))
    }

    /// This project's own store under `root` (`<root>/<project key>`): a sandboxed command in one project is allowed to
    /// read only its own folder (`sandbox_seatbelt::chat`), not another project's outputs (audit M3).
    pub fn for_project(root: impl Into<PathBuf>, project: &Path) -> Self {
        Self::new(root.into().join(harness_security::env::project_key(project)))
    }

    /// Stores `output`, its secrets masked first (`redact::scrub`), by content-addressed id and returns `(id, path)`.
    /// Identical content reuses the same file. The folder (and its parent, the shared `offloaded`) is `0700` and the
    /// file `0600`; files older than [`OFFLOAD_TTL`] are removed on the way (audit M3).
    pub fn store(&self, output: &str) -> io::Result<(String, PathBuf)> {
        use std::io::Write as _;
        use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
        // Outputs stored before this rule sit unmasked straight in `offloaded`: they age out too.
        if let Some(parent) = self.root.parent().filter(|p| p.file_name().is_some_and(|n| n == "offloaded")) {
            prune(parent, OFFLOAD_TTL);
        }
        let output = harness_security::redact::scrub(output).0;
        let id = crate::short_id(&output);
        let file = self.path_for(&id);
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&self.root)?;
        for dir in [Some(self.root.as_path()), self.root.parent().filter(|p| p.file_name().is_some_and(|n| n == "offloaded"))].into_iter().flatten() {
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        }
        prune(&self.root, OFFLOAD_TTL);
        if !file.exists() {
            // `create_new` (O_EXCL) never follows a planted link.
            match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&file) {
                Ok(mut f) => f.write_all(output.as_bytes())?,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        Ok((id, file))
    }

    /// Reads back previously offloaded content by `id` (rejecting non-hex ids to prevent traversal).
    pub fn read(&self, id: &str) -> io::Result<String> {
        let id = id.strip_prefix("offload:").unwrap_or(id);
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("invalid offload id `{id}`")));
        }
        std::fs::read_to_string(self.path_for(id))
    }

    /// Offloads `output` if it exceeds `limit_chars`, returning head + pointer + tail (`keep = limit * 2 / 3`).
    pub fn offload(&self, output: &str, limit_chars: usize) -> OffloadOutcome {
        let total = output.chars().count();
        if total <= limit_chars {
            return OffloadOutcome { text: output.to_owned(), id: None, path: None };
        }
        let keep = limit_chars * 2 / 3;
        let head_len = keep * HEAD_SHARE.0 / HEAD_SHARE.1;
        let tail_len = keep - head_len;
        let (id, path, handle) = match self.store(output) {
            Ok((id, file)) => {
                let msg = format!("full output offloaded to {} — read it with read_file offset/limit", file.display());
                (Some(id), Some(file), msg)
            }
            Err(_) => (None, None, "truncated, offload failed".to_owned()),
        };
        let text = format!(
            "{}\n…[{} of {total} chars omitted; {handle}]…\n{}",
            take_head(output, head_len),
            total - head_len - tail_len,
            take_tail(output, tail_len)
        );
        OffloadOutcome { text, id, path }
    }
}

/// How long an offloaded output is kept: a session's pointers outlive a day of work, not a month.
pub const OFFLOAD_TTL: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 3600);

/// Removes the offloaded outputs (`<hex id>.txt` regular files) in `dir` last changed more than `older_than` ago.
fn prune(dir: &Path, older_than: std::time::Duration) {
    let now = std::time::SystemTime::now();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let ours = name.strip_suffix(".txt").is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_hexdigit()));
        let Ok(meta) = entry.metadata() else { continue };
        let old = meta.modified().ok().and_then(|m| now.duration_since(m).ok()).is_some_and(|age| age > older_than);
        if ours && meta.is_file() && old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Offload directory inside a validated [`HarnessEnv`]:`<env.home>/offloaded` (sandbox-readable).
pub fn offload_dir_for(env: &HarnessEnv) -> PathBuf {
    env.home.join("offloaded")
}

/// Offload directory from explicit home-override and user-home values with a fallback dot-folder name.
pub fn offload_dir_in(override_home: Option<OsString>, user_home: Option<OsString>, dot_dir: &str) -> PathBuf {
    let home = user_home.filter(|h| !h.is_empty()).map_or_else(|| PathBuf::from("."), PathBuf::from);
    override_home.filter(|h| !h.is_empty()).map_or_else(|| home.join(dot_dir), PathBuf::from).join("offloaded")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_output_is_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let store = OffloadStore::new(dir.path());
        let out = store.offload("hello", 6_000);
        assert_eq!(out, OffloadOutcome { text: "hello".into(), id: None, path: None });
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn long_output_keeps_head_and_tail_and_offloads_content_addressed() {
        let dir = tempfile::tempdir().unwrap();
        let store = OffloadStore::new(dir.path());
        let body = format!("START{}END", "m".repeat(20_000));
        let out = store.offload(&body, 6_000);
        assert!(out.text.starts_with("START") && out.text.ends_with("END"));
        assert!(out.text.chars().count() < 4_300, "{}", out.text.chars().count());
        let id = out.id.as_deref().expect("id");
        let file = out.path.as_ref().expect("path");
        assert_eq!(std::fs::read_to_string(file).unwrap(), body);
        assert_eq!(store.read(id).unwrap(), body);
        assert_eq!(store.read(&format!("offload:{id}")).unwrap(), body);
        assert!(out.text.contains("offloaded to"));
    }

    #[test]
    fn head_is_1500_and_tail_2500_at_the_standard_limit() {
        let dir = tempfile::tempdir().unwrap();
        let store = OffloadStore::new(dir.path());
        let body: String = (0..10_000).map(|i| char::from(b'a' + (i % 26) as u8)).collect();
        let out = store.offload(&body, 6_000);
        let (head, rest) = out.text.split_once('\n').unwrap();
        assert_eq!(head.chars().count(), 1_500);
        assert_eq!(rest.rsplit_once('\n').unwrap().1.chars().count(), 2_500);
    }

    #[test]
    fn multibyte_text_is_cut_on_char_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let store = OffloadStore::new(dir.path());
        let out = store.offload(&"é€😀".repeat(5_000), 3_000);
        assert!(out.text.contains("omitted"));
    }

    #[test]
    fn same_output_offloads_to_the_same_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = OffloadStore::new(dir.path());
        let body = "z".repeat(9_000);
        assert_eq!(store.offload(&body, 3_000).path, store.offload(&body, 3_000).path);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// Audit M3: masked, private, per project, and aged out.
    #[test]
    fn stored_output_is_masked_private_per_project_and_pruned() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("offloaded");
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let store = OffloadStore::for_project(&root, &a);
        assert_ne!(store.root(), OffloadStore::for_project(&root, &b).root(), "one folder per project");
        let key = "sk-ant-api03-ABCDEFGHIJKLMNOPQRSTUVWX";
        let (_, file) = store.store(&format!("{}ANTHROPIC_API_KEY={key}\n", "x".repeat(7_000))).unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(!text.contains(key), "the key is masked before it is stored");
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&file), mode(store.root()), mode(&root)), (0o600, 0o700, 0o700));
        // An output older than the TTL goes on the next store; a legacy flat file in `offloaded` too.
        let old = store.path_for("abc123");
        let legacy = root.join("def456.txt");
        for f in [&old, &legacy] {
            std::fs::write(f, "old").unwrap();
            let week_ago = std::time::SystemTime::now() - OFFLOAD_TTL - std::time::Duration::from_secs(60);
            std::fs::File::options().write(true).open(f).unwrap().set_modified(week_ago).unwrap();
        }
        store.store("fresh").unwrap();
        assert!(!old.exists() && !legacy.exists() && file.exists());
    }

    #[test]
    fn for_env_places_offload_under_harness_home_and_read_rejects_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let home = dir.path().join("custom-home");
        let env = HarnessEnv::resolve(Some(home.clone().into()), None, &repo);
        let store = OffloadStore::for_env(&env);
        assert_eq!(store.root(), home.join("offloaded"));
        assert!(store.read("../etc/passwd").is_err());
        assert!(store.read("not-hex!").is_err());
    }
}
