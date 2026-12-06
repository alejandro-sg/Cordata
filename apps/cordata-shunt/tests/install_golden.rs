//! Shunt plan S8: the three hosts' deny documents and the settings entries `install` writes, against golden JSON.
//! `UPDATE_GOLDEN=1 cargo test -p cordata-shunt install_golden` re-records them.

use std::path::{Path, PathBuf};

use cordata_shunt::install;
use serde_json::{Value, json};
use shunt_core::{Decision, Host, hook};

const BINARY: &str = "/opt/cordata/bin/cordata-shunt";
const REASON: &str = "src/big.rs is 3000 lines (limit 1200). Read only the part you need with offset and limit (that is always allowed), or ask the cordata_shunt MCP tool bulk_read a question about it.";

fn golden(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden").join(name)
}

fn check(name: &str, actual: &Value) {
    let path = golden(name);
    let text = format!("{}\n", serde_json::to_string_pretty(actual).unwrap());
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::write(&path, &text).unwrap();
        return;
    }
    let want = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e} (record with UPDATE_GOLDEN=1)", path.display()));
    assert_eq!(text, want, "{name} differs from its golden file");
}

#[test]
fn install_golden() {
    let deny = Decision::Deny { reason: REASON.into() };
    check("deny_claude.json", &hook(Host::Claude, &deny));
    check("deny_agy.json", &hook(Host::Agy, &deny));
    check("deny_grok.json", &hook(Host::Grok, &deny));
    check("allow.json", &json!({"claude": hook(Host::Claude, &Decision::Allow), "agy": hook(Host::Agy, &Decision::Allow), "grok": hook(Host::Grok, &Decision::Allow)}));
    let bin = Path::new(BINARY);
    check("settings_claude.json", &install::with_hook(json!({}), install::entry(Host::Claude, bin)).unwrap());
    check("hooks_grok.json", &install::with_hook(json!({}), install::entry(Host::Grok, bin)).unwrap());

    // Not one shared object: each host gets its own document.
    let docs = [Host::Claude, Host::Agy, Host::Grok].map(|h| hook(h, &deny));
    assert_ne!(docs[0], docs[1]);
    // Deny only: nothing rewrites the tool's input or output.
    for doc in &docs {
        let text = doc.to_string();
        assert!(!text.contains("updatedInput") && !text.contains("updatedToolOutput"), "{text}");
    }
    assert_eq!(docs[2]["decision"], "deny", "Grok's top-level decision");
}
