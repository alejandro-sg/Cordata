//! `cordata-shunt hook --host claude|agy|grok` · `cordata-shunt mcp` · `cordata-shunt install --host H [--user] [--yes]
//! [--print] [--remove]` · `cordata-shunt ledger`. See the library docs.

use std::io::{BufRead as _, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use cordata_shunt::{config::Config, hook, install, ledger};

const USAGE: &str = "usage: cordata-shunt hook --host claude|agy|grok | mcp | install --host H [--user] [--yes] [--print] [--remove] | ledger";

const HELP: &str = "cordata-shunt: keeps oversized file reads out of a coding CLI's context; a bulk_read tool answers them on Ollama.

  cordata-shunt install --host claude|agy|grok   wire the read hook and the bulk_read tool into that CLI, for this project
      --user     the hook for every project (the CLI's user settings); the bulk_read tool stays per project
      --print    print the settings to add by hand; change nothing
      --yes      write without asking
      --remove   take it out again
  cordata-shunt ledger                            reads blocked and tokens avoided so far (JSON)
  cordata-shunt hook --host H                     the read hook itself (the CLI runs it; reads a hook event on stdin)
  cordata-shunt mcp                               the bulk_read tool server (the CLI runs it, over stdio)

Settings: shunt.* in ~/.cordata/settings.json (docs/settings.md). The answering model must be an Ollama model.";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(code) => code,
        Err(message) => {
            eprintln!("cordata-shunt: {message}");
            ExitCode::from(2)
        }
    }
}

fn flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

fn value<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).map(String::as_str)
}

fn home() -> Option<PathBuf> {
    harness_security::env::cordata_home()
}

fn cwd() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// The binary `mcp` runs (`apps/cordata-shunt-mcp`).
const MCP_SERVER: &str = "cordata-shunt-mcp";

/// [`MCP_SERVER`] beside this binary (as run, then with links resolved: `make cli` links the binaries), else on an
/// absolute `PATH` entry.
fn mcp_server() -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt as _;
    let runnable = |p: &Path| p.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    let exe = std::env::current_exe().ok();
    let beside = [exe.clone(), exe.and_then(|e| e.canonicalize().ok())].into_iter().flatten().filter_map(|e| e.parent().map(|d| d.join(MCP_SERVER)));
    let on_path = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).filter(|d| d.is_absolute()).map(|d| d.join(MCP_SERVER)).collect::<Vec<_>>()).unwrap_or_default();
    beside.chain(on_path).find(|p| runnable(p))
}

fn run(args: &[String]) -> Result<ExitCode, String> {
    match args.first().map(String::as_str) {
        None | Some("-h" | "--help" | "help") => {
            println!("{HELP}");
            Ok(ExitCode::SUCCESS)
        }
        Some(_) if flag(args, "--help") || flag(args, "-h") => {
            println!("{HELP}");
            Ok(ExitCode::SUCCESS)
        }
        Some("hook") => {
            let host = hook::parse_host(value(args, "--host").ok_or("hook needs --host")?)?;
            let policy = Config::load(home().as_deref()).map(|c| c.policy()).unwrap_or_default();
            let mut input = String::new();
            let _ = std::io::stdin().take(8 << 20).read_to_string(&mut input);
            let (out, decision) = hook::respond(host, policy, &input, &cwd());
            println!("{out}");
            if let (Some((shunt_core::Decision::Deny { .. }, avoided)), Some(target)) = (decision, ledger::target(home().as_deref())) {
                let host = value(args, "--host").map(str::to_owned);
                let _ = ledger::append_at(&target, &ledger::Entry { ts: ledger::now(), kind: "deny".into(), host, avoided_est: avoided, ..Default::default() });
            }
            Ok(ExitCode::SUCCESS)
        }
        Some("mcp") => {
            // The answerer links the model client, so it is its own binary and the hook (every tool call) stays small.
            // `exec` keeps this process's stdio, folder and environment: the server is what this command always ran.
            use std::os::unix::process::CommandExt as _;
            let server = mcp_server().ok_or(format!("{MCP_SERVER} is not beside this binary or on PATH; build it with `make tui-build`"))?;
            let err = std::process::Command::new(&server).exec();
            Err(format!("{}: {err}", server.display()))
        }
        Some("install") => install_cmd(args),
        Some("ledger") => {
            let home = home().ok_or("no Cordata home")?;
            println!("{}", serde_json::to_string_pretty(&ledger::totals(&home)).expect("serializes"));
            Ok(ExitCode::SUCCESS)
        }
        _ => Err(USAGE.into()),
    }
}

fn install_cmd(args: &[String]) -> Result<ExitCode, String> {
    let host = hook::parse_host(value(args, "--host").ok_or("install needs --host")?)?;
    let binary = std::env::current_exe().map_err(|e| e.to_string())?;
    if flag(args, "--print") {
        println!("{}", serde_json::to_string_pretty(&install::print_doc(host, &binary)).expect("serializes"));
        return Ok(ExitCode::SUCCESS);
    }
    let scope = if flag(args, "--user") { install::Scope::User } else { install::Scope::Project };
    let home = harness_security::env::user_home();
    let cwd = cwd();
    let path = install::target(host, scope, &cwd, home.as_deref())?;
    let remove = flag(args, "--remove");
    if let Some(other) = install::also_loaded(host, scope, &cwd, home.as_deref()).filter(|_| !remove)
        && install::read_settings(&other).is_ok_and(|s| install::has_hook(&s))
    {
        return Err(format!("{} already holds the cordata-shunt hook, and this host loads it from there too; \
                            installing here would run it twice", other.display()));
    }
    // The hook file, then (in a project) the MCP server the deny reason points the model at.
    type Edit<'a> = Box<dyn Fn(serde_json::Value) -> Result<serde_json::Value, String> + 'a>;
    let mut writes: Vec<(PathBuf, serde_json::Value, serde_json::Value, Edit)> = Vec::new();
    let before = install::read_settings(&path)?;
    let after = if remove { install::without_hook(before.clone()) } else { install::with_hook(before.clone(), install::entry(host, &binary))? };
    let hook_edit: Edit = Box::new(|v| if remove { Ok(install::without_hook(v)) } else { install::with_hook(v, install::entry(host, &binary)) });
    writes.push((path, before, after, hook_edit));
    if scope == install::Scope::Project {
        let mcp = install::mcp_target(&cwd);
        let before = install::read_settings(&mcp)?;
        let others_keep_it = [shunt_core::Host::Claude, shunt_core::Host::Grok].into_iter().filter(|h| *h != host).any(|h| {
            install::target(h, scope, &cwd, home.as_deref()).ok().and_then(|p| install::read_settings(&p).ok()).is_some_and(|s| install::has_hook(&s))
        });
        let after = match (remove, others_keep_it) {
            (false, _) => install::with_mcp(before.clone(), &binary)?,
            (true, false) => install::without_mcp(before.clone()),
            (true, true) => before.clone(),
        };
        let (bin_ref, keep) = (&binary, others_keep_it);
        let mcp_edit: Edit = Box::new(move |v| match (remove, keep) {
            (false, _) => install::with_mcp(v, bin_ref),
            (true, false) => Ok(install::without_mcp(v)),
            (true, true) => Ok(v),
        });
        writes.push((mcp, before, after, mcp_edit));
    }
    writes.retain(|(_, before, after, _)| before != after);
    if writes.is_empty() {
        println!("already as asked; nothing to write");
        return Ok(ExitCode::SUCCESS);
    }
    for (path, _, after, _) in &writes {
        println!("{}:\n{}", path.display(), serde_json::to_string_pretty(after).expect("serializes"));
    }
    let paths: Vec<&Path> = writes.iter().map(|(p, ..)| p.as_path()).collect();
    if !flag(args, "--yes") && !confirm(&paths)? {
        println!("not written");
        return Ok(ExitCode::from(1));
    }
    for (path, before, after, edit) in writes {
        install::write_settings_rebased(&path, &before, &after, edit)?;
        println!("written: {}", path.display());
    }
    if remove {
        return Ok(ExitCode::SUCCESS);
    }
    match (host, scope) {
        (shunt_core::Host::Grok, install::Scope::Project) => println!("grok runs project hooks once the folder is trusted: /hooks-trust in a grok session"),
        (shunt_core::Host::Claude, install::Scope::Project) => println!("claude asks once before it starts the project's cordata_shunt MCP server"),
        (_, install::Scope::User) => println!(
            "user-wide hook only; register the MCP server yourself: claude mcp add --scope user cordata_shunt -- {} mcp",
            binary.display()
        ),
        _ => {}
    }
    Ok(ExitCode::SUCCESS)
}

fn confirm(paths: &[&Path]) -> Result<bool, String> {
    let names: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
    print!("Write the above to {}? [y/N] ", names.join(" and "));
    std::io::stdout().flush().map_err(|e| e.to_string())?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line).map_err(|e| e.to_string())?;
    Ok(matches!(line.trim(), "y" | "Y" | "yes"))
}
