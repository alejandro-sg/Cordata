//! The hook's and the server's file I/O: measuring, reading, and keeping reads inside the project.

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use shunt_core::Measurement;

/// The most of a file read to count its lines or outline it.
const SCAN_LIMIT: u64 = 64 << 20;

/// `path` against `cwd` when relative, `~/` against the user's home.
pub fn resolve(path: &str, cwd: &Path) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = harness_security::env::user_home() {
            return home.join(rest);
        }
    }
    let p = Path::new(path);
    if p.is_absolute() { p.to_path_buf() } else { cwd.join(p) }
}

/// Bytes and lines of a regular file; `None` when it is missing or not a regular file.
pub fn measure(path: &Path) -> Option<Measurement> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let bytes = meta.len() as usize;
    let file = std::fs::File::open(path).ok()?;
    let mut reader = BufReader::with_capacity(1 << 16, file.take(SCAN_LIMIT));
    let mut lines = 0usize;
    let mut last = b'\n';
    loop {
        let buf = match reader.fill_buf() {
            Ok(b) if b.is_empty() => break,
            Ok(b) => b,
            Err(_) => return Some(Measurement { bytes: Some(bytes), lines: None }),
        };
        lines += buf.iter().filter(|b| **b == b'\n').count();
        last = *buf.last().unwrap_or(&last);
        let n = buf.len();
        reader.consume(n);
    }
    if bytes > 0 && last != b'\n' {
        lines += 1;
    }
    Some(Measurement { bytes: Some(bytes), lines: Some(lines) })
}

/// A file's text, lossily decoded, at most [`SCAN_LIMIT`] bytes.
pub fn read_text(path: &Path) -> Option<String> {
    let mut bytes = Vec::new();
    std::fs::File::open(path).ok()?.take(SCAN_LIMIT).read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// The outline a deny quotes.
pub fn outline(path: &Path) -> Option<String> {
    read_text(path).map(|text| harness_tools::builtin::outline(&text))
}

/// A path the answering server may read: inside `root` once symlinks are resolved, and not a credential file.
pub fn inside(root: &Path, path: &str) -> Result<PathBuf, String> {
    if shunt_core::is_secret(path) {
        return Err(format!("{path}: a credential file is never read"));
    }
    let full = resolve(path, root).canonicalize().map_err(|e| format!("{path}: {e}"))?;
    let root = root.canonicalize().map_err(|e| format!("{}: {e}", root.display()))?;
    if !full.starts_with(&root) {
        return Err(format!("{path}: outside the project ({})", root.display()));
    }
    if shunt_core::is_secret(&full.to_string_lossy()) {
        return Err(format!("{path}: a credential file is never read"));
    }
    Ok(full)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_count_a_last_line_without_a_newline() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.txt");
        std::fs::write(&p, "a\nb\nc").unwrap();
        assert_eq!(measure(&p), Some(Measurement { bytes: Some(5), lines: Some(3) }));
        std::fs::write(&p, "").unwrap();
        assert_eq!(measure(&p).unwrap().lines, Some(0));
        assert!(measure(dir.path()).is_none(), "a folder is not measured");
    }

    #[test]
    fn reads_stay_in_the_project_and_off_credentials() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ok.rs"), "fn a() {}").unwrap();
        std::fs::write(dir.path().join(".env"), "K=V").unwrap();
        assert!(inside(dir.path(), "ok.rs").is_ok());
        assert!(inside(dir.path(), ".env").is_err());
        assert!(inside(dir.path(), "/etc/hosts").is_err());
        assert!(inside(dir.path(), "../x").is_err());
    }
}
