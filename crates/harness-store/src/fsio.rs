//! Atomic file writes shared by the crates that keep state on disk.

use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

/// Writes `bytes` to `path` through a sibling temp file (`<path>.tmp<pid>.<n>`, mode 0600, fsynced) and a rename, so a
/// crash never leaves a half-written file and two processes never share a temp file. Creates the parent folder.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Appended to the whole file name (not `with_extension`, which maps `a.json` and `a.toml` to one name) and
    // numbered, so neither another file nor another thread of this process shares the temp file.
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut name = path.file_name().ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "path has no file name"))?.to_os_string();
    name.push(format!(".tmp{}.{}", std::process::id(), SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    let tmp = path.with_file_name(name);
    let res = (|| {
        let mut file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn writes_private_creates_parents_and_leaves_no_temp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a/b/state.json");
        super::write_atomic(&path, b"one").unwrap();
        super::write_atomic(&path, b"two").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"two");
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn same_stem_files_and_threads_never_share_a_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.json"), dir.path().join("a.toml"));
        std::thread::scope(|s| {
            for i in 0..8 {
                let (a, b) = (&a, &b);
                s.spawn(move || {
                    for n in 0..50 {
                        super::write_atomic(a, format!("json-{i}-{n}").repeat(500).as_bytes()).unwrap();
                        super::write_atomic(b, format!("toml-{i}-{n}").repeat(500).as_bytes()).unwrap();
                    }
                });
            }
        });
        assert!(std::fs::read_to_string(&a).unwrap().starts_with("json-"));
        assert!(std::fs::read_to_string(&b).unwrap().starts_with("toml-"));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2, "no temp left behind");
    }
}
