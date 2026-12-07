# Scripts

macOS-oriented, plain bash.

| Script | Does |
|---|---|
| `install-cli.sh` | Symlinks `bin/cordata` into `~/.local/bin` (`make cli`). |
| `store-key.sh` / `check-key.sh` | Store a provider's API key (`PROVIDER=anthropic`, the default, or `ollama`) in the macOS Keychain; for Ollama, show where the key comes from and whether it is accepted. |
| `package-app.sh` | Builds, signs and self-tests `Cordata.app` (`make app`). |
| `check-bundle.sh` | Checks a signed `Cordata.app`: hardened runtime, exact entitlements, no planted dylib paths, its identifier. |
| `verify-gpui-snapshot.sh` | Proves the `gpui-pre` crates match the Zed sources they claim to be (`make app-check`; needs the network). |
| `check-layers.sh` | The harness layer rules, checked offline with `cargo tree` and a source grep. |
| `check-no-ambient-env.sh` | Only `harness-security::env` reads `HOME`, `CORDATA_HOME` or the whole environment. |
| `check-no-acp-core.sh` | No host depends on the old `acp-core` shim. |
| `check-file-sizes.sh` | No `.rs` file in the given folders is longer than the given limit (`1200 crates apps` in `verify.sh`). |
| `verify.sh` | Secrets check, the four `check-*` scripts above, then `make tui-test` (`--all` adds `make app-test`). Exit 0 or fail (`make verify`). |
| `bench.sh` | Release-build timings of the hot paths, offline: redaction, frame draw, session save, MCP start, repo map vs grep, cold starts (`make bench`). |
| `lib.sh` | Shared helpers the other scripts source. Not run directly. |

The secrets scan is a Rust binary (`crates/cordata-guard`): `make secrets`, `make secrets ARGS=--history`, and the
pre-commit hook (`make hooks`).
