# Shunt + multi-provider orchestrator (experimental)

Branch `exp/shunt-orchestrator`, based on `harness-rfc/agy-next` at `f909b3a`. Milestones are `S0`–`S12`; every
commit on this branch names the one it serves. Full plan, model catalog and evidence:
[reports/Multi provider shunt orchestrator plan.md](../reports/Multi%20provider%20shunt%20orchestrator%20plan.md).

Goal: one scheduler that knows which quota pool each step should drain, a shunt that keeps bulk reads and boilerplate
out of subscription contexts, and a minimal TUI to supervise it. The four paid plans are six separately metered pools:

| Pool | Plan | How it is metered | Remaining-quota signal |
|---|---|---|---|
| Claude Pro | Claude Pro, $20 | rolling 5 h window + weekly cap, shared with claude.ai | `rate_limit_event` in `claude -p` stream-json |
| agy Gemini | Google AI Pro, $19.99 | 5 h refresh + weekly cap, Neon/Carbon/Hydrogen share it | quota errors only (no headless `/usage` known) |
| agy Claude/GPT | same plan | separate 5 h + weekly group | quota errors only |
| X Subscription | Grok tier (open decision 5) | weekly pool shared with Grok apps; size unpublished | `total_cost_usd` / usage in `grok -p` JSON |
| Ollama credit | Ollama Pro, $20 | $60/month per token, concurrency 3, no windows | `GET /api/balance`, `GET /api/usage` |
| Keyed API (optional) | none by default | per token | provider usage fields |

## Decisions

| # | Decision | Status |
|---|---|---|
| 1 | Base: re-point `exp/shunt-orchestrator` to `f909b3a` rather than fast-forward `main` first | **Decided 2026-12-05.** `main` unchanged |
| 2 | Uncommitted native-app work on `agy-next` | **Decided 2026-12-05.** Parked on `park/app-wall-approvals` (`e972093`), not built or tested |
| 3 | Does Cordata's own chat client (`acp-tui`) survive the TUI refactor? | Open |
| 4 | Does the remote lane (`remote-ec2`, `remote-ssh`, `sandbox-linux`) stay? | Open |
| 5 | Grok tier: Plus $8, Premium $30, or legacy SuperGrok | Open, blocks S0b |
| 6 | Monthly cap for every overage path (Claude credits, agy AI credits, xAI credits, Ollama beyond $60) | Open, default **0** |
| 7 | May shunted file contents leave the machine for Ollama Cloud, per repository, or local-only? | Open, default local-only |
| 8 | Answer-accuracy threshold in the S7 benchmark that turns the shunt on by default | Open, shunt off until set |
| 9 | Enable S12: the user's `claude` pointed at Ollama Cloud via `ANTHROPIC_BASE_URL` | Open, default **off** |
| 10 | `XAI_API_KEY` in the Keychain for a keyed Grok shunt backend (not the Grok CLI worker) | Open, default no |

### Why the shunt is Rust, not bash + jq + curl

The pasted build prompt asked for a bash/jq/curl Claude Code plugin. AGENTS.md §2.1 keeps the agent and orchestrator in
Rust, and Spotify's script transport hit `ARG_MAX`. The shunt is therefore a pure `shunt-core` crate plus one
`cordata-shunt` binary with three faces: a stdio MCP server, `hook --host claude|agy|grok` adapters that only deny with
a deterministic outline (under 100 ms, because Grok's hook timeout is 5 s), and a plain CLI. Spotify's 51 offline eval
cases are ported; answer-accuracy evals are added because no published shunt measures them.

## Hard rules for every worker

These are enforced in worker code and covered by tests, not just documented.

- **Never read another tool's credentials:** Claude's Keychain item or `CLAUDE_CODE_OAUTH_TOKEN`,
  `~/.gemini/jetski-standalone-oauth-token` or any `~/.gemini/**` auth state, `~/.grok/auth.json`. The user runs every
  login (`claude`, `agy`, `grok login`) themselves, including on a remote box.
- **Claude subscription workers:** strip `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN` and `ANTHROPIC_BASE_URL` from the
  child environment; never pass `--bare`; always pass an explicit `--model`, never `fable` or `best` (in `-p` mode a
  Fable request bills usage credits without asking). On untrusted repos add `--strict-mcp-config` and
  `--setting-sources user`.
- **Antigravity:** run only the unmodified `agy` with whole agentic tasks; never use it as a tool-less completion proxy.
- **Grok:** never set `XAI_API_KEY` for the CLI worker; never trigger `grok import` or `/import-claude`.
- **No pooling of accounts or logins.** Capacity is pooled only by the scheduler choosing which CLI gets the next task.

## Terms-of-service snapshot

Every page below was read on **2026-12-05**. Re-read them before changing a worker adapter, and update this table.

| Provider | Source | What it allows / forbids | Note |
|---|---|---|---|
| Anthropic | [code.claude.com legal and compliance](https://code.claude.com/docs/en/legal-and-compliance) | Allows the user's own subscription in the unmodified binary; forbids third parties collecting, storing or intermediating claude.ai tokens or routing requests through them | Consumer terms page showed "Effective Oct 8, 2025"; newer version not confirmed |
| Google | [Antigravity FAQ](https://antigravity.google/docs/faq) | Allows unmodified `agy` as a tool or subagent of another harness, headless or via ACP; forbids OAuth tokens outside the runtime, raw-model-proxy use and pooling entitlements | Reversed staff forum answers of 2026-11-23 around 2026-12-01; changed twice in two weeks |
| xAI | [Grok Build headless scripting](https://docs.grok.com/build/cli/headless-scripting) | Documents scripted headless and ACP use with the cached login | Consumer terms returned 403 to automated fetch: **unverified** |
| Ollama | [ollama.com/pricing](https://ollama.com/pricing), [2026-08-31 pricing post](https://ollama.com/blog/transparent-pricing) | Per-token billing, zero data retention, no training on prompts | Key-based; key lives in the Keychain |

## Facts to verify before the milestone that needs them

- S0b: real `grok --help`, `grok models` and one `grok -p --output-format streaming-json` run (Grok Build is not
  installed; it switched to Cursor's harness on 2026-11-30).
- S0b: `agy` past 1.5.6, `agy models`, one stream-json run, the quota-error text, and whether empty output without a
  TTY (reported bug #76) still happens.
- S2: whether Claude's `rate_limit_event` names its window; `-p` exit code and text at a hard limit; Ollama's HTTP
  status when credit runs out and whether Pro overage auto-charges.
- S6: Ollama `think` at top level vs in `options`.
- S8: Claude's `updatedToolOutput` shape for Read; whether Grok honours `hookSpecificOutput` rewrites.
