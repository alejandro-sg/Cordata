//! What a project using the facade needs, in one `use harness::prelude::*;`.

pub use crate::builder::{Agent, AgentFile, Harness, OneLine, Run};
pub use crate::error::{Error, Result};
pub use crate::events::AppEvent;
pub use harness_core::provider::ToolSpec;
pub use harness_core::tool::{BoxFuture, ExecPlan, Tool, ToolCx, ToolOutput, ToolPlan};
pub use harness_protocol::ToolKind;
pub use serde_json::{Value, json};

/// A [`ToolSpec`] from a name, a description that says when to use the tool, and its input schema.
#[macro_export]
macro_rules! tool_spec {
    ($name:expr, $description:expr, $schema:expr $(,)?) => {
        $crate::prelude::ToolSpec { name: ::std::borrow::Cow::Borrowed($name), description: ::std::borrow::Cow::Borrowed($description), schema: $schema }
    };
}
pub use crate::tool_spec;
