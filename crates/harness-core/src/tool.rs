//! Tool traits, `ToolPlan`, `ToolRegistry`, and output offloading (harness RFC M4b, M4c).
//!
//! `Execute` and `Network` tools return [`ToolPlan::Exec`] carrying an [`ExecPlan`]; the pipeline hands that plan to
//! a [`Sandbox`] rather than spawning a subprocess inside the tool itself (H-01).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub use harness_context::DEFAULT_OFFLOAD_CHARS as OFFLOAD_CHARS;
pub use harness_protocol::ToolKind as ProtocolToolKind;
pub use harness_sandbox::{BoxFuture, Confinement, ExecPlan, Exit, Sandbox, SandboxError};
use harness_security::HarnessEnv;
use serde_json::Value;

use crate::provider::ToolSpec;

/// Files over this many lines come back as an outline unless a range is asked for.
pub const OUTLINE_LINES: usize = 1_200;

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
        self.offload_dir.map_or_else(|| HarnessEnv::from_process().home.join("offloaded"), Path::to_path_buf)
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
    fn kind(&self, input: &Value) -> ProtocolToolKind;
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
        Ok(exit) => {
            let code = exit.code.map_or("signal".to_owned(), |c| c.to_string());
            Err(format!("exit {code}\n{}{}", exit.output, git_denial_hint(&exit.output)))
        }
        Err(SandboxError::TimedOut { output }) => Err(format!("timed out after {}s\n{output}", timeout.as_secs())),
        Err(SandboxError::Unavailable(why) | SandboxError::Spawn(why)) => Err(why),
    }
}

/// The sandbox keeps `.git/config`, `.git/hooks` and `.git/info/attributes` read-only everywhere (THREAT_MODEL,
/// Boundary 2): a command that trips on it is told why, so the model stops retrying or reaching for `git stash`.
fn git_denial_hint(output: &str) -> &'static str {
    let denied = |l: &&str| l.contains("Operation not permitted");
    // A linked worktree keeps its index and refs in the main checkout's `.git/worktrees/<name>`, outside the project.
    if output.lines().filter(denied).any(|l| l.contains(".git/worktrees/")) {
        return "\n[sandbox] this checkout is a git worktree whose git folder lies outside the project, so git commands that \
                write (add, checkout, commit, stash) cannot run here. Read with git (diff, show, log) and edit files directly; \
                leave staging and commits to the person.";
    }
    let tripped = output.lines().filter(denied).any(|l| l.contains(".git/hooks") || l.contains(".git/config") || l.contains(".git/info"));
    if tripped {
        "\n[sandbox] .git config, hooks and attributes are read-only here, by design: commands that create or reconfigure a \
         git repository (git init, git config, tests that build git fixtures) cannot run in this sandbox. Do not work \
         around it; say which command the person should run themselves."
    } else {
        ""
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

    pub fn extend_boxed(&mut self, tools: impl IntoIterator<Item = Box<dyn Tool>>) {
        for tool in tools {
            self.register_boxed(tool);
        }
    }

    pub fn get(&self, name: &str) -> Option<&dyn Tool> {
        self.by_name.get(name).map(|&idx| self.tools[idx].as_ref())
    }

    pub fn len(&self) -> usize {
        self.tools.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools.iter().map(|t| t.spec().clone()).collect()
    }

    pub fn kind_of(&self, name: &str, input: &Value) -> ProtocolToolKind {
        self.get(name).map_or(ProtocolToolKind::Unknown, |t| t.kind(input))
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

/// Output over [`OFFLOAD_CHARS`] goes to `dir` via the unified [`harness_context::OffloadStore`].
pub fn limit_output(text: String, dir: &Path) -> String {
    harness_context::OffloadStore::new(dir).offload(&text, OFFLOAD_CHARS).text
}

/// Offload directory inside a validated [`HarnessEnv`].
pub fn offload_dir_for(env: &HarnessEnv) -> PathBuf {
    harness_context::offload_dir_for(env)
}

/// Offload directory from explicit home-override and user-home values with a fallback dot-folder name.
pub fn offload_dir_in(
    override_home: Option<std::ffi::OsString>,
    user_home: Option<std::ffi::OsString>,
    dot_dir: &str,
) -> PathBuf {
    harness_context::offload_dir_in(override_home, user_home, dot_dir)
}

#[cfg(test)]
mod hint_tests {
    #[test]
    fn a_git_metadata_denial_says_why() {
        let hint = super::git_denial_hint("fatal: cannot copy '/x/hooks/pre-commit.sample' to '/t/repo/.git/hooks/pre-commit.sample': Operation not permitted");
        assert!(hint.contains("read-only here, by design"));
        assert_eq!(super::git_denial_hint("rm: /x: Operation not permitted"), "");
        let worktree = "fatal: Unable to create '/r/.git/worktrees/df3/index.lock': Operation not permitted";
        assert!(super::git_denial_hint(worktree).contains("git worktree"));
    }
}
