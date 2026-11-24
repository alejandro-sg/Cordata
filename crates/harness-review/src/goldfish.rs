//! What a fresh-context ("goldfish") reviewer sees, and when a review may carry that name.
//!
//! The reviewer gets the diff, the task's acceptance criteria and a reading list of project files, nothing else: no
//! drafter conversation, no session, and instruction files only when the list names them. A path that leaves the
//! project (`..`, absolute, a symlink out) is dropped from the list.

use std::path::{Component, Path, PathBuf};

/// The reviewer's whole input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoldfishContext {
    pub diff: String,
    pub criteria: Vec<String>,
    /// Project-relative files the reviewer may read.
    pub reading_list: Vec<PathBuf>,
    /// Entries refused, with the reason.
    pub refused: Vec<(String, &'static str)>,
}

const INSTRUCTION_FILES: [&str; 5] = ["AGENTS.md", "CLAUDE.md", "CORDATA.md", "GEMINI.md", ".cursorrules"];

impl GoldfishContext {
    /// Builds the context: `wanted` paths are checked against `root`; instruction files stay out unless listed in
    /// `instructions`.
    pub fn build(root: &Path, diff: &str, criteria: &[String], wanted: &[&str], instructions: &[&str]) -> Self {
        let mut ctx = Self { diff: diff.to_owned(), criteria: criteria.to_vec(), reading_list: Vec::new(), refused: Vec::new() };
        let real_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        for raw in wanted {
            let rel = Path::new(raw);
            if rel.is_absolute() || rel.components().any(|c| matches!(c, Component::ParentDir | Component::Prefix(_))) {
                ctx.refused.push(((*raw).to_owned(), "outside the project"));
                continue;
            }
            if let Ok(real) = root.join(rel).canonicalize()
                && !real.starts_with(&real_root)
            {
                ctx.refused.push(((*raw).to_owned(), "a link out of the project"));
                continue;
            }
            let name = rel.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if INSTRUCTION_FILES.contains(&name) && !instructions.contains(raw) {
                ctx.refused.push(((*raw).to_owned(), "an instruction file not listed"));
                continue;
            }
            ctx.reading_list.push(rel.to_path_buf());
        }
        ctx
    }

    /// The prompt the reviewer process receives on stdin.
    pub fn prompt(&self) -> String {
        let mut out = String::from("You are a fresh-context reviewer. Review only the diff below against the criteria. Answer with JSON: {\"findings\": [{\"severity\": \"blocker|major|minor|nit\", \"scope\": \"path\", \"issue_key\": \"short-name\", \"text\": \"...\"}]}.\n\n## Criteria\n");
        for c in &self.criteria {
            out.push_str(&format!("- {c}\n"));
        }
        out.push_str("\n## Files you may read\n");
        for p in &self.reading_list {
            out.push_str(&format!("- {}\n", p.display()));
        }
        out.push_str("\n## Diff\n");
        out.push_str(&self.diff);
        out
    }
}

/// How a reviewer was launched: only all of these together earn the "goldfish" label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    pub new_process: bool,
    /// The reviewer's own clone of the project.
    pub own_clone: Option<PathBuf>,
    pub empty_session: bool,
    /// Instruction files it was given, each listed on purpose.
    pub instruction_files: Vec<String>,
    /// The model, recorded; an unrecorded model is not goldfish.
    pub model: Option<String>,
}

impl Launch {
    /// `Ok` when the review may be labelled goldfish; else every reason it may not.
    pub fn goldfish(&self) -> Result<(), Vec<&'static str>> {
        let mut why = Vec::new();
        if !self.new_process {
            why.push("not a new worker process");
        }
        if self.own_clone.is_none() {
            why.push("no clone of its own");
        }
        if !self.empty_session {
            why.push("its session was not empty");
        }
        if self.model.as_deref().is_none_or(str::is_empty) {
            why.push("its model was not recorded");
        }
        if why.is_empty() { Ok(()) } else { Err(why) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reading_list_stays_in_the_project_and_instructions_need_listing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "x").unwrap();
        std::fs::write(dir.path().join("AGENTS.md"), "x").unwrap();
        let ctx = GoldfishContext::build(dir.path(), "diff", &["tests pass".into()], &["src/a.rs", "../secret", "/etc/passwd", "AGENTS.md"], &[]);
        assert_eq!(ctx.reading_list, [PathBuf::from("src/a.rs")]);
        assert_eq!(ctx.refused.len(), 3);
        let listed = GoldfishContext::build(dir.path(), "diff", &[], &["AGENTS.md"], &["AGENTS.md"]);
        assert_eq!(listed.reading_list, [PathBuf::from("AGENTS.md")]);
    }

    #[test]
    fn only_a_fresh_recorded_isolated_launch_is_goldfish() {
        let good = Launch { new_process: true, own_clone: Some("/tmp/c".into()), empty_session: true, instruction_files: vec![], model: Some("claude-x".into()) };
        assert!(good.goldfish().is_ok());
        let reused = Launch { new_process: false, empty_session: false, model: None, ..good };
        assert_eq!(reused.goldfish().unwrap_err().len(), 3);
    }
}
