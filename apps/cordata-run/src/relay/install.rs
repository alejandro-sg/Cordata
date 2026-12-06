//! `cordata relay install [--chain CMD] [--yes] [--print] [--remove]` (decision 14): set Claude Code's `statusLine` in
//! `~/.claude/settings.json` to `cordata-run relay statusline`, after showing the change. The command that was there
//! (or `--chain CMD`) is kept in `<cordata home>/relay/chain.json` and run first, so another plugin's badge stays.
//! `--remove` puts the chained command back. Only the `statusLine` key is touched.

use std::path::{Path, PathBuf};

use cordata_shunt::install::{read_settings, shell_quote, write_settings_rebased};
use serde_json::{Value, json};

use super::relay_dir;

/// The words that mark our status line in a settings file.
const MARK: &str = "relay statusline";

pub fn settings_path(user_home: &Path) -> PathBuf {
    user_home.join(".claude").join("settings.json")
}

/// Exactly the line `install` writes: a `cordata-run` binary, then `relay statusline`. A person's own command that
/// merely mentions the words is not ours.
pub fn ours(status_line: &Value) -> bool {
    status_line.get("command").and_then(Value::as_str).is_some_and(|c| {
        c.strip_suffix(&format!(" {MARK}")).is_some_and(|bin| bin.trim_matches('\'').ends_with("cordata-run"))
    })
}

/// `(new settings, command to chain)`. The chain is `--chain` when given, else the command that was there unless it
/// is ours already.
pub fn with_status_line(mut settings: Value, binary: &Path, chain: Option<&str>, kept: Option<&str>) -> Result<(Value, Option<String>), String> {
    let obj = settings.as_object_mut().ok_or("settings.json is not a JSON object; not touching it")?;
    let old = obj.get("statusLine").cloned().unwrap_or(Value::Null);
    let previous = (!ours(&old)).then(|| old.get("command").and_then(Value::as_str).map(str::to_owned)).flatten();
    let chain = chain.map(str::to_owned).or(previous).or_else(|| kept.map(str::to_owned));
    let mut line = json!({"type": "command", "command": format!("{} {MARK}", shell_quote(&binary.to_string_lossy()))});
    if let Some(padding) = old.get("padding") {
        line["padding"] = padding.clone();
    }
    obj.insert("statusLine".into(), line);
    Ok((settings, chain))
}

/// The settings with the chained command back as the status line (or no status line).
pub fn without_status_line(mut settings: Value, chain: Option<&str>) -> Value {
    if let Some(obj) = settings.as_object_mut()
        && obj.get("statusLine").is_some_and(ours)
    {
        match chain {
            Some(c) => {
                let padding = obj["statusLine"].get("padding").cloned();
                let mut line = json!({"type": "command", "command": c});
                if let Some(p) = padding {
                    line["padding"] = p;
                }
                obj.insert("statusLine".into(), line);
            }
            None => {
                obj.remove("statusLine");
            }
        }
    }
    settings
}

fn confirm(question: &str) -> bool {
    use std::io::Write as _;
    eprint!("{question} [y/N] ");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).is_ok() && matches!(line.trim(), "y" | "Y" | "yes")
}

pub struct Options {
    pub chain: Option<String>,
    pub yes: bool,
    pub print: bool,
    pub remove: bool,
}

pub fn main(home: &Path, opts: Options) -> i32 {
    let Some(user_home) = harness_security::env::user_home() else {
        eprintln!("cordata relay install: no home folder");
        return 1;
    };
    // A dotfiles symlink stays a symlink: write the file it points to.
    let path = settings_path(&user_home);
    let path = std::fs::canonicalize(&path).unwrap_or(path);
    let settings = match read_settings(&path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("cordata relay install: {e}");
            return 1;
        }
    };
    let chain_file = relay_dir(home).join("chain.json");
    let kept = super::statusline::chain_command(home);
    let before = settings.get("statusLine").cloned().unwrap_or(Value::Null);
    let (next, chain) = if opts.remove {
        (without_status_line(settings.clone(), kept.as_deref()), None)
    } else {
        let binary = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("cordata-run"));
        match with_status_line(settings.clone(), &binary, opts.chain.as_deref(), kept.as_deref()) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("cordata relay install: {e}");
                return 1;
            }
        }
    };
    let after = next.get("statusLine").cloned().unwrap_or(Value::Null);
    eprintln!("{}\n  statusLine before: {before}\n  statusLine after:  {after}", path.display());
    if let Some(c) = &chain {
        eprintln!("  runs first, same stdin: {c}");
    }
    if opts.print {
        println!("{}", serde_json::to_string_pretty(&json!({"statusLine": after})).expect("serializes"));
        return 0;
    }
    if before == after && (opts.remove || chain == kept) {
        eprintln!("nothing to change");
        return 0;
    }
    if !opts.yes && !confirm("Write this?") {
        eprintln!("not changed");
        return 1;
    }
    let chain_result = match &chain {
        Some(c) => super::write_atomic(&chain_file, &serde_json::to_vec_pretty(&json!({"command": c})).expect("serializes")),
        None => std::fs::remove_file(&chain_file).or_else(|e| if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(e) }),
    };
    if let Err(e) = chain_result {
        eprintln!("cordata relay install: {}: {e}", chain_file.display());
        return 1;
    }
    // Claude may have written the file while we waited (or at the prompt): redo only our edit on what is there now.
    let redo = |fresh: Value| {
        // Someone else replaced the status line itself: chaining their new command would not match chain.json.
        if fresh.get("statusLine") != settings.get("statusLine") {
            return Err("the status line changed while we waited; run `cordata relay install` again".to_owned());
        }
        if opts.remove {
            Ok(without_status_line(fresh, kept.as_deref()))
        } else {
            let binary = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("cordata-run"));
            with_status_line(fresh, &binary, opts.chain.as_deref(), kept.as_deref()).map(|(s, _)| s)
        }
    };
    if let Err(e) = write_settings_rebased(&path, &settings, &next, redo) {
        eprintln!("cordata relay install: {e}");
        return 1;
    }
    eprintln!("{}", if opts.remove { "removed; the status line is back as it was" } else { "installed; Claude picks it up on its next update" });
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    const BIN: &str = "/opt/cordata/target/release/cordata-run";

    #[test]
    fn install_keeps_other_keys_and_chains_what_was_there() {
        let settings = json!({"model": "opus", "statusLine": {"type": "command", "command": "bash badge.sh", "padding": 1}, "hooks": {}});
        let (next, chain) = with_status_line(settings, Path::new(BIN), None, None).unwrap();
        assert_eq!(next["model"], "opus");
        assert_eq!(next["hooks"], json!({}));
        assert_eq!(next["statusLine"]["command"], format!("{BIN} relay statusline"));
        assert_eq!(next["statusLine"]["padding"], 1);
        assert_eq!(chain.as_deref(), Some("bash badge.sh"));
        // Installing again keeps the chain from chain.json, not our own command.
        let (again, chain) = with_status_line(next, Path::new(BIN), None, Some("bash badge.sh")).unwrap();
        assert_eq!(chain.as_deref(), Some("bash badge.sh"));
        assert!(ours(&again["statusLine"]));
    }

    #[test]
    fn an_explicit_chain_wins_and_remove_restores() {
        let (next, chain) = with_status_line(json!({}), Path::new(BIN), Some("bash caveman.sh"), None).unwrap();
        assert_eq!(chain.as_deref(), Some("bash caveman.sh"));
        let back = without_status_line(next.clone(), chain.as_deref());
        assert_eq!(back["statusLine"], json!({"type": "command", "command": "bash caveman.sh"}));
        assert_eq!(without_status_line(next, None), json!({}));
        let foreign = json!({"statusLine": {"type": "command", "command": "other"}});
        assert_eq!(without_status_line(foreign.clone(), Some("x")), foreign, "someone else's line is left alone");
        let mentions = json!({"statusLine": {"type": "command", "command": "echo relay statusline"}});
        assert!(!ours(&mentions["statusLine"]), "mentioning the words is not ours");
        assert_eq!(without_status_line(mentions.clone(), None), mentions);
        assert!(with_status_line(json!([]), Path::new(BIN), None, None).is_err());
    }

    #[test]
    fn a_path_with_a_quote_stays_one_word() {
        let (next, _) = with_status_line(json!({}), Path::new("/a b/it's/cordata-run"), None, None).unwrap();
        assert_eq!(next["statusLine"]["command"], r"'/a b/it'\''s/cordata-run' relay statusline");
    }
}
