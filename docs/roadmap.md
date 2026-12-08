# Roadmap after the v0 trial

Written 2026-12-07, at `054aae2` on `integrate/close-gaps`. Claude Code plans and reviews, and Cordata builds: the
`cordata` skill (`skills/cordata`, `make skill`) drives `cordata run --plan … --land review --detach`, then
`attach`, `review`, and `land` or `reject`. This page says what happens after one week of real use. Each stage starts
only when the one before has earned it.

## Where v0 stands

| Works, run live on 2026-12-07 | Not yet shown |
|---|---|
| `run --plan` checks a plan before it starts (exit 2 with every problem), skips research, never replans | A week of real tasks in real repos, not a scratch project |
| Steps with disjoint files run in parallel. agy ran 2 steps, Ollama ran 3 (deepseek, glm); Claude reviewed and audited | A task large enough that parallel steps beat Claude doing it alone |
| Seatbelt plus a per-family egress proxy: the claude CLI's Datadog telemetry was denied | `usage_low`, a paused question, and a failed step that has to be replanned |
| `review` / `land` / `reject`; `attach` waits for a just-detached run and exits 0 on `to_review` | How the skill holds up in Claude's hands, untouched, across sessions |
| Ollama Cloud steps priced (2026-12-07 page, peak rates); Claude windows from the status line | Whether the quota-first rules move work off Claude in practice |

Run numbers so far: 2 runs, 5 steps, 4/4 criteria on the second run, 29 s wall time, $0.17 list price (mostly
Claude's notional review), 0 rejects.

## Week 1: the trial (2026-12-08 to 2026-12-14)

Use it on real work: every task that splits into two or more steps with disjoint files goes through the skill
instead of Claude subagents. One-file fixes stay with Claude. Cordata already records everything needed:
`~/.cordata/orchestrator/<run>/receipt.json` holds criteria, cost, wall time and the audit verdict, and the run record
(`cordata show RUN --json`) holds the workers per step and the landed or rejected history.

Keep one line of judgement per run in `~/.cordata/trial.md`: worth it or not, and why. The skill already asks Claude
to report friction after each run.

On day 7, I aggregate the runs into one table with these columns:

| Measure | From |
|---|---|
| Runs, steps, landed / rejected / failed | run records (`history`: `landed`, `rejected`) |
| Share of steps on agy and Ollama vs Claude | `plan.steps[].worker` |
| Wall time per run vs a guess for Claude alone | `receipt.wall_seconds`, your note |
| Real spend (Ollama) and notional spend (Claude, agy) | `usage` rows, `quota::is_subscription` |
| Times you fixed the result by hand before landing | your note, `git log` after `land` |
| Cordata failures (stalls, bad errors, a sandbox denying a needed path) | your notes, `warnings`, step tapes |

## The gate (day 7)

| Result | Then |
|---|---|
| At least 8 runs, at least 70% landed without hand fixes, at least half the steps off Claude, and you reached for it unprompted | **Continue**: v1, then v2 |
| It works but you had to remember to use it, or most steps went to Claude anyway | **Narrow**: fix the top 3 frictions, trial one more week before v1 |
| Fewer than 5 runs, or most were rejected or redone | **Stop**: keep the code, park the project. Claude subagents cover your needs |

The thresholds are a starting point: change them before day 7, not after seeing the numbers.

## Stage 1: fix what the trial found (about 2 days)

These come first whatever the gate says, because v1 wraps the same commands. Only the frictions the trial actually hit
go here; nothing speculative. Known candidates to check against the trial data:

- **agy on detached runs.** `docs/orchestrator.md` says to keep Antigravity to attended runs (Google does not support
  unattended background use on consumer plans), and the skill runs everything `--detach`. Decide: attended only, or
  leave agy out of detached runs by default.
- **Notional cost.** `review --stat` mixes Claude's list-price estimate with Ollama's real dollars in one figure.
  Split it into "spent" and "plan-covered".
- **Off-peak Ollama.** Ollama is priced at peak rates, so it overcounts off-peak work, mildly. Fix it only if Ollama
  turns out to be most of the trial's steps.
- **Routing.** It says "learning (0/30 outcomes)" on every run, and stays that way until 30 outcomes exist. After the
  trial, check that the bandit has started deciding.

## Stage 2: v1, an MCP server (about 3-4 days, only after **Continue**)

Goal: Claude gets typed results instead of parsing text output, and no Bash permission prompts for `cordata` calls.

- A new crate `apps/cordata-mcp`, stdio, Rust. It calls `cordata-run`'s library directly (`cli::start_run`,
  `review::review_text`, the `status_cmd` JSON), not the binary.
- Tools: `delegate(plan)` returns a run id; `wait(run, timeout_s ≤ 300)` blocks until the run stops or the timeout
  passes; `status(run)`; `result(run)` returns the diff, checks and cost; `answer`; `land`; `reject`; `quota()`.
  A long-poll `wait` replaces the background `attach`.
- The plan schema becomes the tool's input schema (`harness_orchestra::plan` already validates it), so Claude gets the
  rules from the schema rather than the skill's prose.
- `land` stays behind the skill's "ask the user first" rule; the server does not add its own consent layer.
- Definition of done: the week-1 tasks re-run through MCP give the same results, and `cargo test -p cordata-mcp`
  passes offline with a scripted worker.

## Stage 3: v2, a Claude Code plugin (about 2 days, after v1 has a week of use)

One install instead of `make skill`, `make cli` and a hand-set status line: the skill, the MCP server, and a hook if
one earns its place. Check first, against the plugin docs of that day:

- Can a plugin ship a `statusLine`? If not, the status line stays a manual one-liner and the plugin documents it.
- How does a plugin point at the release binaries, which are built locally and not downloaded?

## Decided out

- **Grok as a worker.** Dropped on 2026-12-07: under the sandbox `grok -p` never reached the egress proxy
  ("Connection failed repeatedly"). The `grok_build` pool still reads usage, for `status`.
- **The remote box, `export` and `harness-bench`.** Removed in `054aae2`.
- **The relay hand-off.** Removed; only its status line survives, as `cordata statusline`.

## Open decisions, after the gate

1. **The TUI and its chat engine.** If Claude Code stays the front end, `acp-tui` (8.0k lines), `cordata-view` (5.7k)
   and `cordata-theme` (0.3k) serve nothing in the delegation flow. The engine crates stay either way, because the
   Ollama worker (`worker-native`) runs on `harness-core`, `harness-tools` and `harness-providers`. Decide on the
   trial evidence: did you open `cordata` at all that week?
2. **Security H3.** Workers can read Keychain items stored with `make key`, because Claude's login uses the same
   Keychain. Fixing it means moving Cordata's own keys out of the login Keychain, or denying those items by name.
   This matters most if Ollama becomes the main worker, since its key is one of those items.
3. **Security H4.** Auto mode can send data out in a fetch URL without asking. This is a chat-engine issue only, so
   decision 1 settles it.
4. **Branches.** `integrate/close-gaps` is unpushed and ahead of `exp/shunt-orchestrator` and `main`. The skill link
   follows whatever branch is checked out, so merge before the trial, or keep that checkout on this branch all week.
