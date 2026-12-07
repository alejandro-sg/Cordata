//! Pure step file-scope validation and matching.
//!
//! Scope entries, relative to the project: `src/app.py` (that file and same-name siblings `src/app.py.*`),
//! `src/` or `src/**` (everything under it), `src/*.py` / `**/x.py` (a glob).

use std::path::Path;

use regex::Regex;

const GLOB: [char; 3] = ['*', '?', '['];
const ERE_SPECIAL: &str = ".^$*+?()[]{}|\\";
const TEMPLATES: [&str; 4] = ["example", "sample", "template", "dist"];

pub fn has_glob(text: &str) -> bool {
    text.contains(GLOB)
}

/// `.env`, `.env.local` … but not the committed templates. Matches the final path component.
pub fn is_secret_path(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name == ".env" || name.strip_prefix(".env.").is_some_and(|suffix| !TEMPLATES.contains(&suffix))
}

/// `./src//a.py` → `src/a.py`; a directory keeps one trailing `/`.
pub fn normalize(entry: &str) -> String {
    let mut raw = entry.trim().to_owned();
    let is_dir = raw.ends_with('/') || raw.ends_with("/**");
    if let Some(stripped) = raw.strip_suffix("/**") {
        raw = stripped.to_owned();
    }
    let clean = raw.split('/').filter(|p| !p.is_empty() && *p != ".").collect::<Vec<_>>().join("/");
    if is_dir && !clean.is_empty() { clean + "/" } else { clean }
}

/// Why `entry` cannot be a scope entry, or `None`. Absolute paths, `..` and secrets files are refused.
pub fn valid(entry: &str) -> Option<String> {
    let raw = entry.trim();
    if raw.is_empty() {
        return Some("empty scope entry".into());
    }
    if raw.starts_with('/') {
        return Some(format!("{} is absolute; scope entries are project-relative", py_repr(raw)));
    }
    if raw.split('/').any(|p| p == "..") {
        return Some(format!("{} leaves the project", py_repr(raw)));
    }
    if is_secret_path(raw) {
        return Some(format!("{} is a secrets file", py_repr(raw)));
    }
    // Git's own folder holds what git later runs outside any sandbox (config, hooks); case-folded, as APFS is (H6).
    if raw.split('/').any(|p| p.eq_ignore_ascii_case(".git")) {
        return Some(format!("{} is inside a .git folder", py_repr(raw)));
    }
    None
}

/// Python's `repr` for a `str`: single quotes unless the text has a `'` and no `"`; backslash and control characters
/// escaped; other printable characters (including non-ASCII) kept.
pub fn py_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') { '"' } else { '\'' };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

pub fn is_dir_entry(entry: &str, root: &str) -> bool {
    entry.ends_with('/') || (!has_glob(entry) && Path::new(root).join(entry).is_dir())
}

/// Python's `fnmatch.fnmatchcase`: `*` matches anything including `/`, `?` one char, `[seq]` / `[!seq]`. Each pattern
/// is compiled once per process (a sandbox walk asks thousands of paths against the same few scope entries).
fn fnmatch(name: &str, pattern: &str) -> bool {
    type Compiled = std::sync::Mutex<std::collections::HashMap<String, Option<Regex>>>;
    static COMPILED: std::sync::LazyLock<Compiled> = std::sync::LazyLock::new(Default::default);
    let cached = COMPILED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(pattern).cloned();
    let re = cached.unwrap_or_else(|| {
        let re = Regex::new(&fnmatch_regex(pattern)).ok();
        let mut compiled = COMPILED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if compiled.len() >= 1024 {
            compiled.clear();
        }
        compiled.insert(pattern.to_owned(), re.clone());
        re
    });
    re.is_some_and(|r| r.is_match(name))
}

/// The regex [`fnmatch`] matches `pattern` with.
fn fnmatch_regex(pattern: &str) -> String {
    let chars: Vec<char> = pattern.chars().collect();
    let mut re = String::from("(?s)^");
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        i += 1;
        match c {
            '*' => re.push_str(".*"),
            '?' => re.push('.'),
            '[' => {
                let mut j = i;
                if j < chars.len() && chars[j] == '!' {
                    j += 1;
                }
                if j < chars.len() && chars[j] == ']' {
                    j += 1;
                }
                while j < chars.len() && chars[j] != ']' {
                    j += 1;
                }
                if j >= chars.len() {
                    re.push_str("\\[");
                } else {
                    let mut body: String = chars[i..j].iter().collect::<String>().replace('\\', "\\\\");
                    i = j + 1;
                    if let Some(rest) = body.strip_prefix('!') {
                        body = format!("^{rest}");
                    } else if body.starts_with('^') {
                        body = format!("\\{body}");
                    }
                    re.push('[');
                    re.push_str(&body);
                    re.push(']');
                }
            }
            other => re.push_str(&regex::escape(&other.to_string())),
        }
    }
    re.push('$');
    re
}

/// A step that writes Rust source runs `cargo`, which rewrites the root `Cargo.lock` as a side effect.
pub fn lockfile_follows_scope<S: AsRef<str>>(rel: &str, scope: &[S]) -> bool {
    rel == "Cargo.lock"
        && scope.iter().any(|raw| {
            let e = normalize(raw.as_ref());
            e.ends_with(".rs") || e.ends_with("Cargo.toml") || e.ends_with('/')
        })
}

/// Is project-relative `path` inside `scope`?
pub fn matches<S: AsRef<str>>(path: &str, scope: &[S], root: &str) -> bool {
    lockfile_follows_scope(normalize(path).trim_end_matches('/'), scope) || names(path, scope, root)
}

/// Does `scope` itself name `path`? Unlike [`matches`] this leaves out the lockfile a Rust step is merely tolerated to
/// rewrite, so a plan may still promise that `Cargo.lock` does not change.
pub fn names<S: AsRef<str>>(path: &str, scope: &[S], root: &str) -> bool {
    let normalized = normalize(path);
    let rel = normalized.trim_end_matches('/');
    for raw in scope {
        let entry = normalize(raw.as_ref());
        if entry.is_empty() {
            continue;
        }
        if has_glob(&entry) {
            if fnmatch(rel, entry.trim_end_matches('/')) {
                return true;
            }
            continue;
        }
        if is_dir_entry(&entry, root) {
            let base = entry.trim_end_matches('/');
            if rel == base || rel.starts_with(&format!("{base}/")) {
                return true;
            }
            continue;
        }
        if rel == entry || rel.strip_prefix(&format!("{entry}.")).is_some_and(|rest| !rest.contains('/')) {
            return true;
        }
    }
    false
}

/// The changed paths no scope entry covers, sorted.
pub fn out_of_scope<P: AsRef<str>, S: AsRef<str>>(changed: &[P], scope: &[S], root: &str) -> Vec<String> {
    let mut out: Vec<String> = changed.iter().map(|p| p.as_ref().to_owned()).filter(|p| !matches(p, scope, root)).collect();
    out.sort();
    out
}

pub fn literal_prefix(entry: &str) -> String {
    entry.split('/').take_while(|part| !has_glob(part)).collect::<Vec<_>>().join("/")
}

pub fn ere(text: &str) -> String {
    text.chars().map(|c| if ERE_SPECIAL.contains(c) { format!("\\{c}") } else { c.to_string() }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_cleans_and_keeps_directories() {
        assert_eq!(normalize("./src//a.py"), "src/a.py");
        assert_eq!(normalize("src/**"), "src/");
        assert_eq!(normalize(" src/ "), "src/");
        assert_eq!(normalize("./"), "");
    }

    #[test]
    fn valid_refuses_absolute_parent_and_secrets() {
        assert!(valid("src/a.py").is_none());
        assert!(valid("").unwrap().contains("empty"));
        assert!(valid("/etc/passwd").unwrap().contains("absolute"));
        assert!(valid("a/../b").unwrap().contains("leaves the project"));
        assert!(valid("cfg/.env.local").unwrap().contains("secrets file"));
        assert!(valid(".env.example").is_none());
        for git in [".git/hooks/pre-commit", ".git", "./.git/config", "vendor/sub/.git/", ".GIT/config"] {
            assert!(valid(git).unwrap().contains(".git folder"), "{git}");
        }
        assert!(valid(".github/workflows/ci.yml").is_none() && valid(".gitignore").is_none());
    }

    #[test]
    fn matching_rules() {
        let root = "/nonexistent";
        assert!(matches("src/a.py", &["src/a.py"], root));
        assert!(matches("src/a.py.tmp", &["src/a.py"], root), "same-name sibling");
        assert!(!matches("src/a.py.d/x", &["src/a.py"], root));
        assert!(matches("src/deep/x.rs", &["src/"], root));
        assert!(!matches("srcx/a.rs", &["src/"], root));
        assert!(matches("src/a.py", &["src/*.py"], root));
        assert!(matches("src/sub/a.py", &["src/*.py"], root), "fnmatch's * crosses /");
        assert!(matches("deep/x.py", &["**/x.py"], root));
        assert!(!matches("a.rs", &["*.py"], root));
        assert!(matches("a1.py", &["a[0-9].py"], root));
        assert!(!matches("ab.py", &["a[!a-z].py"], root));
        assert_eq!(out_of_scope(&["b.py", "a.py", "src/z"], &["src/"], root), ["a.py", "b.py"]);
        assert!(out_of_scope(&["Cargo.lock"], &["crates/x/src/lib.rs"], root).is_empty());
        assert_eq!(out_of_scope(&["Cargo.lock"], &["calc/add.py"], root), ["Cargo.lock"]);
    }

    #[test]
    fn a_plain_entry_naming_a_directory_on_disk_is_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("lib")).unwrap();
        let root = dir.path().to_str().unwrap();
        assert!(matches("lib/x.rs", &["lib"], root));
        assert!(!matches("lib/x.rs", &["lib"], "/nonexistent"));
    }
}
