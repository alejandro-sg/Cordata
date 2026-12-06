//! `harness-bench`                              prints the measured baseline as JSON
//! `harness-bench --write P`                    records it to `P`
//! `harness-bench --check P [--max-regress N]`  recomputes and fails on difference (or regression > N); a file whose
//!                                              `kind` is `shunt` is checked against the shunt bench, exactly
//! `harness-bench shunt [--write P]`            prints (or records) the shunt bench (shunt plan S7)
//! `harness-bench --time [--runs N] -- CMD ARGS…`  prints the median wall time of `CMD` in ms (for `make bench`)
//! `harness-bench repomap --embed off --min-mrr-code-from P`  fails if the repo map's code-word MRR fell below P's

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(code) => code,
        Err(message) => {
            eprintln!("harness-bench: {message}");
            ExitCode::from(2)
        }
    }
}

fn run(args: &[String]) -> Result<ExitCode, String> {
    match args.first().map(String::as_str) {
        None => {
            println!("{}", pretty(&measured()?));
            Ok(ExitCode::SUCCESS)
        }
        Some("--write") => {
            let path = args.get(1).ok_or("--write needs a path")?;
            let text = format!("{}\n", pretty(&measured()?));
            if let Some(dir) = std::path::Path::new(path).parent().filter(|d| !d.as_os_str().is_empty()) {
                std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            }
            std::fs::write(path, text).map_err(|e| format!("{path}: {e}"))?;
            println!("harness-bench: baseline written to {path}");
            Ok(ExitCode::SUCCESS)
        }
        Some("--check" | "--max-regress") => {
            let mut path: Option<&str> = None;
            let mut max_regress: Option<f64> = None;
            let mut i = 0;
            while i < args.len() {
                match args[i].as_str() {
                    "--check" => {
                        path = Some(args.get(i + 1).map(String::as_str).ok_or("--check needs a path")?);
                        i += 2;
                    }
                    "--max-regress" => {
                        let raw = args.get(i + 1).ok_or("--max-regress needs a number")?;
                        let val: f64 = raw.parse().map_err(|_| format!("invalid --max-regress value `{raw}`"))?;
                        if !val.is_finite() || val < 0.0 {
                            return Err(format!("--max-regress must be non-negative, got `{raw}`"));
                        }
                        max_regress = Some(val);
                        i += 2;
                    }
                    other => return Err(format!("unknown argument {other}")),
                }
            }
            let path = path.ok_or("--check needs a path")?;
            let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
            let kind = serde_json::from_str::<serde_json::Value>(&text).ok().and_then(|v| v["kind"].as_str().map(str::to_owned));
            if kind.as_deref() == Some(harness_bench::shunt::KIND) {
                return shunt_check(path, &text);
            }
            let recorded: harness_bench::Baseline = serde_json::from_str(&text).map_err(|e| format!("{path}: {e}"))?;
            let current = measured()?;
            if let Some(limit) = max_regress {
                let reg = harness_bench::regressions(&recorded, &current, limit);
                if reg.is_empty() {
                    println!("harness-bench: matches {path} (max-regress {limit})");
                    return Ok(ExitCode::SUCCESS);
                }
                eprintln!("harness-bench: regression against {path} (max-regress {limit}):");
                reg.iter().for_each(|r| eprintln!("  {r}"));
                return Ok(ExitCode::FAILURE);
            }
            let diff = harness_bench::differences(&recorded, &current);
            if diff.is_empty() {
                println!("harness-bench: matches {path}");
                return Ok(ExitCode::SUCCESS);
            }
            eprintln!("harness-bench: differs from {path} (re-record with --write if the change is intended):");
            diff.iter().for_each(|d| eprintln!("  {d}"));
            Ok(ExitCode::FAILURE)
        }
        Some("--time") => {
            let (runs, rest) = match args.get(1).map(String::as_str) {
                Some("--runs") => (args.get(2).and_then(|n| n.parse().ok()).ok_or("--runs needs a number")?, &args[3..]),
                _ => (11, &args[1..]),
            };
            let rest = rest.strip_prefix(&["--".to_owned()][..]).unwrap_or(rest);
            let (program, program_args) = rest.split_first().ok_or("--time needs a command")?;
            let ms = harness_bench::timing::median_ms(program, program_args, runs).map_err(|e| format!("{program}: {e}"))?;
            println!("{ms:.1}");
            Ok(ExitCode::SUCCESS)
        }
        Some("repomap") => repomap(&args[1..]),
        Some("shunt") => {
            let text = format!("{}\n", serde_json::to_string_pretty(&harness_bench::shunt::measure()).expect("serializes"));
            match (args.get(1).map(String::as_str), args.get(2)) {
                (None, _) => print!("{text}"),
                (Some("--write"), Some(path)) => {
                    std::fs::write(path, text).map_err(|e| format!("{path}: {e}"))?;
                    println!("harness-bench: shunt bench written to {path}");
                }
                _ => return Err("usage: harness-bench shunt [--write P]".into()),
            }
            Ok(ExitCode::SUCCESS)
        }
        Some(other) => Err(format!("unknown argument {other}")),
    }
}

fn measured() -> Result<harness_bench::Baseline, String> {
    harness_bench::measure().map_err(|e| format!("could not set up the fixtures: {e}"))
}

fn pretty(baseline: &harness_bench::Baseline) -> String {
    serde_json::to_string_pretty(baseline).expect("baseline serializes")
}

/// `harness-bench repomap --embed off --min-mrr-code-from P`: the repo map's code-word MRR on the synthetic project,
/// embedder off, must not fall below the `mrr_code_words` recorded in `P` (harness RFC M8b gate).
fn repomap(args: &[String]) -> Result<ExitCode, String> {
    let (mut embed_off, mut floor_from) = (true, None);
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--embed" => embed_off = it.next().is_some_and(|v| v == "off"),
            "--min-mrr-code-from" => floor_from = it.next().cloned(),
            other => return Err(format!("repomap: unknown argument {other}")),
        }
    }
    if !embed_off {
        return Err("repomap: only --embed off is hermetic; the model-backed bench is `make bench`".into());
    }
    let measured = measured()?;
    println!("harness-bench repomap: code-word MRR {:.4} (embedder off), ranks {:?}", measured.mrr_code_words, measured.ranks);
    let Some(path) = floor_from else { return Ok(ExitCode::SUCCESS) };
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{path}: {e}"))?;
    let recorded: harness_bench::Baseline = serde_json::from_str(&text).map_err(|e| format!("{path}: {e}"))?;
    if measured.mrr_code_words + 1e-9 < recorded.mrr_code_words {
        eprintln!("harness-bench repomap: code-word MRR fell from {:.4} to {:.4}", recorded.mrr_code_words, measured.mrr_code_words);
        return Ok(ExitCode::FAILURE);
    }
    println!("harness-bench repomap: at or above {:.4} from {path}", recorded.mrr_code_words);
    Ok(ExitCode::SUCCESS)
}

fn shunt_check(path: &str, text: &str) -> Result<ExitCode, String> {
    let recorded: harness_bench::shunt::ShuntBaseline = serde_json::from_str(text).map_err(|e| format!("{path}: {e}"))?;
    let diff = harness_bench::shunt::differences(&recorded, &harness_bench::shunt::measure());
    if diff.is_empty() {
        println!("harness-bench: matches {path}");
        return Ok(ExitCode::SUCCESS);
    }
    eprintln!("harness-bench: differs from {path} (re-record with `harness-bench shunt --write {path}` if intended):");
    diff.iter().for_each(|d| eprintln!("  {d}"));
    Ok(ExitCode::FAILURE)
}
