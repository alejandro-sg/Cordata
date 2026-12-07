# Architecture

A map, not a manual. Safety assumptions are in [`THREAT_MODEL.md`](THREAT_MODEL.md); settings are in
[`docs/settings.md`](docs/settings.md).

Everything is Rust. There is no daemon, no Python and no chat-bot front door: a front end runs the agent in its own
process.

```text
 acp-tui (ratatui)                     Cordata.app (GPUI)
        │ SessionHandle / AppEvent             │
        ▼                                      ▼
 ┌───────────────────────────── harness ────────────────────────────────┐
 │ native engine: genai streaming · tools (read_file, edit_file,        │
 │   run_command, code_search, code_map, code_outline) · approval gate  │
 │ Seatbelt confinement (sandbox-exec), scrubbed env, fail closed       │
 └──────────────────────────────────────────────────────────────────────┘
        │ providers: Anthropic · Gemini · OpenAI-compatible · Ollama
        ▼
 ~/.cordata  (settings, state.db ledger, checkpoints)

 cordata run / status / show / review / land / reject / resume / attach ──► cordata-run ──► cordata-orchestrator
```

## Crates
<!-- covers: Cargo.toml @ d51e955 -->

| crate | what |
|---|---|
| `crates/harness`, `examples/sql-reviewer` | the facade (`acp-core` until harness RFC M8a) over `harness-core`: since M11 also the outside entry, with `prelude`, the `Harness` builder that adds a project's tools, an agent file and the bundles (`coding`, always in; the `mac`, `linux`, `remote` features) ([docs/harness.md](docs/harness.md); `examples/sql-reviewer` is the proof), the session API both front ends use: `SessionHandle`, `AppEvent`, the permission round-trip, the person's rules (`policy`), saved sessions (`history`), and the native engine (`native/`) |
| `crates/harness-ui-model` | L1, no I/O: the one attention queue every front end ranks by (rank, then age; each item with its place and link) and the effects it asks hosts to run (harness RFC M8a), and the run board reducer: lanes from the plan DAG, members, typed posts, waits, three stall rules with evidence, replay (M8c) |
| `crates/harness-notify` | L3: the notification backends (terminal OSC 9/777, `osascript`, silent), and ntfy from a box (R3: run id, state and tag only, at most a `view` action to `cordata://run/<id>`, the token to curl on stdin); system notifications stay silent from debug and test builds |
| `apps/acp-tui` | the inline terminal client |
| `crates/harness-core`, `crates/harness-providers`, `crates/harness-tools`, `crates/harness-mcp` | L2: the chat engine and its approval gate; L3: the provider adapters, the built-in tools and the confined MCP client (harness RFC M4a–c) |
| `crates/harness-context` | L1 context economy: the offload store, compaction, tool pruning, micro-skills, loop guard, prefix cache alignment (harness RFC M5) |
| `crates/harness-store`, `crates/store-sqlite` | the storage traits (M3b); run records, events, handoffs, sessions and receipts in `~/.cordata/state.db` (M6a) |
| `apps/cordata-quota` | quota pools, usage and spend envelopes in `state.db` (harness RFC M6a) |
| `crates/harness-checkpoints` | the shadow-git checkpoint store behind the orchestrator's rollbacks (M6d) |
| `crates/harness-orchestra`, `crates/pipeline-coding` | L2: the orchestrator kernel (plan DAG, executor, tape, handoff, recovery); L3: the coding phases (research, audit, conformance) (harness RFC M6a–c) |
| `crates/worker-cli`, `crates/worker-native`, `crates/isolation-cow` | the `claude` and `agy` workers and the vault gate; the Ollama Cloud worker; the APFS clonefile waves (M6d) |
| `crates/shunt-core`, `apps/cordata-shunt` | no I/O: the deny-only policy for a subscription CLI's PreToolUse hook (which reads would put an oversized file into the model's context); the `cordata shunt` binary: the hook for `claude`, `agy` and `grok`, its `install`, the `bulk_read` MCP server that answers on Ollama, and its ledger |
| `crates/cordata-orchestrator` | plan → dispatch → execute → harden → audit, the dispatcher and bandit, knowledge, the synthesizer, and compatibility re-exports of `harness-orchestra`, `pipeline-coding` and `worker-cli` |
| `apps/cordata-relay` | the subscription relay (S13): Claude status-line meter and notices, `relay install`, the brief and hand-off to agy/grok (`relay.targets`); also the bounded child-process runner `proc` that `cordata-run` re-exports |
| `apps/cordata-run` | `cordata run` (with its pre-flight checks), `status`, `show`, `review`, `land`, `reject`, `board`, `resume`, `pause`, `stop`, `answer`, `attach`, `export`, `evolve`, `learn`, `relay`, `remote`, and the box's `serve-ssh`, `idle-check` and `install-box` |
| `apps/cordata-evolve` | the frozen self-improvement cycle and taste evaluator behind `cordata evolve` (M6c) |
| `crates/peer-bus` | the per-run message bus workers use to talk to each other; its binary is `cordata-bus` (`cordata-bus mcp` is the shim a worker's CLI starts; M6d) |
| `crates/harness-repomap` | L3: the ranked repository map behind the `code_map` tool and the workers' task packets (was `cordata-repomap`). Each question word gets a seed, names most files use are damped as hubs, a cut map says how much it cut and what budget fits it all, at most eight projects stay cached, and a `LanguagePlugin` adds a grammar (harness RFC M8b) |
| `crates/harness-routing` | L2, no I/O: which worker runs a step next. A stage with no ceiling routes nothing and no escalation passes a ceiling; escalation needs two fresh failures, stays in its category, happens once per step and stage, and then asks the person; no move across categories unless listed; fail-open refused (harness RFC M9a; wired into the execute phase through `apps/cordata-run/src/routing.rs`, off unless `orchestrator.routeCeiling` is set) |
| `crates/harness-review` | L2, no I/O: fresh-context review. What a goldfish reviewer may see (the diff and a path-contained reading list, never the drafter's conversation, instruction files or agent folders, and an environment cut to PATH and locale), when a review earns that name, the review-loop enum (two clean rounds converge, five is the cap, churn asks), and summary-only fan-in that counts reviewers that did not run (harness RFC M9b; the review rounds after harden, `orchestrator.review`, and the lead's hand-in use it) |
| `crates/harness-learn`, `crates/harness-learner` | L2: the bounded learning gate, which only L4 hosts may depend on (a learner uses the L1 `harness-learner` types and so cannot import the grader). A learner proposes a parent and child tree for one surface; the SurfaceSpec validator checks the host's repo, paths of parent and child, size caps, secrets and grader words and gives its problems back once; the replay gate keeps the base on ties and abstentions, and only its proof can be adopted; nothing adopts without the person unless automatic adoption is on (low blast radius, at most 3 per repo per week); adoption needs the files to hold the parent and never follows a link; the adoption log under `~/.cordata/learned` (denied to every sandbox, H-13) reverts byte for byte, resumably (harness RFC M10). `cordata learn` lists what was adopted and `cordata learn revert <id>` restores it; each repo's learned files live under `~/.cordata/learned/repos/`. No learner proposes changes from a run yet |
| `crates/remote-ec2` | L3: a Cordata box on EC2 (R1). A pure plan with its cost (by region and type) and tag-fenced IAM; apply takes only a confirmed plan, re-plans to refuse a changed one, launches with no instance profile, IMDSv2 then metadata disabled, encrypted gp3 and stop-on-shutdown, and terminates on any failure after launch. Over an `Ec2Api` trait; `sdk::Ec2Sdk` (feature `aws`, off by default) is the AWS SDK adapter, with credentials only from the laptop Keychain or a short-lived SSO profile. `cordata remote` drives it |
| `crates/remote-ssh` | L3: reaching a box (R2). `SshStdio` carries the harness-protocol NDJSON over `ssh -T box -- …` stdio with the Hello handshake (plain host and words only, the process dies with the channel); code goes in as a git bundle with a WIP snapshot of tracked edits (untracked files stay; anything secret-shaped in the carried history refuses it) and comes back as `refs/cordata/runs/<id>`; the lingering user unit template, sd_notify, and the `AwaitingSecrets` decision after a restart. The box's login shell is `cordata-run serve-ssh` (status, show, attach, answer, pause, stop, pull only) |
| `apps/cordata-floorplan` | `cordata floorplan`: an architectural map of a project with the files being worked on, in the terminal or as HTML |
| `apps/cordata-doctor` | `cordata doctor`, including `--docs` (which doc sections are stale) |
| `crates/cordata-guard` | `cordata-secrets` (no credential in git: `make secrets`, the pre-commit hook, `make verify`) |
| `crates/harness-bench` | the hermetic token, repo-map and shunt baseline (`bench/baseline.json`), checked with `--check`, and the release timings `scripts/bench.sh` runs |
| `crates/harness-security` | L1: the environment and home validation, the one redactor, credentials and the Keychain, the guard by `ToolKind`, the person's policy, the auto judge, the hooks spec and the kill switch (harness RFC M2a, M3a) |
| `crates/harness-protocol` | L0: run events, control lines, tool kinds every crate agrees on (harness RFC M1b) |
| `crates/harness-sandbox`, `crates/sandbox-seatbelt` | the Sandbox, CowCopy and PeerAuth traits (L1), and the one Seatbelt profile builder for chat and workers (L3; harness RFC M2b), and the H-09 egress rules compiled to an offline profile plus a route to the proxy (M9c; `cordata run` uses them when `orchestrator.egress` lists hosts) |
| `crates/sandbox-linux`, `crates/harness-egress` | the Linux bubblewrap backend (behind the `harness` feature `linux`, which no shipped binary enables) and the per-run allow-only egress proxy for `orchestrator.egress` (harness RFC R0a, R0b) |
| `crates/cordata-view`, `cordata-theme`, `cordata-app` | state and palette shared by both front ends; the native window, its field view and its menu bar item (`cordata-view`'s `field`, `runs` and `tray` are the pure models) |

## A turn

1. The prompt goes to the engine with the project's instructions and any attachments.
2. The provider streams text and tool calls. The guard refuses what it must, then your `chat.deny` / `chat.allow` rules (`harness::policy`), then in auto mode (the default) fixed rules allow what they can show is safe, and every other edit and command asks at the approval gate.
3. Commands run under a Seatbelt profile that runs them offline (unless the call asked for the network and you approved), scopes writes to the project and caches, and drops the environment's secrets.
4. The conversation is saved, credentials masked, to `~/.cordata/sessions` (`harness::history`) for `/resume`.
5. Hooks (`.cordata/hooks.json`, [`docs/settings.md`](docs/settings.md#tool-hooks-hooksjson)) run around each tool call. Context is compacted when it nears the window. Auto mode is described in [`docs/auto-mode.md`](docs/auto-mode.md). The chat takes no checkpoints: only `cordata run` does, so only a run can be rolled back.

## The orchestrator
<!-- covers: crates/cordata-orchestrator, crates/harness-orchestra, crates/pipeline-coding, apps/cordata-run, apps/cordata-quota, crates/store-sqlite @ d51e955 -->

```text
 cordata run "goal"
        │
 Machine (state.db: orch_runs) ── dispatch (learned bandit over the roster) ◄── quota ledger
   RESEARCH ─► PLAN ─► EXECUTE (parallel waves over pools, checkpoints, Seatbelt write scope) ─► SYNTHESIZE ─► HARDEN (other family) ─► AUDIT ─► CONFORMANCE (the lead)
        │                 │ quota line / provider limit → handoff packet → same step, another pool
        ▼
 claude -p · agy · native (Ollama Cloud, `worker-native`)
```

[`docs/orchestrator.md`](docs/orchestrator.md) has the detail.

## Tests

`make tui-test` and `make app-test`, offline. Anything that needs a real CLI or the sandbox skips when it is absent.
`make secrets` scans for exposed keys.
