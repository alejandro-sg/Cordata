# AGENTS.md — Cordata Workspace Index

Index and operational invariants for coding agents working on Cordata. Keep this file under 200 lines; load details on demand via progressive disclosure.

---

## 1. Non-Guessable Commands

| Command | Purpose |
|---|---|
| `make tui-build` | Release-builds every crate except the native app's (with `cordata-run/aws`), including the binaries `cordata` runs: `acp-tui`, `cordata-run`, `cordata-doctor`, `cordata-floorplan`, `cordata-shunt`, `cordata-bus` |
| `make verify` | `scripts/verify.sh`: secrets scan, `scripts/check-layers.sh`, `check-no-ambient-env.sh`, `check-no-acp-core.sh`, `check-file-sizes.sh 1200 crates apps`, then `make tui-test`; `ARGS=--all` adds `make app-test`. Exit 0 or fail |
| `make app-check` | clippy `-D warnings` on the app's packages only (`cordata-app`, `cordata-view`, `cordata-theme`), cargo-deny on the whole workspace, gpui snapshot proof (network once) |
| `make app-check-offline` | The offline half of `app-check`: that clippy and `cargo deny --frozen check bans licenses sources` |
| `make cli` | Symlinks `cordata` binary to `~/.local/bin/cordata` |
| `make tui-test` | Runs the Rust tests of every crate except the native app's (one root workspace: `crates/`, `apps/`) |
| `make app-test` | Runs the Rust tests of the native GPUI app and what only it builds on (`cordata-app`, `cordata-view`, `cordata-theme`) |
| `cargo run -p harness-bench -- --check bench/baseline.json` | Hermetic token and repo-map baseline (scripted provider, synthetic fixtures); `--write` re-records it |
| `cordata doctor` | Checks the built binaries, `cordata` on PATH, the `claude`, `agy` and `grok` CLIs, Ollama, the chat model's key, ripgrep, git, `orchestrator.pools`, the run's network route, settings, user hooks, the kill switch and stale docs. `cordata run` checks the Seatbelt sandbox itself before it starts |
| `cordata doctor --docs` | Lists `ARCHITECTURE.md` / `docs/*.md` sections whose `<!-- covers: paths @ rev -->` files changed since review; `--stamp` marks them reviewed at HEAD, `--suggest` proposes `covers:` paths for unmarked sections from the repo map |
| `make secrets` | Scans workspace for exposed API keys, tokens, or credentials (`cordata-secrets`) |
| `cordata review RUN_ID [--stat]` | A finished run's diff, each step's worker and result, failing checks and cost |
| `cordata land RUN_ID` / `cordata reject RUN_ID [--undo]` | Commit only the files inside the run's plan scopes / restore them from the run's start checkpoint (`--undo` reverses a reject) |

---

## 2. Invariants & Persistent Gotchas

1. **Rust only**: the agent, orchestrator, ledger and checkpoints are Rust (`crates/`, `apps/`). No Python, no Discord, no daemon (exceptions: the per-run egress proxy `harness-egress` for `orchestrator.egress`, which lives as long as its run, and the ntfy server on a Cordata box). `proto/` holds only a shared test fixture.
2. **Zero Plaintext Secrets**: Never write API keys or tokens into `.env`, code, or tests. Keys reside in the laptop's Keychain (`make key`, `scripts/store-key.sh`), or in memory or `systemd-creds` on a Cordata box, pushed from that Keychain.
3. **No Unfenced File Reads**: Files over 1,200 lines are read as an outline first (`OUTLINE_LINES`, `crates/harness-core/src/tool.rs`). Tool output over 6,000 characters is offloaded to `~/.cordata/offloaded/` (`DEFAULT_OFFLOAD_CHARS`, `crates/harness-context/src/offload.rs`). Colocated self-contained pods under 1,200 lines are preferred for maximum LLM attention locality.
4. **Hermetic Testing**: `cargo test` must pass offline with no model and no provider key. Tests that need a real CLI or sandbox skip when it is absent.
5. **No Hallucinated Binary Behavior**: Use the `rea` MCP server (`inspect_macho`, `inspect_signature`) to verify native arm64 Mach-O binaries, load commands, and entitlements. Do not decompile whole multi-hundred-megabyte binaries with Hopper (`search_strings` times out at 330s).
6. **No API-key Claude worker**: Claude runs only through the user's own `claude` binary and login; Cordata never stores or reads another tool's credentials.

---

## 3. Autonomous Execution Rules

### The 3-Part Brief
Format initial work units into three strict components:
- **Task**: The exact functional requirement.
- **Guardrails**: Hard invariants and forbidden edits (e.g., no new workspace dependencies).
- **Definition of Done**: A deterministic command that exits 0 upon success.
After completion, deliver an artifact or visual diff report detailing changes and assumptions.

### Verification Scripts over Prompting
Never instruct the model to "double-check" its work. Translate acceptance criteria into deterministic scripts:
- Run `scripts/verify.sh` or `make tui-test`.
- Hard Pass (exit 0) or Fail is the only acceptable proof of completion.

### Deterministic Guards, No Shouting
Do not rely on ALL CAPS or prompt pleadings. Invariants are enforced physically:
- The chat engine's built-in guard (`crates/harness-security/src/guard.rs`) refuses `.env` and `.git/` writes, recursive deletes and `.env` redirects before any approval prompt.
- In ask mode every edit and command asks first; in auto mode (the default) fixed rules allow what they can show is safe and ask for the rest. The sandbox scopes what an allowed command can touch.

### Sub-Agents & Fresh-Context Review
- Keep the main chat context clean: run heavy research, external fetch and binary analysis in your own harness's sub-agents.
- Cordata's chat engine has no sub-agent tool.
- Parallel orchestrator waves run in isolated APFS clonefile sandboxes (`crates/cordata-orchestrator/src/synthesizer.rs`).
- For post-implementation review, use a fresh sub-agent with no conversation history (from your own harness) to audit the diff against these invariants. `/goldfish` (`.cordata/commands/goldfish.md`) is only a review prompt run in the current conversation.

---

## 4. Progressive Disclosure Directory

Only read these documents when their specific domain is relevant:

| Domain | Document Reference |
|---|---|
| Architecture & Layers | [ARCHITECTURE.md](ARCHITECTURE.md) |
| Threat Model & Sandbox | [THREAT_MODEL.md](THREAT_MODEL.md) |
| Configuration & Settings | [docs/settings.md](docs/settings.md) |
| Multi-Agent Orchestrator | [docs/orchestrator.md](docs/orchestrator.md) |
| TUI & Command Deck | [apps/acp-tui/README.md](apps/acp-tui/README.md) |
| Native App Architecture | [docs/app.md](docs/app.md) |
| Harness Facade & Extension Points | [docs/harness.md](docs/harness.md) |
