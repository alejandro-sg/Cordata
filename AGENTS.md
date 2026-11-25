# AGENTS.md — Cordata Workspace Index

Index and operational invariants for coding agents working on Cordata. Keep this file under 200 lines; load details on demand via progressive disclosure.

---

## 1. Non-Guessable Commands

| Command | Purpose |
|---|---|
| `make tui-build` | Builds the release binaries `cordata` runs (`acp-tui`, `cordata-run`, `cordata-doctor`, `cordata-floorplan`, `cordata-bus`) |
| `make verify` | `scripts/verify.sh`: secrets scan + `make tui-test`; `ARGS=--all` adds `make app-test`. Exit 0 or fail |
| `make app-check` | clippy `-D warnings`, cargo-deny, gpui snapshot proof (network once) |
| `make app-check-offline` | The offline half of `app-check`: clippy `-D warnings` and `cargo deny check bans licenses sources` |
| `make cli` | Symlinks `cordata` binary to `~/.local/bin/cordata` |
| `make tui-test` | Runs the Rust tests of every crate except the native app's (one root workspace: `crates/`, `apps/`) |
| `make app-test` | Runs the Rust tests of the native GPUI app and what only it builds on (`cordata-app`, `cordata-view`, `cordata-theme`) |
| `cargo run -p harness-bench -- --check bench/baseline.json` | Hermetic token and repo-map baseline (scripted provider, synthetic fixtures); `--write` re-records it |
| `cordata doctor` | Inspects environment, CLIs, model providers, and Seatbelt sandbox |
| `cordata doctor --docs` | Lists `ARCHITECTURE.md` / `docs/*.md` sections whose `<!-- covers: paths @ rev -->` files changed since review; `--stamp` marks them reviewed at HEAD, `--suggest` proposes `covers:` paths for unmarked sections from the repo map |
| `make secrets` | Scans workspace for exposed API keys, tokens, or credentials (`cordata-secrets`) |

---

## 2. Invariants & Persistent Gotchas

1. **Rust only**: the agent, orchestrator, ledger and checkpoints are Rust (`crates/`, `apps/`). No Python, no Discord, no daemon (exceptions: the box-local egress proxy `harness-egress` and the ntfy server on a Cordata box). `proto/` holds only a shared test fixture.
2. **Zero Plaintext Secrets**: Never write API keys or tokens into `.env`, code, or tests. Keys reside in the laptop's Keychain (`make key`, `scripts/store-key.sh`), or in memory or `systemd-creds` on a Cordata box, pushed from that Keychain.
3. **No Unfenced File Reads**: Large files over 1,200 lines trigger outline-only views (`context.outlineLines = 1200`). Over-limit tool outputs (>6,000 chars) are offloaded to `~/.cordata/offloaded/`. Colocated self-contained pods under 1,200 lines are preferred for maximum LLM attention locality.
4. **Hermetic Testing**: `cargo test` must pass offline with no model and no provider key. Tests that need a real CLI or sandbox skip when it is absent.
5. **No Hallucinated Binary Behavior**: Use the `rea` MCP server (`inspect_macho`, `inspect_signature`) to verify native arm64 Mach-O binaries, load commands, and entitlements. Do not decompile whole multi-hundred-megabyte binaries with Hopper (`search_strings` times out at 330s).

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
- The chat engine's built-in guard (`crates/cordata-guard`) refuses `.env` and `.git/` writes, recursive deletes and `.env` redirects before any approval prompt.
- Every edit and command asks first; the sandbox scopes what an approved command can touch.

### Sub-Agents & Fresh-Context Review
- Keep the main chat context clean: run heavy research, external fetch and binary analysis in your own harness's sub-agents.
- Cordata's chat engine has no sub-agent: its `delegate` tool is not implemented and returns an error. There is no built-in `/goldfish`.
- Parallel orchestrator waves run in isolated APFS clonefile sandboxes (`crates/cordata-orchestrator/src/synthesizer.rs`).
- For post-implementation review, use a fresh sub-agent with no conversation history (from your own harness) to audit the diff against these invariants. `.cordata/commands/goldfish.md` is only a review prompt run in the current conversation.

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

---

## 5. Daily-driver trial (from 2026-11-13, six weeks)

**Superseded by the harness RFC (approved 2026-11-23); commits cite their milestone ID.** The rules below are kept for the record.

Cordata is positioned as a supervisor around Claude Code and Antigravity ([README.md](README.md)). While the trial runs:

- **Frozen** unless a [trial-log](docs/trial-log.md) friction entry names the need: UI and brand work, `cordata evolve`, and chat-engine parity features (plan mode, rewind, images, sub-agents).
- **In scope**: the wrap (dock terminal, `--detach`/`attach`), shorter review (diff annotations, base-divergence check, worker-to-person "blocked"), and the measurements in the trial log.
- Every commit in scope says which friction entry or metric it serves.
- **Decided against**: an API-key Claude worker. Claude runs only through the user's own `claude` binary and login; Cordata never stores or reads another tool's credentials.
