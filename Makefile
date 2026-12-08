.PHONY: install check check-offline tui tui-build tui-test key check-key secrets hooks verify bench install-cli cli skill

# One workspace (Cargo.toml at the root, harness RFC M1a); `tui-test` tests all of it, so a new crate is in it the day
# it is added.
TUI_PKGS := --workspace

# One step for a fresh clone: release binaries, `cordata` on your PATH, then the environment check. The check reports;
# it does not fail the install (`make key` comes after it).
install: tui-build cli
	-@bin/cordata doctor

# Lints and the supply chain: clippy on the whole workspace (warnings are errors) and cargo-deny (licences, bans, sources,
# advisories; the advisory database is fetched).
check:
	@cargo clippy --workspace --all-targets -- -D warnings
	@cargo deny check

# The offline half of check: clippy, and cargo-deny's bans, licences and sources (no advisory database fetch).
check-offline:
	@cargo clippy --workspace --all-targets -- -D warnings
	@cargo deny --frozen check bans licenses sources

# Rust clients and tools — see apps/acp-tui/README.md.
tui:
	@cargo run -q -p acp-tui -- $(ARGS)

# Only the packages that ship a binary `cordata` runs: a whole-workspace build also links the bench
# tool, and lets one binary's features leak into the others.
BIN_PKGS := -p acp-tui -p cordata-run -p cordata-doctor -p peer-bus -p cordata-guard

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

# The Claude Code skill that drives `cordata run --plan` (skills/cordata): linked into ~/.claude/skills.
skill:
	@mkdir -p "$$HOME/.claude/skills"
	@ln -sfn "$(CURDIR)/skills/cordata" "$$HOME/.claude/skills/cordata"
	@echo "linked ~/.claude/skills/cordata -> $(CURDIR)/skills/cordata"
