//! Reading and writing a JSON settings file another program also writes (`~/.claude/settings.json`): a dotfiles
//! symlink stays a symlink, the write is atomic, and a change made while we waited is kept.

use std::path::Path;

use serde_json::{Value, json};

/// One word for `/bin/sh`: left bare when plain, else single-quoted.
pub fn shell_quote(s: &str) -> String {
    if s.chars().all(|c| c.is_ascii_alphanumeric() || "/._-+".contains(c)) { s.to_owned() } else { format!("'{}'", s.replace('\'', r"'\''")) }
}

pub fn read_settings(path: &Path) -> Result<Value, String> {
    match std::fs::read_to_string(path) {
        Ok(text) if text.trim().is_empty() => Ok(json!({})),
        Ok(text) => serde_json::from_str(&text).map_err(|e| format!("{}: not JSON ({e}); not touching it", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

pub fn write_settings(path: &Path, settings: &Value) -> Result<(), String> {
    // A dotfiles symlink stays a symlink: write the file it points to.
    let resolved = std::fs::canonicalize(path).ok();
    let path = resolved.as_deref().unwrap_or(path);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let text = format!("{}\n", serde_json::to_string_pretty(settings).expect("serializes"));
    let tmp = path.with_extension("json.cordata-relay.tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}

/// [`write_settings`] for a file another program may also write: `next` was made from `base`, which was read before
/// a prompt or a long step. Just before writing, read the file again; if it is no longer `base`, run `edit` once more on
/// the fresh content instead of putting `next` over what the other writer did. No lock is taken on the file.
pub fn write_settings_rebased(path: &Path, base: &Value, next: &Value, edit: impl FnOnce(Value) -> Result<Value, String>) -> Result<(), String> {
    let fresh = read_settings(path)?;
    if &fresh == base {
        return write_settings(path, next);
    }
    write_settings(path, &edit(fresh)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_symlinked_settings_file_stays_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("dotfiles-settings.json");
        let link = dir.path().join("settings.json");
        std::fs::write(&real, "{}").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        write_settings(&link, &json!({"a": 1})).unwrap();
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(read_settings(&real).unwrap(), json!({"a": 1}));
    }

    #[test]
    fn a_change_made_while_we_waited_is_kept_not_clobbered() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let base = json!({"model": "opus"});
        write_settings(&path, &base).unwrap();
        let add = |mut v: Value| -> Result<Value, String> {
            v["statusLine"] = json!({"type": "command", "command": "x"});
            Ok(v)
        };
        let next = add(base.clone()).unwrap();
        // The other writer adds a key after we read `base`.
        write_settings(&path, &json!({"model": "opus", "theme": "dark"})).unwrap();
        write_settings_rebased(&path, &base, &next, add).unwrap();
        let got = read_settings(&path).unwrap();
        assert_eq!(got["theme"], "dark", "their change survives");
        assert_eq!(got["statusLine"]["command"], "x", "our edit is applied on top");
        // Unchanged since the read: `next` is written as is.
        let calls = std::cell::Cell::new(0);
        write_settings_rebased(&path, &got, &json!({"x": 1}), |v| {
            calls.set(1);
            Ok(v)
        })
        .unwrap();
        assert_eq!((read_settings(&path).unwrap(), calls.get()), (json!({"x": 1}), 0));
    }

    #[test]
    fn plain_words_stay_bare_and_others_are_quoted() {
        assert_eq!(shell_quote("/opt/bin/cordata-run"), "/opt/bin/cordata-run");
        assert_eq!(shell_quote("/a b/it's"), r"'/a b/it'\''s'");
    }
}
