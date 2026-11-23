//! A relocated Cordata home is denied to confined commands and workers like `~/.cordata` is, so none can remove the
//! kill switch or plant `hooks.json` there (harness RFC M3a). Its own test binary: it sets CORDATA_HOME.

use std::path::Path;

use sandbox_seatbelt::{chat, worker};

#[test]
fn a_relocated_home_is_denied_last() {
    let dir = tempfile::tempdir().unwrap();
    let relocated = dir.path().join("cordata-home");
    std::fs::create_dir_all(&relocated).unwrap();
    // SAFETY: the only test in this binary; nothing else touches the environment.
    unsafe { std::env::set_var("CORDATA_HOME", &relocated) };
    let resolved = relocated.canonicalize().unwrap().display().to_string();
    let deny = format!("(deny file-read* file-write* (subpath \"{resolved}\"))");
    let profile = chat::process_profile("/Users/golden", &chat::Confinement { project: Path::new("/nonexistent/p"), network: false, writable: &[dir.path().to_path_buf()] });
    let lines: Vec<&str> = profile.lines().collect();
    assert_eq!(lines[lines.len() - 2], deny, "after the writable roots, so it wins");
    assert!(lines[lines.len() - 1].contains(&format!("{resolved}/offloaded")));
    let worker = worker::profile("/Users/golden", "/nonexistent/p", &["(deny file-write* (subpath \"/nonexistent/p\"))".to_owned()], None);
    assert!(worker.contains(&deny));
}
