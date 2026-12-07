<div align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="apps/cordata-app/assets/brand/cordata-mark.svg">
    <source media="(prefers-color-scheme: light)" srcset="apps/cordata-app/assets/brand/cordata-mark-light.svg">
    <img alt="Cordata" src="apps/cordata-app/assets/brand/cordata-mark-light.svg" height="96">
  </picture>
  <h1>Cordata</h1>
</div>

## What is Cordata?

A supervisor for coding agents on your Mac. It does not try to be a better Claude Code. It sits around the coding CLIs
you already use (Claude Code, Antigravity), plus Ollama Cloud models through its own engine, and gives you what no single vendor's tool does: one place to see what is
running and what needs you, a check that the work meets criteria you can run, a ledger of quota and spend across
vendors, and a sandbox under all of it.

1. **`cordata run "goal"`** is the supervisor. It hands a job to the coding CLIs: one model researches and plans, another implements, a model from a different family reviews, and the planner checks the result against its own plan. Every step carries acceptance criteria that need no judgement. A failed run restores your tree to the checkpoint taken before it started, unless some steps finished: those are kept for you to review.
2. **Cordata.app** is the cockpit: a field of what needs you and what is moving, a dock terminal where you can run Claude Code or another agent by hand with its state (working, blocked, idle) shown, and a menu bar item to answer safe approvals without opening the window.
3. **`cordata`** is a small chat agent of its own, with its commands confined to a macOS sandbox: in auto mode (the default) fixed rules allow what they can show is safe and the rest asks; in ask mode every edit and command asks. It is the least complete piece: no web access, plan mode, rewind or image input, and it uses API keys, not a subscription.

Cordata launches each vendor's own binary and never reads or stores another tool's login. Everything runs on your machine; the only network calls go to the model providers you configure. It is a single-developer project, macOS only (Apple Silicon for the app), and it changes often.

## What stands out

**One screen for everything running, ranked by what needs you.** The window opens on the *field*: your threads and
orchestrated runs, with only what asks for attention drawn. A blocked command, a working thread, two threads editing the
same component, a thread ready to review. The rest is one line: "7 idle threads". The right rail holds the exact command
waiting on you and the changes ready to review, with the check result. No thread list to hunt through.

**Answer from the menu bar.** Cordata lives there: `C` quiet, `(•` working, `C● 2` when two things wait on you. Its menu
shows the exact command and offers Allow or Reject without opening the window. Risky calls say "Review in Cordata…"
instead, and a click only answers the call the menu showed.

**Several models, checked against each other.** `cordata run` has one model research and plan, another implement, a model
from a different family review, and the planner audit the result against its own plan. Steps of a wave run in
copy-on-write clones of your project with disjoint file scopes, and fold back only what stayed in scope.

**Hold a run, read it, send it on.** When a worker stops (quota line, rate limit, failure, or you) the step moves on with
a handoff packet: how far it got, the checkpoint, the diff, what failed. Hold a run at its next safe point, then resume it
on another worker or with a sentence of your own as direction. When it ends, `cordata review` shows its diff, `cordata land`
commits it and `cordata reject` puts the files back (`--undo` reverses that).

**Quota-aware.** Each plan's rolling and weekly quota is metered. When a pool nears its limit, the step continues on
another pool. `cordata status` shows what is left and spends nothing.

![cordata status showing quota pools](docs/img/quota-pools.png)

**You decide what is not provably safe.** Auto mode (the default) lets fixed rules (no model involved) allow the calls
they can show are safe; every other edit and command stops at an approval card with the exact command or diff. Ask mode
(⇧⇥) asks for every one. A built-in guard refuses `.env` and `.git/` writes and recursive deletes before either, and
commands run in a macOS sandbox.

![Cordata.app asking approval before editing a file](docs/img/app-approval.png)

**Keys stay out of files, and setup is one command.** API keys live in the macOS Keychain or your environment, and
`make secrets` fails the build if one lands in the tree. `cordata doctor` says what is installed, which key it found and
the fix for what is missing.

![cordata doctor output](docs/img/doctor.png)

## Quick start

You need macOS, [Rust](https://rustup.rs), Git and [ripgrep](https://github.com/BurntSushi/ripgrep) (`brew install ripgrep`).

```bash
git clone https://github.com/alejandro-sg/Cordata.git cordata && cd cordata
make install                        # builds, links `cordata` into ~/.local/bin, runs `cordata doctor`
make key                            # stores your Anthropic key in the Keychain (hidden prompt; the chat needs it, cordata run does not)
cd ~/your/project && cordata        # start chatting
```

No Anthropic key? Use Ollama instead: `make key PROVIDER=ollama`, or just run a local Ollama server. Other settings are in [docs/settings.md](docs/settings.md).

For the native window: `make app INSTALL=1` (see [docs/app.md](docs/app.md)).

## Use it

```bash
cordata                                   # chat in the current project; Ctrl+K opens the command deck
cordata "why does the build fail?"        # start with a prompt
cordata run "Add retries to the HTTP client and test them"
cordata run "…" --review-plan            # stop after the plan so you read it before anything is built
cordata run "…" --land review --detach   # leave the result for review; keep running if the terminal closes
cordata attach <run_id>                   # follow a detached run; a notification says when it stops
cordata status                            # quota left in each pool, recent runs; spends nothing
cordata show <run_id>                     # a run's plan, who did what, the audit (--step s3 --follow tails a step live)
cordata review <run_id>                   # a finished run: its diff, each step's worker and result, failing checks, cost (--stat: no diff)
cordata land <run_id>                     # commit what the run changed, as "cordata: <goal>"
cordata reject <run_id>                   # put the files the run changed back as they were before it (--undo reverses it)
cordata resume <run_id>                   # continue a paused or interrupted run
cordata floorplan --html                  # map of the project and the files being worked on
```

In the chat prompt: `/` lists commands (`/run` starts an orchestrated run from the thread, `/context` itemises the
prompt, `/model` switches model), `@` attaches a file, `!git status` runs a command and shows the agent its output, `?`
shows every key, ⇧⇥ switches between ask and auto mode.

`cordata run` needs no setting for the network. Each worker reaches only its own hosts through an allow-only proxy the run serves for as long as it runs: Claude Code `api.anthropic.com:443`, `claude.ai:443`, `platform.claude.com:443`; Antigravity `*.googleapis.com:443`; the Ollama worker's own client talks only to `ollama.com:443` and runs commands offline. The Seatbelt sandbox shuts every other route, DNS included. `orchestrator.egress` in `~/.cordata/settings.json` adds hosts (for example a package registry) to every family's list. `--allow-direct` turns the proxy off for one run and prints a warning: the CLIs then reach any host, still inside the Seatbelt sandbox. Before a run says it started, it checks its workers, routing settings, egress rules and sandbox, and refuses with the fix (exit 2 or 78) without doing anything. The spend cap (`--max-usd`, default 2) bounds pay-as-you-go spend; it bounds Claude Code and Antigravity's list-price estimates too only when you set it yourself. Set `orchestrator.pools` to your real plans so handoffs happen at the right moment. Details: [docs/orchestrator.md](docs/orchestrator.md).

## Documentation

- [Orchestrator](docs/orchestrator.md): roles, dispatch, quota, handoffs
- [Terminal client](apps/acp-tui/README.md): keys, prompt box, what the chat does not have
- [Native app](docs/app.md): Cordata.app
- [Settings](docs/settings.md): every setting, including tool hooks
- [Auto mode](docs/auto-mode.md): what auto mode allows without asking, and the folded transcript
- [Claude Code hooks for the app's terminal](docs/hooks.md): declare agent state over OSC 7501
- [Architecture](ARCHITECTURE.md) · [Threat model](THREAT_MODEL.md) · [Security](SECURITY.md)

## Development

```bash
make verify          # secrets scan, layer/env/file-size checks, terminal workspace tests; exit 0 or fail (ARGS=--all adds the app's)
make tui-test        # terminal workspace tests (offline; no model or key needed)
make app-test        # native app tests
make app-check       # clippy -D warnings on the app's crates, cargo-deny, gpui snapshot proof
make secrets         # no credential in the tree
cordata doctor --docs   # doc sections whose covered code changed since review
```

Contributor and agent rules are in [AGENTS.md](AGENTS.md).

## License

MIT
