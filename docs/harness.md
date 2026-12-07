# The harness facade

<!-- covers: crates/harness/src, examples/sql-reviewer @ d51e955 -->

`harness` is the one crate an outside project depends on. It wraps the built-in agent (`harness-core` with its
providers, tools, MCP, hooks and the platform sandbox) and lets a project add its own tools and an agent file. A
project inherits the guard, the person's policy, approvals, the sandbox, the context economy and checkpoints; it does
not fork anything.

```rust
use harness::prelude::*;

let agent = Harness::from_agent_file("agent.toml")?.tool(MyTool::default()).build()?;   // preflight here
let mut run = agent.start("Review migrations/0042_add_index.sql")?;
while let Some(event) = run.events.recv().await { println!("{}", event.one_line()); }
```

A tool returns a plan (`ToolPlan::Exec(ExecPlan)` or an output); it never runs a process itself. The engine applies
the guard, asks for approval by the tool's `ToolKind`, and runs the plan in the sandbox, never with the network (only
the built-in `run_command` can ask for it, and only when `chat.network` allows). A tool that says it is read-only is
not asked about, so its command plans are refused. `build` refuses a name already taken by a built-in tool or another
added one, and the `mcp__` prefix, which is MCP's. The proof is [`examples/sql-reviewer`](../examples/sql-reviewer): one domain tool, 33 lines of
Rust (29 not blank) and an agent file, tested without a database or a model.

**Agent file** (`agent.toml`): `model`, `cwd` (relative to the file) and `history`; any other key is refused.

**Bundles** are re-exports under `harness::bundles`: `coding` (the built-in tools, always in, not a feature), and the
cargo features `mac` (the Seatbelt sandbox, default), `linux` (the bubblewrap, seccomp and Landlock pipeline), `remote`
(SSH stdio transport and code sync for a box). The engine picks `SeatbeltSandbox` on macOS (`mac`), `LinuxSandbox` on Linux
(`linux`), or fails closed when no platform sandbox is enabled. `Harness::sandbox` replaces that pick with a
configured backend (`SessionOptions::sandbox`).

## Extension points

| You want to... | Implement | Register with | Crate |
|---|---|---|---|
| Add a tool | `Tool` (`spec`, `kind`, `plan`) | `Harness::tool` | `harness-core` |
| Add a model provider | `Provider` | the engine's provider switch | `harness-core`, `harness-providers` |
| Run commands on another OS | `Sandbox` | `Harness::sandbox` (else the platform default) | `harness-sandbox` (`sandbox-seatbelt`, `sandbox-linux`) |
| Copy trees cheaply | `CowCopy` | `isolation-cow` | `harness-sandbox` |
| Authenticate a local socket peer | `PeerAuth` | the bus, the app's control socket | `harness-sandbox` |
| Fetch a secret | `CredentialSource` | the host | `harness-security` |
| Store sessions or runs elsewhere | `SessionStore` / `RunStore` | the host | `harness-store` (`store-sqlite`) |
| Add a CLI agent | `Dialect` + `LineParser` | `CliWorker::new(dialect, egress)` | `worker-cli` |
| Reach a run elsewhere | `Transport` | `StreamTransport`, `SshStdio` | `harness-orchestra`, `remote-ssh` |
| Host agents on another provider | `Ec2Api` today (a `RemoteProvisioner` per provider) | `Ec2Provisioner` | `remote-ec2` |
| Notify the person | `Notifier` | the host | `harness-notify` |
| Propose a learned change | `Learner` | the host's gate (`harness-learn`, L4 hosts only) | `harness-learner` |
| Score a learned change | `Grader` | `harness_learn::gate::replay` | `harness-learn` |
| Watch everything | `Observer` | the orchestrator | `harness-orchestra` |
