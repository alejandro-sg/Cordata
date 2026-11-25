//! The facade's builder (harness RFC M11): an outside project adds its own tools and an agent file, and inherits the
//! guard, policy, approvals, sandbox, context economy and checkpoints of the built-in agent.
//!
//! ```no_run
//! # async fn demo() -> harness::Result<()> {
//! use harness::prelude::*;
//! let agent = Harness::from_agent_file("agent.toml")?.build()?;
//! let mut run = agent.start("Review migrations/0042_add_index.sql")?;
//! while let Some(event) = run.events.recv().await { println!("{}", event.one_line()); }
//! # Ok(()) }
//! ```

use std::path::{Path, PathBuf};
use std::sync::Arc;

use harness_core::tool::Tool;
use serde::Deserialize;
use tokio::sync::mpsc;

use crate::error::{Error, Result};
use crate::events::AppEvent;
use crate::session::{ExtraTools, SandboxOverride, SessionHandle, SessionOptions};

/// An agent file: which model, and where the agent works (relative to the file). Unknown keys are refused.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentFile {
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    /// Keep the conversation for `/resume`.
    #[serde(default)]
    pub history: bool,
}

/// Builds an agent: the built-in engine plus the project's tools.
#[derive(Clone)]
pub struct Harness {
    cwd: PathBuf,
    model: Option<String>,
    history: bool,
    tools: Vec<Arc<dyn Tool>>,
    sandbox: Option<Arc<dyn harness_sandbox::Sandbox>>,
}

impl Harness {
    /// An agent working in `cwd`.
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self { cwd: cwd.into(), model: None, history: false, tools: Vec::new(), sandbox: None }
    }

    /// From an agent file (TOML).
    pub fn from_agent_file(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let text = std::fs::read_to_string(path).map_err(|e| Error::Setup(format!("{}: {e}", path.display())))?;
        let file: AgentFile = toml::from_str(&text).map_err(|e| Error::Setup(format!("{}: {e}", path.display())))?;
        let base = path.parent().filter(|p| !p.as_os_str().is_empty()).map_or_else(|| PathBuf::from("."), Path::to_path_buf);
        let cwd = file.cwd.map_or(base.clone(), |c| if c.is_absolute() { c } else { base.join(c) });
        Ok(Self { cwd, model: file.model, history: file.history, tools: Vec::new(), sandbox: None })
    }

    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    /// Override the platform default sandbox (e.g. a configured [`sandbox_linux::LinuxSandbox`]).
    pub fn sandbox(mut self, sandbox: impl harness_sandbox::Sandbox + 'static) -> Self {
        self.sandbox = Some(Arc::new(sandbox));
        self
    }

    /// Add a domain tool. It returns a plan; the engine applies the guard, asks for approval by its kind and runs it
    /// in the sandbox. A name already taken (built in or added) is refused at `build`.
    pub fn tool(mut self, tool: impl Tool + 'static) -> Self {
        self.tools.push(Arc::new(tool));
        self
    }

    /// Check the setup before anything starts (the preflight).
    pub fn build(self) -> Result<Agent> {
        if !self.cwd.is_dir() {
            return Err(Error::Setup(format!("{} is not a folder", self.cwd.display())));
        }
        let builtin = harness_tools::default_registry();
        let mut names: Vec<String> = Vec::new();
        for tool in &self.tools {
            let name = tool.spec().name.to_string();
            // MCP tools are named `mcp__server__tool` and registered at start: that prefix is theirs alone.
            if builtin.get(&name).is_some() || names.contains(&name) || name.starts_with("mcp__") {
                return Err(Error::Setup(format!("a tool named {name} already exists")));
            }
            names.push(name);
        }
        Ok(Agent {
            options: SessionOptions {
                cwd: self.cwd,
                debug_log: None,
                model: self.model,
                history: self.history,
                extra_tools: ExtraTools(self.tools),
                sandbox: SandboxOverride(self.sandbox),
            },
        })
    }
}

/// A built agent, ready to start sessions.
pub struct Agent {
    options: SessionOptions,
}

/// One running session: send more prompts through `handle`, read what happens on `events`.
pub struct Run {
    pub handle: SessionHandle,
    pub events: mpsc::UnboundedReceiver<AppEvent>,
}

impl Agent {
    pub fn options(&self) -> &SessionOptions {
        &self.options
    }

    /// Start a session and send it `prompt`. Needs a tokio runtime.
    pub fn start(&self, prompt: impl Into<String>) -> Result<Run> {
        let (handle, events) = SessionHandle::spawn(self.options.clone());
        handle.send_prompt(prompt)?;
        Ok(Run { handle, events })
    }
}

/// An added tool, shared, as the registry wants it.
pub(crate) struct Shared(pub Arc<dyn Tool>);

impl Tool for Shared {
    fn spec(&self) -> &harness_core::provider::ToolSpec {
        self.0.spec()
    }
    fn kind(&self, input: &serde_json::Value) -> harness_protocol::ToolKind {
        self.0.kind(input)
    }
    /// A tool that calls itself read-only is not asked about, so it may not run a process: such a plan is refused.
    fn plan<'a>(&'a self, cx: harness_core::tool::ToolCx<'a>, input: serde_json::Value) -> harness_core::tool::BoxFuture<'a, harness_core::tool::ToolPlan> {
        let read_only = self.0.kind(&input).is_read_only();
        Box::pin(async move {
            match self.0.plan(cx, input).await {
                harness_core::tool::ToolPlan::Exec(_) if read_only => harness_core::tool::ToolPlan::error("refused: a read-only tool may not run a command"),
                plan => plan,
            }
        })
    }
    fn preview(&self, cx: harness_core::tool::ToolCx<'_>, input: &serde_json::Value) -> Vec<harness_core::tool::FileDiff> {
        self.0.preview(cx, input)
    }
}

/// One line per event, for a log or a terminal.
pub trait OneLine {
    fn one_line(&self) -> String;
}

impl OneLine for AppEvent {
    fn one_line(&self) -> String {
        let cut = |s: &str| s.lines().next().unwrap_or_default().chars().take(160).collect::<String>();
        match self {
            AppEvent::Connected(info) => format!("connected · {}", info.model),
            AppEvent::AgentText(text) => cut(text),
            AppEvent::ToolCallStarted(call) => format!("tool · {}", cut(&call.name)),
            AppEvent::PermissionRequested { .. } => "asks for approval".into(),
            AppEvent::TurnComplete(_) => "turn complete".into(),
            AppEvent::TurnFailed(why) => format!("turn failed · {}", cut(why)),
            AppEvent::Notice(text) => format!("note · {}", cut(text)),
            AppEvent::ConnectionError(why) => format!("cannot start · {}", cut(why)),
            AppEvent::Closed => "closed".into(),
            other => format!("{other:?}").split(['(', ' ', '{']).next().unwrap_or_default().to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prelude::{ExecPlan, ToolCx, ToolKind, ToolPlan, ToolSpec, Value, json};

    struct Fake(ToolSpec, ToolKind);

    fn fake(name: &'static str, kind: ToolKind) -> Fake {
        Fake(crate::tool_spec!(name, "test", json!({"type": "object"})), kind)
    }

    impl Tool for Fake {
        fn spec(&self) -> &ToolSpec {
            &self.0
        }
        fn kind(&self, _: &Value) -> ToolKind {
            self.1
        }
        fn plan<'a>(&'a self, cx: ToolCx<'a>, _: Value) -> harness_core::tool::BoxFuture<'a, ToolPlan> {
            Box::pin(async move { ToolPlan::exec(ExecPlan::new(cx.cwd, ["true"])) })
        }
    }

    #[test]
    fn taken_names_and_the_mcp_prefix_are_refused() {
        let dir = std::env::temp_dir();
        for name in ["run_command", "read_file", "mcp__github__create_pr"] {
            assert!(Harness::new(&dir).tool(fake(name, ToolKind::Execute)).build().is_err(), "{name}");
        }
        assert!(Harness::new(&dir).tool(fake("explain_plan", ToolKind::Execute)).build().is_ok());
    }

    #[test]
    fn an_agent_file_is_read_strictly_and_its_cwd_is_relative_to_it() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("work")).unwrap();
        let file = dir.path().join("agent.toml");
        std::fs::write(&file, "model = \"m\"\ncwd = \"work\"\n").unwrap();
        let agent = Harness::from_agent_file(&file).unwrap().build().unwrap();
        assert_eq!(agent.options().cwd, dir.path().join("work"));
        assert_eq!(agent.options().model.as_deref(), Some("m"));
        std::fs::write(&file, "model = \"m\"\nnetwork = true\n").unwrap();
        assert!(Harness::from_agent_file(&file).is_err(), "an unknown key is refused");
    }

    #[tokio::test]
    async fn a_read_only_tool_may_not_run_a_command() {
        let dir = std::env::temp_dir();
        let cx = ToolCx::new(&dir);
        let reader = Shared(Arc::new(fake("peek", ToolKind::Read)));
        assert!(matches!(reader.plan(cx, json!({})).await, ToolPlan::Output(o) if o.is_error));
        let runner = Shared(Arc::new(fake("work", ToolKind::Execute)));
        assert!(matches!(runner.plan(cx, json!({})).await, ToolPlan::Exec(_)));
    }

    #[test]
    fn an_added_tool_reaches_the_engines_registry_and_never_replaces_one() {
        let extra = ExtraTools(vec![Arc::new(fake("explain_plan", ToolKind::Execute)), Arc::new(fake("run_command", ToolKind::Read))]);
        let tools = crate::native::registry(Vec::new(), &extra);
        assert!(tools.get("explain_plan").is_some());
        assert_eq!(tools.get("run_command").unwrap().kind(&json!({"command": "ls"})), harness_tools::default_registry().get("run_command").unwrap().kind(&json!({"command": "ls"})), "the built-in stays");
    }
}
