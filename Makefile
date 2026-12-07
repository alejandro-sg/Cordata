.PHONY: install app app-run app-test app-check app-check-offline tui tui-build tui-test key check-key secrets hooks verify bench install-cli cli

# One workspace (Cargo.toml at the root, harness RFC M1a). The old per-workspace targets keep their names as package
# sets: "app" is the native app and what only it builds on, "tui" is everything else.
APP_PKGS := -p cordata-app -p cordata-view -p cordata-theme
# Everything else, so a new crate is in it the day it is added.
TUI_PKGS := --workspace --exclude cordata-app --exclude cordata-view --exclude cordata-theme

# One step for a fresh clone: release binaries, `cordata` on your PATH, then the environment check. The check reports;
# it does not fail the install (`make key` comes after it).
install: tui-build cli
	-@bin/cordata doctor

# Cordata.app, the native app (apps/cordata-app, docs/app.md). `app` builds, signs and self-tests the bundle into
# target/Cordata.app (SIGN_IDENTITY="Cordata Local" keeps macOS privacy grants across rebuilds; INSTALL=1 copies it
# to ~/Applications).
app:
	@scripts/package-app.sh $(if $(INSTALL),--install,)

app-run:
	@cargo run -q -p cordata-app -- $(ARGS)

# The shared state (cordata-view, also the terminal's), the palette's WCAG checks, the app's headless tests.
app-test:
	@cargo test $(APP_PKGS) --features cordata-view/crossterm

# Lints and the supply chain: clippy (warnings are errors), cargo-deny (licences, bans, sources, advisories) and the
# proof that the gpui-pre crates are zed@93d7456 (network once).
app-check:
	@cargo clippy $(APP_PKGS) --all-targets -- -D warnings
	@cargo deny check
	@scripts/verify-gpui-snapshot.sh

# The offline half of app-check: clippy, and cargo-deny's bans, licences and sources (no advisory database fetch).
app-check-offline:
	@cargo clippy $(APP_PKGS) --all-targets -- -D warnings
	@cargo deny --frozen check bans licenses sources

# Rust clients and tools — see apps/acp-tui/README.md.
tui:
	@cargo run -q -p acp-tui -- $(ARGS)

# Only the packages that ship a binary `cordata` runs: a whole-workspace build also links the example and the bench
# tool, and lets one binary's features leak into the others.
BIN_PKGS := -p acp-tui -p cordata-run -p cordata-doctor -p cordata-floorplan -p peer-bus -p cordata-shunt -p cordata-shunt-mcp -p cordata-guard

tui-build:
	@cargo build --release $(BIN_PKGS) --features cordata-run/aws

tui-test:
	@cargo test $(TUI_PKGS)

# Store a provider's API key in the macOS Keychain (hidden prompt): PROVIDER=anthropic (default) or ollama.
key:
	@scripts/store-key.sh $(PROVIDER)

# Where is the Ollama key coming from, and does Ollama accept it? (never prints the key)
check-key:
	@scripts/check-key.sh

# Fails if a credential is in a tracked or not-ignored file (crates/cordata-guard). `make secrets ARGS=--history`
# also reads every commit. `make hooks` runs the staged-change version before each commit.
secrets:
	@cargo run -q -p cordata-guard --bin cordata-secrets -- $(ARGS)

hooks:
	@git config core.hooksPath .githooks && echo "pre-commit secret check enabled (.githooks/pre-commit)"

verify:
	@scripts/verify.sh $(ARGS)

# Release-build timings of the hot paths (scripts/bench.sh): redaction, frame draw, session save, MCP start, cold start.
bench:
	@scripts/bench.sh

# Put `cordata` on your PATH (a symlink in ~/.local/bin)
install-cli cli:
	@scripts/install-cli.sh
