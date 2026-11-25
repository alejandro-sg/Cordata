//! The example's tool returns a plan, so it is tested without a database or a model: one statement, `EXPLAIN` only,
//! read-only, through `psql` with no rc file. And the facade takes it, refusing a tool whose name is taken.

use harness::prelude::*;
use sql_reviewer::ExplainPlan;

async fn plan(sql: Value) -> ToolPlan {
    ExplainPlan::default().plan(ToolCx::new(std::path::Path::new("/tmp")), json!({"sql": sql})).await
}

#[tokio::test]
async fn one_statement_explained_read_only() {
    let ToolPlan::Exec(exec) = plan(json!("SELECT * FROM items WHERE id = 1;")).await else { panic!("a plan to run") };
    assert_eq!(exec.argv, ["psql", "--no-psqlrc", "-v", "ON_ERROR_STOP=1", "-c", "SET default_transaction_read_only = on", "-c", "EXPLAIN SELECT * FROM items WHERE id = 1"]);
    assert!(exec.env.is_empty());
    for bad in [json!("SELECT 1; DROP TABLE items"), json!(""), json!(7), json!("ANALYZE SELECT pg_sleep(60)"), json!("analyze select 1"), json!("(ANALYZE) SELECT 1"), json!("SELECT 1 -- x"), json!("/* c */ ANALYZE SELECT 1")] {
        assert!(matches!(plan(bad.clone()).await, ToolPlan::Output(o) if o.is_error), "{bad}");
    }
    assert_eq!(ExplainPlan::default().kind(&json!({})), ToolKind::Execute, "guard, approval and sandbox apply");
}

#[test]
fn the_facade_takes_the_tool_and_refuses_a_taken_name() {
    let dir = std::env::temp_dir();
    let agent = Harness::new(&dir).tool(ExplainPlan::default()).build().expect("builds");
    assert_eq!(agent.options().extra_tools.0.len(), 1);
    assert!(Harness::new(&dir).tool(ExplainPlan::default()).tool(ExplainPlan::default()).build().is_err(), "two tools, one name");
    let file = Harness::from_agent_file(concat!(env!("CARGO_MANIFEST_DIR"), "/agent.toml")).unwrap().build().unwrap();
    assert_eq!(file.options().model.as_deref(), Some("claude-sonnet-5-5"));
    assert_eq!(file.options().cwd, std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("."));
}
