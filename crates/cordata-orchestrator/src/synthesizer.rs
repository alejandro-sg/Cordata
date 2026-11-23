//! Isolated parallel waves and the SYNTHESIZE pass that folds them back together.
//!
//! Copy-on-write sandbox isolation, harvest, and all-or-nothing divergence detection live in
//! [`isolation_cow`] (L3, harness RFC M6d) and are re-exported here for compatibility.
//!
//! **Synthesize.** After the last wave, before HARDEN, [`check`] reads the combined change: syntax of every changed file
//! (Python, JSON, TOML, YAML) and, for Python, imports between project modules — a `from pkg.mod import name` whose module
//! exists in the project but no longer defines `name` is exactly the drift two agents writing two sides of one interface
//! produce.
//!
//! Syntax differs from CPython's `compile()` in two ways: Python is parsed with tree-sitter (grammar errors only — not the
//! semantic ones `compile` also raises, like `return` outside a function) and the messages are the parsers' own.

use std::path::{Path, PathBuf};

use tree_sitter::{Node, Parser, Tree};

use crate::machine::Synthesis;

pub use isolation_cow::{
    CowIsolation, DEPENDENCY_DIRS, MAX_FILES, SANDBOX_PREFIX, SKIP, Sandbox, create, diverged, harvest, remember,
    scoped_files, sweep,
};

// ---------------------------------------------------------------------------------------------- the SYNTHESIZE checks

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    /// `syntax` | `import`
    pub check: &'static str,
    pub path: String,
    pub line: Option<usize>,
    pub message: String,
}

impl Problem {
    pub fn render(&self) -> String {
        match self.line {
            Some(line) if line > 0 => format!("{}:{line}: [{}] {}", self.path, self.check, self.message),
            _ => format!("{}: [{}] {}", self.path, self.check, self.message),
        }
    }
}

fn parse_python(text: &str) -> Option<Tree> {
    let mut parser = Parser::new();
    parser.set_language(&tree_sitter_python::LANGUAGE.into()).ok()?;
    parser.parse(text, None)
}

/// The first syntax error in the tree: `(line, message)`.
fn first_error(tree: &Tree, text: &str) -> Option<(usize, String)> {
    if !tree.root_node().has_error() {
        return None;
    }
    fn find<'t>(node: Node<'t>) -> Option<Node<'t>> {
        if node.is_error() || node.is_missing() {
            return Some(node);
        }
        let mut cursor = node.walk();
        node.children(&mut cursor).filter(|c| c.has_error() || c.is_error() || c.is_missing()).find_map(find)
    }
    let node = find(tree.root_node())?;
    let line = node.start_position().row + 1;
    let shown = text.lines().nth(node.start_position().row).map(|l| l.trim().chars().take(80).collect::<String>()).unwrap_or_default();
    let what = if node.is_missing() { format!("missing {}", node.kind()) } else { "invalid syntax".to_owned() };
    Some((line, if shown.is_empty() { what } else { format!("{what}: {shown}") }))
}

fn syntax_error(path: &str, text: &str) -> Option<(Option<usize>, String)> {
    let suffix = Path::new(path).extension().map(|e| format!(".{}", e.to_string_lossy().to_lowercase())).unwrap_or_default();
    match suffix.as_str() {
        ".py" | ".pyi" => parse_python(text).and_then(|t| first_error(&t, text)).map(|(l, m)| (Some(l), m)),
        ".json" => serde_json::from_str::<serde::de::IgnoredAny>(text).err().map(|e| (Some(e.line()), e.to_string())),
        ".toml" => text.parse::<toml::Table>().err().map(|e| {
            let line = e.span().map(|s| text[..s.start.min(text.len())].matches('\n').count() + 1);
            (line, e.message().lines().next().unwrap_or("").chars().take(200).collect())
        }),
        ".yaml" | ".yml" => {
            use serde::Deserialize;
            for document in serde_yaml::Deserializer::from_str(text) {
                if let Err(e) = serde::de::IgnoredAny::deserialize(document) {
                    let line = e.location().map(|l| l.line());
                    return Some((line, e.to_string().lines().next().unwrap_or("").chars().take(200).collect()));
                }
            }
            None
        }
        _ => None,
    }
}

/// The project file a dotted module name refers to, if it is one of the project's own (`None` for a library).
fn module_file(project: &Path, module: &str, importer: &str) -> Option<PathBuf> {
    let parts: Vec<&str> = module.split('.').collect();
    let importer_dir = project.join(importer).parent().map(Path::to_path_buf).unwrap_or_else(|| project.to_path_buf());
    for base in [project.to_path_buf(), importer_dir] {
        let joined = parts.iter().fold(base, |p, part| p.join(part));
        let (file, package) = (PathBuf::from(format!("{}.py", joined.display())), joined.join("__init__.py"));
        for candidate in [file, package] {
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn text_of<'a>(node: Node<'_>, src: &'a str) -> &'a str {
    node.utf8_text(src.as_bytes()).unwrap_or("")
}

/// Names bound at the top of a module, or `None` when it is too clever to judge statically (conditional definitions, a
/// star import) or does not parse.
fn defined_names(path: &Path) -> Option<std::collections::HashSet<String>> {
    let text = String::from_utf8_lossy(&std::fs::read(path).ok()?).into_owned();
    let tree = parse_python(&text)?;
    if tree.root_node().has_error() {
        return None;
    }
    let mut names = std::collections::HashSet::new();
    let mut star = false;
    let mut cursor = tree.root_node().walk();
    for node in tree.root_node().named_children(&mut cursor) {
        collect_binding(node, &text, &mut names, &mut star)?;
    }
    (!star).then_some(names)
}

/// Adds the names a top-level statement binds. `None` bails out (a conditional statement).
fn collect_binding(node: Node<'_>, src: &str, names: &mut std::collections::HashSet<String>, star: &mut bool) -> Option<()> {
    match node.kind() {
        "function_definition" | "class_definition" => {
            names.insert(text_of(node.child_by_field_name("name")?, src).to_owned());
        }
        "decorated_definition" => {
            if let Some(def) = node.child_by_field_name("definition") {
                collect_binding(def, src, names, star)?;
            }
        }
        "expression_statement" => {
            let mut c = node.walk();
            for child in node.named_children(&mut c) {
                if child.kind() == "assignment" {
                    assignment_targets(child, src, names);
                }
            }
        }
        "import_statement" => {
            let mut c = node.walk();
            for alias in node.children_by_field_name("name", &mut c) {
                let bound = match alias.kind() {
                    "aliased_import" => alias.child_by_field_name("alias").map(|a| text_of(a, src).to_owned()),
                    _ => Some(text_of(alias, src).to_owned()),
                };
                if let Some(b) = bound {
                    names.insert(b.split('.').next().unwrap_or("").to_owned());
                }
            }
        }
        "import_from_statement" => {
            let mut c = node.walk();
            if node.children(&mut c).any(|ch| ch.kind() == "wildcard_import") {
                *star = true;
            }
            let mut c = node.walk();
            for alias in node.children_by_field_name("name", &mut c) {
                let bound = match alias.kind() {
                    "aliased_import" => alias.child_by_field_name("alias").map(|a| text_of(a, src).to_owned()),
                    _ => Some(text_of(alias, src).to_owned()),
                };
                if let Some(b) = bound {
                    names.insert(b.split('.').next().unwrap_or("").to_owned());
                }
            }
        }
        "if_statement" | "try_statement" => return None, // conditional definitions: too clever to judge statically
        _ => {}
    }
    Some(())
}

/// `ast.Assign` / `ast.AnnAssign` targets: every `Name` in the left side (an attribute contributes its object only).
fn assignment_targets(assignment: Node<'_>, src: &str, names: &mut std::collections::HashSet<String>) {
    fn walk(node: Node<'_>, src: &str, names: &mut std::collections::HashSet<String>) {
        match node.kind() {
            "identifier" => {
                names.insert(text_of(node, src).to_owned());
            }
            "attribute" => {
                if let Some(object) = node.child_by_field_name("object") {
                    walk(object, src, names);
                }
            }
            _ => {
                let mut c = node.walk();
                for child in node.named_children(&mut c) {
                    walk(child, src, names);
                }
            }
        }
    }
    if let Some(left) = assignment.child_by_field_name("left") {
        walk(left, src, names);
    }
    // `a = b = 1` nests the second assignment on the right.
    if let Some(right) = assignment.child_by_field_name("right").filter(|r| r.kind() == "assignment") {
        assignment_targets(right, src, names);
    }
}

struct FromImport {
    line: usize,
    level: usize,
    module: Option<String>,
    names: Vec<String>,
}

fn from_imports(tree: &Tree, src: &str) -> Vec<FromImport> {
    fn walk(node: Node<'_>, src: &str, out: &mut Vec<FromImport>) {
        if node.kind() == "import_from_statement" {
            let (mut level, mut module) = (0, None);
            if let Some(m) = node.child_by_field_name("module_name") {
                if m.kind() == "relative_import" {
                    let text = text_of(m, src);
                    level = text.chars().take_while(|c| *c == '.').count();
                    let rest = text[level..].trim();
                    module = (!rest.is_empty()).then(|| rest.to_owned());
                } else {
                    module = Some(text_of(m, src).to_owned());
                }
            }
            let mut c = node.walk();
            let mut names = Vec::new();
            for alias in node.children_by_field_name("name", &mut c) {
                let original = if alias.kind() == "aliased_import" { alias.child_by_field_name("name").map(|n| text_of(n, src)) } else { Some(text_of(alias, src)) };
                names.extend(original.map(str::to_owned));
            }
            let mut c = node.walk();
            if node.children(&mut c).any(|ch| ch.kind() == "wildcard_import") {
                names.push("*".into());
            }
            out.push(FromImport { line: node.start_position().row + 1, level, module, names });
        }
        let mut c = node.walk();
        for child in node.named_children(&mut c) {
            walk(child, src, out);
        }
    }
    let mut out = Vec::new();
    walk(tree.root_node(), src, &mut out);
    out
}

/// What is wrong with the combined change, deterministically: syntax, and imports between the project's own modules.
pub fn check(project: &Path, files: &[String]) -> Vec<Problem> {
    let mut problems: Vec<Problem> = Vec::new();
    let mut sorted: Vec<&String> = files.iter().collect();
    sorted.sort();
    sorted.dedup();
    for rel in sorted {
        let path = project.join(rel);
        if !path.is_file() {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else { continue };
        let text = String::from_utf8_lossy(&bytes).into_owned();
        if let Some((line, message)) = syntax_error(rel, &text) {
            problems.push(Problem { check: "syntax", path: rel.clone(), line, message });
        }
        if !rel.ends_with(".py") || problems.iter().any(|p| &p.path == rel && p.check == "syntax") {
            continue;
        }
        let Some(tree) = parse_python(&text) else { continue };
        for import in from_imports(&tree, &text) {
            let module = if import.level > 0 {
                // `from .add import add` in pkg/__init__.py: resolve against the importer's package, `level` dirs up.
                let mut base = Path::new(rel).parent().map(Path::to_path_buf).unwrap_or_default();
                for _ in 1..import.level {
                    base = base.parent().map(Path::to_path_buf).unwrap_or_default();
                }
                let mut parts: Vec<String> = base.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).filter(|p| !p.is_empty()).collect();
                parts.extend(import.module.clone());
                parts.join(".")
            } else {
                match &import.module {
                    Some(m) => m.clone(),
                    None => continue,
                }
            };
            if module.is_empty() {
                continue;
            }
            let target = if import.level == 0 {
                module_file(project, &module, rel)
            } else {
                let joined = module.split('.').fold(project.to_path_buf(), |p, part| p.join(part));
                [PathBuf::from(format!("{}.py", joined.display())), joined.join("__init__.py")].into_iter().find(|c| c.is_file())
            };
            let Some(target) = target else { continue };
            let Some(names) = defined_names(&target) else { continue };
            let shown = format!("{}{}", ".".repeat(import.level), import.module.clone().unwrap_or_default());
            for name in &import.names {
                if name == "*" || names.contains(name) || module_file(project, &format!("{module}.{name}"), rel).is_some() {
                    continue; // defined, a star import, or a submodule rather than a name
                }
                let target_rel = target.strip_prefix(project).unwrap_or(&target).to_string_lossy().into_owned();
                problems.push(Problem {
                    check: "import",
                    path: rel.clone(),
                    line: Some(import.line),
                    message: format!("`from {shown} import {name}`: {target_rel} defines no `{name}`"),
                });
            }
        }
    }
    problems
}

/// The machine's [`Synthesis`]: each problem rendered as one line.
pub struct FileSynthesis;

impl Synthesis for FileSynthesis {
    fn check(&self, project: &str, files: &[String]) -> Vec<String> {
        check(Path::new(project), files).iter().map(Problem::render).collect()
    }
}
