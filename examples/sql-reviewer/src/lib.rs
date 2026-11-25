use harness::prelude::*;

/// Plans `EXPLAIN` of one read-only statement; never `EXPLAIN ANALYZE`, never two statements.
pub struct ExplainPlan(ToolSpec);

impl Default for ExplainPlan {
    fn default() -> Self {
        Self(harness::tool_spec!("explain_plan", "Use when a migration's query cost matters. Do not use for schema diffs.",
            json!({"type": "object", "properties": {"sql": {"type": "string"}}, "required": ["sql"]})))
    }
}

impl Tool for ExplainPlan {
    fn spec(&self) -> &ToolSpec { &self.0 }
    fn kind(&self, _: &Value) -> ToolKind { ToolKind::Execute } // guard, approval and sandbox apply
    fn plan<'a>(&'a self, cx: ToolCx<'a>, input: Value) -> BoxFuture<'a, ToolPlan> {
        Box::pin(async move {
            let Some(sql) = input["sql"].as_str().map(|s| s.trim().trim_end_matches(';')).filter(|s| !s.is_empty() && ![";", "--", "/*"].iter().any(|t| s.contains(t)) && !s.starts_with('(') && !s.to_ascii_lowercase().starts_with("analyze")) else {
                return ToolPlan::error("one SQL statement, as a string");
            };
            ToolPlan::exec(ExecPlan::new(cx.cwd, ["psql", "--no-psqlrc", "-v", "ON_ERROR_STOP=1", "-c", "SET default_transaction_read_only = on", "-c", &format!("EXPLAIN {sql}")]))
        })
    }
}
