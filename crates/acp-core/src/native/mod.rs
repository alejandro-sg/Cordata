//! The in-process agent: a streaming chat loop over `harness-providers` (Anthropic, Gemini, OpenAI, Ollama), its tools, the
//! permission gate and sandboxed commands. Front ends drive it through `SessionHandle` and read `AppEvent`s.

mod approval;
mod engine;
pub mod mcp;
pub(crate) mod sandbox;
mod tools;

pub(crate) use engine::run;

/// Whether a provider's key is set (environment or Keychain), without saying what it is. Reads the Keychain: call it off
/// the UI thread.
pub fn key_present(provider: &str) -> bool {
    harness_providers::key_present(provider)
}
pub(crate) use harness_protocol::Msg;
#[cfg(test)]
pub(crate) use harness_protocol::Call;
