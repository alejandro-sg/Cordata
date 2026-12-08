# The orchestrator

`cordata run "goal"` hands a coding task to real coding CLIs (Claude Code `claude`, Antigravity `agy`) and to Ollama Cloud
models through Cordata's own engine, and moves the work between them when a quota runs low. A cheap model researches and plans, a strong one implements, a different model
family reviews, and the planner checks the result against its own plan.

```text
 goal ─► RESEARCH ─► PLAN ─► EXECUTE ─► HARDEN ─► AUDIT ─► CONFORMANCE ─┬─► done
                                waves of    other family    tier 1:      ├─► gaps: fix pass, then HARDEN ► AUDIT ► CONFORMANCE
                                independent reviews         deterministic│      (up to --max-rounds, default 3)
                                steps                                    └─► replan (once), or fail with rollback
```

## Using it
<!-- covers: apps/cordata-run/src/main.rs, apps/cordata-run/src/cli.rs, apps/cordata-run/src/cli/resume.rs, apps/cordata-run/src/show.rs, apps/cordata-run/src/detach.rs, apps/cordata-run/src/receipt.rs, crates/worker-cli/src/claude.rs @ d51e955 -->

```bash
cordata run "Add retries to the HTTP client and test them" --cwd ~/proj
cordata status            # quota left in each pool, recent runs and handoffs; spends nothing
cordata show <run_id>     # plan, history, audit, verdicts, usage per role and worker
cordata board <run_id>    # the run as a team: lanes, members, posts, waits on, stalls; --upto N replays, --json
cordata review <run_id>   # a finished run: its diff, each step's worker and result, failing checks, cost (--stat: no diff)
cordata land <run_id>     # commit the run's files as "cordata: <goal>"
cordata reject <run_id>   # restore the run's files from its start checkpoint; --undo puts them back
cordata resume <run_id>   # continue a paused or interrupted run (refused if your settings now turn off a safety guard
                          # the run started with — harden, tier2, screen, conformance, isolate_waves —
                          # unless you pass --allow-weaker-guards; other changed settings are recorded as a warning)
```

On a Cordata box (remote mode, harness RFC R2-R4) the same binary is also the login
shell and the idle check:

```bash
cordata-run -c "status --json"        # what `ssh box -- status --json` runs: only status, show, attach, board, answer,
                                      # pause, stop, pull and receive-bundle pass (`serve-ssh`); `answer RUN ASK TEXT` needs the
                                      # question's ask id; `receive-bundle RUN` reads a goal line and a git bundle on stdin
cordata-run idle-check --decide-only  # exit 0 when nothing kept the box up for 15 min (the root timer then powers off)
cordata-run install-box --system-dir … --user-dir …   # first boot: the run, target and idle units
```

From the laptop, `cordata remote` manages the box (built with the `aws` feature by `make tui-build`; AWS credentials
from the Keychain pair or `--sso-profile` only):

```bash
cordata remote init --security-group sg-… --binaries-url https://… --binaries-sha256 …   # shows the cost, asks, launches
cordata remote start      # starts a stopped box, waits for it on the tailnet; its runs come back from their units
cordata remote status     # running / stopped and today's cost line (a lower bound: the box's own stops are not reported)
cordata remote destroy    # asks; refused while `status --json`'s `open_runs` lists any run, unless --force
cordata run --remote -- "goal"   # the project as a git bundle (HEAD plus a WIP snapshot of tracked edits) to the box
cordata remote pull RUN   # the box's result into the local branch cordata/RUN; you review and merge it yourself
```

The box record is kept as `remote_box` events in `state.db`. The one-time Tailscale key is read from the Keychain
(`cordata-tailscale-authkey`) only after the yes. On the box, `receive-bundle` takes the bundle into the mirror as `refs/cordata/in/RUN`, checks it out in its own
worktree, saves a fresh run record and starts `cordata-run@RUN` (which resumes it, and comes back after a reboot). When
the run settles done or to review, the box commits the worktree and publishes `refs/cordata/runs/RUN` on top of what
came in, through the worktree's git folder as recorded at checkout, with no hooks or fsmonitor (a worker can rewrite
the worktree's `.git`). A receive that fails part way leaves no worktree or ref, and its record settles failed; nothing is pushed anywhere, and no git credential is on the box. Not built yet: pushing secrets into the box
(a box whose runs need one is refused at `start`).

`idle-check` caps every box-keeping condition. A run's runner holds an exclusive `flock` on `runner.lock` for as long as its process lives (the kernel drops it on any death, so a recycled pid never looks alive, and a second `resume` is refused, as is one whose lock file cannot be used or whose record changed between its read and the lock); `runner.pid` is cleared only when the run settles cleanly, so a crashed runner stays visible and counts as idle. A run with no recorded progress (record update or step event) for 4 h stops keeping the box up even behind a live runner. `attach --json` clients age out 30 min after their last control command. `cordata-run@.service` has no `RuntimeMaxSec` (systemd counts it as a failure and `Restart=on-failure` would loop); `resume --foreground` exits 0 once settled or parked, or when another runner already drives the run, so only unexpected crashes restart, and SIGTERM (power-off, `systemctl stop`) leaves the run as last saved, not terminal, with its unit still enabled, so it resumes at the next boot (Ctrl+C still cancels).

A run needs no network setting: each coding CLI family gets an allow-only proxy the run serves, holding it to its own
hosts (Claude Code `api.anthropic.com`, `claude.ai`, `platform.claude.com`; agy `*.googleapis.com`, all on 443), plus
any `orchestrator.egress` adds; the Seatbelt sandbox shuts every other route. The Ollama worker's own client talks only
to `ollama.com` and runs commands offline. `--allow-direct` turns the proxies off for one run, with a warning; the CLIs
still run inside the Seatbelt sandbox described in [`THREAT_MODEL.md`](../THREAT_MODEL.md). See
[`settings.md`](settings.md#network-route).

**Pre-flight.** Before a run prints its header (and before `--detach` forks, so the refusal reaches you, not the run's
log), `cordata run` checks, in this order: every `--workers` name is one it has a worker for (`grok` is relay
only), a worker of those families is installed (for `ollama`, its key is set), the routing settings load, the
egress rules load, and the Seatbelt sandbox applies (inside another sandbox it does not;
`CORDATA_SANDBOX_SEATBELT=off` accepts that). A refusal names the fix and exits 2 for an unknown worker name or a bad
routing setting, 78 (`EX_CONFIG`) for no worker, egress rules that do not load or no sandbox; nothing has been done. `resume` makes the same
worker, routing and route checks. The kernel then asks every ranked worker whether it can run (a missing CLI, no
Seatbelt) and stops before spending anything when no worker can take the plan or execute role.

**Handing a run back.** A run works in the project itself, so what it did is what changed since its start checkpoint
inside its plan's file scopes. `cordata review <run_id>` prints that diff (`--stat` for the summary only) with each
step's worker and result, the failing checks and the cost. `cordata land <run_id>` commits exactly those files as
`cordata: <goal>` (a run that is done or ready to review, once). `cordata reject <run_id>` snapshots the present, then
restores those files from the start checkpoint and records the run `cancelled`; `reject --undo` brings them back. Files
changed outside the plan's scopes are listed and never touched, and a run still running is refused (`cordata stop` it
first).

`cordata show <run_id> --step <id>` prints that step's tape, the scrubbed, size-capped event log each worker attempt writes
to `~/.cordata/orchestrator/<run_id>/steps/<step>-<attempt>.ndjson`; add `--attempt N` for an earlier attempt and
`--follow` to tail it while the step runs. `show <run_id> --timeline` draws the run as a waterfall of spans, and
`cordata export <run_id> --otlp` writes the run as OpenTelemetry GenAI spans (a local file; Cordata sends nothing).

`run --land review` finishes the run in `to_review` instead of `done`, with the work left in the project for you to read
(the default, `--land all`, is the old behavior). `run --detach` prints the run id and starts the run in its own session (`setsid`), with console output in
`~/.cordata/orchestrator/<run_id>/run.log`, so it survives the terminal that launched it. `caffeinate` keeps the Mac awake
while it runs, `cordata attach <run_id>` follows the log until the run stops (`attach <run_id> --json` instead streams the run's typed
events, `events.ndjson`, scrubbed and capped at 16 MiB, as NDJSON after a `Hello` exchange: the peer's `Hello` is due
within 10 s, and `ControlCommand` lines it writes to stdin go to the run's control file), and a macOS notification says when it
finishes, needs you (`paused`, `usage_low`), is ready to review or stops (from a release build; a debug or test build
stays silent unless `CORDATA_NOTIFY=on`, `harness-notify`). The notification names only the run id and
state. A phone push (ntfy, R3) also goes out when `CORDATA_NTFY_SERVER` (an `https://` URL) and `CORDATA_NTFY_TOPIC`
are set and the unit carries the access token as the systemd credential `ntfy-token`; the token is never read from
the environment. `cordata pause|stop <run_id>` write one control line for a run that exists and has not ended.
`cordata resume` picks up a run whose process is gone. Keep Antigravity to attended runs: Google does not support
unattended background use on consumer plans. `--session-id` ties a run
to the chat thread that started it (`/run` in the chat passes it).

`run` also takes `--workers claude_code,antigravity,ollama` (`ollama` is Ollama Cloud through Cordata's own engine and needs a key rather than a CLI), `--run-id ID`, `--max-usd N`, `--max-rounds N`, `--max-parallel N` (default 3),
`--no-research`, `--no-harden`, `--no-tier2`, `--no-step-check`, `--no-screen`, `--no-conformance` and `--json`. A run that
fails the pre-flight exits 2 or 78 before doing anything (above). Ctrl+C stops the run where it is and records it `cancelled`. Every run has a control file, `~/.cordata/orchestrator/<run_id>/control.ndjson`: a line `{"cmd":"pause"}` pauses the run at its next safe point (never mid-call), and the window's Hold button writes exactly that. `cordata resume <run_id> --direction "…"` adds your words to the next unfinished step's task and notes it on the run; `--workers` picks who continues. `--redo-step <step_id>` runs a step again, even a completed one, with its worker and acceptance checks; an ended run goes back to `execute`, so later steps, hardening and the audit run again, and `--direction` then goes on that step (cancelled runs refuse). Every run writes
`~/.cordata/orchestrator/<run_id>/plan.md` and `walkthrough.md`. Every run (and resume) also writes `receipt.json` there:
criteria results, diffstat, cost, wall time and audit findings, and prints a one-line summary (not with `--json`). Its
`logic` list is the run read as a logic diff: for each plan step, the behavior it was to bring and why (`behavior`,
`because`, which the planner writes in plain words; a step without them falls back to its description), how the step
ended, and the changed files inside its scope. It comes from the plan and the checkpoint store, never from a model.

`run --review-plan` (or `orchestrator.reviewPlan`) stops after the first plan is written: the run is `paused`, no worker
has built anything, and the plan with each step's expected behavior is printed and saved as `plan.md`. Read it, then
`cordata resume <run_id>` builds it; to change course, cancel and run again with a better goal. A replan after a failed
audit is held the same way, so every plan is read before it is built. The window shows such a run as "plan awaits you",
with each step's expected behavior under its name and an Approve and build button in place of Resume.

`run --plan FILE` builds a plan the caller wrote (the JSON a planner would give: `goal`, `steps`, `acceptance_criteria`)
instead of asking a planner. It is checked before the run starts or detaches, by the same rules as a planner's draft,
and refused with every problem (exit 2). The run skips research and never replans: a plan that does not work out stops
the run with the reasons, for the caller to plan again. The goal argument defaults to the plan's own. This is how Claude
Code leads a run: it plans and reviews, Cordata builds (`skills/cordata/SKILL.md`, linked by `make skill`).

Set `orchestrator.pools` to your real plans so handoffs happen at the right moment. The defaults are conservative caps:

```json
[
  {"pool_id": "claude_code", "family": "claude_code", "unit": "usd", "window_limit": 20, "weekly_limit": 150},
  {"pool_id": "antigravity", "family": "antigravity", "unit": "tokens", "window_limit": 8000000}
]
```

A pool may also set `concurrency`, the tasks its vendor allows at once (the default `ollama_cloud` pool has 3): a wave never
runs more steps on that pool together, and a step that finds every fitting pool full waits for a slot.

Default pools your list does not name are added after it (the run prints a warning, and `cordata status` lists them),
so what your list leaves out runs under the default caps, not uncapped. To keep a family out of a run, pass
`--workers`.

The run's dollar cap (`--max-usd`, `orchestrator.maxUsd`, default 2) bounds pay-as-you-go spend (Ollama Cloud). The
dollars Claude Code and Antigravity report are a list-price estimate on a subscription, so the default cap does not cut
them off; their pools do. Set the cap yourself, with the flag or the setting, and it bounds every family's dollars. The
token cap (`orchestrator.maxTokens`) always counts everything. Each step of a parallel wave reserves its share of the
run's cap and of each pool's headroom when it starts; its retries spend from that share, and a step that spends it waits for the next wave. A CLI learns a
request's cost only after it, so every worker is given its budget less a hold for one more request: twice the costliest
request this run has made (before its first, the costliest in the ledger), at least a tenth of the budget and at most
half. Each request re-sends a longer conversation, hence the doubling. Claude Code steps also stream their token counts
(`--include-partial-messages`): Cordata prices every request as it streams, sub-agents' included, from Anthropic's list
prices per model (a version the table does not name takes its family's dearest price, an unknown family the dearest of
all; hour-long cache writes at 2x, the long-context tiers), and stops the CLI at the first update past the budget. Checked
against a real Claude Code 2.1.317 call (`crates/worker-cli/tests/fixtures/claude_haiku_5_5_partial_stream.jsonl`): the estimate came
within 1% of the reported cost. What a request can still add after the line is its input (known when it starts) and the
output of one update. The prices are a table in `crates/worker-cli/src/claude.rs` (from 2026-11-03); a price rise Anthropic makes later
would make the estimate low until it is updated. Antigravity and Ollama Cloud steps are metered by the hold alone.

Other `orchestrator.*` settings are in [`settings.md`](settings.md).

## How a run goes
<!-- covers: crates/harness-orchestra/src/kernel.rs, crates/harness-orchestra/src/plan.rs, crates/harness-orchestra/src/executor, crates/pipeline-coding/src @ d51e955 -->

1. **Research** (on by default). The planner, read-only, writes a brief of findings with evidence (`path:line` plus a
   quote). A deterministic check, no model, verifies each file reference; unverifiable findings are dropped, and the
   brief is refused if fewer than half survive. The first planner that answers is used, with one fallback from another
   family at most, and the whole phase gets one and a half planner timeouts; past that the run plans without a brief.
2. **Plan.** Steps name the files they may write, carry acceptance criteria that need no judgement (`command`, `test`,
   `file_exists`, `file_not_changed`, `regex_match`, and `regex_absent` for text that must be gone from a file or a whole
   directory), a `complexity`, optional `lane` label and `depends_on`. The planner is asked for an explicit `depends_on`
   graph that leaves steps independent wherever their scopes are disjoint. A step whose draft gave no `depends_on` waits
   for every earlier step whose write scope overlaps its own (or is unknown, or either step only reads); a step that
   declared it, even as `[]`, keeps it. A plan with an unknown dependency, a cycle, or no step grounded in a finding is
   refused. `plan.md` says how many steps can start at once and how long the critical path is.
3. **Execute.** Steps run from a ready queue, up to `--max-parallel` (default 3) at once: a step starts as soon as the
   steps it depends on are done and a slot is free, not when the slowest step of its wave finishes. Steps are taken in
   plan order while their write scopes are pairwise disjoint (with each other and with the running steps), and never
   ahead of an earlier open step whose scope overlaps theirs. A step that starts while another runs gets its own
   copy-on-write sandbox (`crates/isolation-cow`) and is harvested into the project when it is done; a step that starts
   with nothing else running works in the project, and nothing joins it. Without isolation, steps that run together
   start together and share the tree (the old waves), and a rollback restores only that step's scope. Running steps
   are spread over the pools: each attempt takes the least busy pool among equally good candidates (a step counts on
   its pool from the moment it is picked), and a pool at its `concurrency` takes no more. Git snapshots, sandbox
   clones, harvests and the repository map run on the runtime's blocking pool, so one step's git or clone never stalls
   the other steps' workers. Before a step's output is harvested, the project's copy of every file the step touched is compared with what the sandbox was cloned from; if the project changed any of them meanwhile, nothing is written and those files are reported as conflicts. A step that defeats every attempt is retried with the strongest
   worker before the run replans. A step that fails for good does not stop the steps that do not depend on it. Each
   step's state is saved to the run record when it starts and ends, so a crash or stop resumes past the finished steps.
   When a step still fails after its recoveries but other steps finished, the run ends `to_review` with the finished
   work kept in the project and the reason naming what is not done, instead of restoring it. Before a replan or a
   failure restores the project, the discarded work is saved as `discarded-NNN.patch` beside the plan.
4. **Harden.** A worker that can run commands runs the acceptance commands and fixes real failures inside the scope:
   one from a model family that executed nothing, else one of the executors' family on a model they did not use; a
   worker that cannot run commands (agy headless) is never given the review. With neither, harden is skipped with a
   warning that says why.
   With `orchestrator.review` on (off by default), fresh-context review rounds follow (`crates/pipeline-coding/src/review.rs`,
   `harness-review`): a reviewer from another model family sees only the diff, the criteria and the plan's files, and
   answers with findings; an executor fixes the blockers and majors in scope; two clean rounds converge, and five rounds or a
   new finding where a fix was just applied ends the loop with a question for you in the run's warnings.
5. **Audit.** First a reviewer model (not the planner, when another worker has quota) screens every command the audit is
   about to run and scores its risk; a command at 0.8 or above is refused. Its score is combined with a pattern guard's
   by taking the higher, so the model can refuse more but never less. Commands are screened once per run. Tier 1 is
   deterministic: scope, criteria, verifier commands run with no network and no project writes. Before the first step
   the same screened commands run once on the untouched project (a plain `cargo test` with `--no-fail-fast`); a check
   that fails after the work only on tests that already failed before is passed with a warning instead of sent back as
   drift. Tier 2 has the planner compare the result with its plan.
6. **Conformance.** The lead judges the final diff against the plan and brief: `accept`, `gaps` or `replan`. The lead is
   `orchestrator.lead` (a candidate key or its prefix, such as `claude_code:opus`) when it names a usable worker, else
   the strongest usable planner that can run commands. Its prompt pages the diff by whole file and names every file left
   out, with a digest per step (worker, status, files, the worker's own account) and a summary of known problems. The
   complete hand-in, full diff included, is saved as `handin.md` in the run's folder. When the lead gives no usable
   verdict, the run is accepted on the deterministic checks with a warning.

After each step the sandboxed output is checked (syntax of changed Python, JSON, TOML and YAML files, and imports between
project modules; Python is parsed with tree-sitter) before it is harvested into the project.

**Builds and test runs, once per tree.** On a Rust project the run builds (`cargo check --offline --workspace
--all-targets`) before the first step; if that fails, the per-step build check is off. A step that works in the
project is built there when it is done. A sandboxed step is not built alone: its work is harvested and waits, sandbox
kept, for one build of the merged project, made when nothing else runs or when a step that depends on it is waiting
(its dependents do not start before). When that build fails, each waiting step is built alone in its sandbox; one that
fails there is taken back out of the project and runs again with the compiler's words, and when all build alone the
steps only fail together and SYNTHESIZE repairs it. Every build and every command check (the baseline, Tier 1, the
synthesis and keep-for-review builds) goes through one cache per run (`crates/pipeline-coding/src/checks.rs`): it is
skipped when the same command already passed on a tree with the same content digest (`harness_orchestra::digest`:
every file's path, mode and bytes, leaving out `.git`, `target` and the tool caches a check may write; dependency
trees such as `node_modules` by size and modification time). Only passes are remembered, the digest is read before
and after the command, and a tree that cannot be read in full is always checked. A baseline `cargo test
--no-fail-fast` that passed vouches for the plan's own `cargo test` on the same tree. For a plan of two independent
steps with one test criterion that is four full runs (the first build, the baseline, one merged build, the audit's
test) where it was seven (plus a build per step, a wave build and a synthesis build).

Between phases the run checks the kill switch: while `~/.cordata/HALT` (`$CORDATA_HOME/HALT`) exists it parks as `paused`
(reason `halted`), and `cordata resume` continues it once the file is gone. A phase already running finishes first.

## Quota and handoffs

Each pool has a rolling window (5 h) and a weekly window with a soft line at 80 % and a hard line at 95 %. Usage is
metered by Cordata and corrected by the provider's own readings when it reports them (Claude Code emits its five-hour
and seven-day utilisation on every run). When a pool crosses its soft line, or a provider limit hits mid-step, the step is
rolled back, a handoff packet (step, checkpoint, partial diff, failed attempts, open assumptions, scrubbed and fenced as
untrusted data) is saved, and the same step continues on another pool.

## Dispatch
<!-- covers: crates/cordata-orchestrator/src/dispatch.rs, crates/cordata-orchestrator/src/bandit.rs, crates/harness-orchestra/src/roster.rs @ d51e955 -->

Hard gates come first and are never learned: the role, the CLI being installed, the pool being under its hard line, and
the reviewer coming from a family that wrote none of the change. Then the order: the cheapest competent worker per role.
With no evidence, planning and research prefer the cheapest standard-tier worker, execution and harden the strongest.
`--dispatch off|shadow|live|auto` controls learning: `shadow` records what the learned policy would have chosen and
acts as `off`; `live` acts on it. `auto` (default) starts in shadow and goes live on its own once the learned policy has
earned it: after 30 logged outcomes, trained on the older 70% and replayed on the newest 30%, it must pass as often as
the always-strongest order (within 2 points) at no more cost per success. The run's warnings say which way it went and
why; a policy that drifts (a model that got worse) falls back to shadow on the next run.

Each candidate is a model at an effort (`claude_code:opus@high`): the bandit learns model and effort together, so a
cheaper effort that passes as often wins its role. The agy models the installed CLI does not list (`agy models`) are
left out of a run, and planning tries each family's best before any family's second.

With `orchestrator.routeCeiling` set (`fast`, `standard` or `strong`; off by default), each execute attempt also asks
the router (`harness-routing`, wired in `apps/cordata-run/src/routing.rs`) which of those workers it may use. A step starts
on the weakest allowed tier, moves one tier up only after two failed attempts in a row (once per step), never past the
ceiling, and stays in its category (`local` Ollama, `cloud` CLIs) unless `orchestrator.routeFallbacks` lists the move.
When nothing fits, the step pauses as `worker_unavailable` with the router's reason, and you decide.

Before each step the executor checks the step's pool against what a step there usually costs (the 75th percentile of
recent steps). With no pool able to fit one, the run stops at that step boundary (`usage_low`) with each pool's room
and when it frees up, rather than being cut off mid-step; `cordata status` shows about how many steps each pool has
left.

## What the CLIs do headless

- **Claude Code** is run with `--setting-sources project --disable-slash-commands --strict-mcp-config`, because user hooks,
  plugins and skills otherwise add ~29k cache tokens before the first word. Its `total_cost_usd` is list price, notional
  on a subscription.
- **agy** cannot run commands headless: anything needing a grant is denied and listed in `denied_actions`. A write step
  that changes nothing after a refused action counts as a failure, and the prompt tells the worker it has no shell. Its
  `--mode plan` is its own planning workflow, not read-only, so plan and audit roles use the default mode. It reports
  tokens, never dollars.
- The audit sandbox denies writes to anything named `.env`, so a test fixture that writes one fails as an acceptance
  criterion; prefer `command` or `file_exists` criteria for such suites.

## The run bus (workers talking to each other)
<!-- covers: crates/peer-bus @ d51e955 -->

Parallel steps coordinate through one message bus per run (`crates/peer-bus`, binary `cordata-bus`), modelled on herdr's socket API
but built for untrusted workers:

- The orchestrator owns a unix socket at `~/.cordata/bus/<random>/bus.sock` for the life of the run (no daemon). The
  worker Seatbelt profile still denies `~/.cordata`. It gets one `path-literal` connect allowance for its own run's
  socket, so it cannot replace that socket, bind a fake one, or reach another run's.
- Each Claude Code step gets a 256-bit token in its environment (`CORDATA_BUS_TOKEN`, never argv) and
  `--mcp-config` naming `cordata-bus mcp`. `--strict-mcp-config` keeps every other MCP server out. The bus serves a
  token only to the worker process it was issued to, or one of that process's descendants (checked with `LOCAL_PEERPID`
  on macOS, `SO_PEERCRED` on Linux). It stamps the sender itself.
- Tools: `read` (long-poll up to 30 s; `to_me` keeps only what names your step), `post` (note/question/answer/finding/blocked/worker_done, ≤4 KiB, scrubbed, 20/min; a question or answer may name one step it is for with `to`, checked against the run's steps: a filter on reads, never a doorbell), `status`,
  `peers`, `claim`/`release`. Claims are advisory and only allowed inside the step's own scope.
  Plan and audit steps may only read and set status.
- Read results are fenced as peer data. Peer messages cannot grant permission, widen a scope or approve anything.
  No tool can type into another worker; only the orchestrator starts workers.
- Antigravity has no per-run MCP flag. Steps run there (and any retry) get a digest of the bus in their prompt instead.
  The bus is reported to the run's record as `bus_messages` every 30 s while a worker runs, at every `blocked` and
  `worker_done`, and at the end of each wave. `CORDATA_BUS=off` disables the bus.
- At its first dispatch each step's **brief** is posted by the orchestrator: Task (description, behavior), Guardrails
  (role, scope) and Definition of Done (criteria commands), built from plan fields only
  (`harness_orchestra::brief`). A worker cannot post `brief`.
- While a worker produces output a durable `progress{step_id, n}` (counts only) is recorded at most once a minute, so
  the board can tell a long build from a hang. `quiet_after_s` (default 600, `RunConfig`) is how long a running step
  may be silent before the board shows it as stalled.

### The run board

`cordata board <run_id>` (the terminal's Ctrl+B, the window's ⇧⌘B) shows one run as a team, folded from its plan
and `events.ndjson` by one reducer in `harness-ui-model` (no I/O, no model): lanes (each connected group of
`depends_on`), members (worker, tokens, cost, last sign of life), posts by kind, what each step waits on, and stalls.
A stall is one of three rules with its reason and the event seqs that prove it: `Silent` (running, no sign of life for
`quiet_after_s`), `UpstreamFailed` (a dependency failed), `RunnerGone` (the host reports no runner and nothing happened
for `quiet_after_s`). Asking the person, paused, waiting on a running step and a plan awaiting approval are not
stalls. A post's text never changes a state; done comes only from `step_result`. An unknown event or post kind is an
error; without a runner report (`runner.pid` locally; remote runs report from the box) a running step shows as unknown, never moving. `--upto N` replays: the
board at seq N is the same reducer stopped there.

### Telling the person it is blocked (one way)

`blocked` and `worker_done` are the worker's return to the person, not to peers: no peer `read` or digest shows them,
and only the orchestrator takes them (`Bus::take_return`, once each).

- **`blocked{question}`**, or a step that stopped on an action it was refused with no rule to grant it (agy's
  `denied_actions`, Claude's `permission_denials`, surfaced as `the worker made no change and was refused`), **parks the
  step**: the worker is cancelled, its work undone, the step goes `blocked` with `blocked_reason = "asks: <question>"`
  and the rest of its wave carries on. The run records a `needs_you` event (also in the ledger) with a single-use `ask_id`, the plan in the stored
  run shows the step, and `cordata status` lists it under *Needs You* with the question as text.
  It shows no Allow button: nothing a worker says grants anything.
- **Answer** with `cordata resume <run_id> --direction "…"`. On a run that is still going and inside its wait, that
  writes an `answer` line to the run's control file and the parked step restarts with your words on its task (the park
  costs no failed attempt). On a paused or stopped run the direction goes to the parked step first and resume runs it.
  Pausing while parked keeps the question on the step.
- **Timeout**: `blocked_wait_s` (default 600, `RunConfig`) is how long a run waits. After it the step counts as an
  ordinary failed attempt ("asked the person and got no answer in Ns: …"), so an unattended run still finishes; `0` never
  parks.
- **`worker_done{evidence}`** is kept as a `worker_done` event and in the step's log with `verified: false`: the
  worker's account, not proof. The step is still judged by its checks and the audit.

## Code
<!-- covers: crates/cordata-orchestrator, crates/harness-orchestra, crates/pipeline-coding, crates/worker-cli, crates/worker-native, crates/isolation-cow, crates/harness-checkpoints, apps/cordata-run, apps/cordata-quota, crates/store-sqlite @ d51e955 -->

`crates/harness-orchestra` (L2): `kernel.rs` (the durable state machine), `plan.rs`, `executor/`, `handoff.rs`,
`tape.rs`, `scope.rs`, `recovery.rs`, `epoch.rs` and `ensure.rs`; `executor/schedule.rs` is the ready queue and the
merged-tree check, `digest.rs` the tree digest, `blocking.rs` the off-thread helper. `crates/pipeline-coding` (L3):
`phases.rs` (the coding phases), `harden.rs`, `research.rs`, `audit.rs`, `baseline.rs` and `checks.rs` (the per-run
check cache). `crates/cordata-orchestrator`: `dispatch.rs` and `bandit.rs`,
`knowledge.rs`, `synthesizer.rs`, and re-exports of the above. `crates/worker-cli`: `cli.rs` (one streaming contract),
`claude.rs`, `agy.rs`, `scope.rs` (the Seatbelt write scope) and `egress.rs` (the worker's route: the run's proxy, or direct); the profile's denials and
composition are `crates/sandbox-seatbelt`, shared with the chat engine. `crates/isolation-cow` holds the clonefile
waves and `crates/harness-checkpoints` the checkpoint store. The `ollama` worker is `crates/worker-native`
(`apps/cordata-run/src/native_worker.rs` re-exports it): it drives `harness-core` and answers the engine's approvals for
the step (edits inside the step's files, offline commands only for roles that change files, nothing else).
`crates/pipeline-coding` also holds `lead.rs` (the lead's hand-in) and `artifacts.rs` (`plan.md`, `walkthrough.md`).
`apps/cordata-run` is the command: `cli.rs` (run), `cli/resume.rs`, `preflight.rs` (the checks before a run starts),
`review.rs` (`review`, `land`, `reject`), `routing.rs` (the execute phase's route hook), `egress.rs` (the run's allow-only proxies, one per CLI family), `remote_run.rs` (`run --remote`, `receive-bundle`, the published result and `remote pull`), `show.rs` (show, export), `direction.rs`,
`display.rs` (`events.ndjson`) and `detach.rs` (the detached run's log, `caffeinate`, the notification, `attach` and
`attach --json`), `idle.rs` (the box's idle rule and the runner lock), `serve_ssh.rs` (the box's login-shell allowlist)
and `remote.rs` (`cordata remote`: the laptop's side of an EC2 box). `apps/cordata-quota` holds the quota pools, `crates/store-sqlite` the run records, events and
handoffs.

## What a project teaches

Each run ends by adding what it taught to `~/.cordata/knowledge/<project key>.jsonl` (Antigravity's knowledge items in
miniature): a worker that gave up on refused commands, models the installed agy does not offer, the check commands that
passed on a finished run, and why a run failed or stopped. Lessons are read off the run record, with no model call. A
lesson seen again counts up; at most 40 are kept. The planner and every worker get the eight most-seen as "What earlier
runs on this project learned". Delete the file to start over.
