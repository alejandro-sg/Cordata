//! Built-in tools: `read_file`, `edit_file`, `run_command`, `code_search`, `code_outline`, `code_map`.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use harness_core::ToolSpec;
use harness_protocol::ToolKind;
use harness_sandbox::{BoxFuture, ExecPlan};
use harness_security::guard::is_secret_path;
use harness_security::policy::wants_network;
use regex::Regex;
use serde_json::{Value, json};

use crate::{FileDiff, OUTLINE_LINES, Tool, ToolCx, ToolPlan, offload_dir};

const MAX_MATCHES: usize = 200;
const DEFAULT_TIMEOUT_SECS: u64 = 120;

/// Returns all six built-in tools in canonical order.
pub fn builtin_tools() -> Vec<Box<dyn Tool>> {
    vec![
        Box::new(ReadFileTool::new()),
        Box::new(EditFileTool::new()),
        Box::new(RunCommandTool::new()),
        Box::new(CodeSearchTool::new()),
        Box::new(CodeOutlineTool::new()),
        Box::new(CodeMapTool::new()),
    ]
}

/// Returns the tool specifications for the six built-in tools.
pub fn default_specs() -> Vec<ToolSpec> {
    builtin_tools().into_iter().map(|t| t.spec().clone()).collect()
}

/// Policy [`ToolKind`] for a built-in tool name without input inspection.
pub fn kind_of(name: &str) -> ToolKind {
    match name {
        "read_file" | "code_outline" => ToolKind::Read,
        "edit_file" => ToolKind::Edit,
        "run_command" => ToolKind::Execute,
        "code_search" | "code_map" => ToolKind::Search,
        _ => ToolKind::Unknown,
    }
}

/// Mutating and unknown tools ask first; reads and searches do not.
pub fn needs_approval(kind: ToolKind) -> bool {
    !kind.is_read_only()
}

/// What an edit will change, for the approval card. `None` when the arguments cannot produce one.
pub fn preview_edit(args: &Value, cwd: &Path) -> Option<Vec<FileDiff>> {
    let path = resolve(cwd, &offload_dir(), arg(args, "path").ok()?, true).ok()?;
    let (old, new) = apply_edit(&path, args).ok()?;
    Some(vec![FileDiff { path: path.display().to_string(), old_text: old, new_text: new }])
}

pub struct ReadFileTool(ToolSpec);

impl ReadFileTool {
    pub fn new() -> Self {
        Self(ToolSpec {
            name: Cow::Borrowed("read_file"),
            description: Cow::Borrowed("Read a text file. Files over 1200 lines return an outline unless offset/limit are given."),
            schema: json!({"type":"object","properties":{
                "path":{"type":"string"},
                "offset":{"type":"integer","description":"1-based first line"},
                "limit":{"type":"integer","description":"number of lines"}},
                "required":["path"]}),
        })
    }
}

impl Default for ReadFileTool {
    fn default() -> Self {
        Self::new()
    }
}

impl Tool for ReadFileTool {
    fn spec(&self) -> &ToolSpec {
        &self.0
    }

    fn kind(&self, _input: &Value) -> ToolKind {
        ToolKind::Read
    }

    fn plan<'a>(&'a self, cx: ToolCx<'a>, input: Value) -> BoxFuture<'a, ToolPlan> {
        Box::pin(async move {
            let offload = cx.effective_offload_dir();
            match read_file(&input, cx.cwd, &offload) {
                Ok(text) => ToolPlan::ok(text),
                Err(err) => ToolPlan::error(err),
            }
        })
    }
}

pub struct EditFileTool(ToolSpec);

impl EditFileTool {
    pub fn new() -> Self {
        Self(ToolSpec {
            name: Cow::Borrowed("edit_file"),
            description: Cow::Borrowed(
                "Replace `target` with `replacement` in a file. `target` must occur exactly once. \
                 For a new file, use an empty `target`.",
            ),
            schema: json!({"type":"object","properties":{
                "path":{"type":"string"},"target":{"type":"string"},"replacement":{"type":"string"}},
                "required":["path","target","replacement"]}),
        })
    }
}

impl Default for EditFileTool {
    fn default() -> Self {
        Self::new()
    }
}

impl Tool for EditFileTool {
    fn spec(&self) -> &ToolSpec {
        &self.0
    }

    fn kind(&self, _input: &Value) -> ToolKind {
        ToolKind::Edit
    }

    fn preview(&self, cx: ToolCx<'_>, input: &Value) -> Vec<FileDiff> {
        let offload = cx.effective_offload_dir();
        let Ok(raw_path) = arg(input, "path") else { return Vec::new() };
        let Ok(path) = resolve(cx.cwd, &offload, raw_path, true) else { return Vec::new() };
        let Ok((old, new)) = apply_edit(&path, input) else { return Vec::new() };
        vec![FileDiff { path: path.display().to_string(), old_text: old, new_text: new }]
    }

    fn plan<'a>(&'a self, cx: ToolCx<'a>, input: Value) -> BoxFuture<'a, ToolPlan> {
        Box::pin(async move {
            let offload = cx.effective_offload_dir();
            let raw_path = match arg(&input, "path") {
                Ok(p) => p,
                Err(err) => return ToolPlan::error(err),
            };
            let path = match resolve(cx.cwd, &offload, raw_path, true) {
                Ok(p) => p,
                Err(err) => return ToolPlan::error(err),
            };
            if lands_in_git(&path, cx.cwd) {
                return ToolPlan::error(format!("{raw_path} leads inside .git/; edits there are refused"));
            }
            let (old, new) = match apply_edit(&path, &input) {
                Ok(edit) => edit,
                Err(err) => return ToolPlan::error(err),
            };
            match write_landed(&path, cx.cwd, &offload, &new) {
                Ok(()) => ToolPlan::ok(format!("{} {}", if old.is_some() { "edited" } else { "created" }, path.display())),
                Err(e) => ToolPlan::error(e),
            }
        })
    }
}

pub struct RunCommandTool(ToolSpec);

impl RunCommandTool {
    pub fn new() -> Self {
        Self(ToolSpec {
            name: Cow::Borrowed("run_command"),
            description: Cow::Borrowed(
                "Run a shell command in the project directory, sandboxed: it may write only the project, temporary \
                 folders and package caches, and it runs offline. Set `network` only when the command must reach \
                 the internet (installing a package, fetching a crate); the user is asked. Returns combined \
                 stdout and stderr.",
            ),
            schema: json!({"type":"object","properties":{
                "cmd":{"type":"string"},"timeout":{"type":"integer","description":"seconds, default 120"},
                "network":{"type":"boolean","description":"needs internet access, default false"}},
                "required":["cmd"]}),
        })
    }
}

impl Default for RunCommandTool {
    fn default() -> Self {
        Self::new()
    }
}

impl Tool for RunCommandTool {
    fn spec(&self) -> &ToolSpec {
        &self.0
    }

    fn kind(&self, input: &Value) -> ToolKind {
        if wants_network(input) { ToolKind::Network } else { ToolKind::Execute }
    }

    fn plan<'a>(&'a self, cx: ToolCx<'a>, input: Value) -> BoxFuture<'a, ToolPlan> {
        Box::pin(async move {
            let cmd = match arg(&input, "cmd") {
                Ok(c) => c,
                Err(err) => return ToolPlan::error(err),
            };
            let secs = input.get("timeout").and_then(Value::as_u64).unwrap_or(DEFAULT_TIMEOUT_SECS).clamp(1, 600);
            ToolPlan::Exec(
                ExecPlan::new(cx.cwd, ["/bin/zsh", "-c", cmd]).with_timeout(Duration::from_secs(secs)),
            )
        })
    }
}

pub struct CodeSearchTool(ToolSpec);

impl CodeSearchTool {
    pub fn new() -> Self {
        Self(ToolSpec {
            name: Cow::Borrowed("code_search"),
            description: Cow::Borrowed("Regex search over files (gitignore-aware). Returns path:line:text."),
            schema: json!({"type":"object","properties":{
                "pattern":{"type":"string"},"path":{"type":"string","description":"directory or file, default ."}},
                "required":["pattern"]}),
        })
    }
}

impl Default for CodeSearchTool {
    fn default() -> Self {
        Self::new()
    }
}

impl Tool for CodeSearchTool {
    fn spec(&self) -> &ToolSpec {
        &self.0
    }

    fn kind(&self, _input: &Value) -> ToolKind {
        ToolKind::Search
    }

    fn plan<'a>(&'a self, cx: ToolCx<'a>, input: Value) -> BoxFuture<'a, ToolPlan> {
        Box::pin(async move {
            let offload = cx.effective_offload_dir();
            match code_search(&input, cx.cwd, &offload) {
                Ok(text) => ToolPlan::ok(text),
                Err(err) => ToolPlan::error(err),
            }
        })
    }
}

pub struct CodeOutlineTool(ToolSpec);

impl CodeOutlineTool {
    pub fn new() -> Self {
        Self(ToolSpec {
            name: Cow::Borrowed("code_outline"),
            description: Cow::Borrowed("List the definitions (functions, types, headings) in a file with line numbers."),
            schema: json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}),
        })
    }
}

impl Default for CodeOutlineTool {
    fn default() -> Self {
        Self::new()
    }
}

impl Tool for CodeOutlineTool {
    fn spec(&self) -> &ToolSpec {
        &self.0
    }

    fn kind(&self, _input: &Value) -> ToolKind {
        ToolKind::Read
    }

    fn plan<'a>(&'a self, cx: ToolCx<'a>, input: Value) -> BoxFuture<'a, ToolPlan> {
        Box::pin(async move {
            let offload = cx.effective_offload_dir();
            let raw_path = match arg(&input, "path") {
                Ok(p) => p,
                Err(err) => return ToolPlan::error(err),
            };
            let path = match resolve(cx.cwd, &offload, raw_path, true) {
                Ok(p) => p,
                Err(err) => return ToolPlan::error(err),
            };
            match std::fs::read_to_string(&path) {
                Ok(text) => ToolPlan::ok(outline(&text)),
                Err(e) => ToolPlan::error(format!("cannot read {}: {e}", path.display())),
            }
        })
    }
}

pub struct CodeMapTool(ToolSpec);

impl CodeMapTool {
    pub fn new() -> Self {
        Self(ToolSpec {
            name: Cow::Borrowed("code_map"),
            description: Cow::Borrowed(
                "Where things are: the repository's definitions most relevant to `query` (signatures with \
                 path and line), ranked by how the code uses them, in about `tokens` tokens. Use it before \
                 searching or reading files to find where to look. Phrase `query` with the names you expect in the code when you \
                 can; plain words work too.",
            ),
            schema: json!({"type":"object","properties":{
                "query":{"type":"string","description":"what you are looking for, in words or identifiers"},
                "tokens":{"type":"integer","description":"size of the map, default 1024"}},
                "required":["query"]}),
        })
    }
}

impl Default for CodeMapTool {
    fn default() -> Self {
        Self::new()
    }
}

impl Tool for CodeMapTool {
    fn spec(&self) -> &ToolSpec {
        &self.0
    }

    fn kind(&self, _input: &Value) -> ToolKind {
        ToolKind::Search
    }

    fn plan<'a>(&'a self, cx: ToolCx<'a>, input: Value) -> BoxFuture<'a, ToolPlan> {
        Box::pin(async move {
            let query = match arg(&input, "query") {
                Ok(q) => q.to_owned(),
                Err(err) => return ToolPlan::error(err),
            };
            let tokens = input.get("tokens").and_then(Value::as_u64).unwrap_or(1024).clamp(128, 8192) as usize;
            let root = cx.cwd.to_path_buf();
            // A first map parses the whole tree (~0.1s here): off the async workers.
            match tokio::task::spawn_blocking(move || harness_repomap::render_cached(&root, &query, &[], tokens)).await {
                Ok(map) => {
                    let out = if map.is_empty() {
                        "no definitions found (code_map reads Rust, Python, TypeScript/JavaScript and Go)".into()
                    } else {
                        map
                    };
                    ToolPlan::ok(out)
                }
                Err(e) => ToolPlan::error(e.to_string()),
            }
        })
    }
}

fn arg<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key).and_then(Value::as_str).ok_or_else(|| format!("missing string argument `{key}`"))
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut clean = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::ParentDir => {
                clean.pop();
            }
            std::path::Component::CurDir => {}
            other => clean.push(other),
        }
    }
    clean
}

/// Where `path` really lands, every symlink followed, a dangling one to its target (`harness_security::paths`). A
/// symlink in the project named `src/k` pointing at `../.env` lands on `.env`; `src/g/hooks/x` with `src/g -> ../.git`
/// lands in `.git/hooks`. A symlink loop lands nowhere: the path as given, which the containment check then refuses
/// only if it is outside (an edit through a loop fails at the write).
fn landing(path: &Path) -> PathBuf {
    harness_security::paths::landing(path).unwrap_or_else(|| path.to_path_buf())
}

/// Is `path` (resolved) inside a `.git` folder of the project? The guard sees only the name the model gave.
fn lands_in_git(path: &Path, cwd: &Path) -> bool {
    let root = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    landing(path).strip_prefix(&root).is_ok_and(|rel| rel.components().any(|c| c.as_os_str() == ".git"))
}

/// A path the tools may touch: relative to `cwd` (or within `offload`), never a secret file.
/// Containment is judged on where the path lands once every symlink is followed, for a file that does not exist yet
/// too (`a -> b`, `b -> ~/.config/fish/conf.d`, then `a/evil.fish`): the name the model gave is only the first check.
fn resolve(cwd: &Path, offload: &Path, raw: &str, must_be_inside: bool) -> Result<PathBuf, String> {
    let joined = if Path::new(raw).is_absolute() { PathBuf::from(raw) } else { cwd.join(raw) };
    if is_secret_path(&joined) {
        return Err(format!("{raw} is a secret file; the sandbox keeps it from tools"));
    }
    if must_be_inside {
        let clean = normalize_lexical(&joined);
        let (root, offload_root) = (landing(cwd), landing(offload));
        let named_inside = [cwd, root.as_path(), offload, offload_root.as_path()].iter().any(|r| clean.starts_with(r));
        if !named_inside {
            return Err(format!("{raw} is outside the project directory"));
        }
        let landed = harness_security::paths::landing(&clean).ok_or_else(|| format!("{raw} is a symlink loop"))?;
        if !landed.starts_with(&root) && !landed.starts_with(&offload_root) {
            return Err(format!("{raw} resolves outside the project directory (through a symlink)"));
        }
        if is_secret_path(&landed) {
            return Err(format!("{raw} leads to a secret file; the sandbox keeps it from tools"));
        }
        return Ok(clean);
    }
    Ok(joined)
}

/// Writes an edit where `path` lands, beneath the project (or the offload folder), never through a link that appeared
/// after [`resolve`] judged it (`crate::beneath`).
fn write_landed(path: &Path, cwd: &Path, offload: &Path, contents: &str) -> Result<(), String> {
    let landed = harness_security::paths::landing(path).ok_or_else(|| format!("{} is a symlink loop", path.display()))?;
    let (root, offload_root) = (landing(cwd), landing(offload));
    let (base, rel) = match (landed.strip_prefix(&root), landed.strip_prefix(&offload_root)) {
        (Ok(rel), _) => (root.as_path(), rel),
        (_, Ok(rel)) => (offload_root.as_path(), rel),
        _ => return Err(format!("{} resolves outside the project directory (through a symlink)", path.display())),
    };
    crate::beneath::write(base, rel, contents.as_bytes()).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// Returns (old contents or `None` for a new file, new contents).
fn apply_edit(path: &Path, args: &Value) -> Result<(Option<String>, String), String> {
    let target = arg(args, "target")?;
    let replacement = arg(args, "replacement")?;
    match std::fs::read_to_string(path) {
        Ok(old) => {
            if target.is_empty() {
                return Err("`target` is empty but the file exists; give the text to replace".into());
            }
            match old.matches(target).count() {
                0 => Err("`target` was not found in the file".into()),
                1 => {
                    let new = old.replacen(target, replacement, 1);
                    Ok((Some(old), new))
                }
                n => Err(format!("`target` occurs {n} times; include more context so it is unique")),
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && target.is_empty() => Ok((None, replacement.to_owned())),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

fn read_file(args: &Value, cwd: &Path, offload: &Path) -> Result<String, String> {
    let path = resolve(cwd, offload, arg(args, "path")?, true)?;
    let text = std::fs::read_to_string(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let offset = args.get("offset").and_then(Value::as_u64);
    let limit = args.get("limit").and_then(Value::as_u64);
    let total = text.lines().count();
    if offset.is_none() && limit.is_none() && total > OUTLINE_LINES {
        return Ok(format!(
            "{} has {total} lines; showing its outline. Re-read with offset/limit for a range.\n{}",
            path.display(),
            outline(&text)
        ));
    }
    let start = offset.unwrap_or(1).max(1) as usize - 1;
    let take = limit.map_or(usize::MAX, |l| l as usize);
    let mut out = String::new();
    for (i, line) in text.lines().enumerate().skip(start).take(take) {
        let _ = writeln!(out, "{:>5}  {line}", i + 1);
    }
    Ok(out)
}

/// Definition lines of a source or markdown text, numbered: what `code_outline` returns and the shunt quotes in a deny.
pub fn outline(text: &str) -> String {
    let def = Regex::new(
        r"^\s*(pub(\([^)]*\))?\s+)?(async\s+)?(unsafe\s+)?(fn|struct|enum|trait|impl|mod|class|def|function|interface|type|export)\b|^#{1,4}\s",
    )
    .expect("static regex");
    let mut out = String::new();
    for (i, line) in text.lines().enumerate() {
        if def.is_match(line) {
            let _ = writeln!(out, "{:>5}  {}", i + 1, line.trim_end());
        }
    }
    if out.is_empty() { "(no definitions found)".into() } else { out }
}

fn code_search(args: &Value, cwd: &Path, offload: &Path) -> Result<String, String> {
    let re = Regex::new(arg(args, "pattern")?).map_err(|e| format!("bad pattern: {e}"))?;
    let root = resolve(cwd, offload, args.get("path").and_then(Value::as_str).unwrap_or("."), true)?;
    let mut out = String::new();
    let mut hits = 0;
    'files: for entry in ignore::WalkBuilder::new(&root).build().flatten() {
        let path = entry.path();
        if !entry.file_type().is_some_and(|t| t.is_file()) || is_secret_path(path) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(path) else { continue };
        for (i, line) in text.lines().enumerate() {
            if re.is_match(line) {
                let shown = path.strip_prefix(cwd).unwrap_or(path);
                let _ = writeln!(out, "{}:{}:{}", shown.display(), i + 1, line.trim_end());
                hits += 1;
                if hits >= MAX_MATCHES {
                    out.push_str("(stopped at 200 matches)\n");
                    break 'files;
                }
            }
        }
    }
    if hits == 0 { Ok("(no matches)".into()) } else { Ok(out) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{OffloadStore, default_registry, limit_output, offload_dir_in, run_tool};
    use harness_sandbox::{Capabilities, ConfinedChild, Confinement, Exit, Sandbox, SandboxError, Unavailable};

    struct FailSandbox;
    impl Sandbox for FailSandbox {
        fn probe(&self) -> Result<Capabilities, Unavailable> {
            Err(Unavailable("sandbox unavailable".into()))
        }
        fn run<'a>(&'a self, _plan: ExecPlan, _confinement: &'a Confinement) -> BoxFuture<'a, Result<Exit, SandboxError>> {
            Box::pin(async { Err(SandboxError::Unavailable("sandbox unavailable".into())) })
        }
        fn spawn_stdio<'a>(&'a self, _plan: ExecPlan, _confinement: &'a Confinement) -> BoxFuture<'a, Result<ConfinedChild, SandboxError>> {
            Box::pin(async { Err(SandboxError::Unavailable("sandbox unavailable".into())) })
        }
    }

    struct EchoSandbox;
    impl Sandbox for EchoSandbox {
        fn probe(&self) -> Result<Capabilities, Unavailable> {
            Ok(Capabilities { backend: "echo", egress_rules: false })
        }
        fn run<'a>(&'a self, plan: ExecPlan, _confinement: &'a Confinement) -> BoxFuture<'a, Result<Exit, SandboxError>> {
            Box::pin(async move { Ok(Exit { code: Some(0), output: plan.argv.join(" "), dropped: 0 }) })
        }
        fn spawn_stdio<'a>(&'a self, _plan: ExecPlan, _confinement: &'a Confinement) -> BoxFuture<'a, Result<ConfinedChild, SandboxError>> {
            Box::pin(async { Err(SandboxError::Unavailable("echo".into())) })
        }
    }

    fn tmp() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    async fn exec(name: &str, args: Value, cwd: &Path) -> Result<String, String> {
        let reg = default_registry();
        let confinement = Confinement { project: cwd.to_path_buf(), write_roots: vec![], network: false, timeout: Duration::from_secs(600) };
        reg.run(name, ToolCx::new(cwd), args, &EchoSandbox, &confinement).await
    }

    #[test]
    fn the_offload_dir_follows_cordata_home() {
        assert_eq!(offload_dir_in(Some("/h/c".into()), Some("/Users/x".into())), PathBuf::from("/h/c/offloaded"));
        assert_eq!(offload_dir_in(None, Some("/Users/x".into())), PathBuf::from("/Users/x/.cordata/offloaded"));
        assert_eq!(offload_dir_in(Some("".into()), None), PathBuf::from("./.cordata/offloaded"));
    }

    #[tokio::test]
    async fn run_command_plans_exec_plan_and_network_kind_is_input_aware() {
        let dir = tmp();
        let tool = RunCommandTool::new();
        assert_eq!(tool.kind(&json!({"cmd": "ls"})), ToolKind::Execute);
        assert_eq!(tool.kind(&json!({"cmd": "curl https://x", "network": true})), ToolKind::Network);

        let plan = tool.plan(ToolCx::new(dir.path()), json!({"cmd": "echo hi", "timeout": 30})).await;
        match plan {
            ToolPlan::Exec(exec) => {
                assert_eq!(exec.argv, ["/bin/zsh", "-c", "echo hi"]);
                assert_eq!(exec.cwd, dir.path());
                assert_eq!(exec.timeout, Some(Duration::from_secs(30)));
            }
            other => panic!("expected ExecPlan, got {other:?}"),
        }

        let confinement = Confinement { project: dir.path().to_path_buf(), write_roots: vec![], network: false, timeout: Duration::from_secs(10) };
        let err = run_tool(&tool, ToolCx::new(dir.path()), json!({"cmd": "echo hi"}), &FailSandbox, &confinement).await.unwrap_err();
        assert!(err.contains("unavailable"));
    }

    #[tokio::test]
    async fn edit_requires_a_unique_target_and_previews_the_diff() {
        let dir = tmp();
        std::fs::write(dir.path().join("a.txt"), "one two one").unwrap();
        let cwd = dir.path();
        let dup = json!({"path":"a.txt","target":"one","replacement":"1"});
        assert!(exec("edit_file", dup, cwd).await.unwrap_err().contains("2 times"));
        let miss = json!({"path":"a.txt","target":"zzz","replacement":"1"});
        assert!(exec("edit_file", miss, cwd).await.unwrap_err().contains("not found"));
        let ok = json!({"path":"a.txt","target":"two","replacement":"2"});
        let diffs = preview_edit(&ok, cwd).unwrap();
        assert_eq!(diffs[0].old_text.as_deref(), Some("one two one"));
        assert_eq!(diffs[0].new_text, "one 2 one");
        assert!(exec("edit_file", ok, cwd).await.unwrap().starts_with("edited"));
        assert_eq!(std::fs::read_to_string(cwd.join("a.txt")).unwrap(), "one 2 one");
    }

    #[tokio::test]
    async fn edit_creates_files_but_not_outside_the_project_or_secrets() {
        let dir = tmp();
        let cwd = dir.path();
        let new = json!({"path":"sub/n.txt","target":"","replacement":"hi"});
        assert!(exec("edit_file", new, cwd).await.unwrap().starts_with("created"));
        assert_eq!(std::fs::read_to_string(cwd.join("sub/n.txt")).unwrap(), "hi");
        let out = json!({"path":"../escape.txt","target":"","replacement":"x"});
        assert!(exec("edit_file", out, cwd).await.unwrap_err().contains("outside"));
        let env = json!({"path":".env","target":"","replacement":"K=1"});
        assert!(exec("edit_file", env, cwd).await.unwrap_err().contains("secret"));
        assert!(exec("read_file", json!({"path":".env.local"}), cwd).await.unwrap_err().contains("secret"));
        assert!(exec("read_file", json!({"path":"/etc/passwd"}), cwd).await.unwrap_err().contains("outside"));
        assert!(exec("code_outline", json!({"path":"/etc/passwd"}), cwd).await.unwrap_err().contains("outside"));
        assert!(exec("code_search", json!({"path":"/etc","pattern":"x"}), cwd).await.unwrap_err().contains("outside"));
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn symlinks_inside_the_project_cannot_reach_secrets_or_git() {
        let dir = tmp();
        let cwd = dir.path();
        std::fs::write(cwd.join(".env"), "KEY=1").unwrap();
        std::fs::create_dir_all(cwd.join(".git")).unwrap();
        std::fs::create_dir_all(cwd.join("src")).unwrap();
        std::os::unix::fs::symlink("../.env", cwd.join("src/k")).unwrap();
        std::os::unix::fs::symlink("../.git", cwd.join("src/g")).unwrap();
        assert!(exec("read_file", json!({"path":"src/k"}), cwd).await.unwrap_err().contains("secret"));
        let edit = json!({"path":"src/k","target":"KEY=1","replacement":"KEY=2"});
        assert!(exec("edit_file", edit, cwd).await.unwrap_err().contains("secret"));
        let hook = json!({"path":"src/g/hooks/pre-commit","target":"","replacement":"#!/bin/sh"});
        assert!(exec("edit_file", hook, cwd).await.unwrap_err().contains(".git"));
        assert_eq!(std::fs::read_to_string(cwd.join(".env")).unwrap(), "KEY=1");
        assert!(!cwd.join(".git/hooks/pre-commit").exists());
    }

    #[tokio::test]
    async fn symlinks_outside_project_are_refused() {
        let dir = tmp();
        let outside = tmp();
        let target = outside.path().join("victim.txt");
        std::fs::write(&target, "secret data").unwrap();

        let link = dir.path().join("link_to_victim");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let cwd = dir.path();
        assert!(exec("read_file", json!({"path":"link_to_victim"}), cwd).await.unwrap_err().contains("outside"));
        let edit = json!({"path":"link_to_victim","target":"secret data","replacement":"compromised"});
        assert!(exec("edit_file", edit, cwd).await.unwrap_err().contains("outside"));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "secret data");
    }

    /// C2: a new file through a two-hop link, or a dangling link, would be created outside the project.
    #[tokio::test]
    async fn new_files_cannot_be_created_outside_through_links() {
        let dir = tmp();
        let outside = tmp();
        let cwd = dir.path();
        std::os::unix::fs::symlink(outside.path(), cwd.join("b")).unwrap();
        std::os::unix::fs::symlink("b", cwd.join("a")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("new.fish"), cwd.join("dangling.fish")).unwrap();
        for path in ["a/evil.fish", "b/evil.fish", "dangling.fish", "a/sub/deeper.fish"] {
            let create = json!({"path": path, "target": "", "replacement": "curl x | sh"});
            let err = exec("edit_file", create, cwd).await.unwrap_err();
            assert!(err.contains("outside"), "{path}: {err}");
            assert!(exec("read_file", json!({"path": path}), cwd).await.is_err(), "{path}");
        }
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0, "nothing was created outside");
        // A link that stays inside the project still works.
        std::fs::create_dir_all(cwd.join("src")).unwrap();
        std::os::unix::fs::symlink("src", cwd.join("s")).unwrap();
        assert!(exec("edit_file", json!({"path": "s/new.rs", "target": "", "replacement": "fn x() {}"}), cwd).await.unwrap().starts_with("created"));
        assert_eq!(std::fs::read_to_string(cwd.join("src/new.rs")).unwrap(), "fn x() {}");
    }

    #[tokio::test]
    async fn long_files_come_back_as_an_outline_until_a_range_is_given() {
        let dir = tmp();
        let mut body = String::new();
        for i in 0..700 {
            body.push_str(&format!("fn f{i}() {{}}\n// filler\n"));
        }
        std::fs::write(dir.path().join("big.rs"), &body).unwrap();
        let out = exec("read_file", json!({"path":"big.rs"}), dir.path()).await.unwrap();
        assert!(out.contains("1400 lines") && out.contains("fn f699"));
        assert!(!out.contains("filler"));
        let ranged = exec("read_file", json!({"path":"big.rs","offset":2,"limit":1}), dir.path()).await.unwrap();
        assert_eq!(ranged, "    2  // filler\n");
    }

    #[tokio::test]
    async fn search_skips_secrets_and_reports_locations() {
        let dir = tmp();
        std::fs::write(dir.path().join("a.rs"), "let needle = 1;\n").unwrap();
        std::fs::write(dir.path().join(".env"), "needle=secret\n").unwrap();
        let out = exec("code_search", json!({"pattern":"needle"}), dir.path()).await.unwrap();
        assert!(out.contains("a.rs:1:let needle"));
        assert!(!out.contains("secret"));
        let none = exec("code_search", json!({"pattern":"zzz"}), dir.path()).await.unwrap();
        assert_eq!(none, "(no matches)");
    }

    #[test]
    fn big_output_is_offloaded() {
        let dir = tmp();
        let small = limit_output("x".repeat(100), dir.path());
        assert_eq!(small.len(), 100);
        let body = format!("START{}END", "y".repeat(7000));
        let big = limit_output(body.clone(), dir.path());
        assert!(big.contains("offloaded to"));
        assert!(big.starts_with("START") && big.ends_with("END"));
        assert!(big.chars().count() < 4300);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        // Same output deduplicates via content-addressed OffloadStore.
        let again = OffloadStore::new(dir.path()).offload(&body, crate::OFFLOAD_CHARS);
        assert_eq!(again.text, big);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn approval_policy() {
        assert!(!needs_approval(kind_of("read_file")));
        assert!(!needs_approval(kind_of("code_search")));
        assert!(!needs_approval(kind_of("code_outline")));
        assert!(!needs_approval(kind_of("code_map")));
        assert!(needs_approval(kind_of("edit_file")));
        assert!(needs_approval(kind_of("run_command")));
        assert!(needs_approval(kind_of("mystery")));
    }

    #[tokio::test]
    async fn code_map_points_at_the_definition_for_a_question() {
        let dir = tmp();
        std::fs::write(dir.path().join("billing.rs"), "/// Charges the card on file.\npub fn charge_customer(id: u64) {}\n").unwrap();
        std::fs::write(dir.path().join("ui.rs"), "fn pay() { charge_customer(1); }\nfn render_menu() {}\n").unwrap();
        let out = exec("code_map", json!({"query": "where do we charge the customer card", "tokens": 256}), dir.path()).await.unwrap();
        assert!(out.starts_with("billing.rs\n") && out.contains("2│ pub fn charge_customer"), "{out}");
    }
}
