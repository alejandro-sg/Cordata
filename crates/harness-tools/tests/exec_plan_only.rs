//! H-01 lint test: `harness-tools` and `harness-mcp` never spawn processes directly (`std::process`,
//! `tokio::process`, or `Command::new`); every command execution goes through `ExecPlan` and `Sandbox`.

use std::fs;
use std::path::{Path, PathBuf};

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = fs::read_dir(dir).unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()));
    for entry in entries {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn exec_plan_only() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let workspace_root = manifest_dir.parent().unwrap().parent().unwrap();
    let targets = [
        workspace_root.join("crates/harness-tools/src"),
        workspace_root.join("crates/harness-mcp/src"),
    ];
    let forbidden = ["std::process", "tokio::process", "Command::new"];

    let mut files = Vec::new();
    for dir in &targets {
        assert!(dir.is_dir(), "expected crate source directory {}", dir.display());
        collect_rs_files(dir, &mut files);
    }
    assert!(!files.is_empty(), "expected at least one .rs source file");

    let mut violations = Vec::new();
    for file in files {
        let text = fs::read_to_string(&file).unwrap_or_else(|e| panic!("cannot read {}: {e}", file.display()));
        for (idx, line) in text.lines().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") {
                continue;
            }
            for pat in forbidden {
                if line.contains(pat) {
                    violations.push(format!("{}:{}: forbidden `{pat}`", file.display(), idx + 1));
                }
            }
        }
    }
    assert!(violations.is_empty(), "process spawning found outside sandbox pipeline:\n{}", violations.join("\n"));
}
