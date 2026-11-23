//! Synthetic fixtures, generated here and nowhere else: a small Rust project with known definitions, questions about
//! it whose answers are known, and scripted agent sessions. Nothing is read from a real session (those are private).
//! Bump [`FIXTURE_VERSION`] whenever anything in this file changes what the bench measures.

use std::path::Path;

/// Recorded in the baseline; a changed fixture is a different benchmark, not a regression.
pub const FIXTURE_VERSION: u32 = 1;

/// One definition of the synthetic project: file, name, doc comment, the definitions it calls.
pub struct Def {
    pub file: &'static str,
    pub name: &'static str,
    pub doc: &'static str,
    pub calls: &'static [&'static str],
}

pub const DEFS: &[Def] = &[
    Def { file: "src/ledger.rs", name: "append_entry", doc: "Append one entry to the ledger file, flushing it to disk.", calls: &["format_currency"] },
    Def { file: "src/ledger.rs", name: "replay_ledger", doc: "Rebuild every account balance by replaying the ledger entries in order.", calls: &["append_entry", "sum_line_items"] },
    Def { file: "src/ledger.rs", name: "compact_ledger", doc: "Rewrite the ledger keeping only the latest balance per account.", calls: &["replay_ledger"] },
    Def { file: "src/auth.rs", name: "verify_token", doc: "Check a bearer token's signature and its expiry time.", calls: &["rotate_signing_key"] },
    Def { file: "src/auth.rs", name: "rotate_signing_key", doc: "Replace the signing key and keep the previous one for a grace period.", calls: &[] },
    Def { file: "src/auth.rs", name: "hash_password", doc: "Derive a salted password hash with a slow key derivation function.", calls: &[] },
    Def { file: "src/http.rs", name: "route_request", doc: "Dispatch an HTTP request to its handler by method and path.", calls: &["parse_headers", "verify_token", "write_response"] },
    Def { file: "src/http.rs", name: "parse_headers", doc: "Split raw header lines into lowercase names and trimmed values.", calls: &[] },
    Def { file: "src/http.rs", name: "write_response", doc: "Serialize a status line, headers and body onto the socket.", calls: &[] },
    Def { file: "src/cache.rs", name: "evict_oldest", doc: "Drop the least recently used cache entry when the cache is full.", calls: &[] },
    Def { file: "src/cache.rs", name: "cache_lookup", doc: "Find a cached value by key and mark it recently used.", calls: &[] },
    Def { file: "src/cache.rs", name: "cache_insert", doc: "Store a value under a key, evicting when over capacity.", calls: &["evict_oldest"] },
    Def { file: "src/queue.rs", name: "enqueue_job", doc: "Push a job onto the work queue with its priority.", calls: &[] },
    Def { file: "src/queue.rs", name: "retry_with_backoff", doc: "Retry a failed job with exponential backoff and jitter.", calls: &["enqueue_job", "dead_letter"] },
    Def { file: "src/queue.rs", name: "dead_letter", doc: "Move a job that failed too often to the dead letter store.", calls: &[] },
    Def { file: "src/config.rs", name: "load_settings", doc: "Read settings.toml and apply environment variable overrides.", calls: &["validate_ports", "default_timeout"] },
    Def { file: "src/config.rs", name: "validate_ports", doc: "Reject listen ports that are privileged or already taken.", calls: &[] },
    Def { file: "src/config.rs", name: "default_timeout", doc: "The request timeout used when settings name none.", calls: &[] },
    Def { file: "src/report.rs", name: "render_invoice", doc: "Render an invoice as plain text with per-line totals.", calls: &["sum_line_items", "format_currency"] },
    Def { file: "src/report.rs", name: "sum_line_items", doc: "Add up quantity times unit price over every line item.", calls: &[] },
    Def { file: "src/report.rs", name: "format_currency", doc: "Format cents as a currency amount with two decimals.", calls: &[] },
    Def { file: "src/sync.rs", name: "diff_snapshots", doc: "Compute the changes between two warehouse inventory snapshots.", calls: &[] },
    Def { file: "src/sync.rs", name: "apply_patch_set", doc: "Apply a set of inventory changes, stopping at the first conflict.", calls: &["resolve_conflict"] },
    Def { file: "src/sync.rs", name: "resolve_conflict", doc: "Pick the newer of two conflicting inventory counts.", calls: &[] },
    Def { file: "tests/ledger_test.rs", name: "test_replay_ledger", doc: "Replaying the ledger twice gives the same balances.", calls: &["replay_ledger"] },
];

/// Code-word questions (they use the code's own words, so the bench needs no embedding model): the question, the
/// definition that answers it, and its file.
pub const QUESTIONS: &[(&str, &str, &str)] = &[
    ("append an entry to the ledger", "append_entry", "src/ledger.rs"),
    ("replay the ledger to rebuild balances", "replay_ledger", "src/ledger.rs"),
    ("compact the ledger to the latest balance", "compact_ledger", "src/ledger.rs"),
    ("verify a bearer token signature", "verify_token", "src/auth.rs"),
    ("rotate the signing key", "rotate_signing_key", "src/auth.rs"),
    ("hash a password with a salt", "hash_password", "src/auth.rs"),
    ("route an http request to its handler", "route_request", "src/http.rs"),
    ("parse header lines", "parse_headers", "src/http.rs"),
    ("evict the oldest cache entry", "evict_oldest", "src/cache.rs"),
    ("insert a value into the cache", "cache_insert", "src/cache.rs"),
    ("retry a failed job with backoff", "retry_with_backoff", "src/queue.rs"),
    ("dead letter a job", "dead_letter", "src/queue.rs"),
    ("load settings and environment overrides", "load_settings", "src/config.rs"),
    ("render an invoice", "render_invoice", "src/report.rs"),
    ("diff two inventory snapshots", "diff_snapshots", "src/sync.rs"),
    ("apply a patch set of inventory changes", "apply_patch_set", "src/sync.rs"),
];

/// Topics that get decoy definitions, and the file they land in.
const DECOY_TOPICS: &[(&str, &str, &str)] = &[
    ("ledger", "src/ledger.rs", "append replay compact ledger entry balance"),
    ("token", "src/auth.rs", "verify bearer token signature signing key password hash"),
    ("request", "src/http.rs", "route http request handler parse header lines"),
    ("cache", "src/cache.rs", "evict oldest cache entry insert value"),
    ("job", "src/queue.rs", "retry failed job backoff dead letter queue"),
    ("settings", "src/config.rs", "load settings environment overrides ports"),
    ("invoice", "src/report.rs", "render invoice line items currency"),
    ("inventory", "src/sync.rs", "diff apply inventory snapshots patch set changes"),
];
const DECOY_VERBS: &[&str] = &[
    "count", "summarize", "export", "sample", "trend", "chart", "audit", "archive", "mirror", "index", "tally", "probe",
    "trace", "label", "score", "batch", "stream", "freeze", "thaw", "seal", "stamp", "split", "merge", "scan",
];

/// Harder questions: the doc comment's words, few of the name's. Coverage is measured over both sets, so a better
/// ranking has room to show (the code-word set alone is at the ceiling).
pub const DESCRIBED: &[(&str, &str, &str)] = &[
    ("flush one record to disk", "append_entry", "src/ledger.rs"),
    ("keep the previous key for a grace period", "rotate_signing_key", "src/auth.rs"),
    ("slow key derivation function", "hash_password", "src/auth.rs"),
    ("serialize a status line onto the socket", "write_response", "src/http.rs"),
    ("mark a value recently used", "cache_lookup", "src/cache.rs"),
    ("exponential jitter", "retry_with_backoff", "src/queue.rs"),
    ("reject privileged listen ports", "validate_ports", "src/config.rs"),
    ("pick the newer of two conflicting counts", "resolve_conflict", "src/sync.rs"),
    ("quantity times unit price", "sum_line_items", "src/report.rs"),
    ("cents with two decimals", "format_currency", "src/report.rs"),
    ("push work with a priority", "enqueue_job", "src/queue.rs"),
    ("which timeout applies when none is named", "default_timeout", "src/config.rs"),
];

/// The key facts a question's answer needs: the answering definition and every definition it calls.
pub fn key_facts(answer: &str) -> Vec<&'static str> {
    let Some(def) = DEFS.iter().find(|d| d.name == answer) else { return Vec::new() };
    std::iter::once(def.name).chain(def.calls.iter().copied()).collect()
}

/// Writes the synthetic project under `root`. Bodies are padding with a fixed shape, so a map has real lines to cut.
pub fn write_project(root: &Path) -> std::io::Result<()> {
    let mut files: Vec<(&str, String)> = Vec::new();
    for def in DEFS {
        let text = match files.iter_mut().find(|(f, _)| *f == def.file) {
            Some((_, text)) => text,
            None => {
                files.push((def.file, String::new()));
                &mut files.last_mut().expect("just pushed").1
            }
        };
        let test = def.file.starts_with("tests/");
        if test {
            text.push_str("#[test]\n");
        }
        text.push_str(&format!("/// {}\npub fn {}(input: &str) -> usize {{\n", def.doc, def.name));
        for call in def.calls {
            text.push_str(&format!("    let _ = crate::{call}(input);\n"));
        }
        for line in 0..6 {
            text.push_str(&format!("    let step_{line} = input.len().wrapping_mul({line} + 3);\n    let _ = step_{line};\n"));
        }
        text.push_str("    input.len()\n}\n\n");
    }
    // Decoys: definitions that share the topic words, so a small budget has to choose and a ranking can miss.
    for (topic, file, words) in DECOY_TOPICS {
        let text = match files.iter_mut().find(|(f, _)| f == file) {
            Some((_, text)) => text,
            None => {
                files.push((file, String::new()));
                &mut files.last_mut().expect("just pushed").1
            }
        };
        for (i, verb) in DECOY_VERBS.iter().enumerate() {
            text.push_str(&format!("/// {verb} the {topic} statistics: {words}, entry {i}.\npub fn {topic}_{verb}_stats_{i}(input: &str, {topic}_window: usize) -> usize {{\n    input.len().wrapping_add({i})\n}}\n\n"));
        }
    }
    for (file, text) in files {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().expect("fixture files live in a folder"))?;
        std::fs::write(path, text)?;
    }
    std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"inventory\"\nversion = \"0.1.0\"\nedition = \"2024\"\n")
}

/// A tool call the script makes and the size of what it returns.
pub struct Call {
    pub tool: &'static str,
    pub args: &'static str,
    pub output_chars: usize,
}

/// One model reply: its text and the tool calls it makes (none ends the turn).
pub struct Round {
    pub text: &'static str,
    pub calls: &'static [Call],
}

/// A person's prompt and the replies it takes.
pub struct Turn {
    pub prompt: &'static str,
    pub rounds: &'static [Round],
}

/// A scripted task. `passed` is the script's verdict: failed tasks are counted apart from passed ones.
pub struct Task {
    pub name: &'static str,
    pub passed: bool,
    pub turns: &'static [Turn],
}

pub const TASKS: &[Task] = &[
    Task {
        name: "fix-cache-eviction",
        passed: true,
        turns: &[Turn {
            prompt: "The cache never evicts; fix evict_oldest so cache_insert stays under capacity.",
            rounds: &[
                Round { text: "Reading the cache module.", calls: &[Call { tool: "read_file", args: r#"{"path":"src/cache.rs"}"#, output_chars: 2_400 }] },
                Round { text: "Editing evict_oldest.", calls: &[Call { tool: "edit_file", args: r#"{"path":"src/cache.rs","old":"input.len()","new":"input.len().min(64)"}"#, output_chars: 120 }] },
                Round { text: "Running the tests.", calls: &[Call { tool: "run_command", args: r#"{"command":"cargo test"}"#, output_chars: 9_000 }] },
                Round { text: "Fixed: evict_oldest now drops the oldest entry and the tests pass.", calls: &[] },
            ],
        }],
    },
    Task {
        name: "explain-request-routing",
        passed: true,
        turns: &[
            Turn {
                prompt: "Does route_request call verify_token?",
                rounds: &[
                    Round { text: "Searching.", calls: &[Call { tool: "code_search", args: r#"{"query":"verify_token"}"#, output_chars: 900 }] },
                    Round { text: "route_request parses headers, then calls verify_token before write_response.", calls: &[] },
                ],
            },
            Turn {
                prompt: "Show me the architecture map of the http module.",
                rounds: &[
                    Round { text: "Mapping.", calls: &[Call { tool: "code_map", args: r#"{"query":"http"}"#, output_chars: 3_200 }] },
                    Round { text: "The http module has three functions; route_request is the entry point.", calls: &[] },
                ],
            },
        ],
    },
    Task {
        name: "add-retry-jitter",
        passed: true,
        turns: &[Turn {
            prompt: "Add jitter to retry_with_backoff and run the queue tests.",
            rounds: &[
                Round { text: "Reading.", calls: &[Call { tool: "read_file", args: r#"{"path":"src/queue.rs"}"#, output_chars: 2_100 }] },
                Round { text: "Editing.", calls: &[Call { tool: "edit_file", args: r#"{"path":"src/queue.rs","old":"wrapping_mul(0 + 3)","new":"wrapping_mul(0 + 4)"}"#, output_chars: 120 }] },
                Round { text: "Testing.", calls: &[Call { tool: "run_command", args: r#"{"command":"cargo test queue"}"#, output_chars: 14_000 }] },
                Round { text: "Reading the failure.", calls: &[Call { tool: "read_file", args: r#"{"path":"tests/ledger_test.rs"}"#, output_chars: 800 }] },
                Round { text: "Testing again.", calls: &[Call { tool: "run_command", args: r#"{"command":"cargo test queue"}"#, output_chars: 3_000 }] },
                Round { text: "Jitter added; the queue tests pass.", calls: &[] },
            ],
        }],
    },
    Task {
        name: "migrate-settings-format",
        passed: false,
        turns: &[Turn {
            prompt: "Move load_settings from settings.toml to settings.yaml.",
            rounds: &[
                Round { text: "Reading.", calls: &[Call { tool: "read_file", args: r#"{"path":"src/config.rs"}"#, output_chars: 2_000 }] },
                Round { text: "Running the build.", calls: &[Call { tool: "run_command", args: r#"{"command":"cargo build"}"#, output_chars: 22_000 }] },
                Round { text: "The yaml parser is not a dependency; I stopped without changing anything.", calls: &[] },
            ],
        }],
    },
];

/// Deterministic tool output of `chars` characters: numbered lines that differ, so nothing compresses by accident.
pub fn output(tool: &str, chars: usize) -> String {
    let mut text = String::with_capacity(chars + 64);
    let mut line = 0usize;
    while text.len() < chars {
        text.push_str(&format!("{tool} line {line:05}: value {} status ok\n", line.wrapping_mul(7919) % 10_007));
        line += 1;
    }
    text.truncate(chars);
    text
}
