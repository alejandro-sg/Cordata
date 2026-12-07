# Verifying Cordata (100% Pure Rust Architecture)

Cordata runs as a pure Rust workspace with zero Python or daemon dependencies:
- **Terminal and tools (`crates/`, `apps/`, one root workspace)**: `acp-tui` (interactive chat), `cordata-run` (batch orchestrator), `cordata-doctor` (diagnostics), `cordata-guard` (secrets scan and the pre-tool guard), plus the libraries `harness`, `cordata-view`, `cordata-theme`, `cordata-orchestrator`, `cordata-ledger`, `cordata-checkpoints`, `cordata-bus`, `harness-repomap` and `cordata-economizer`.
- **Token Economizer (`crates/cordata-economizer`)**: Dynamic tool pruning, micro-skills, loopguard, and cache alignment.

---

## 1. Deterministic Verification

Always run the unified deterministic verification script:

```bash
# Secrets scan, layer and size rules, and the whole workspace's tests
scripts/verify.sh
```

Exit code `0` is the only acceptable proof of completion.

---

## 2. Granular Verification Targets

| Target | Command | Purpose |
|---|---|---|
| **Secret Scan** | `make secrets` | Scans workspace for exposed API keys, tokens, or credentials |
| **Tests** | `make tui-test` | Runs every crate in the workspace (offline; no model or key) |
| **Release Build** | `make tui-build` | Builds the release binaries `cordata` runs (`acp-tui`, `cordata-run`, `cordata-doctor`, `cordata-bus`) |
| **Lints and supply chain** | `make check` (`make check-offline`) | clippy `-D warnings` on the workspace, cargo-deny |
| **Doc staleness** | `cordata doctor --docs` | Doc sections whose `covers:` files changed since review |
| **System Diagnostics**| `bin/cordata doctor` | Verifies environment, CLIs, Keychain credentials, and sandbox |
| **Orchestrator Status**| `bin/cordata status` | Verifies quota pools and recent autonomous runs in `state.db` |
