# Auto mode

Reference for what is built: `crates/harness-security/src/policy/auto` (the judge).

## Auto mode
<!-- covers: crates/harness-security/src/policy/auto @ d51e955 -->

`chat.mode` is `auto` (the default since 2026-12-06) or `ask`. It is read from the user settings file only; a project or local value is
ignored with a warning. In a session, ⇧⇥ cycles it, and the engine
applies the switch from the next tool call, mid-turn.

The order in the engine does not change: guard, network-off, `chat.deny`, `chat.allow`. Auto mode only replaces the
final **ask** step with `auto::judge(tool, args, cwd, policy)`, a pure function that returns `Allow(reason)` or
`Ask(reason)`. It never calls a model, so a decision is instant and tests stay hermetic.

| Call | Auto |
|---|---|
| `read_file`, `code_search`, `code_outline`, `code_map` | never asked, in either mode |
| `edit_file` inside the project or a `chat.writable` folder | allow ("edit inside the project") |
| `run_command` offline | allow ("sandboxed, offline"), unless locally destructive |
| `run_command` with network that is a read-only fetch | allow ("read-only fetch") |
| any other network command | ask ("needs the network: why") |
| MCP and other tools | ask ("auto mode does not judge tool") |

**Locally destructive** commands ask even offline: `git reset --hard|--merge|--keep`, `git clean`, `git checkout --`,
`git restore`, `git stash drop|clear`, `git branch -d`, `git push`, `rm -r`/`rm -rf`, `find -delete`, `dd of=`, and `>`
redirection onto a file. Each is matched on every segment of a chained command.

A **read-only fetch** is a single command whose program is `curl`, `wget`, `git fetch`, `git ls-remote`, `git clone`
(into the project), `gh api` with GET only, or `gh … view|list|status|diff`. Only `head`, `tail`, `wc`, `jq`, `sed -n`,
`grep` and `rg` may follow a pipe. It is refused as a fetch when it:

- sends data (`-d`, `--data*`, `-F`, `--form`, `-T`, `--upload-file`, `-X` other than GET or HEAD, `--post-data`, ...);
- pipes into a shell or interpreter (`sh`, `bash`, `zsh`, `python*`, `node`, `ruby`, `perl`);
- writes outside the project;
- contains a secret (`harness_security::redact::scrub` finds one, such as an API key in a URL);
- targets a raw IP or `localhost`-like host, or embeds `user:pass@`.

Anything `judge` cannot parse asks (fail closed).

**What does not change.** Guard refusals, `chat.deny`, `chat.network = off` and the Seatbelt sandbox all apply in
auto mode, and a network call is never remembered by "Always".

**Being seen.** An auto-allowed call emits `AppEvent::AutoAllowed { id, reason }`; the reducer keeps the reason by call
id (`auto · read-only fetch`) and adds no line of its own. An ask in auto mode puts its reason on the approval card
(`Auto mode asks: needs the network to POST`).

