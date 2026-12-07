# The harness facade

<!-- covers: crates/harness/src @ d51e955 -->

`harness` is the session API both front ends (`acp-tui`, `cordata-app`) and `cordata-run` use. It wraps the built-in
agent (`harness-core` with its providers, tools, MCP, hooks and the platform sandbox): `SessionHandle` (prompt,
resume, forget, model and mode switches, cancel, shutdown), `AppEvent`, the permission round-trip, the person's rules
(`policy`), saved sessions (`history`) and the native engine (`native/`). It is not an outside entry point: no crate
outside this workspace builds on it.

**Sandbox**: the engine picks `SeatbeltSandbox` on macOS (cargo feature `mac`, default) or `LinuxSandbox` on Linux
(`linux`), and fails closed when no platform sandbox is enabled.

## Seams inside the workspace

These traits are how the workspace's own crates plug into each other; each has an implementation here.

| Seam | Trait | Crate |
|---|---|---|
| A tool | `Tool` (`spec`, `kind`, `plan`) | `harness-core` (the built-ins are `harness-tools`) |
| A model provider | `Provider` | `harness-core`, `harness-providers` |
| Running commands confined | `Sandbox` | `harness-sandbox` (`sandbox-seatbelt`, `sandbox-linux`) |
| Copying trees cheaply | `CowCopy` | `harness-sandbox` (`isolation-cow`) |
| Authenticating a local socket peer | `PeerAuth` | `harness-sandbox` |
| Fetching a secret | `CredentialSource` | `harness-security` |
| Storing sessions or runs | `SessionStore` / `RunStore` | `harness-store` (`store-sqlite`) |
| A CLI agent | `Dialect` + `LineParser` | `worker-cli` |
| Reaching a run elsewhere | `Transport` (`StreamTransport`, `SshStdio`) | `harness-orchestra`, `remote-ssh` |
| An EC2 box | `Ec2Api` (`Ec2Provisioner`) | `remote-ec2` |
| Notifying the person | `Notifier` | `harness-notify` |
| Watching a run | `Observer` | `harness-orchestra` |
