//! `harness-tools`: L3 built-in tools (`read_file`, `edit_file`, `run_command`, `code_search`, `code_outline`,
//! `code_map`), the [`Tool`] trait, [`ToolPlan`], and output offloading (harness RFC M4b).
//!
//! `Execute` and `Network` tools return [`ToolPlan::Exec`] carrying an [`ExecPlan`]; the caller hands that plan to a
//! [`Sandbox`] rather than spawning a subprocess inside the tool itself (H-01).

pub mod builtin;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub use builtin::{
    CodeMapTool, CodeOutlineTool, CodeSearchTool, EditFileTool, ReadFileTool, RunCommandTool, builtin_tools,
    default_specs, kind_of, needs_approval, preview_edit,
};
pub use harness_protocol::ToolKind;
pub use harness_providers::ToolSpec;
pub use harness_sandbox::{BoxFuture, Confinement, ExecPlan, Exit, Sandbox, SandboxError};
use serde_json::Value;

/// Files over this many lines come back as an outline unless a range is asked for.
pub const OUTLINE_LINES: usize = 1_200;
/// Tool output over this many characters is written to disk and replaced by a head + pointer.
pub const OFFLOAD_CHARS: usize = 6_000;
const HEAD_CHARS: usize = 2_000;

/// One file an edit tool call changes. `old_text` is read from disk before the call runs (`None` for a new file).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDiff {
    pub path: String,
    pub old_text: Option<String>,
    pub new_text: String,
}

/// Read-only context handed to [`Tool::plan`].
#[derive(Debug, Clone, Copy)]
pub struct ToolCx<'a> {
    pub cwd: &'a Path,
    pub offload_dir: Option<&'a Path>,
}

impl<'a> ToolCx<'a> {
    pub fn new(cwd: &'a Path) -> Self {
        Self { cwd, offload_dir: None }
    }

    pub fn with_offload_dir(mut self, dir: &'a Path) -> Self {
        self.offload_dir = Some(dir);
        self
    }

    pub fn effective_offload_dir(&self) -> PathBuf {
        self.offload_dir.map_or_else(offload_dir, Path::to_path_buf)
    }
}

/// An in-process result produced directly by a tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutput {
    pub text: String,
    pub is_error: bool,
}

impl ToolOutput {
    pub fn ok(text: impl Into<String>) -> Self {
        Self { text: text.into(), is_error: false }
    }

    pub fn err(text: impl Into<String>) -> Self {
        Self { text: text.into(), is_error: true }
    }

    pub fn into_result(self) -> Result<String, String> {
        if self.is_error { Err(self.text) } else { Ok(self.text) }
    }
}

/// What [`Tool::plan`] produces: either an [`ExecPlan`] for the [`Sandbox`] or an in-process [`ToolOutput`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolPlan {
    Exec(ExecPlan),
    Output(ToolOutput),
}

impl ToolPlan {
    pub fn ok(text: impl Into<String>) -> Self {
        Self::Output(ToolOutput::ok(text))
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self::Output(ToolOutput::err(text))
    }

    pub fn exec(plan: ExecPlan) -> Self {
        Self::Exec(plan)
    }
}

/// A tool callable by the model. Mutating/executing tools plan an [`ExecPlan`]; the pipeline runs it inside [`Sandbox`].
pub trait Tool: Send + Sync {
    fn spec(&self) -> &ToolSpec;
    fn kind(&self, input: &Value) -> ToolKind;
    fn plan<'a>(&'a self, cx: ToolCx<'a>, input: Value) -> BoxFuture<'a, ToolPlan>;

    fn preview(&self, _cx: ToolCx<'_>, _input: &Value) -> Vec<FileDiff> {
        Vec::new()
    }
}

/// Executes a [`Tool`] through the sanctioned pipeline: in-process [`ToolOutput`] returns directly, while
/// [`ToolPlan::Exec`] runs through `sandbox` inside `confinement` (H-01).
pub async fn run_tool(
    tool: &dyn Tool,
    cx: ToolCx<'_>,
    input: Value,
    sandbox: &dyn Sandbox,
    confinement: &Confinement,
) -> Result<String, String> {
    match tool.plan(cx, input).await {
        ToolPlan::Output(output) => output.into_result(),
        ToolPlan::Exec(plan) => {
            let effective_timeout = plan.timeout.map_or(confinement.timeout, |t| t.min(confinement.timeout));
            format_sandbox_result(sandbox.run(plan, confinement).await, effective_timeout)
        }
    }
}

/// Formats a [`Sandbox::run`] outcome into the text returned to the model.
pub fn format_sandbox_result(result: Result<Exit, SandboxError>, timeout: Duration) -> Result<String, String> {
    match result {
        Ok(exit) if exit.success() => Ok(exit.output),
        Ok(exit) => Err(format!("exit {}\n{}", exit.code.map_or("signal".to_owned(), |c| c.to_string()), exit.output)),
        Err(SandboxError::TimedOut { output }) => Err(format!("timed out after {}s\n{output}", timeout.as_secs())),
        Err(SandboxError::Unavailable(why) | SandboxError::Spawn(why)) => Err(why),
    }
}

/// A collection of [`Tool`] implementations indexed by tool name.
#[derive(Default)]
pub struct ToolRegistry {
    tools: Vec<Box<dyn Tool>>,
    by_name: HashMap<String, usize>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registry pre-populated with the six built-in tools.
    pub fn with_builtins() -> Self {
        let mut reg = Self::new();
        for tool in builtin_tools() {
            reg.register_boxed(tool);
        }
        reg
    }

    pub fn register<T: Tool + 'static>(&mut self, tool: T) {
        self.register_boxed(Box::new(tool));
    }

    pub fn register_boxed(&mut self, tool: Box<dyn Tool>) {
        let name = tool.spec().name.to_string();
        if let Some(&idx) = self.by_name.get(&name) {
            self.tools[idx] = tool;
        } else {
            let idx = self.tools.len();
            self.tools.push(tool);
            self.by_name.insert(name, idx);
        }
    }

    pub fn get(&self, name: &str) -> Option<&dyn Tool> {
        self.by_name.get(name).map(|&idx| self.tools[idx].as_ref())
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools.iter().map(|t| t.spec().clone()).collect()
    }

    pub fn kind_of(&self, name: &str, input: &Value) -> ToolKind {
        self.get(name).map_or(ToolKind::Unknown, |t| t.kind(input))
    }

    pub fn preview(&self, name: &str, cx: ToolCx<'_>, input: &Value) -> Vec<FileDiff> {
        self.get(name).map_or_else(Vec::new, |t| t.preview(cx, input))
    }

    pub async fn run(
        &self,
        name: &str,
        cx: ToolCx<'_>,
        input: Value,
        sandbox: &dyn Sandbox,
        confinement: &Confinement,
    ) -> Result<String, String> {
        let Some(tool) = self.get(name) else {
            return Err(format!("unknown tool `{name}`"));
        };
        run_tool(tool, cx, input, sandbox, confinement).await
    }
}

/// Output over [`OFFLOAD_CHARS`] goes to `dir`; the model gets the head and the path.
pub fn limit_output(text: String, dir: &Path) -> String {
    let total = text.chars().count();
    if total <= OFFLOAD_CHARS {
        return text;
    }
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let file = dir.join(format!("native-{stamp}-{n}.txt"));
    let head: String = text.chars().take(HEAD_CHARS).collect();
    match std::fs::create_dir_all(dir).and_then(|()| std::fs::write(&file, &text)) {
        Ok(()) => format!("{head}\n…[{total} chars; full output offloaded to {} — read it with read_file offset/limit]", file.display()),
        Err(_) => format!("{head}\n…[{total} chars; truncated, offload failed]"),
    }
}

/// `$CORDATA_HOME/offloaded`, else `~/.cordata/offloaded` (B3: a relocated home keeps its offloaded outputs).
pub fn offload_dir() -> PathBuf {
    offload_dir_in(harness_security::env::var_cordata_home(), harness_security::env::var_home())
}

/// [`offload_dir`] from explicit `CORDATA_HOME` and `HOME` values (an empty one counts as unset).
pub fn offload_dir_in(cordata_home: Option<std::ffi::OsString>, home: Option<std::ffi::OsString>) -> PathBuf {
    let home = home.filter(|h| !h.is_empty()).map_or_else(|| PathBuf::from("."), PathBuf::from);
    cordata_home.filter(|h| !h.is_empty()).map_or_else(|| home.join(".cordata"), PathBuf::from).join("offloaded")
}
