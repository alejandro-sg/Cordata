//! Lifecycle hook seam for the L2 chat engine (harness RFC M4c).
//!
//! L2 stays sans-I/O and spawns no processes (`scripts/check-layers.sh`); concrete command-running hook registries
//! implement [`Hooks`] in higher layers and are injected into [`crate::engine::Setup`].

pub use harness_security::policy::hooks::HookDecision;
use serde_json::Value;

/// Pre- and post-tool lifecycle hook evaluator.
pub trait Hooks: Send + Sync {
    fn evaluate_pre_tool_use(&self, tool_name: &str, tool_args: &Value) -> HookDecision;
    fn evaluate_post_tool_use(&self, tool_name: &str, tool_args: &Value, output: &str, success: bool) -> HookDecision;
}

/// Default no-op hook evaluator when no workspace/user hooks are wired.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopHooks;

impl Hooks for NoopHooks {
    fn evaluate_pre_tool_use(&self, _tool_name: &str, _tool_args: &Value) -> HookDecision {
        HookDecision::Allow
    }

    fn evaluate_post_tool_use(&self, _tool_name: &str, _tool_args: &Value, _output: &str, _success: bool) -> HookDecision {
        HookDecision::Allow
    }
}
