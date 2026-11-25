//! `cordata learn [list] | revert <id>` (harness RFC M10): what the learning gate adopted, and the one-command revert.
//!
//! The adoption log lives under `~/.cordata/learned` ([`harness_learn::default_dir`]), which every sandbox profile
//! denies (H-13). An adopted tree lives under that folder too, at [`dest`] for its repo, so a revert needs only the id.
//! Adopting goes through [`adopt`], which takes a [`ReplayPassed`]: nothing reaches the files without the replay gate.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use harness_learn::gate::ReplayPassed;
use harness_learn::log::{Adoption, AdoptionLog, AdoptionPolicy, Approval, Record};
use harness_learn::spec::canonical_repo;

/// Where a repo's learned files live: `<learned>/repos/<canonical repo, non-safe chars as '_'>`.
pub fn dest(learned: &Path, repo: &str) -> PathBuf {
    let key: String = canonical_repo(repo).chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' { c } else { '_' }).collect();
    let safe = if matches!(key.as_str(), "" | "." | "..") { "_".to_owned() } else { key };
    learned.join("repos").join(safe)
}

/// Adopt a change that passed replay into its repo's folder, and log it.
pub fn adopt(learned: &Path, passed: ReplayPassed, approval: Approval, policy: &AdoptionPolicy, now: u64) -> Result<Adoption, String> {
    let to = dest(learned, &passed.validated().proposal().repo);
    std::fs::create_dir_all(&to).map_err(|e| format!("{}: {e}", to.display()))?;
    let log = AdoptionLog::open(learned).map_err(|e| e.to_string())?;
    log.adopt(passed, approval, policy, &to, now).map_err(|e| e.to_string())
}

/// One line per adoption, newest first, with whether it was reverted.
pub fn list(learned: &Path) -> Result<Vec<String>, String> {
    if !learned.join("log.jsonl").exists() {
        return Ok(Vec::new());
    }
    let records = AdoptionLog::open(learned).map_err(|e| e.to_string())?.records().map_err(|e| e.to_string())?;
    let reverted: HashSet<&str> = records
        .iter()
        .filter_map(|r| match r {
            Record::Reverted { id, .. } => Some(id.as_str()),
            Record::Adopted(_) => None,
        })
        .collect();
    let lines: Vec<String> = records
        .iter()
        .rev()
        .filter_map(|r| match r {
            Record::Adopted(a) => Some(format!(
                "{}  {:?} for {} · {} · {:.3} over {:.3}{}",
                a.id,
                a.surface,
                a.repo,
                if a.automatic { "automatic".to_owned() } else { format!("approved by {}", a.approved_by) },
                a.score,
                a.base_score,
                if reverted.contains(a.id.as_str()) { " · reverted" } else { "" }
            )),
            Record::Reverted { .. } => None,
        })
        .collect();
    Ok(lines)
}

/// Restore an adoption's parent, byte for byte.
pub fn revert(learned: &Path, id: &str, now: u64) -> Result<(), String> {
    let log = AdoptionLog::open(learned).map_err(|e| e.to_string())?;
    let repo = log
        .records()
        .map_err(|e| e.to_string())?
        .into_iter()
        .find_map(|r| match r {
            Record::Adopted(a) if a.id == id => Some(a.repo),
            _ => None,
        })
        .ok_or_else(|| format!("no adoption {id}"))?;
    log.revert(id, &dest(learned, &repo), now).map_err(|e| e.to_string())
}

/// `cordata learn …`.
pub fn learn_cmd(revert_id: Option<&str>) -> i32 {
    let Some(learned) = harness_learn::default_dir() else {
        eprintln!("cordata learn: no Cordata home, so nothing is learned");
        return 2;
    };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let result = match revert_id {
        Some(id) => revert(&learned, id, now).map(|()| vec![format!("{id} reverted: its files are as they were before it")]),
        None => list(&learned).map(|lines| if lines.is_empty() { vec!["nothing adopted".to_owned()] } else { lines }),
    };
    match result {
        Ok(lines) => {
            for line in lines {
                println!("{line}");
            }
            0
        }
        Err(e) => {
            eprintln!("cordata learn: {e}");
            1
        }
    }
}
