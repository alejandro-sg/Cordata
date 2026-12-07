# Shunt + multi-provider orchestrator

> **The shunt is removed** (S5–S8, decisions 7 and 8). Measured on real runs, the shunt saved nothing (workers read slices with offset and limit, and the hook allowed every read). The pools, signal parsers, worker guards, floor and relay below stay.

Branch `exp/shunt-orchestrator`. As reviewed on 2026-12-05, `HEAD` is `3ad47ab` (`docs(s0)`), its parent is `f909b3a` (`harness-rfc/agy-next`), and `git merge-base HEAD f909b3a` is `f909b3a`. Decision 1 is done. Do not run `git branch -f`. `main` stays where it is.

Goal: one scheduler that knows which quota pool each step should drain, a shunt that keeps bulk reads and boilerplate out of subscription contexts, and a supervisor floor in the existing terminal. The scheduler, the wave executor, the quota ledger, the sandbox, and the attention queue already exist. This plan adds pool rows and signal parsers, a Grok dialect, and one deny-only shunt binary. It does not add a second scheduler, event model, attention queue, or eval runner.

Every commit on this branch names the milestone it serves. Vendor pages below were read on 2026-12-05. Re-read the page before changing the adapter that depends on it.

## What the scheduler already is

A step has a role. A checked-in catalog maps that role to candidate models, each tagged with a pool id. `LearnedDispatcher` ranks those candidates with the existing score, `Q̂ − λ·cost − μ·QuotaScarcity`, where scarcity is `QuotaLedger::pool_pct` (`crates/cordata-orchestrator/src/dispatch.rs`). `shadow` records the learned order and returns the default. `harness-routing` keeps a step in its category unless `fallbacks` lists the move, and an empty set asks the person. `fail_open` stays false. The executor builds waves of pending steps whose `owns` sets are pairwise disjoint, caps parallelism, and isolates a multi-step wave in `isolation-cow`. Workers are `Dialect` + `LineParser` behind one `CliWorker`. Events stay `WorkerEvent { event_type: String, payload: Value }`. A Grok worker is a new dialect file, not a new engine.

Do not multiply cost by scarcity. That subtracts `pool_pct` twice. Do not change the formula until the ledger returns real percentages and a test shows `pool_pct` is the wrong scarcity signal. Do not add a review-direction gate and do not add best-of-N in this plan. If best-of-N is built later, it is an executor mode: N candidates, N ≤ 3, tests run by the orchestrator.

`QuotaLedger` already stores a unit (`usd`, `tokens`, or `requests`), one window, an optional weekly cap, `limited_until`, and `resets_at`, plus a free-form `provider_quota` object (`crates/harness-orchestra/src/quota.rs`). The six pools are rows in `default_pools` (`apps/cordata-quota/src/lib.rs`) and parsers into that object. Today's `ollama_cloud` row is 600 requests per hour. That number is not on Ollama's current pricing page. Replace the meter. Do not invent a remaining percentage for a pool whose signal does not carry one. An unknown scarcity stays unknown. `limited_until` is set only from a reset the signal actually reported.

The native engine already outlines a file over 1,200 lines when `read_file` is called without `offset` and `limit` (`crates/harness-tools/src/builtin.rs`). That outline stays; the shunt that denied oversized reads inside `claude`, `agy` and `grok` is removed.

## Pools

Four paid plans, six meters. Prices and windows below are the vendor pages fetched 2026-12-05. Independent benchmark columns from the earlier draft are omitted. They were not re-fetched.

| Pool | Plan | Meter | Remaining-quota signal the parser may use |
|---|---|---|---|
| Claude Pro | Claude Pro, $20/month, or $17/month when $200 is billed annually | Session starts at the first message and resets in full five hours later, plus a weekly cap at a fixed account time. Shared with claude.ai, Claude Desktop, mobile, and Claude Code. Opus-family and Sonnet-family caps can block one family while the other still works. Anthropic calls the five-hour limit rolling. Implement the session mechanics above. Ultra, for a verified account, has no five-hour limit. | `rateLimitType` and `unifiedWindows` when the CLI sends them (`five_hour`, `seven_day`, `seven_day_opus`, `seven_day_sonnet`, `overage`). The TypeScript `SDKRateLimitEvent` does not name the window. Status-line `rate_limits.*.used_percentage` is a separate channel. A missing window stays unknown. `api_retry` with `error: "rate_limit"` is not plan exhaustion. |
| agy Gemini | Google AI Pro, $19.99/month (US) | Paid Pro and Ultra: refresh every five hours until a weekly cap. Neon, Carbon, and Hydrogen share this quota. Free, Google AI Plus, and Pro trials are not given the five-hour sentence. Google One's 5x and 20x figures are Gemini-app limits. Do not copy them onto Antigravity. | `agy usage --output-format json` or `agy -p "/usage" --output-format json` (CLI 1.5.22+). This machine is on 1.5.25. Field names come from an S0b fixture. A quota error is the fallback when a turn hits the cap, not the only read. |
| agy Claude | Same Google AI plan | Separate five-hour and weekly group, still labeled "Claude and GPT" by `/usage`. The models page lists Claude Sonnet 5.5 and Opus 5.5 for paid non-trial Pro, Ultra, and Enterprise. It lists no GPT model. Do not create a GPT pool. | Same `agy usage` document, the Claude group. Claude CLI slugs were not in the fetched headless examples. S0b `agy models` supplies them. |
| X Subscription | Open decision 5 | Weekly pool shared across eligible Grok and Cursor surfaces. Size unpublished. Plus includes the agent at medium effort, Fast off, Grok 4.7 at 256k, and no own API keys. Premium is 4× Plus. | None published as JSON. `usage` and `total_cost_usd` in `grok -p` are that run's tokens and cost. Pool and OAuth paths often omit cost. Absence is unreported, never zero and never "pool full." Remaining usage is the dashboard. Its JSON shape was not captured. |
| Ollama credit | Ollama Pro, $20/month ($200/year) | $60 of monthly per-token credit on the current plan, concurrency 3 with queueing, no five-hour or weekly window, no rollover. A legacy Pro account that has not switched still returns session and weekly percents. | `GET https://ollama.com/api/balance` with `Authorization: Bearer`. Current shape: `included.balance_usd`, `included.allowance_usd`, `included.period`. Legacy shape: `session` and `weekly` `remaining_percent`. A parser that reads only `balance_usd` mis-reads a legacy account. `GET https://ollama.com/api/usage` is spend history, not the balance route, and not `docs.ollama.com/api/usage` (that page is per-response counters). |
| Keyed API | None until decision 10 | Per request, prepaid console credits. `grok-4.3` and `grok-4.20-0309-*` are on this meter and are not in the weekly pool. | `usage.cost_in_usd_ticks` (1 USD = 10^10 ticks) plus token counts. No remaining-subscription field. |

Overage (Claude usage credits, Antigravity AI credits, xAI additional-usage credits, Ollama past the included $60) stays closed unless the user sets a monthly cap. The default cap is 0. That is Cordata refusing to send. It is not a documented Ollama, Anthropic, or xAI refusal, and it is not a statement that a card will not be charged. Ollama's published line is that included credit is used first and purchased credit is drawn next, and that after the included amount "you can keep going at the same per-token rate." No current page states the `/api/chat` status when both balances are zero.

## Decisions

| # | Decision | Status |
|---|---|---|
| 1 | Base is `f909b3a`, not a fast-forward of `main` | **Decided 2026-12-05.** Done. `main` unchanged. Do not move the branch pointer. |
| 2 | Uncommitted native-app work that was on `agy-next` | **Decided 2026-12-05.** Parked on `park/app-wall-approvals` (`e972093`), not built and not tested. This review did not check that branch out. No milestone reads `record.rs` or `approvals.rs` from it. |
| 3 | Does Cordata's own chat client (`acp-tui`) survive a TUI change? | **Decided 2026-12-06.** Yes. The chat entrypoint and the scrollback stay. The supervisor is the floor overlay (F2) in that client. |
| 4 | Do `remote-ec2` and `remote-ssh` stay? | **Decided 2026-12-06.** Yes. `sandbox-linux` stays too: it is the Linux sandbox, and deleting it makes the Linux build fail closed (`crates/harness/src/native/mod.rs`). `harness-egress` and `harness-notify` stay. |
| 5 | Grok tier: Plus $8, Premium $30, or an existing SuperGrok plan | **Decided 2026-12-06.** Route as Plus: effort medium, 256k, Fast off, no customer API key. An existing SuperGrok login may still run. The dialect must not request high, xhigh, Fast, or 500k. Does not block fixture capture. |
| 6 | Monthly cap for every overage path | **Decided 2026-12-06.** 0. A client stop. The floor says so. |
| 7 | May shunted file contents leave the machine for Ollama Cloud, per repository, or local-only? | **Removed 2026-12-07: measured on real runs, the shunt saved nothing (workers read slices with offset and limit, and the hook allowed every read).** |
| 8 | Answer-accuracy threshold that turns the shunt on by default | **Removed 2026-12-07: measured on real runs, the shunt saved nothing (workers read slices with offset and limit, and the hook allowed every read).** |
| 9 | Enable the Ollama-backed `claude` pool (`ANTHROPIC_BASE_URL`) | **Decided 2026-12-06.** Off. |
| 10 | `XAI_API_KEY` in the Keychain as a keyed Grok HTTP backend, separate from the `grok` CLI worker | **Decided 2026-12-06.** No. The Grok strip stays unreported. |
| 11 | Relay context from an interactive `claude` session | **Decided 2026-12-06.** Cordata reads only the `transcript_path` Claude passes to the status line, and only when that file is under `~/.claude/projects/` and named for the session. Extraction is deterministic (no model): your prompts, the latest todo list or plan, failed commands, the last reply. Never `api-request`, `account`, or any auth line. |
| 12 | Relay surface | **Decided 2026-12-06.** `cordata relay` (CLI) plus the floor. The app dock calls the same CLI later. |
| 13 | Relay trigger | **Decided 2026-12-06.** Notify only: 80 % says the relay is ready, 95 % says it again. The person runs it. Claude is never stopped by Cordata. |
| 14 | Claude status line | **Decided 2026-12-06.** `cordata relay install` may set `statusLine` in `~/.claude/settings.json` after showing the change, and chains the command that was there (or `--chain CMD`), so another plugin's badge stays. |

## Catalog

Encode this as data loaded by the existing roster and pool code. Do not add a crate for it. Drop stale Pro rows: `gemini-3.8-flash-medium`, `gpt-oss-120b-medium`, `gemini-4-argon-high` (Enterprise-only or absent on the models page; the December 1 recap was not re-fetched), and `qwen3-coder:480b` (absent from the Ollama pricing table; whether a library URL still exists was not checked). `fable` stays out of subscription defaults. An explicit user opt-in may allow it, default off, because on Pro it bills usage credits.

Claude API list prices, 1M context, fetched 2026-12-05. These are a cost signal, not the Pro allowance. Haiku 5.5 is $0.10 / $0.50 per million at the floor and $0.50 / $2.50 when the prompt exceeds 100,000 tokens. Opus 5.5 is $4 / $20. Sonnet 5.5 is $2 / $10. Fable 5.2 is $8 / $40. Pro includes Opus, Sonnet, and Haiku. Pro's default model is Opus 5.5.

Antigravity CLI slugs are effort-suffixed: `gemini-4-neon-{xhigh,high,medium,low}`, `gemini-4-carbon-{high,medium,low}`, `gemini-4-hydrogen-{xhigh,high,medium,low}`. Neon context in Antigravity is up to 512K tokens. Carbon and Hydrogen context lengths were not re-fetched. `gemini-pro-orchestrator-neon` and `gemini-pro-orchestrator` draw the Gemini group. Their internal fan-out is not metered per step, so one call is one Gemini-group charge of unknown split. API list prices for Gemini were not re-fetched. Leave them out of the data file until they are.

Grok 4.7 API price below 200k prompt tokens is $2 / $0.50 cached / $6 per million, and doubles at or above 200k. That API window is 500k. The Plus CLI window for Grok 4.7 is 256k. Composer 2.5 additional-usage rates are $0.50 / $0.20 cached / $2.50. Fast is 2× the standard token rates. The API page says long-context Fast is 1.5×. A Build-page footnote says 3×. Do not route Fast until that disagreement is resolved. Fast is not on the public API. Keyed `grok-4.3` and `grok-4.20-0309-*` are $1.25 / $0.20 cached / $2.50 under 200k, double at or above 200k, 1M context, decision 10 only.

Ollama prices are USD per million tokens, input / cached input / output, from the pricing page fetched 2026-12-05. Cached input is exactly 2% of input on `mimo-v2.6-flash` and `deepseek-v4.1-flash`. It is 20% on `glm-5.3-flash`. Do not apply 2% to every row.

| Model | Price | Context |
|---|---|---|
| mimo-v2.6-flash | 0.14 / 0.0028 / 0.28 | 1M |
| deepseek-v4.1-flash | 0.30 / 0.006 / 1.20; off-peak half | 1M |
| glm-5.3-flash | 0.15 / 0.03 / 0.50 | 1M. Thinking always on. Library names levels low, high, max. |
| mimo-v2.6-pro | 0.435 / 0.0036 / 0.87 | 1M |
| inkling-2-small | 0.30 / 0.03 / 1.00 | 1M |
| ergo | 1.10 / 0.033 / 3.30 | 1M in, 128K out |
| glm-5.4 | 1.40 / 0.26 / 4.40 | 1M in, 128K out |
| kimi-k3.1-pro | 2.00 / 0.20 / 10.00 | 1M |
| kimi-k2.7-code | 0.95 / 0.19 / 4.00 | 256K |
| beam | 0.125 / 0.015 / 0.40 | 1M |
| gpt-oss:120b / :20b | 0.15 / 0.014 / 0.60 and 0.07 / 0.035 / 0.30 | 128K each |
| clef | 0.24 input only | `clef:cloud` 64K. Local `clef:latest` 256K. Paid plan or purchased credit. |
| nemotron-3-super | 0.015 / 0.015 / 0.60 | `nemotron-3-super:cloud` is 256K. Cached input equals input. |

Off-peak is outside 12:00–18:00 UTC on weekdays and all day on weekends, and only `deepseek-v4.1-flash` and `deepseek-v4-pro` have those rows. `think` is a top-level field beside `options`, with values `true`, `false`, `null`, or a string that `/api/show` lists. Do not send `options.think`. A model that cannot disable thinking uses its lowest level. The docs do not say that response is an error and do not say it is silent. Cloud structured outputs are unsupported on the capability page. `glm-5.4`'s readme says the opposite. Follow the capability page and validate JSON in Cordata. Native `/api/chat` returns `prompt_eval_count`, `prompt_eval_cached_count`, and `eval_count`. Whether `harness-providers` already exposes them is unchecked. Read that code before adding a second HTTP client. The cloud API does not support built-in web search through `/v1/responses`, and the Anthropic-compatible endpoint does not support `cache_control`.

Default role map, as routing policy, with no benchmark numbers attached: planner is Opus 5.5 on Claude Pro, then Opus inside `agy` on the Claude group, then Neon on the Gemini group. Implementer is Sonnet 5.5 or Neon. Cheap scoped work is Hydrogen or `deepseek-v4.1-flash`. Bulk read and boilerplate go through the shunt, on Ollama Cloud (decision 7). Web search on the Grok CLI is a flag the dialect can turn off with `--disable-web-search`. Do not cite Artificial Analysis figures until they are re-fetched.

## The shunt

Removed 2026-12-07: measured on real runs, the shunt saved nothing (workers read slices with offset and limit, and the hook allowed every read). `crates/shunt-core`, `apps/cordata-shunt`, `apps/cordata-shunt-mcp`, `bench/shunt.json`, the `shunt.*` settings and the floor's SHUNT strip are gone; the file `outline` moved to `crates/harness-tools/src/outline.rs`.

## Workers

Keep the existing environment allowlist and `env_clear`. Do not add a second scrubber. `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, and `ANTHROPIC_BASE_URL` stay off the subscription worker. `extra_env` is the only way a name gets back in, and S12 is the only worker allowed to use it for those three.

Unsetting the three variables in the parent is not sufficient. A settings-file `env` block replaces the inherited value in most sessions, and untrusted `claude -p` loads project settings unless `--setting-sources` excludes `project`. For an untrusted repo the subscription worker passes `--setting-sources user` and `--strict-mcp-config` with an explicit `--mcp-config`. Either flag alone leaves a hole. User settings, including the user's own hooks and `env` block, still load. That residual is real. `--bare` is refused on a subscription worker: bare mode does not use the subscription login, and the project's `env` block still applies under it. The docs also say `--bare` is expected to become the default for `-p` later. A subscription worker must keep an explicit non-bare invocation when that happens.

Pass an explicit `--model` of `opus`, `sonnet`, `haiku`, or a full included id, so a saved Fable default or `ANTHROPIC_MODEL` cannot bill usage credits. The CLI does have a default (Opus 5.5 on Pro). The flag is a guard, not a fix for a missing default. Reject `fable` on subscription workers unless the user opts in. Reject `best` when the installed Claude Code is older than v2.1.321, where `best` resolved to Fable. On v2.1.321 and later, `best` is Opus and is included. When the version cannot be read, reject `best`.

`worker-cli/src/grok.rs` implements `Dialect` and `LineParser` for the headless JSON the S0b fixture actually contains. Ignore unknown event types. When it runs, it requests Plus levers only (decision 5): effort medium, context 256k, Fast off, no customer API key. Documented flags the dialect may pass: `--max-turns`, `--no-subagents`, `--disable-web-search`, `--sandbox`, `--allow`, `--deny`, `--no-auto-update`. `--prompt-file` is not a requirement until `--help` shows it. Never set `XAI_API_KEY` on this worker. An active session token outranks that variable. A worker without a session, or the ACP sample's preference for the key when the variable is set, bills console credits (`api.x.ai`) instead of the weekly pool (`cli-chat-proxy.grok.com`). Never read `~/.grok/auth.json`. Never run `grok import` (that imports Claude Code sessions) or `/import-claude` (that imports permissions, environment, MCP servers, and hooks).

Antigravity workers run the unmodified `agy` the user installed. Do not read OAuth tokens, do not modify the runtime, do not use `agy` as a raw model proxy for an external completion loop, and do not pool entitlements. Headless `agy -p` and `agy acp` are permitted interfaces, including calling `agy` as a tool or subagent. The FAQ does not require "whole agentic tasks" and does not ban a prompt that uses no tools. "Raw model proxy" is undefined. A short tool-less prompt is not labeled here. Spawning unmodified `agy -p` for a task is inside the allow-list. Lifting the token, or stripping the agent and forwarding bare completions to an outside loop, is inside the ban. Quota reads go through `agy usage`, not an internal HTTP API. Unknown `--model` exits non-zero. Since v1.5.7, unset `agentMode` makes `agy -p` use `auto` where that mode exists.

S12, only if decision 9 is turned on, is a separate worker family. Its own child environment sets `ANTHROPIC_BASE_URL=https://ollama.com`, `ANTHROPIC_AUTH_TOKEN` to the Ollama key, and `ANTHROPIC_API_KEY` empty. The base URL alone leaves the Claude subscription as the billed credential and would send that credential to Ollama. Do not set `CLAUDE_CODE_OAUTH_TOKEN` in that child. Do not weaken the subscription worker's allowlist to build this. Anthropic documents the gateway variable and calls routing Claude Code to non-Claude models unsupported. The legal page forbids third parties to route requests through Claude subscription credentials. It does not, in the pages fetched, forbid this triple. The pool stays off by default. It loses `cache_control` and hosted web search is not fully supported on Ollama's integration page.

## Hard rules

Status 2026-12-06: S1, S4 done; S2 done for Claude (stream windows), Antigravity (`agy usage`) and Ollama (both balance shapes), Grok stays unreported; S0b done for agy; for Grok 2.0.13 the hook facts come from the docs embedded in its binary (hooks in `.grok/hooks/*.json` or `~/.grok/hooks/*.json`, Claude-shaped; `Read`/`Bash` matchers alias `read_file`/`run_terminal_cmd`; `permissionDecision` is read; Claude's settings hooks load too; project hooks wait for folder trust). S5 done, then removed 2026-12-07 with the shunt: the 34 Spotify cases were ported (only `head -100` differs, on purpose), and a line cap shrinks the bytes judged. S6 done: `cordata-shunt hook|mcp|install|ledger`; live `bulk_read` on Ollama Cloud answered a planted fact right, with provider-reported tokens in the ledger. S10 shows the shunt: the floor's SHUNT strip (hooks per host, `.mcp.json`, workers, backend model, blocked / answered / Ollama tokens / tokens kept out, latest entries, a flash when it moves) from `cordata status --json`'s `shunt` section. `cordata shunt install --host claude` writes the hook and the project's `.mcp.json`; grok runs Claude's project hook and reads that `.mcp.json`, so one install covers both (live check: grok was blocked, called `bulk_read`, answered right). S7 done: `bench/shunt.json` (10 tasks, worker tokens counted apart from subscription tokens avoided, estimated). S8 done: `install` for Claude and Grok (Antigravity's path still unconfirmed, `--print` only), golden documents, and orchestrated Claude gets `cordata_shunt` in `--mcp-config` only when `shunt.enabled` is set (default off). The deny hook rides along in `--settings` (`--setting-sources user` keeps project hooks out, so without it no worker big read ever reached the shunt; live check: haiku's `Read` of a 3,000-line file was denied with the `bulk_read` call shape). A confined worker cannot write `~/.cordata`, so its hook and MCP server append to a per-call spool named in `CORDATA_SHUNT_LEDGER`, which the runner folds into the ledger after the call. Live grok check 2026-12-06 (grok 2.0.13, headless `--trust` in a scratch repo): `read_file` of a 3,400-line file was denied, grok surfaced the reason to the model, which then read it with offset and limit; the ledger recorded the deny. Grok's stream shows the reason cut to its first 271 characters plus `[+N chars]`; whether the model gets the outline after that is not verified. S3 not started; S10 is the interactive floor, fed by `cordata status --json --live`, which runs the user's own `agy usage` and reads the Ollama balance with Cordata's Keychain key (sent to `curl` on stdin, never argv). The environment allowlist is enforced today. The Claude subscription checks from S4 (`--setting-sources user`, explicit `--mcp-config`, no `--bare`, `fable` refused without opt-in, `best` refused when the version is old or unknown) are in `worker-cli`. The Grok dialect (S3) and the Ollama-backed Claude worker (S12) are not built. S12 stays off (decision 9).

- Cordata reads its own Keychain items through `CredentialSource` (`cordata-anthropic-api-key`, `cordata-ollama-api-key`). It does not read Claude Code's OAuth item, `CLAUDE_CODE_OAUTH_TOKEN`, `~/.gemini/**` auth state, or `~/.grok/auth.json`. The user runs `claude`, `agy`, and `grok login` themselves. The guard does not currently refuse those paths. The tests added here refuse them.
- Claude subscription workers follow the worker section above: the three variables stay unset, project `env` is excluded on untrusted repos, `--bare` is refused, `fable` is refused without opt-in, and `best` is refused when the version is old or unknown.
- Antigravity follows the worker section above.
- The Grok CLI worker never has `XAI_API_KEY` set and never runs `grok import` or `/import-claude`.
- Account pooling is a prohibition on reading or copying auth files, on setting another person's credential, and on rotating logins. The scheduler chooses among the CLIs the user has already logged into. No test can prove the user has only one login. Do not write a test that pretends to.

## Terms snapshot

Re-read these before changing a worker adapter, and update the table.

| Provider | Source | What the page supports | Note |
|---|---|---|---|
| Anthropic | [Legal and compliance](https://code.claude.com/docs/en/legal-and-compliance) | An end user may sign in to the unmodified `claude` binary with their own subscription, including where a platform hosts that binary. Third parties may not offer Claude.ai login, route requests through Free, Pro, Max, or Ultra credentials, or collect, store, or intermediate those credentials. | Consumer Terms page fetched 2026-12-05 shows "Effective Oct 8, 2025." The version-history control was not expanded. The Acceptable Use Policy was not fetched. Advertised limits assume ordinary individual use. That sentence is not quantified. |
| Anthropic | [LLM gateways](https://code.claude.com/docs/en/llm-gateway) | A gateway credential replaces the subscription login. `ANTHROPIC_BASE_URL` alone does not. Routing Claude Code to non-Claude models is unsupported. | This is the constraint on decision 9. It is not a fetched sentence that says the triple is prohibited. |
| Google | [FAQ](https://antigravity.google/docs/faq), [Terms §6](https://antigravity.google/terms/) | Unmodified `agy` may be wrapped via ACP, called as a tool or subagent, or run headless. OAuth outside the runtime, modifying or bypassing the runtime, raw-model-proxy use, and pooling or reselling entitlements are forbidden. | One restrictive-to-permissive change, in the terms around 30 Nov 2026 and in the FAQ by the 5 Dec fetch. "Staff answers of 23 Nov" does not match the post in hand, which is a user. A second change in the following two weeks was not found. |
| xAI | [Headless scripting](https://docs.grok.com/build/cli/headless-scripting), [overview](https://docs.grok.com/build/overview) | Product docs say to run `grok` headlessly in scripts or bots, and over ACP, with the cached login. | Consumer terms and the acceptable-use page returned HTTP 403 on 2026-12-06. The legal automation clause is unread. Product docs are not that clause. |
| Ollama | [Pricing](https://ollama.com/pricing), [privacy](https://ollama.com/privacy), [terms](https://ollama.com/terms) | Per-token billing on the current Pro plan. Cloud prompts are processed to provide the service and are not used for training. | "Minimize retention" and "never logged" are both Ollama's text and are not the same sentence. Usage metadata is kept. The key stays in the Keychain. |

## Supervisor

`cordata` with no arguments stays a chat session in the terminal scrollback. The floor is an overlay on the same alternate-screen path as the board: F2, and the palette entry `floor`. It draws the existing attention ranks (NeedsApproval, Blocked, PlanAwaits, Escalated, DoneUnseen, Working, Idle) and the pool rows from `cordata status --json`. A pool with no limit is unreported, except `ollama_local`, which has no cap. The gauge uses the ledger percentage only when a limit exists. A stored `0` with no limit is not drawn as an empty or full pool. Grok stays unreported until a remaining-pool signal exists. The policy lines on the floor are decisions 5 through 10.

Do not add a second queue. Do not switch `cordata` with no arguments off the chat session. Do not move the chat onto the alternate screen. The README keeps output in the terminal scrollback. `acp-tui` imports `app`, `commands`, `extras`, `menu`, `settings`, `shell`, and also `runs`, `view`, `key`, and `overlay`. The floor adds one overlay kind. Do not delete `cordata-view`. Do not delete the GPUI app, `cordata-evolve`, `cordata-floorplan`, `remote-ec2`, `remote-ssh`, or `sandbox-linux` in this plan. Deleting `cordata-evolve` would reverse harness milestone M6c. `ARCHITECTURE.md` says `cordata remote init` is not built. `docs/orchestrator.md` and `apps/cordata-run/src/remote.rs` describe it as built. The architecture page is the stale one. That is not a reason to delete the remote lane.

## Relay

Orchestrated runs already hand a step to another pool (`handoff.rs`). The relay covers the session a person types into: `claude` by hand. Claude Pro has no read-on-demand signal, so the status line is the meter.

- `cordata relay statusline` is Claude's `statusLine` command. Each run reads the stdin document, records `rate_limits.five_hour` / `seven_day` (`used_percentage` 0–100, `resets_at` epoch seconds) as `claude_code` signals, keeps a session file (`<home>/relay/sessions/<id>.json`: cwd, transcript path, HEAD at the first sample, model), runs the chained command with the same stdin, and prints its output plus one segment (`5h 72% ~38m`). It reads no auth and calls no model. `rate_limits` appears only for subscribers and only after the first response; a missing window stays missing.
- Forecast: a least-squares line through the current window's samples (same `resets_at`, newest hour, at least two minutes apart). No slope, no forecast. A limit after the reset is "resets first".
- Notify: once per window and reset at 80 % and at 95 % (decision 13), through `harness-notify`.
- `cordata relay [--to agy-claude|agy-gemini|grok] [--print] [--note TEXT]` builds a `HandoffPacket` (`reason: quota_soft_limit_reached`, `from_worker: claude_code`) from the session file, `git diff` against the recorded HEAD, and the transcript extract (decision 11), renders it inside the existing untrusted fence, and replaces itself with `agy -i <brief> --model <slug>` or `grok <brief>` in the same terminal. Target order: `antigravity_claude` (same model family), `antigravity`, `grok_build`, skipping a pool at its hard line or limited. The Grok target passes no effort, Fast, or context flag (decision 5).
- Targets are data: the three above are built in, and `relay.targets` in `~/.cordata/settings.json` (user file only, like `orchestrator.*`) adds or overrides one as `name: {binary, args, pool?}`; `args` must hold `{brief}`, which becomes one argv element (no shell), and `binary` is a PATH name or an absolute executable. `--to NAME` accepts any of them. Example in `docs/settings.md`.

## Milestones

Live CLI checks skip when the binary is absent. `cargo test` stays offline, with no model and no key. Each milestone also keeps `make verify`, `bash scripts/check-layers.sh`, `bash scripts/check-file-sizes.sh`, and `bash scripts/check-no-ambient-env.sh` green.

There is no S0 re-point. There is no S9 router rewrite, no S10a queue, no S10b entrypoint change, and no S11 deletion. Those were the milestones that built a second scheduler, a second queue, or a cut that includes the Linux sandbox.

| ID | Task | Guardrails | Definition of done |
|---|---|---|---|
| S0 | Done. This file is the plan. The branch already contains `f909b3a`. | Do not rewrite `main`. Do not force the branch pointer. Do not edit the parked app branch. | `git merge-base --is-ancestor f909b3a HEAD` |
| S0b | Scrubbed fixtures: `grok --help`, `grok models`, and one `grok -p` stream once `grok` is on `PATH` (it is not, on this machine). `agy models`, one stream-json run, `agy usage --output-format json`, and a quota-error envelope if one is captured without spending a window on purpose. Record the Grok tier for decision 5. | The user runs every login. Cordata reads no auth file. Fixtures contain no ids, tokens, or account fields. | `cargo test -p worker-cli --test fixtures_present` parses each captured file. The Grok case skips while `grok` is absent. S3 and the Grok and agy parsers do not merge before their fixture exists. |
| S1 | Replace `ollama_cloud`'s 600-request window with monthly dollars and a concurrency cap of 3. Add a Grok pool row whose scarcity stays unknown. Split Antigravity into the Gemini group and the Claude group, membership from the models page plus the S0b slug list, with no GPT row. Drop the stale roster slugs. Load the catalog table as data in the existing crates. `fable` requires opt-in. | No new crate. No network in tests. No invented remaining percentages. No Antigravity 5x/20x. Enterprise-only slugs are not Pro rows. | `cargo test -p cordata-quota -p cordata-run` |
| S2 | Parsers into `UsageOutcome.provider_quota` and `limited_until`. Claude: `rateLimitType` / `unifiedWindows` / status-line percentages; ignore `api_retry` rate limits; a missing window stays missing. agy: the S0b usage JSON, with the changelog's human-readable limit sentences only as the error fallback. Grok: per-run tokens; missing `total_cost_usd` stored as unreported. Ollama: both balance shapes. Balance-endpoint 429 means 10 requests per minute on that route, not empty credit. | No scraping of `~/.claude`, `~/.gemini`, or `~/.grok`. Claude's `-p` exit code is not part of the parser. | `cargo test -p cordata-quota -p harness-orchestra` |
| S3 | `worker-cli/src/grok.rs` dialect and line parser from the S0b fixture. Register family `grok_build`. | After S0b. Never set `XAI_API_KEY`. Never read `auth.json`. Never run `grok import` or `/import-claude`. | `cargo test -p worker-cli grok` |
| S4 | Subscription Claude and agy guards in the existing dialects: refuse `--bare`; pass an explicit included `--model`; reject `fable` without opt-in; reject `best` when the version is below 2.1.321 or unknown; on untrusted repos pass `--setting-sources user` and `--strict-mcp-config` with an explicit mcp config. agy slug check uses the S0b model list. | Do not add a second env scrubber. Do not drop subscription login. Tests use fixtures. | `cargo test -p worker-cli && bash scripts/check-no-ambient-env.sh` |
| S5 | Removed 2026-12-07: measured on real runs, the shunt saved nothing (workers read slices with offset and limit, and the hook allowed every read). | | |
| S6 | Removed 2026-12-07: measured on real runs, the shunt saved nothing (workers read slices with offset and limit, and the hook allowed every read). | | |
| S7 | Removed 2026-12-07: measured on real runs, the shunt saved nothing (workers read slices with offset and limit, and the hook allowed every read). | | |
| S8 | Removed 2026-12-07: measured on real runs, the shunt saved nothing (workers read slices with offset and limit, and the hook allowed every read). | | |
| S10 | The floor overlay in `acp-tui`: attention ranks and pool meters. A pool with no limit draws as unreported (`ollama_local` draws as no cap). | After S1. Does not change the no-args entrypoint or the scrollback. One new overlay kind. No new queue type. | `cargo test -p acp-tui -p cordata-view` |
| S13 | Relay: `cordata relay statusline`, `install`, the forecast, the notifications, and `cordata relay` (decisions 11–14). The floor shows time to limit per window. | Notify only. Transcript path checked against `~/.claude/projects/<slug>/<session>.jsonl`. Deterministic extract, scrubbed and fenced. No auth file read. No model call in the status line. Under 1,200 lines per file. | `cargo test -p cordata-run relay && cargo test -p cordata-quota` |
| S12 | Optional `claude_ollama` worker family with the credential triple in that child only. | After S4. Stays off: decision 9 is off. Never the subscription worker's environment. | `cargo test -p worker-cli claude_ollama_env_isolated` |

Order: S1 can start now. S4 can start now for the Claude guards. S0b before S3, before the agy and Grok parsers in S2, and before agy slug validation. The Claude parser in S2 can use the published Python types and the labeled GitHub captures, and must tolerate a missing window. S10 after S1. S12 after S4. The shunt lane (S5–S8) is removed. The TUI lane waits on neither to be useful, and it does not block them.

## Facts still to verify

Do not fill these in from memory. A milestone that needs one of them waits on the fixture or stays disabled.

Blocks a parser, an install path, or a default-on switch:

- `grok` is not on `PATH`. No `--help`, `models`, or `-p` stdout was captured. The repo headless guide and the short docs.grok.com page do not describe the same JSON. Which one the post-30-Nov binary emits is unverified, including whether a subscription run omits `total_cost_usd`.
- Which hook JSON that binary honors. The short page documents top-level `decision` and fail-open. The repo guide documents `hookSpecificOutput`, `updatedInput`, and PostToolUse `updatedToolOutput`.
- Whether a Grok or Antigravity PreToolUse `reason` is inserted into the model context.
- One agy stream-json fixture, and the headless JSON for a consumer five-hour refusal. Changelog sentences are not that envelope. Captured 2026-12-06 on agy 1.5.25: `agy usage --output-format json` (`command.data.groups[].buckets[]` with `window` `5h`/`weekly`, `remaining_fraction`, `reset_time`; an unused group reports `1970-01-01T00:00:00Z`, read as no reset) and `agy models` (Claude slugs `claude-{opus,sonnet}-5-5-{low,medium,high}`, no GPT). Both are in `apps/cordata-quota/tests/fixtures/`.
- How the CLI reports a Pro trial versus paid Pro. Trials are not given the five-hour sentence.
- The numeric exit code of `claude -p` at a hard session or weekly limit, and whether the stream-json result is the interactive "You've hit your session limit" string. The open 2.1.334 report that emitted only `seven_day` is unresolved.
- The HTTP status of Ollama `/api/chat` and `/api/generate` when included and purchased balances are both zero, and whether Pro or Max then charges a card, requires a purchased balance, or stops.
- Grok's project MCP config path, and Antigravity's MCP server registration file.
- Claude Read's PostToolUse output object. Required only if a later change proposes `updatedToolOutput`. The deny tier does not need it.
- Whether `harness-providers` already returns `prompt_eval_count`, `prompt_eval_cached_count`, and `eval_count`. Whether `OffloadStore` accepts an arbitrary sidecar.
- `park/app-wall-approvals` was not checked out. Nothing in this plan reads it.
- xAI consumer terms and the acceptable-use policy (HTTP 403). Whether a third party may store a session, run concurrent `grok` processes on one seat, or read `auth.json` is not established. Cordata's refusal to read the file is Cordata's rule.
- The character cap, if any, on Claude's `permissionDecisionReason`. Whether user-settings `env` is among the sessions that keep the inherited shell value.

Leave blank. Do not estimate:

- The X Subscription pool size, the in-pool draw of Grok 4.7 versus Composer, and whether Plus "Grok API access" puts API tokens inside the weekly pool.
- Fast's long-context multiplier (API page 1.5×, Build footnote 3×).
- A SuperGrok close date. The official statement is that new self-serve customers start on The X Subscription and existing plans continue.
- Artificial Analysis indexes, time-per-task, Terminal-Bench, the one-hour subscription prompt-cache TTL, the "Explore runs on Opus" default, Grok subagent concurrency, and how much faster Opus consumes the Pro allowance than Sonnet or Haiku. No official token count for the Pro windows was on the pages read.
- Antigravity API list prices, non-US prices, the relative cost of Neon versus Hydrogen inside the shared quota, and whether the App, IDE, and CLI draw one account pool.
- Ollama's concurrency-queue length, the meaning of "larger pro models," the live `/api/tags` list, whether `options.think` is accepted, `/api/show` thinking values for these models on `https://ollama.com`, and whether the OpenAI-compatible surface omits `prompt_eval_cached_count`.
- Whether a Qwen library URL still exists. The free-plan allowance: the August post and the current pricing page disagree, and this plan does not rely on a free allowance.
- `glm-5.4` structured outputs: the readme and the capability page disagree.
- The Anthropic Acceptable Use Policy, including any 12 Nov 2026 revision, and any later Consumer Terms date hidden in the version-history control.
- A macOS retest of agy issue #76. The issue is closed and changelog 1.0.15 records the Windows fix.
- Whether a short tool-less `agy -p` prompt is the "raw model proxy" the FAQ forbids. The term is undefined.
- Whether Cordata is a "competing product" under Ollama Terms §4. No page reviewed decides it. Ollama documents Claude Code, Codex, and a customer API.
- The Augment orchestrator survey, the XDA writeup, and the Parecode A/B post. They were not re-fetched. This plan does not treat them as findings.

## Corrections log

Checked against `research_notes/Shunt orchestrator plan corrections/` on 2026-12-05. The note named on each row is the one that overturns the earlier text.

| What changed | Note |
|---|---|
| S0's re-point is already done. `HEAD` is `3ad47ab` on top of `f909b3a`. `git branch -f` would drop this file. The branch is not `main` at `4229e23`. | `architecture_review.md` |
| There is no AGENTS.md §2.1. Item 1 does not forbid bash. Item 2 (no key in the environment or a file) is why the answering face is Rust and uses `CredentialSource`. | `architecture_review.md` |
| Spotify's argv ceiling is a script limit at 400000 bytes (120000 on Linux), not a reported crash. Port the 34 hook fixtures. Leave the 17 transport tests. | `architecture_review.md` |
| No new event enum, attention queue, eval runner, or scheduler. `WorkerEvent` is a string plus a payload. The attention ranks and `harness-bench` already exist. Cost is not multiplied by scarcity. | `architecture_review.md` |
| `shunt-core` must be added to `layer_of` and `PLACED` or the layer script does not see it. Modes are TOML. The MCP face is a short loop, not a clone of `peer-bus`. Three host mappers. Deny only. | `architecture_review.md` |
| The TUI renders the existing queue. It does not take over `cordata` with no arguments or the alternate screen while decision 3 is open. `cordata-view` is not deleted. S11's deletions are not milestones. `sandbox-linux` is the Linux sandbox. Deleting `cordata-evolve` would reverse M6c. | `architecture_review.md` |
| The shunt gate is `bench/shunt.json`. `--check bench/baseline.json` stays the token baseline. The "within 5 points" bar has no source. Q6 does not mention the shunt. | `architecture_review.md` |
| "Enforced in worker code" was true of the env allowlist only. Path bans, `--bare`, `fable` / `best`, and account pooling were not in the worker code reviewed. Pooling cannot be proved by a test that only selects a CLI. | `architecture_review.md` |
| Antigravity remaining quota is `agy usage` / `agy -p "/usage"` since 1.5.22. This machine is 1.5.25. Issue #76 is closed. "Update past 1.5.6" is stale. Ultra's 5x and 20x are not Antigravity multiples. No GPT row. | `antigravity_claims.md` |
| The FAQ and Terms §6 allow unmodified headless and subagent use. They do not require whole agentic tasks. The 23 Nov post in hand is a user. One policy change was found, not two. | `antigravity_claims.md` |
| `total_cost_usd` is per-run cost and is often omitted on the subscription path. It is not the remaining weekly bar. Plus is medium effort, Fast off, 256k, and no own API keys. `XAI_API_KEY` does not always outrank the session token. | `grok_claims.md` |
| `grok import` copies sessions. `/import-claude` imports settings. Composer 2.5's price is on the vendor page. Fast is not a blanket 2× pool draw, and the Plus window is not 500k. Decision 5 does not block S0b. | `grok_claims.md` |
| Grok's short hooks page fails open unless the deny is explicit. A Claude-only `hookSpecificOutput` document is unsafe there until S0b. 100 ms is not Grok's timeout. The repo guide does document output replacement. The deny tier still does not use it. | `grok_claims.md` and `architecture_review.md` |
| The cited TypeScript `rate_limit_event` does not name the window. Parse `rateLimitType` / `unifiedWindows`, and do not treat `api_retry` as Pro exhaustion. The five-hour limit is a session that resets in full, not a trailing sum. Opus and Sonnet family caps exist. | `claude_claims.md` |
| `--model` is a guard against a saved Fable default. Pro defaults to Opus 5.5. `best` is Opus on v2.1.321+. `--strict-mcp-config` does not stop project hooks. The 10,000-character cap names `additionalContext`, not `permissionDecisionReason`. Project `env` replaces a scrubbed parent. | `claude_claims.md` |
| S12 must set `ANTHROPIC_AUTH_TOKEN` and empty `ANTHROPIC_API_KEY`. The base URL alone leaves the subscription credential in force. | `claude_claims.md` and `ollama_claims.md` |
| Ollama's cap of 0 is a client policy. Exhaustion status and Pro auto-charge are unpublished. `think` is top-level. "No error" is stronger than the docs. `nemotron-3-super:cloud` is 256K. The 600-request hour is not an Ollama pricing fact. Legacy balance JSON is a different object. | `ollama_claims.md` |
