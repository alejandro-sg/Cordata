# Verifying Cordata (100% Pure Rust Architecture)

Cordata runs as a pure Rust workspace with zero Python or daemon dependencies:
- **Terminal and tools (`crates/`, `apps/`, one root workspace)**: `acp-tui` (interactive chat), `cordata-run` (batch orchestrator), `cordata-doctor` (diagnostics), `cordata-guard` (secrets scan and the pre-tool guard), `cordata-floorplan`, plus the libraries `acp-core`, `cordata-orchestrator`, `cordata-ledger`, `cordata-checkpoints`, `cordata-bus`, `cordata-repomap` and `cordata-economizer`.
- **Native macOS app (`apps/cordata-app`)**: `cordata-app` (GPUI native application), `cordata-view`, `cordata-theme`.
- **Token Economizer (`crates/cordata-economizer`)**: Dynamic tool pruning, micro-skills, loopguard, and cache alignment.

---

## 1. Deterministic Verification

Always run the unified deterministic verification script:

```bash
# Standard fast verification (secrets scan + all TUI workspace tests)
scripts/verify.sh

# Comprehensive verification (secrets scan + TUI workspace tests + native GPUI app tests)
scripts/verify.sh --all
```

Exit code `0` is the only acceptable proof of completion.

---

## 2. Granular Verification Targets

| Target | Command | Purpose |
|---|---|---|
| **Secret Scan** | `make secrets` | Scans workspace for exposed API keys, tokens, or credentials |
| **TUI Tests** | `make tui-test` | Runs every crate except the native app's (offline; no model or key) |
| **Native App Tests** | `make app-test` | Runs the native app, view and theme tests |
| **Release Build** | `make tui-build` | Builds the release binaries `cordata` runs (`acp-tui`, `cordata-run`, `cordata-doctor`, `cordata-floorplan`, `cordata-bus`) |
| **Lints and supply chain** | `make app-check` | clippy `-D warnings`, cargo-deny, gpui snapshot proof (network once) |
| **Doc staleness** | `cordata doctor --docs` | Doc sections whose `covers:` files changed since review |
| **System Diagnostics**| `bin/cordata doctor` | Verifies environment, CLIs, Keychain credentials, and sandbox |
| **Orchestrator Status**| `bin/cordata status` | Verifies quota pools and recent autonomous runs in `state.db` |
