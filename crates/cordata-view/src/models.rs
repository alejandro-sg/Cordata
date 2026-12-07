//! The models the chat engine can answer with, as the model switcher offers them: the genai name harness takes
//! (`SessionHandle::set_model`, `CORDATA_NATIVE_MODEL`), who serves it, and its context window for the context gauge.
//! Any other genai name works too (typed into the switcher); its window is then unknown and the gauge shows tokens only.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Model {
    pub id: &'static str,
    pub label: &'static str,
    /// The provider key it needs (`harness::native::keys`' names): `anthropic`, `openai`, `gemini`, `ollama_cloud`.
    pub provider: &'static str,
    /// Context window in tokens.
    pub window: u64,
    /// One word on what it is for.
    pub note: &'static str,
}

pub const CATALOG: &[Model] = &[
    Model {
        id: "claude-opus-5-5",
        label: "Claude Opus 5.5",
        provider: "anthropic",
        window: 200_000,
        note: "deepest",
    },
    Model {
        id: "claude-sonnet-5-5",
        label: "Claude Sonnet 5.5",
        provider: "anthropic",
        window: 200_000,
        note: "balanced",
    },
    Model {
        id: "claude-haiku-5-5",
        label: "Claude Haiku 5.5",
        provider: "anthropic",
        window: 200_000,
        note: "fastest",
    },
    Model {
        id: "gpt-5",
        label: "GPT-5",
        provider: "openai",
        window: 400_000,
        note: "openai",
    },
    Model {
        id: "gpt-5-mini",
        label: "GPT-5 mini",
        provider: "openai",
        window: 400_000,
        note: "cheap",
    },
    Model {
        id: "gemini-2.5-pro",
        label: "Gemini 2.5 Pro",
        provider: "gemini",
        window: 1_048_576,
        note: "long context",
    },
    Model {
        id: "gemini-2.5-flash",
        label: "Gemini 2.5 Flash",
        provider: "gemini",
        window: 1_048_576,
        note: "fast",
    },
    Model {
        id: "ollama_cloud::kimi-k3",
        label: "Kimi K3",
        provider: "ollama_cloud",
        window: 262_144,
        note: "ollama cloud default",
    },
    Model {
        id: "ollama_cloud::deepseek-v4.1-flash",
        label: "DeepSeek V4.1 Flash",
        provider: "ollama_cloud",
        // Ollama pricing page, fetched 2026-12-05 (docs/shunt-orchestrator.md, Catalog).
        window: 1_000_000,
        note: "cost-effective",
    },
    Model {
        id: "ollama_cloud::glm-5.3-flash",
        label: "GLM 5.3 Flash",
        provider: "ollama_cloud",
        window: 1_000_000,
        note: "fastest",
    },
];

pub fn find(id: &str) -> Option<&'static Model> {
    CATALOG.iter().find(|m| m.id == id)
}

