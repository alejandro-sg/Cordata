use harness::prelude::*;

#[tokio::main]
async fn main() -> harness::Result<()> {
    let agent = Harness::from_agent_file("agent.toml")?.tool(sql_reviewer::ExplainPlan::default()).build()?;
    let mut run = agent.start("Review migrations/0042_add_index.sql")?;
    while let Some(event) = run.events.recv().await { println!("{}", event.one_line()); }
    Ok(())
}
