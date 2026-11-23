//! Brand-derived system prompts and instruction-file discovery (harness RFC M4c).
//!
//! `HarnessEnv.brand` determines the agent identity in the default system prompt and the `<BRAND>.md`,
//! `.<brand>/<BRAND>.md`, and `<BRAND>.local.md` instruction filenames without hardcoding a specific product name.

use std::path::{Path, PathBuf};

use harness_security::HarnessEnv;

/// Maximum characters kept from each instruction file so a huge one cannot exhaust the context window.
pub const MAX_INSTRUCTION_CHARS: usize = 20_000;

/// Lowercase filesystem/dotdir slug derived from `brand`.
pub fn brand_slug(brand: &str) -> String {
    let s: String = brand
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if s.is_empty() { "harness".to_owned() } else { s }
}

/// Uppercase instruction filename stem derived from `brand`.
pub fn brand_doc_stem(brand: &str) -> String {
    let s: String = brand
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if s.is_empty() { "HARNESS".to_owned() } else { s }
}

/// Default system prompt parameterized by `HarnessEnv.brand`.
pub fn default_system_prompt(brand: &str) -> String {
    format!(
        "You are {brand}, a coding agent running in the user's terminal. \
Answer concisely. Use the tools to read, search and edit the project and to run commands; \
edits and commands are shown to the user for approval first. Commands run offline and may write only inside the \
project: set `network` on a command only when it must reach the internet."
    )
}

/// Guidance files, broad to specific: user-level (`<env.home>/<BRAND>.md`), then the project's (the first of
/// `<BRAND>.md`, `.<brand>/<BRAND>.md`, and any `extra_project_files` that exists and is non-empty), then this
/// machine's (`<BRAND>.local.md`). Each is capped at [`MAX_INSTRUCTION_CHARS`].
pub fn project_instructions(env: &HarnessEnv, cwd: &Path, extra_project_files: &[String]) -> Option<String> {
    let stem = brand_doc_stem(env.brand);
    let slug = brand_slug(env.brand);
    let mut project_candidates = vec![cwd.join(format!("{stem}.md")), cwd.join(format!(".{slug}/{stem}.md"))];
    project_candidates.extend(extra_project_files.iter().map(|name| cwd.join(name)));

    let groups: [(&str, Vec<PathBuf>); 3] = [
        ("yours", vec![env.home.join(format!("{stem}.md"))]),
        ("this project's", project_candidates),
        ("this machine's", vec![cwd.join(format!("{stem}.local.md"))]),
    ];

    let parts: Vec<String> = groups
        .iter()
        .filter_map(|(who, paths)| {
            paths.iter().find_map(|path| {
                let text = std::fs::read_to_string(path).ok()?;
                let text = text.trim();
                if text.is_empty() {
                    return None;
                }
                let name = path.file_name()?.to_string_lossy().into_owned();
                let body: String = text.chars().take(MAX_INSTRUCTION_CHARS).collect();
                Some(format!("Instructions from {who} {name}:\n{body}"))
            })
        })
        .collect();

    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brand_derives_system_prompt_and_instruction_filenames() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cwd = dir.path().join("repo");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(cwd.join(".acme")).unwrap();

        let env = HarnessEnv::resolve(Some(home.clone().into()), None, &cwd).with_brand("Acme");
        assert!(default_system_prompt(env.brand).starts_with("You are Acme, "));
        assert!(project_instructions(&env, &cwd, &[]).is_none());

        std::fs::write(home.join("ACME.md"), "global rule").unwrap();
        std::fs::write(cwd.join(".acme/ACME.md"), "project rule").unwrap();
        std::fs::write(cwd.join("ACME.local.md"), "local rule").unwrap();
        // Unlisted fallback names are ignored unless passed via `extra_project_files`.
        std::fs::write(cwd.join("OTHER.md"), "ignored").unwrap();

        let out = project_instructions(&env, &cwd, &[]).unwrap();
        let g = out.find("Instructions from yours ACME.md:\nglobal rule").unwrap();
        let p = out.find("Instructions from this project's ACME.md:\nproject rule").unwrap();
        let l = out.find("Instructions from this machine's ACME.local.md:\nlocal rule").unwrap();
        assert!(g < p && p < l, "{out}");
        assert!(!out.contains("ignored"));
    }

    #[test]
    fn instructions_cap_length_and_pick_first_project_candidate() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cwd = dir.path().join("repo");
        std::fs::create_dir_all(&cwd).unwrap();
        let env = HarnessEnv::resolve(Some(home.into()), None, &cwd).with_brand("Acme");

        std::fs::write(cwd.join("FALLBACK.md"), "use tabs").unwrap();
        std::fs::write(cwd.join("ACME.local.md"), "my machine").unwrap();
        let extras = vec!["PRIMARY.md".to_owned(), "FALLBACK.md".to_owned()];

        let text = project_instructions(&env, &cwd, &extras).unwrap();
        assert!(text.contains("this project's FALLBACK.md:\nuse tabs"), "{text}");
        assert!(text.find("FALLBACK.md").unwrap() < text.find("ACME.local.md").unwrap(), "{text}");

        std::fs::write(cwd.join("PRIMARY.md"), "x".repeat(MAX_INSTRUCTION_CHARS + 500)).unwrap();
        let text = project_instructions(&env, &cwd, &extras).unwrap();
        assert!(text.contains("PRIMARY.md") && !text.contains("FALLBACK.md:"), "first project file wins");
        assert!(text.chars().count() < MAX_INSTRUCTION_CHARS + 400);
    }
}
