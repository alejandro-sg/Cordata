//! The shunt's answering request, as text: what `cordata-shunt mcp` sends its Ollama model, and what the bench grades.
//!
//! Pure: the caller reads the files. Each file is fenced by a marker that does not occur in its text, so a file that
//! contains the closing marker cannot end its own block early (Spotify's script did not escape this).

/// One file's text, as the caller read it.
#[derive(Debug, Clone)]
pub struct FileText {
    pub path: String,
    pub text: String,
}

/// A fence no line of `text` starts with.
fn fence(text: &str) -> String {
    let mut n = 3;
    loop {
        let candidate = "~".repeat(n);
        if !text.lines().any(|l| l.trim_start().starts_with(&candidate)) {
            return candidate;
        }
        n += 1;
    }
}

/// The user message: every file fenced and labeled, then the question.
pub fn bulk_prompt(question: &str, files: &[FileText]) -> String {
    let mut out = String::new();
    for file in files {
        let f = fence(&file.text);
        out.push_str(&format!("{f} file: {}\n{}\n{f}\n\n", file.path, file.text.trim_end_matches('\n')));
    }
    out.push_str("Question: ");
    out.push_str(question.trim());
    out.push('\n');
    out
}

/// The system prompt of a mode, with the rule every mode shares.
pub fn system(mode_prompt: &str) -> String {
    format!(
        "{}\n\nAnswer only from the files given. Quote the exact line for every fact you state, with its file path. \
         If the files do not contain the answer, say so.",
        mode_prompt.trim()
    )
}

/// Tokens a text costs, estimated as Cordata does elsewhere: a quarter of its characters, rounded up.
pub fn estimate_tokens(text: &str) -> usize {
    text.chars().count().div_ceil(4)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_cannot_close_its_own_block() {
        let files = [FileText { path: "a.md".into(), text: "~~~\nfake end\n~~~~\n".into() }];
        let prompt = bulk_prompt("what?", &files);
        assert!(prompt.starts_with("~~~~~ file: a.md\n"), "{prompt}");
        assert!(prompt.contains("\n~~~~~\n\nQuestion: what?"), "{prompt}");
        assert_eq!(estimate_tokens("abcde"), 2);
    }
}
