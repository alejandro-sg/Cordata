---
name: cordata
description: Delegate a multi-file coding task to Cordata, which builds your plan in parallel across claude, agy and Ollama workers (each sandboxed, quota-aware), checks the combined result, and hands it back for you to review, land or reject. Use when a change splits into 2+ steps with disjoint files, when the user says "use cordata", "delegate this", or wants cheaper workers to do the typing while you plan and review.
---

# Cordata: you plan and review, workers build

You (Claude Code) are the lead. Cordata executes **your** plan: it sends each step to a worker
(claude, agy or Ollama) in a Seatbelt sandbox on its own copy-on-write clone, runs steps with disjoint
files at the same time, builds the combined tree once, checks your acceptance criteria, and stops for
your review. It never invents its own plan when you pass `--plan`, and it never replans: a plan that
does not work out stops the run, and you plan again.

Use it when the work splits into independent steps. For a one-file fix, just do it yourself.

## 1. Check quota first, then shape the plan to it

```bash
cordata status --json --live | jq '[.pools[] | {pool_id, level, pct, steps_left, to_hard, windows: [.windows[]? | {window, utilization, resets_at}]}]'
```

`--live` refreshes agy's and Ollama's readings (a second or two); Claude's windows come from this session's status
line. Each pool has `level` (`ok`, `soft`, `hard`, `exhausted`), `pct` (0-1 used), and for Claude
`five_hour` / `seven_day` windows with `resets_at` (Unix seconds). Pools: `claude_code`, `antigravity` (Gemini
models), `antigravity_claude` (Claude models inside agy), `ollama_cloud` (dollars of monthly credit), `ollama_local`.

Shape the plan to what is left:
- `claude_code` `five_hour` above 0.6, or `level` not `ok`: mark mechanical steps `"complexity": "low"` so they go to
  agy/Ollama, keep `high` for the few that need Claude, and consider `--no-harden` (the cross-family review costs calls).
- A family whose pools are `hard` or `exhausted`: leave it out with `--workers` (e.g. `--workers antigravity,ollama`).
- `ollama_cloud` `to_hard` is dollars left before its cap; pass `--max-usd` at or below it for a big run.
- Every family low: tell the user when the soonest window resets (`resets_at`) instead of starting a run that will
  stall in `usage_low`.

`cordata doctor` only if a run refuses to start.

## 2. Write the plan

Explore the code first, as you would before editing. Then write the plan to a file outside the
project (the scratchpad), not into the repo:

```json
{
  "goal": "One sentence: what is true when this is done",
  "steps": [
    {
      "step_id": "s1",
      "name": "Short imperative name",
      "description": "Everything the worker needs: what to change, where, which functions, constraints, what not to touch. The worker sees only this, its files, and a repo map. Be as specific as you would be with a new teammate.",
      "file_scope": ["src/parser.rs", "tests/parser.rs"],
      "depends_on": [],
      "complexity": "low"
    }
  ],
  "acceptance_criteria": [
    {"id": "c1", "type": "command", "description": "parser tests pass", "target": "cargo test -p mycrate parser", "expected_exit_code": 0}
  ]
}
```

Rules that the plan is refused for breaking:
- Steps need `step_id`, `name`, `description`, `file_scope`. At most 12 steps, at most 20 criteria.
- `file_scope` lists every file the step may create or change (project-relative; globs allowed). A worker's
  writes outside its scope are thrown away. `"risk": "read_only"` steps may have an empty scope.
- Give every step `depends_on` (`[]` when none). Steps that do not depend on each other run at the same time,
  so they must not share files.
- At least one criterion must be checkable without a model. Types: `command` / `test` (a shell command in
  `target`, never a bare test name), `file_exists`, `file_not_changed`, `regex_match` / `regex_absent`
  (`target` is `path::regex`). A command must exit 0 exactly when the work is right: no `|| true`, no `; echo`.
- `complexity`: `low` | `medium` | `high` steers the step to a cheaper or stronger worker. Use `low` for
  mechanical edits so they go to agy/Ollama and save Claude quota.
- Optional: `verifier_commands` (extra commands run after the build), `behavior` / `because` per step
  (plain words, shown in the review).

`cordata run --plan` checks the plan before anything starts and exits 2 with every problem listed. Fix and re-run.

## 3. Start it, detached

```bash
cordata run --plan /path/to/plan.json --cwd /path/to/project --land review --detach
```

It prints the run id (`run-…`). Useful options: `--workers claude_code,antigravity,ollama` (limit families),
`--max-parallel N`, `--max-usd N` (cap pay-as-you-go spend), `--no-harden` (skip the cross-family review of each step).

Exit codes before the run starts: 2 bad plan or arguments, 78 not ready (sandbox, worker CLI, egress); the
message says what to fix. Tell the user; don't work around it with `--allow-direct`.

## 4. Wait for it

Run `cordata attach RUN_ID` in the background (Bash `run_in_background: true`): it returns when the run stops,
and you are notified. Do not poll in a loop. Meanwhile, `cordata show RUN_ID` gives the plan and each step's
state; `cordata show RUN_ID --step s1` a step's live activity.

When it stops, read the state: `cordata show RUN_ID --json | jq '{state, reason, warnings}'` (the full JSON is large):
- `to_review` / `done`: go to step 5.
- `paused` because a step asked a question: `cordata answer RUN_ID "text"`, then it continues. Paused for
  another reason: `cordata resume RUN_ID` (`--direction "text"` adds words to the next step; `--redo-step s1` runs one again).
- `usage_low`: the workers are out of quota; tell the user, `cordata resume RUN_ID` later.
- `failed` / `budget_exhausted`: read `reason`, then `cordata review RUN_ID` for what was done. Fix the plan
  (or finish the remaining work yourself) and start a new run; reject the old one first if its files are wrong.

## 5. Review, then land or reject

```bash
cordata review RUN_ID --stat    # summary: each step's worker and result, failing checks, cost
cordata review RUN_ID           # the full diff
```

The changes are already in the working tree. Review them as you would a teammate's PR: read the diff, run
the project's tests yourself, fix small issues directly.

- **Good**: `cordata land RUN_ID` commits exactly the run's files as `cordata: <goal>`. Ask the user before
  landing unless they already said to.
- **Bad**: `cordata reject RUN_ID` puts the run's files back as they were (`cordata reject RUN_ID --undo` reverses it).

Files changed outside the plan's scopes (the user's own edits) are never touched by land or reject.

## Report to the user

After each run, tell the user in a few lines: the run id, which worker did each step, what passed or failed,
the cost (`review --stat` shows it), and what you landed or rejected. Note anything that went wrong with
Cordata itself (a confusing message, a worker that stalled, a step that took far longer than doing it yourself):
the user is trialing Cordata this week and wants that signal.
