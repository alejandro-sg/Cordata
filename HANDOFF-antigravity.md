# Handoff to Antigravity: harness RFC revision 4, after M11 (2026-11-24)

From Claude Code (worktree `.claude/worktrees/harness-rfc-m0-ab0ed6`). Start your own branch from the tip of
`claude/harness-rfc-m0-ab0ed6` (`60df55b` plus this handoff and a docs stamp when this was written). Do not commit to that branch, and do not touch its
worktree.

```bash
git worktree add ../cordata-agy-next -b harness-rfc/agy-next claude/harness-rfc-m0-ab0ed6
```

## Read first

1. `AGENTS.md`: the invariants (Rust only, keys only in the Keychain, hermetic tests, files under 1,200 lines) and
   the 3-part brief.
2. The plan: `reports/Cordata harness RFC revision 4/` (milestones in `09-milestones/`, remote design in `08-remote/`).
3. `docs/harness.md` (the facade and its extension points), `ARCHITECTURE.md` (one row per crate),
   `docs/orchestrator.md` (runs, the bus, the run board, the box-side commands).

## State: every milestone is in, every gate exits 0 at `60df55b`

| Milestone | What | Gate tests |
|---|---|---|
| M0-M7, R0a/R0b | facade rename, protocol, sandbox, store, orchestra, transport, box sandbox and egress | (earlier; all pass) |
| M8a | `harness` facade (was the old core shim), `harness-ui-model`, `harness-notify` | check-no-acp-core |
| M8b | `harness-repomap` | `harness-repomap` tests, `harness-bench repomap` |
| M8c | run board: progress event, PostKind, system-only brief, reducer, `cordata board`, TUI Ctrl+B, app ⇧⌘B | board_lanes, stall_rules, replay_equals_live, brief_is_system_only, brief_from_step, board_json_golden |
| M9a/M9b/M9c | `harness-routing`, `harness-review`, Seatbelt egress rules | pinned_ceilings, canary_isolation, egress_rules_golden |
| M10 | `harness-learn` (gate, L4 hosts only) + `harness-learner` (what learners see) | harness-learn, revert_roundtrip |
| R1 | `remote-ec2`: pure plan with cost, confirmed apply, IAM, first boot; `sdk::Ec2Sdk` behind feature `aws` | plan_is_pure, fake_api |
| R2 | `remote-ssh`: SSH stdio transport, bundle in / refs out, units, `serve-ssh` allowlist | local_pipe_transport, bundle_roundtrip, serve_ssh_allowlist |
| R3 | ntfy (minimal payload), merged attention, single-use ask ids | ntfy_payload_minimal, merged_attention |
| R4 | idle rule, `idle-check`, `install-box`, wake and destroy guard; cost tightening `60df55b` | lifecycle_fake, idle_rule |
| M11 | `harness::prelude`, `Harness` builder, agent file, bundles, `examples/sql-reviewer` | sql-reviewer, check-no-acp-core . |

Full detail per commit: `git log --oneline main..claude/harness-rfc-m0-ab0ed6` (73 commits). Each commit message
says what it did and what it left out.

## Gates (run all before every commit; each must exit 0)

```bash
make verify ARGS=--all && make app-check-offline && cargo run -q -p cordata-doctor -- --docs \
 && bash scripts/check-layers.sh && scripts/check-no-acp-core.sh . && cargo check -p remote-ec2 --features aws
```

When `--docs` flags a section: read it, fix the text, commit, then `cargo run -q -p cordata-doctor -- --docs --stamp`
and commit the stamp on its own.

## What is left, as briefs

### 1. `cordata remote init | start | status | destroy` (R1/R4 CLI)
- **Task.** Commands in `apps/cordata-run` (routed by `bin/cordata`):
  - `init` and `destroy` are built on `remote_ec2::{plan, Ec2Provisioner, sdk::Ec2Sdk}`.
  - `start` and `destroy` go through `remote_ec2::wake::{wake, destroy_checked}`.
  - `status` prints the daily cost line (`daily_cost_line`).
  - `init` shows `ProvisionPlan::render()` and asks before `confirm()`.
  - The box record (name, region, instance id) is kept in the ledger.
- **Guardrails.**
  - Credentials only from `Ec2Sdk::from_keychain` or `from_sso` (R-02); nothing on the box.
  - No AWS call in any test: drive the fakes, like `tests/fake_api.rs` and `tests/lifecycle_fake.rs`.
  - `destroy` refuses open runs unless `--force`.
  - Turn on the `aws` feature only in the binary that needs it.
- **DoD.** New hermetic tests in `apps/cordata-run/tests/` pass, plus the gates above.

### 2. `cordata run --remote` and code sync over the allowlist (R2)
- **Task.**
  1. Send `remote_ssh::bundle::create` over SSH.
  2. Receive it on the box. `receive-bundle` is not in the R-08 allowlist: decide with the person whether it joins
     it, or arrives some other way.
  3. Enable `cordata-run@<id>` for the new run (`systemctl --user enable --now`).
  4. Fetch the result back with `cordata remote pull`.
- **Guardrails.**
  - `serve-ssh` stays a fixed allowlist, never a shell.
  - Agents never push.
  - No git credential on the box.
- **DoD.** A test with a fake `ssh`, as in `remote-ssh/tests/local_pipe_transport.rs`, plus the gates.

### 3. Runner report on the board (M8c follow-up)
- **Task.** Have `cordata board` call `Board::report_runner`. Locally, `runner.pid` (see `apps/cordata-run/src/idle.rs`
  `runner_alive`) now gives this. Then running steps show "moving", not "unknown".
- **Guardrails.** No report means unknown, never moving. A remote run's runner state comes from the box.
- **DoD.** `board_json_golden` updated in the same commit; the gates pass.

### 4. Wire the built-but-unwired pieces into `cordata run`
- **Task.** One commit per piece:
  - `harness-routing` (router)
  - `harness-review` (review loop)
  - `harness-learn` (the gate; a `revert` command too)
  - `sandbox_seatbelt::egress` (egress rules instead of the Vault switch)
- **Guardrails.** Each piece's own guardrails in `09-milestones/`, for example: the router stays closed by default, and
  adoption needs replay.
- **DoD.** Existing gates, plus an integration test per wiring.

### 5. The engine picks the Linux sandbox
- **Task.** `crates/harness/src/native/mod.rs` hard-codes `SeatbeltSandbox`. Choose `sandbox-linux` under the `linux`
  bundle feature on Linux.
- **Guardrails.** Fail closed when no sandbox applies.
- **DoD.** `cargo check --target aarch64-unknown-linux-gnu -p harness --features linux`, plus the gates.

### 6. Small items
- Fresh-context review of `60df55b` (the cost tightening), which was not reviewed independently.
- Add a `lane` field to `harness_orchestra::plan::Step`. The board already reads it from the plan JSON.
- Remote cost is a standing rule: anything that can keep the box running must have a time limit (the person wants
  long sessions to stay as cheap as possible).

## Do not

- Run anything that costs money or needs a real AWS account, a box, a login or the network beyond fetching crates.
  Those steps are the person's; the list is in "Owed by the person" below.
- Write a key, token or credential anywhere but the Keychain, or read another tool's credentials.
- Use a bare `git stash` (the stash is shared between worktrees). Use a WIP commit instead.
- Change AGENTS.md invariants 1 and 2 (the person confirmed R0b's wording: keep it).

## Owed by the person (manual, not for you)

- **R1:**
  - Run `cordata remote init` on a real account, then `cordata-doctor --remote`.
  - Build the musl binary and pin its SHA-256 in the first-boot script.
  - Check that `claude` and `agy` run on arm64.
  - Check the Debian 13 AMI owner id, and Anthropic's apt repository URL and key.
  - Check the IAM names against the Service Authorization Reference.
- **R2:**
  - Reboot the box mid-run and check that it resumes.
  - Check resident memory stays under 100 MB.
  - Check the login shell under Tailscale SSH (Q27).
- **R3:** Do a phone round trip (push, open, answer over SSH).
- **R4:**
  - Stop and start on a real account.
  - Time the wake-up.
  - Check the next day's bill shows the disk only.
  - Create the $15 budget alert once (`remote_ec2::wake::budget`).
- **Other:**
  - Run M9b's ignored real-`claude` test.
  - Run M8b's `make bench` with the local model.
  - Look at the board screens by eye.
  - Do the R0a/R0b steps on a box.

## Known traps

- `scripts/check-no-ambient-env.sh`: only `harness-security::env` may read `HOME`/`CORDATA_HOME`. Pass synthetic
  environments in tests.
- `scripts/check-layers.sh`: every new crate needs a layer in both `layer_of()` and `PLACED`. Only L4 hosts may depend
  on `harness-learn`.
- `cargo clippy -p cordata-run` has old errors in `cli.rs` (too_many_arguments). Clippy new files with `-D warnings`
  anyway.
- `harness` engine resume tests are flaky under full-workspace load; they pass on rerun.
- Protocol schema is 3. Bump `SCHEMA_VERSION` for any breaking change to `harness-protocol`, and update
  `tests/hello_handshake.rs`.
- Commit messages name the milestone (for example `feat(r1): …`) and say what was left out.
