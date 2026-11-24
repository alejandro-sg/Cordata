use super::*;

fn repo(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (path, body) in files {
        let p = dir.path().join(path);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }
    dir
}

#[test]
fn every_grammar_query_compiles() {
    for (lang, q) in QUERIES.iter() {
        assert!(q.is_some(), "{lang:?}");
    }
}

#[test]
fn words_split_identifiers_and_drop_noise() {
    assert_eq!(words("parseMcpConfig"), ["parse", "mcp", "config"]);
    assert_eq!(words("parse_mcp_config(x)"), ["parse", "mcp", "config"]);
    assert_eq!(words("where is the HTTPServer"), ["httpserver"]);
}

#[test]
fn finds_definitions_in_each_language() {
    let dir = repo(&[
        ("a.rs", "pub struct Ledger;\nimpl Ledger { pub fn charge(&self) {} }\npub trait Pool {}\n"),
        ("b.py", "class Vault:\n    def unlock(self):\n        pass\n"),
        ("c.ts", "export function route(x: number) { return x }\nexport class Router {}\ninterface Opts {}\n"),
        ("d.go", "package d\nfunc Serve() {}\ntype Server struct{}\n"),
        ("e.js", "function draw() {}\n"),
    ]);
    let mut map = RepoMap::new(dir.path());
    let r = map.refresh();
    assert_eq!(r.files, 5);
    let names: HashSet<String> = map.files.values().flat_map(|f| f.defs.iter().map(|d| d.name.clone())).collect();
    for want in ["Ledger", "charge", "Pool", "Vault", "unlock", "route", "Router", "Serve", "Server", "draw"] {
        assert!(names.contains(want), "{want} missing from {names:?}");
    }
}

#[test]
fn the_used_definition_outranks_the_unused_and_the_question_steers() {
    let dir = repo(&[
        ("core/redact.rs", "pub fn scrub_secrets(t: &str) -> String { t.into() }\npub fn unused_helper() {}\n"),
        ("ui/a.rs", "fn a() { scrub_secrets(\"x\"); }\n"),
        ("ui/b.rs", "fn b() { scrub_secrets(\"y\"); }\n"),
        ("net/socket.rs", "pub fn open_socket_listener() {}\n"),
    ]);
    let mut map = RepoMap::new(dir.path());
    map.refresh();
    let top = map.search("", &[], 1);
    assert_eq!(top[0].def.name, "scrub_secrets", "referenced from two files");
    let steered = map.search("open a socket listener", &[], 1);
    assert_eq!(steered[0].def.name, "open_socket_listener");
}

#[test]
fn the_render_keeps_to_its_budget_and_refresh_reparses_only_changes() {
    let body: String = (0..400).map(|i| format!("pub fn function_number_{i}() {{}}\n")).collect();
    let dir = repo(&[("big.rs", &body), ("small.rs", "pub fn tiny() {}\n")]);
    let mut map = RepoMap::new(dir.path());
    assert_eq!(map.refresh().parsed, 2);
    let out = map.render("", &[], 200);
    assert!(out.len() <= 200 * CHARS_PER_TOKEN, "{}", out.len());
    assert!(out.contains("│ pub fn"), "{out}");
    assert_eq!(map.refresh().parsed, 0, "nothing changed");
    std::thread::sleep(std::time::Duration::from_millis(10));
    std::fs::write(dir.path().join("small.rs"), "pub fn tiny() {}\npub fn tinier() {}\n").unwrap();
    assert_eq!(map.refresh().parsed, 1);
    std::fs::remove_file(dir.path().join("big.rs")).unwrap();
    assert_eq!(map.refresh().files, 1);
}

#[test]
fn multibyte_text_near_a_definition_does_not_lose_the_file() {
    let body = format!("def f():\n    x = '{}'\n", "é".repeat(400));
    let dir = repo(&[("a.py", &body), ("b.py", "def g():\n    pass\n")]);
    let mut map = RepoMap::new(dir.path());
    let r = map.refresh();
    assert_eq!((r.files, r.defs), (2, 2));
    assert_eq!(map.refresh().parsed, 0);
}

#[test]
fn the_code_outranks_its_tests() {
    let dir = repo(&[
        ("src/store.rs", "/// Writes the session to disk.\npub fn save_session() {}\n#[cfg(test)]\nmod tests {\n    fn save_session_round_trips() { super::save_session(); }\n}\n"),
        ("tests/store_test.rs", "fn save_session_twice() {}\n"),
    ]);
    let mut map = RepoMap::new(dir.path());
    map.refresh();
    let hits = map.search("save session", &[], 3);
    assert_eq!(hits[0].def.name, "save_session");
    assert!(hits[1..].iter().all(|h| h.def.test), "{hits:?}");
    assert!(is_test_path(Path::new("web/src/a.test.ts")) && is_test_path(Path::new("pkg/x_test.go")) && !is_test_path(Path::new("src/testing.rs")));
}

#[test]
fn ignored_files_stay_out() {
    let dir = repo(&[(".gitignore", "target/\n"), ("target/gen.rs", "pub fn generated() {}\n"), ("src/lib.rs", "pub fn real() {}\n")]);
    let mut map = RepoMap::new(dir.path());
    map.refresh();
    assert!(map.render("", &[], 500).contains("real") && !map.render("", &[], 500).contains("generated"));
}

/// T8: a cut map says how much it cut and what budget would fit it all; T6: every word of the question gets a seed.
#[test]
fn the_cut_is_counted_and_every_question_word_is_seeded() {
    let mut body: String = (0..300).map(|i| format!("/// Format the ledger entry number {i}.\npub fn ledger_entry_format_{i}() {{}}\n")).collect();
    body.push_str("pub fn rotate_signing_key() {}\n");
    let dir = repo(&[("a.rs", &body)]);
    let mut map = RepoMap::new(dir.path());
    map.refresh();
    let out = map.render("ledger entry rotate", &[], 120);
    assert!(out.len() <= 120 * CHARS_PER_TOKEN, "{}", out.len());
    assert!(out.contains("rotate_signing_key"), "the word `rotate` gets its seed even though `ledger` matches 300 times: {out}");
    let notice = out.lines().last().unwrap();
    assert!(notice.starts_with('…') && notice.contains("definitions cut; tokens="), "{notice}");
    let fits: usize = notice.split("tokens=").nth(1).unwrap().split(' ').next().unwrap().parse().unwrap();
    assert!(!map.render("ledger entry rotate", &[], fits).contains("definitions cut"), "the named budget fits it all");
    assert!(map.render("ledger entry rotate", &[], 1).len() <= CHARS_PER_TOKEN, "a tiny budget is kept too");
}

/// A name every file uses (a logger) is a hub: it no longer outranks the definition that the code actually leans on.
#[test]
fn hubs_do_not_take_over_the_graph() {
    let mut files: Vec<(String, String)> = (0..10).map(|i| (format!("m{i}.rs"), format!("pub fn work_{i}() {{ log_line(); log_line(); log_line(); }}\n"))).collect();
    files.push(("util.rs".into(), "pub fn log_line() {}\n".into()));
    files.push(("core.rs".into(), "pub fn parse_ledger_entries() {}\n".into()));
    files.push(("use_a.rs".into(), "pub fn a() { parse_ledger_entries(); }\n".into()));
    files.push(("use_b.rs".into(), "pub fn b() { parse_ledger_entries(); }\n".into()));
    let refs: Vec<(&str, &str)> = files.iter().map(|(p, b)| (p.as_str(), b.as_str())).collect();
    let dir = repo(&refs);
    let mut map = RepoMap::new(dir.path());
    map.refresh();
    let hits = map.search("", &[], 3);
    assert_eq!(hits[0].def.name, "parse_ledger_entries", "{hits:?}");
}

/// A plugin adds an extension: here Rust's grammar for `.rsx` files, which the built-ins skip.
#[test]
fn a_language_plugin_maps_new_extensions() {
    struct RustAgain;
    impl LanguagePlugin for RustAgain {
        fn name(&self) -> &str {
            "rust-again"
        }
        fn extensions(&self) -> &[&str] {
            &["rsx"]
        }
        fn language(&self) -> tree_sitter::Language {
            tree_sitter_rust::LANGUAGE.into()
        }
        fn tags_query(&self) -> String {
            tree_sitter_rust::TAGS_QUERY.into()
        }
        fn test_marker(&self) -> Option<&str> {
            Some("#[cfg(test)]")
        }
    }
    let dir = repo(&[("ui.rsx", "pub fn render_widget() {}\n#[cfg(test)]\nmod t { fn checks_widget() {} }\n")]);
    let mut plain = RepoMap::new(dir.path());
    plain.refresh();
    assert!(plain.search("render widget", &[], 5).is_empty(), "the built-ins skip .rsx");
    let mut map = RepoMap::new(dir.path()).with_language(RustAgain).unwrap();
    map.refresh();
    let hits = map.search("render widget", &[], 5);
    assert_eq!(hits[0].def.name, "render_widget", "{hits:?}");
    assert!(hits.iter().any(|h| h.def.name == "checks_widget" && h.def.test), "the plugin's test marker applies");
    struct Broken;
    impl LanguagePlugin for Broken {
        fn name(&self) -> &str {
            "broken"
        }
        fn extensions(&self) -> &[&str] {
            &["rs"]
        }
        fn language(&self) -> tree_sitter::Language {
            tree_sitter_rust::LANGUAGE.into()
        }
        fn tags_query(&self) -> String {
            "(this is not a query".into()
        }
    }
    let refused = RepoMap::new(dir.path()).with_language(Broken).err().unwrap();
    assert!(refused.contains("broken"), "a broken plugin is refused, so it cannot switch Rust off: {refused}");
}

/// On this repository: `cargo test --release -p harness-repomap bench_ -- --ignored --nocapture` (scripts/bench.sh).
#[cfg(test)]
mod bench {
use super::*;

/// (question, a definition that answers it, the file it lives in)
const QUESTIONS: &[(&str, &str, &str)] = &[
    ("where are credentials masked before drawing text", "shown", "cordata-view/src/lib.rs"),
    ("agy worker sandbox rules for its home state", "agy_home_rules", "worker-cli/src/scope.rs"),
    ("which mcp servers start in an untrusted project folder", "configured", "harness-mcp/src/lib.rs"),
    ("orchestrator posts a system message to the run bus", "post_system", "peer-bus/src/lib.rs"),
    ("save chat session history to disk", "save_in", "harness-core/src/history.rs"),
    ("current git worktree detection", "current_worktree", "git_ops.rs"),
    ("does this tool call need approval", "needs_approval", "harness-tools/src/builtin.rs"),
    ("kill the process group of a worker", "kill_group", "worker-cli/src/cli.rs"),
];

/// What an agent does without a map: `code_search` for the question's words (200 matching lines at most, as the
/// native tool caps it), then reads the three files with the most matches in full.
fn grep_and_read(map: &RepoMap, query: &str) -> (usize, Vec<PathBuf>) {
    let terms = words(query);
    let mut lines = 0usize;
    let mut chars = 0usize;
    let mut per_file: Vec<(usize, PathBuf, usize)> = Vec::new();
    for rel in map.files.keys() {
        let Ok(text) = std::fs::read_to_string(map.root.join(rel)) else { continue };
        let mut hits = 0;
        for line in text.lines() {
            let lower = line.to_lowercase();
            if terms.iter().any(|t| lower.contains(t.as_str())) {
                hits += 1;
                if lines < 200 {
                    lines += 1;
                    chars += rel.as_os_str().len() + 8 + line.len().min(200);
                }
            }
        }
        if hits > 0 {
            per_file.push((hits, rel.clone(), text.len()));
        }
    }
    per_file.sort_by_key(|f| std::cmp::Reverse(f.0));
    let read: Vec<PathBuf> = per_file.iter().take(3).map(|(_, p, _)| p.clone()).collect();
    chars += per_file.iter().take(3).map(|(_, _, len)| len).sum::<usize>();
    (chars / CHARS_PER_TOKEN, read)
}

/// The same answers asked the way a person would, with few of the code's own words.
const PARAPHRASED: &[(&str, &str, &str)] = &[
    ("stop secrets from appearing on screen", "shown", "cordata-view/src/lib.rs"),
    ("keep a confined coding agent from overwriting its own executable", "agy_home_rules", "worker-cli/src/scope.rs"),
    ("decide which external tool servers to launch for a repository", "configured", "harness-mcp/src/lib.rs"),
    ("broadcast what a finished step found to the other agents", "post_system", "peer-bus/src/lib.rs"),
    ("persist the conversation so it can be resumed later", "save_in", "harness-core/src/history.rs"),
    ("figure out which checkout of the repository the user is in", "current_worktree", "git_ops.rs"),
    ("require a person to say yes before a tool changes anything", "needs_approval", "harness-tools/src/builtin.rs"),
    ("terminate a child program together with everything it spawned", "kill_group", "worker-cli/src/cli.rs"),
];

fn quality(map: &RepoMap, set: &[(&str, &str, &str)]) -> (Vec<usize>, f64, usize, usize) {
    let ranks: Vec<usize> = set
        .iter()
        .map(|(q, def, file)| map.search(q, &[], 500).iter().position(|h| h.def.name == *def && h.path.to_string_lossy().ends_with(file)).map_or(501, |p| p + 1))
        .collect();
    let mrr = ranks.iter().map(|r| 1.0 / *r as f64).sum::<f64>() / set.len() as f64;
    let in_map = |budget: usize| set.iter().filter(|(q, def, file)| map.search(q, &[], 500).iter().take_while({
        let mut used = 0;
        move |h| { used += h.def.sig.len() + 8; used <= budget * CHARS_PER_TOKEN }
    }).any(|h| h.def.name == *def && h.path.to_string_lossy().ends_with(file))).count();
    (ranks.clone(), mrr, in_map(256), in_map(1024))
}

#[test]
#[ignore]
fn bench_ranking_words_versus_meaning() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut plain = RepoMap::new(&root);
    plain.refresh();
    let mut rows = vec![("graph+BM25", plain)];
    for model in ["potion-base-8M", "potion-code-16M"] {
        let dir = harness_security::env::var_home().map(PathBuf::from).unwrap_or_default().join(".cordata/models").join(model);
        let start = Instant::now();
        let Some(e) = Embedder::load(&dir) else {
            println!("BENCH ranking: {model} not loaded (build with --features embed and put the model in {})", dir.display());
            continue;
        };
        let load = start.elapsed().as_secs_f64() * 1e3;
        let mut map = RepoMap::new(&root).with_embedder(Some(std::sync::Arc::new(e)));
        let r = map.refresh();
        println!("BENCH ranking: {model} load {load:.0}ms, index with embeddings {:.0}ms ({} definitions)", r.ms, r.defs);
        rows.push((model, map));
    }
    for (name, map) in &rows {
        let start = Instant::now();
        let (r1, m1, s1, b1) = quality(map, QUESTIONS);
        let (r2, m2, s2, b2) = quality(map, PARAPHRASED);
        let per_q = start.elapsed().as_secs_f64() * 1e3 / (2 * QUESTIONS.len()) as f64;
        println!("BENCH ranking {name:<16} code words: MRR {m1:.2} ranks {r1:?} in 256/1024 tok {s1}/{b1} | paraphrased: MRR {m2:.2} ranks {r2:?} in 256/1024 tok {s2}/{b2} | {per_q:.1}ms/query");
    }
}

#[test]
#[ignore]
fn bench_repomap_on_this_repository() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut map = RepoMap::new(&root);
    let cold = map.refresh();
    let warm = map.refresh();
    println!("BENCH repomap index: {} files, {} definitions, cold {:.0}ms, warm refresh {:.1}ms", cold.files, cold.defs, cold.ms, warm.ms);
    let (mut map_hits, mut grep_hits, mut map_tokens, mut grep_tokens, mut ms) = (0, 0, 0, 0, 0.0);
    for (q, def, file) in QUESTIONS {
        let start = Instant::now();
        let out = map.render(q, &[], 1024);
        ms += start.elapsed().as_secs_f64() * 1e3;
        let found = out.split('\n').scan(String::new(), |cur, line| {
            if !line.starts_with(' ') {
                *cur = line.to_owned();
            }
            Some((cur.clone(), line.to_owned()))
        }).any(|(path, line)| path.ends_with(file) && line.contains(&format!(" {def}")));
        let (tokens, read) = grep_and_read(&map, q);
        let grep_found = read.iter().any(|p| p.to_string_lossy().ends_with(file));
        map_hits += usize::from(found);
        grep_hits += usize::from(grep_found);
        map_tokens += out.len() / CHARS_PER_TOKEN;
        grep_tokens += tokens;
        println!("BENCH   {:<58} map {} {:>4} tok | grep+read {} {:>6} tok", q, if found { "✓" } else { "✗" }, out.len() / CHARS_PER_TOKEN, if grep_found { "✓" } else { "✗" }, tokens);
    }
    let n = QUESTIONS.len();
    let ranks: Vec<usize> = QUESTIONS
        .iter()
        .map(|(q, def, file)| map.search(q, &[], 500).iter().position(|h| h.def.name == *def && h.path.to_string_lossy().ends_with(file)).map_or(501, |p| p + 1))
        .collect();
    let mrr = ranks.iter().map(|r| 1.0 / *r as f64).sum::<f64>() / n as f64;
    let small = QUESTIONS.iter().filter(|(q, def, file)| {
        let out = map.render(q, &[], 256);
        out.contains(&format!(" {def}")) && out.contains(file)
    }).count();
    println!("BENCH repomap: rank of the answer {ranks:?} (MRR {mrr:.2}); in a 256-token map {small}/{n}");
    println!(
        "BENCH repomap: answer in context {map_hits}/{n} with {} tokens/question ({:.1}ms/query) | grep+read {grep_hits}/{n} with {} tokens/question",
        map_tokens / n,
        ms / n as f64,
        grep_tokens / n
    );
}
}
