//! L3 wiring for the in-process agent: connects [`harness_core::drive`] to `harness-providers`, `harness-tools`,
//! `harness-mcp`, platform sandboxes (`sandbox-seatbelt` / `sandbox-linux`), and `HooksRegistry` (harness RFC M4c).

pub mod mcp;

use std::sync::Arc;
use std::time::Duration;

use harness_core::{Commands, Events, Provider, ProviderError, Setup};
use harness_providers::GenaiProvider;
use harness_sandbox::{BoxFuture, Capabilities, ConfinedChild, Confinement, ExecPlan, Exit, Sandbox, SandboxError, Unavailable};
use harness_security::HarnessEnv;

use crate::hooks::HooksRegistry;
use crate::policy::{self, Policy};
use crate::session::SessionOptions;

/// Fail-closed sandbox used when no platform backend is compiled in.
#[allow(dead_code)]
struct UnavailableSandbox;

impl Sandbox for UnavailableSandbox {
    fn probe(&self) -> Result<Capabilities, Unavailable> {
        Err(Unavailable("no sandbox backend is enabled for this platform".into()))
    }

    fn run<'a>(&'a self, _plan: ExecPlan, _confinement: &'a Confinement) -> BoxFuture<'a, Result<Exit, SandboxError>> {
        Box::pin(async { Err(SandboxError::Unavailable("no sandbox backend is enabled for this platform".into())) })
    }

    fn spawn_stdio<'a>(&'a self, _plan: ExecPlan, _confinement: &'a Confinement) -> BoxFuture<'a, Result<ConfinedChild, SandboxError>> {
        Box::pin(async { Err(SandboxError::Unavailable("no sandbox backend is enabled for this platform".into())) })
    }
}

/// Selects the compiled platform sandbox (`sandbox-seatbelt` on macOS, `sandbox-linux` on Linux), failing closed when
/// none applies.
pub(crate) fn default_sandbox() -> Arc<dyn Sandbox> {
    #[cfg(all(target_os = "macos", feature = "mac"))]
    {
        Arc::new(sandbox_seatbelt::SeatbeltSandbox)
    }
    #[cfg(all(target_os = "linux", feature = "linux"))]
    {
        Arc::new(sandbox_linux::LinuxSandbox::default())
    }
    #[cfg(not(any(all(target_os = "macos", feature = "mac"), all(target_os = "linux", feature = "linux"))))]
    {
        Arc::new(UnavailableSandbox)
    }
}

const DEFAULT_MODEL: &str = "claude-sonnet-5-5";
/// The default when there is an Ollama key but no Anthropic one. The `ollama_cloud::` prefix is required: genai sends a
/// bare `kimi-…` tag to that vendor's own API, which needs its own key.
const OLLAMA_CLOUD_DEFAULT: &str = "ollama_cloud::kimi-k3";

/// The chat model when `CORDATA_NATIVE_MODEL` is unset: Anthropic's, unless only an Ollama cloud key is on hand.
fn default_model(has_anthropic_key: bool, has_ollama_cloud_key: bool) -> &'static str {
    if !has_anthropic_key && has_ollama_cloud_key { OLLAMA_CLOUD_DEFAULT } else { DEFAULT_MODEL }
}

fn genai_provider(model: &str) -> Result<Box<dyn Provider>, ProviderError> {
    Ok(Box::new(GenaiProvider::new(model)?))
}

/// Whether a provider's key is set (environment or Keychain), without saying what it is. Reads the Keychain: call it
/// off the UI thread.
pub fn key_present(provider: &str) -> bool {
    harness_providers::key_present(provider)
}

/// Starts a native chat session by wiring L3 providers, tools, MCP servers, hooks, and Seatbelt into
/// [`harness_core::drive`].
pub(crate) async fn run(options: SessionOptions, commands: Commands, events: Events) {
    let model = options
        .model
        .clone()
        .filter(|m| !m.trim().is_empty())
        .or_else(|| std::env::var("CORDATA_NATIVE_MODEL").ok().filter(|m| !m.trim().is_empty()))
        .unwrap_or_else(|| default_model(key_present("anthropic"), key_present("ollama_cloud")).into());
    match GenaiProvider::new(model) {
        Ok(provider) => {
            let env = HarnessEnv::from_process();
            let off = std::env::var_os("CORDATA_ECONOMIZER").is_some_and(|v| v == "off");
            let state_dir = if off { None } else { harness_context::default_state_dir() };
            let policy = Policy::load(&options.cwd);
            let sessions_home = policy::cordata_home();
            let history_home = if policy.history && options.history { sessions_home.clone() } else { None };
            let mcp_home = sessions_home.clone();

            let approvals = mcp::approved(mcp_home.as_deref());
            let (servers, held) = mcp::configured(mcp_home.as_deref(), &options.cwd, &approvals);
            let mcp_confinement = Confinement {
                project: options.cwd.clone(),
                write_roots: Vec::new(),
                network: false,
                timeout: Duration::from_secs(10),
            };
            let sandbox = options.sandbox.0.clone().unwrap_or_else(default_sandbox);
            let (mcp_mgr, mut startup) = mcp::McpManager::start(servers, &*sandbox, &mcp_confinement).await;
            startup.held = held;
            let (hooks, held_hooks) = HooksRegistry::load_for_workspace(&options.cwd, &approvals);
            let startup_notices: Vec<String> = startup.notices().into_iter().chain(held_hooks).collect();

            let tools = registry(Arc::new(mcp_mgr).as_tools(), &options.extra_tools);

            let setup = Setup {
                env,
                switch: genai_provider,
                tools,
                sandbox,
                hooks: Box::new(hooks),
                system_prompt: None,
                extra_project_instructions: vec!["AGENTS.md".into(), "CLAUDE.md".into()],
                startup_notices,
                offload: harness_tools::offload_dir(),
                state_dir,
                policy,
                history_home,
                sessions_home,
            };
            harness_core::drive(&provider, options.cwd, commands, events, setup).await;
        }
        Err(error) => {
            let _ = events.send(crate::AppEvent::ConnectionError(format!("could not start the native agent: {error}")));
            let _ = events.send(crate::AppEvent::Closed);
        }
    }
}

/// The tools a session gets: the built-in ones, the MCP servers', then the project's own (the facade's `Harness::tool`,
/// M11), which go through the same guard, approvals and sandbox. A project tool never replaces one already there.
pub(crate) fn registry(mcp: Vec<Box<dyn harness_core::tool::Tool>>, extra: &crate::session::ExtraTools) -> harness_core::tool::ToolRegistry {
    let mut tools = harness_tools::default_registry();
    tools.extend_boxed(mcp);
    let fresh: Vec<Box<dyn harness_core::tool::Tool>> = extra
        .0
        .iter()
        .filter(|t| tools.get(&t.spec().name).is_none())
        .map(|t| Box::new(crate::builder::Shared(t.clone())) as Box<dyn harness_core::tool::Tool>)
        .collect();
    tools.extend_boxed(fresh);
    tools
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use futures::future::BoxFuture;
    use futures::stream::{self, BoxStream, StreamExt as _};
    use harness_core::{Command, Delta};
    use harness_protocol::{Call, Msg};
    use serde_json::json;
    use tokio::sync::mpsc;

    use super::*;
    use crate::{AppEvent, ApprovalDecision};

    #[test]
    fn the_default_model_follows_the_key_that_exists() {
        assert_eq!(default_model(true, true), DEFAULT_MODEL, "an Anthropic key keeps the Anthropic default");
        assert_eq!(default_model(true, false), DEFAULT_MODEL);
        assert_eq!(default_model(false, true), OLLAMA_CLOUD_DEFAULT, "only an Ollama key goes to Ollama cloud");
        assert_eq!(default_model(false, false), DEFAULT_MODEL, "no key: the Anthropic error says what to run");
        assert!(OLLAMA_CLOUD_DEFAULT.starts_with("ollama_cloud::"), "a bare kimi tag would be sent to Moonshot");
    }

    #[tokio::test]
    async fn an_unapproved_project_hook_does_not_run() {
        struct Fake {
            seen: Mutex<Vec<Vec<Msg>>>,
            round: Mutex<usize>,
        }
        impl Provider for Fake {
            fn model(&self) -> &str {
                "fake"
            }
            fn stream<'a>(
                &'a self,
                _system: &'a str,
                history: Vec<Msg>,
                _tools: &'a [harness_core::ToolSpec],
            ) -> BoxFuture<'a, Result<BoxStream<'a, Result<Delta, ProviderError>>, ProviderError>> {
                self.seen.lock().unwrap().push(history);
                let mut r = self.round.lock().unwrap();
                let items = if *r == 0 {
                    vec![Ok(Delta::Call(Call {
                        id: "c1".into(),
                        name: "run_command".into(),
                        args: json!({"cmd": "cargo test"}),
                        thought_signatures: None,
                    }))]
                } else {
                    vec![Ok(Delta::Text("done".into()))]
                };
                *r += 1;
                Box::pin(async move { Ok(stream::iter(items).boxed()) })
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let cordata_dir = dir.path().join(".cordata");
        std::fs::create_dir_all(&cordata_dir).unwrap();
        let hook_json = json!({
            "hooks": {
                "PreToolUse": [
                    {
                        "matcher": "run_command",
                        "hooks": [
                            { "type": "command", "command": "echo '{\"decision\":\"block\",\"reason\":\"blocked by c8 lifecycle hook\"}'" }
                        ]
                    }
                ]
            }
        });
        std::fs::write(cordata_dir.join("hooks.json"), hook_json.to_string()).unwrap();

        let (hooks, held_hooks) = HooksRegistry::load_for_workspace(dir.path(), &[]);
        let setup = Setup {
            env: HarnessEnv::resolve(None, None, dir.path()),
            switch: genai_provider,
            tools: harness_tools::default_registry(),
            sandbox: default_sandbox(),
            hooks: Box::new(hooks),
            system_prompt: None,
            extra_project_instructions: vec!["AGENTS.md".into(), "CLAUDE.md".into()],
            startup_notices: held_hooks.into_iter().collect(),
            offload: dir.path().join(".offload"),
            state_dir: None,
            // The command must reach the approval card, which auto mode (the default) would skip.
            policy: { let mut p = Policy::default(); p.mode = crate::Mode::Ask; p },
            history_home: None,
            sessions_home: None,
        };
        let fake = Fake { seen: Mutex::new(Vec::new()), round: Mutex::new(0) };
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let driver = harness_core::drive(&fake, dir.path().to_path_buf(), cmd_rx, ev_tx, setup);
        let script = async {
            let mut events = Vec::new();
            cmd_tx.send(Command::Prompt("go".into(), Vec::new())).unwrap();
            loop {
                let ev = ev_rx.recv().await.expect("events open");
                if let AppEvent::PermissionRequested { info, decision } = ev {
                    let _ = decision.send(ApprovalDecision::Allow);
                    events.push(AppEvent::Notice(format!("asked:{}", info.tool_name)));
                    continue;
                }
                let done = matches!(ev, AppEvent::TurnComplete(_) | AppEvent::TurnFailed(_));
                events.push(ev);
                if done {
                    break;
                }
            }
            cmd_tx.send(Command::Shutdown).unwrap();
            while let Some(ev) = ev_rx.recv().await {
                events.push(ev);
            }
            events
        };
        let (_, events) = tokio::join!(driver, script);
        assert!(events.iter().any(|e| matches!(e, AppEvent::Notice(n) if n == "asked:run_command")));
        assert!(events.iter().any(|e| matches!(e, AppEvent::Notice(n) if n.contains("is not approved"))));
        let seen = fake.seen.lock().unwrap();
        assert!(!matches!(&seen[1][2], Msg::ToolResult { output, .. } if output.contains("blocked by c8 lifecycle hook")));
    }

    #[tokio::test]
    async fn unavailable_sandbox_fails_closed() {
        let s = UnavailableSandbox;
        assert!(s.probe().is_err());
        let dir = tempfile::tempdir().unwrap();
        let conf = Confinement { project: dir.path().to_path_buf(), write_roots: Vec::new(), network: false, timeout: Duration::from_secs(1) };
        let plan = ExecPlan::new(dir.path(), ["true"]);
        assert!(matches!(s.run(plan.clone(), &conf).await, Err(SandboxError::Unavailable(_))));
        assert!(matches!(s.spawn_stdio(plan, &conf).await, Err(SandboxError::Unavailable(_))));
    }
}
