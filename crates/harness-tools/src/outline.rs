//! The outline the native engine's `code_outline` and an over-long `read_file` return: text in, one line per definition out.

use std::fmt::Write as _;
use std::sync::LazyLock;

use regex::Regex;

/// A line that starts a definition (Rust, Python, JS/TS and friends) or a Markdown heading.
static DEFINITION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*(pub(\([^)]*\))?\s+)?(async\s+)?(unsafe\s+)?(fn|struct|enum|trait|impl|mod|class|def|function|interface|type|export)\b|^#{1,4}\s")
        .expect("static regex")
});

/// Every definition line of `text` as `{line:>5}  {text}`, or `(no definitions found)`.
pub fn outline(text: &str) -> String {
    let mut out = String::new();
    for (i, line) in text.lines().enumerate() {
        if DEFINITION.is_match(line) {
            let _ = writeln!(out, "{:>5}  {}", i + 1, line.trim_end());
        }
    }
    if out.is_empty() { "(no definitions found)".into() } else { out }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn definitions_and_headings_are_listed_by_line() {
        let text = "use x;\npub fn a() {}\n  async fn b() {}\n# Title\nlet y = 1;\npub(crate) struct C;\n";
        assert_eq!(outline(text), "    2  pub fn a() {}\n    3    async fn b() {}\n    4  # Title\n    6  pub(crate) struct C;\n");
        assert_eq!(outline("let x = 1;\n"), "(no definitions found)");
    }
}
