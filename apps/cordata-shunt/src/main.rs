//! `cordata-shunt hook --host claude|agy|grok` · `cordata-shunt mcp` · `cordata-shunt install --host H [--user] [--yes]
//! [--print] [--remove]` · `cordata-shunt ledger`. See the library docs.

use std::io::{BufRead as _, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use cordata_shunt::{config::Config, hook, install, ledger, mcp};

const USAGE: &str = "usage: cordata-shunt hook --host claude|agy|grok | mcp | install --host H [--user] [--yes] [--print] [--remove] | ledger";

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

fn run(args: &[String]) -> Result<ExitCode, String> {
    match args.first().map(String::as_str) {
        Some("hook") => {
            let host = hook::parse_host(value(args, "--host").ok_or("hook needs --host")?)?;
            let policy = Config::load(home().as_deref()).map(|c| c.policy()).unwrap_or_default();
            let mut input = String::new();
            let _ = std::io::stdin().take(8 << 20).read_to_string(&mut input);
            let (out, decision) = hook::respond(host, policy, &input, &cwd());
            println!("{out}");
            if let (Some((shunt_core::Decision::Deny { .. }, avoided)), Some(home)) = (decision, home()) {
                let host = value(args, "--host").map(str::to_owned);
                let _ = ledger::append(&home, &ledger::Entry { ts: ledger::now(), kind: "deny".into(), host, avoided_est: avoided, ..Default::default() });
            }
            Ok(ExitCode::SUCCESS)
        }
        Some("mcp") => {
            let config = Config::load(home().as_deref())?;
            let server = mcp::Server { config, root: cwd(), home: home(), answerer: mcp::OllamaModel::new()? };
            server.serve(std::io::stdin().lock(), std::io::stdout().lock()).map_err(|e| e.to_string())?;
            Ok(ExitCode::SUCCESS)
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
    let path = install::target(host, scope, &cwd(), home.as_deref())?;
    let remove = flag(args, "--remove");
    if let Some(other) = install::also_loaded(host, scope, &cwd(), home.as_deref()).filter(|_| !remove) {
        if install::read_settings(&other).is_ok_and(|s| install::has_hook(&s)) {
            return Err(format!("{} already holds the cordata-shunt hook, and this host loads it from there too; \
                                installing here would run it twice", other.display()));
        }
    }
    let before = install::read_settings(&path)?;
    let after = if remove { install::without_hook(before.clone()) } else { install::with_hook(before.clone(), install::entry(host, &binary))? };
    if after == before {
        println!("{}: already as asked; nothing to write", path.display());
        return Ok(ExitCode::SUCCESS);
    }
    println!("{}", serde_json::to_string_pretty(&after).expect("serializes"));
    if !flag(args, "--yes") && !confirm(&path)? {
        println!("not written");
        return Ok(ExitCode::from(1));
    }
    install::write_settings(&path, &after)?;
    println!("written: {}", path.display());
    if host == shunt_core::Host::Grok && scope == install::Scope::Project && !remove {
        println!("grok runs project hooks once the folder is trusted: /hooks-trust in a grok session");
    }
    Ok(ExitCode::SUCCESS)
}

fn confirm(path: &Path) -> Result<bool, String> {
    print!("Write the settings above to {}? [y/N] ", path.display());
    std::io::stdout().flush().map_err(|e| e.to_string())?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line).map_err(|e| e.to_string())?;
    Ok(matches!(line.trim(), "y" | "Y" | "yes"))
}
