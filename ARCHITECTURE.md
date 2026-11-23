# Architecture

A map, not a manual. Safety assumptions are in [`THREAT_MODEL.md`](THREAT_MODEL.md); settings are in
[`docs/settings.md`](docs/settings.md).

Everything is Rust. There is no daemon, no Python and no chat-bot front door: a front end runs the agent in its own
process.

```text
 acp-tui (ratatui)                     Cordata.app (GPUI)
        │ SessionHandle / AppEvent             │
        ▼                                      ▼
 ┌──────────────────────────── acp-core ───────────────────────────────┐
 │ native engine: genai streaming · tools (read_file, edit_file,        │
 │   run_command, code_search, code_map, code_outline) · approval gate  │
 │ Seatbelt confinement (sandbox-exec), scrubbed env, fail closed       │
 └──────────────────────────────────────────────────────────────────────┘
        │ providers: Anthropic · Gemini · OpenAI-compatible · Ollama
        ▼
 ~/.cordata  (settings, state.db ledger, checkpoints)

 cordata run / status / show / resume ──► cordata-run ──► cordata-orchestrator
```

## Crates
<!-- covers: Cargo.toml @ d90cb26 -->

| crate | what |
|---|---|
| `crates/acp-core` | the session API both front ends use: `SessionHandle`, `AppEvent`, the permission round-trip, the person's rules (`policy`), saved sessions (`history`), and the native engine (`native/`) |
| `crates/cordata-economizer` | token economizer: dynamic tool pruning, micro-skills, loopguard failure interception, prefix cache alignment, head/tail output compactor |
| `apps/acp-tui` | the inline terminal client |
| `crates/cordata-ledger` | quota pools, usage, handoffs, events, run records in `~/.cordata/state.db` |
| `crates/cordata-checkpoints` | the shadow-git checkpoint store behind the orchestrator's rollbacks |
| `crates/cordata-orchestrator` | plan → dispatch → execute → harden → audit, workers (`claude`, `agy`; Ollama Cloud runs through `cordata-run`'s `native_worker`), research, the synthesizer, step tapes, and `evolution` (the gated self-improvement cycle) |
| `apps/cordata-run` | the `cordata run` / `status` / `show` / `resume` / `export` / `evolve` command |
| `crates/cordata-bus` | the per-run message bus workers use to talk to each other (`cordata-bus mcp` is the shim a worker's CLI starts) |
| `crates/cordata-repomap` | the ranked repository map behind the `code_map` tool and the workers' task packets |
| `apps/cordata-floorplan` | `cordata floorplan`: an architectural map of a project with the files being worked on, in the terminal or as HTML |
| `apps/cordata-doctor` | `cordata doctor`, including `--docs` (which doc sections are stale) |
| `crates/cordata-guard` | `cordata-secrets` (no credential in git); re-exports the guard and masking now in `harness-security` |
| `crates/harness-security` | L1: the environment and home validation, the one redactor, credentials and the Keychain, the guard by `ToolKind`, the person's policy, the auto judge, the hooks spec and the kill switch (harness RFC M2a, M3a) |
| `crates/harness-protocol` | L0: run events, control lines, tool kinds every crate agrees on (harness RFC M1b) |
| `crates/harness-sandbox`, `crates/sandbox-seatbelt` | the Sandbox, CowCopy and PeerAuth traits (L1), and the one Seatbelt profile builder for chat and workers (L3; harness RFC M2b) |
| `crates/cordata-view`, `cordata-theme`, `cordata-app` | state and palette shared by both front ends; the native window, its field view and its menu bar item (`cordata-view`'s `field`, `runs` and `tray` are the pure models) |

## A turn

1. The prompt goes to the engine with the project's instructions and any attachments.
2. The provider streams text and tool calls. The guard refuses what it must, then your `chat.deny` / `chat.allow` rules (`acp_core::policy`), then every other edit and command passes the approval gate.
3. Commands run under a Seatbelt profile that runs them offline (unless the call asked for the network and you approved), scopes writes to the project and caches, and drops the environment's secrets.
4. The conversation is saved, credentials masked, to `~/.cordata/sessions` (`acp_core::history`) for `/resume`.
5. Hooks (`.cordata/hooks.json`, [`docs/settings.md`](docs/settings.md#tool-hooks-hooksjson)) run around each tool call. Context is compacted when it nears the window. In auto mode ([`docs/auto-mode.md`](docs/auto-mode.md)) fixed rules replace the final ask. The chat takes no checkpoints: only `cordata run` does, so only a run can be rolled back.

## The orchestrator
<!-- covers: crates/cordata-orchestrator, apps/cordata-run, crates/cordata-ledger @ d90cb26 -->

```text
 cordata run "goal"
        │
 Machine (state.db: orch_runs) ── dispatch (learned bandit over the roster) ◄── quota ledger
   RESEARCH ─► PLAN ─► EXECUTE (waves, checkpoints, Seatbelt write scope) ─► HARDEN (other family) ─► AUDIT ─► SYNTHESIZE
        │                 │ quota line / provider limit → handoff packet → same step, another pool
        ▼
 claude -p · agy · native (Ollama Cloud)
```

[`docs/orchestrator.md`](docs/orchestrator.md) has the detail.

## Tests

`make tui-test` and `make app-test`, offline. Anything that needs a real CLI or the sandbox skips when it is absent.
`make secrets` scans for exposed keys.
