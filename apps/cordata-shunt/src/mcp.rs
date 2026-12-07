//! `cordata-shunt mcp`: a short JSON-RPC 2.0 loop over stdio (newline-delimited, MCP's stdio transport).
//!
//! Methods: `initialize`, `ping`, `tools/list`, `tools/call`; notifications get no reply. Tools: `outline` (no model)
//! and one per mode in `modes.toml`. A mode tool takes `paths` inside the project and a `question`, reads the files
//! here, and asks the Ollama model. The subscription model sees only the answer.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use shunt_core::prompt::{self, FileText};

use crate::config::{self, Config};
use crate::{files, ledger};

pub const SERVER_NAME: &str = "cordata_shunt";
const PROTOCOL: &str = "2025-06-18";

/// What answers a mode: the Ollama model, or a script in tests.
pub trait Answerer {
    fn answer(&self, model: &str, system: &str, user: &str) -> Result<Answer, String>;
}

#[derive(Debug, Clone, Default)]
pub struct Answer {
    pub text: String,
    /// `(input, output)` tokens when the provider reported them.
    pub usage: Option<(u64, u64)>,
}

/// The local Ollama daemon through `harness-providers` (no second HTTP client).
pub struct OllamaModel {
    runtime: tokio::runtime::Runtime,
}

impl OllamaModel {
    pub fn new() -> Result<Self, String> {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
        Ok(Self { runtime })
    }
}

impl Answerer for OllamaModel {
    fn answer(&self, model: &str, system: &str, user: &str) -> Result<Answer, String> {
        use futures::StreamExt as _;
        use harness_core::provider::{Delta, Provider as _};
        if let Some(why) = config::ollama_only(model) {
            return Err(why);
        }
        let provider = harness_providers::GenaiProvider::new(model).map_err(|e| e.to_string())?;
        self.runtime.block_on(async {
            let history = vec![harness_protocol::Msg::User { text: user.to_owned() }];
            let mut stream = provider
                .stream(system, history, &[])
                .await
                .map_err(|e| match model.strip_prefix("ollama_cloud::") {
                    Some(_) => format!("{model} on Ollama Cloud: {e} (key: `make key` stores cordata-ollama-api-key)"),
                    None => format!("{model} on the local Ollama daemon: {e} (is it pulled? `ollama pull {model}`)"),
                })?;
            let mut answer = Answer::default();
            while let Some(delta) = stream.next().await {
                match delta.map_err(|e| e.to_string())? {
                    Delta::Text(t) => answer.text.push_str(&t),
                    Delta::Usage(u) => answer.usage = Some((u.input, u.output)),
                    _ => {}
                }
            }
            Ok(answer)
        })
    }
}

pub struct Server<A: Answerer> {
    pub config: Config,
    pub root: PathBuf,
    /// Where the ledger goes; `None` keeps no ledger.
    pub home: Option<PathBuf>,
    pub answerer: A,
}

impl<A: Answerer> Server<A> {
    /// Serve until stdin closes.
    pub fn serve(&self, input: impl BufRead, mut output: impl Write) -> std::io::Result<()> {
        for line in input.lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let reply = match serde_json::from_str::<Value>(&line) {
                Ok(request) => self.handle(&request),
                Err(e) => Some(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": format!("parse error: {e}")}})),
            };
            if let Some(reply) = reply {
                writeln!(output, "{reply}")?;
                output.flush()?;
            }
        }
        Ok(())
    }

    pub fn handle(&self, request: &Value) -> Option<Value> {
        let id = request.get("id").cloned()?;
        let method = request.get("method").and_then(Value::as_str).unwrap_or("");
        let params = request.get("params").cloned().unwrap_or(Value::Null);
        let result = match method {
            "initialize" => Ok(json!({
                "protocolVersion": params.get("protocolVersion").and_then(Value::as_str).unwrap_or(PROTOCOL),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": SERVER_NAME, "version": env!("CARGO_PKG_VERSION")},
            })),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({"tools": self.tools()})),
            "tools/call" => Ok(self.call(&params)),
            other => Err(json!({"code": -32601, "message": format!("method not found: {other}")})),
        };
        Some(match result {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err(error) => json!({"jsonrpc": "2.0", "id": id, "error": error}),
        })
    }

    fn tools(&self) -> Vec<Value> {
        let mut tools = vec![json!({
            "name": "outline",
            "description": "The definitions of a file with their line numbers, read locally with no model. Use it to pick the offset and limit to read.",
            "inputSchema": {"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]},
        })];
        tools.extend(self.config.modes.iter().map(|mode| {
            json!({
                "name": mode.tool,
                "description": mode.description,
                "inputSchema": {"type": "object", "properties": {
                    "question": {"type": "string", "description": "What to find out, or what to produce."},
                    "paths": {"type": "array", "items": {"type": "string"}, "description": "Files inside the project."},
                }, "required": ["paths"]},
            })
        }));
        tools
    }

    fn call(&self, params: &Value) -> Value {
        let name = params.get("name").and_then(Value::as_str).unwrap_or("");
        let args = params.get("arguments").cloned().unwrap_or(Value::Null);
        let result = if name == "outline" { self.outline(&args) } else { self.ask(name, &args) };
        match result {
            Ok(text) => json!({"content": [{"type": "text", "text": text}], "isError": false}),
            Err(text) => json!({"content": [{"type": "text", "text": text}], "isError": true}),
        }
    }

    fn outline(&self, args: &Value) -> Result<String, String> {
        let path = args.get("path").and_then(Value::as_str).ok_or("outline needs a path")?;
        let full = files::inside(&self.root, path)?;
        files::outline(&full).ok_or_else(|| format!("{path}: cannot be read"))
    }

    fn ask(&self, tool: &str, args: &Value) -> Result<String, String> {
        let mode = self.config.mode_for_tool(tool).ok_or_else(|| format!("no such tool: {tool}"))?;
        // `paths` per the schema; a model that has not loaded the schema yet often sends `path` (one string), so take
        // either spelling, as a list or a single string, rather than spend a round trip on the error.
        let paths: Vec<&str> = ["paths", "path", "files", "file_path"]
            .iter()
            .find_map(|k| args.get(*k))
            .map(|v| match v {
                Value::String(s) => vec![s.as_str()],
                Value::Array(a) => a.iter().filter_map(Value::as_str).collect(),
                _ => Vec::new(),
            })
            .unwrap_or_default();
        if paths.is_empty() {
            return Err(format!("{tool} needs paths: the files to read here instead of in your context"));
        }
        let question = args.get("question").and_then(Value::as_str).filter(|q| !q.trim().is_empty()).unwrap_or("Summarize.");
        let mut texts = Vec::new();
        let mut total = 0usize;
        for path in paths {
            let full = files::inside(&self.root, path)?;
            let text = files::read_text(&full).ok_or_else(|| format!("{path}: cannot be read"))?;
            total += text.len();
            if total > self.config.backend.max_input_bytes {
                return Err(format!("the files pass {} bytes, this backend's limit; ask about fewer files", self.config.backend.max_input_bytes));
            }
            texts.push(FileText { path: path.to_owned(), text });
        }
        let user = prompt::bulk_prompt(question, &texts);
        let system = prompt::system(&mode.prompt);
        let answer = self.answerer.answer(&self.config.backend.model, &system, &user)?;
        if let Some(target) = ledger::target(self.home.as_deref()) {
            let (worker_input, worker_output, measured) = match answer.usage {
                Some((i, o)) => (i, o, true),
                None => ((prompt::estimate_tokens(&system) + prompt::estimate_tokens(&user)) as u64, prompt::estimate_tokens(&answer.text) as u64, false),
            };
            let avoided = texts.iter().map(|f| prompt::estimate_tokens(&f.text) as u64).sum();
            let _ = ledger::append_at(
                &target,
                &ledger::Entry { ts: ledger::now(), kind: mode.id.clone(), host: None, worker_input, worker_output, measured, avoided_est: avoided },
            );
        }
        Ok(answer.text)
    }
}

/// The MCP server entry Claude's `--mcp-config` takes for this binary.
pub fn mcp_config_entry(binary: &Path) -> Value {
    json!({"command": binary, "args": ["mcp"]})
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Answers with the line of the given files that contains the question's last word: an extractive script.
    struct Extract;
    impl Answerer for Extract {
        fn answer(&self, _model: &str, _system: &str, user: &str) -> Result<Answer, String> {
            let key = user.lines().last().unwrap_or("").split_whitespace().last().unwrap_or("").trim_end_matches('?').to_owned();
            let line = user.lines().find(|l| l.contains(&key) && !l.starts_with("Question:")).unwrap_or("not found");
            Ok(Answer { text: line.to_owned(), usage: Some((user.len() as u64 / 4, 8)) })
        }
    }

    fn server(dir: &Path) -> Server<Extract> {
        Server { config: Config::parse(config::BUILT_IN).unwrap(), root: dir.to_path_buf(), home: Some(dir.join("home")), answerer: Extract }
    }

    fn call(s: &Server<Extract>, name: &str, args: Value) -> Value {
        s.handle(&json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": name, "arguments": args}})).unwrap()["result"].clone()
    }

    #[test]
    fn a_session_lists_tools_and_answers_from_the_files_here() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("cfg.rs"), "pub fn a() {}\nconst RETRY_LIMIT: u32 = 17;\n").unwrap();
        std::fs::write(dir.path().join(".env"), "SECRET=1").unwrap();
        let s = server(dir.path());
        let mut out = Vec::new();
        let input = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
            "\n"
        );
        s.serve(input.as_bytes(), &mut out).unwrap();
        let replies: Vec<Value> = String::from_utf8(out).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(replies.len(), 2, "a notification gets no reply");
        assert_eq!(replies[0]["result"]["serverInfo"]["name"], SERVER_NAME);
        let names: Vec<&str> = replies[1]["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["outline", "bulk_read", "summarize_log", "summarize_diff", "draft_code", "draft_tests"]);

        let answer = call(&s, "bulk_read", json!({"question": "what is RETRY_LIMIT?", "paths": ["cfg.rs"]}));
        assert_eq!(answer["isError"], false);
        assert!(answer["content"][0]["text"].as_str().unwrap().contains("= 17"), "{answer}");
        let totals = ledger::totals(&dir.path().join("home"));
        assert_eq!(totals["entries"], 1);
        assert!(ledger::recent(&dir.path().join("home"), 1)[0].avoided_est > 0, "the answer keeps its own estimate");
        assert_eq!(totals["avoided_est"], 0, "the totals count denies only");

        let singular = call(&s, "bulk_read", json!({"question": "what is RETRY_LIMIT?", "path": "cfg.rs"}));
        assert_eq!(singular["isError"], false, "a lone `path` string is taken too: {singular}");
        assert_eq!(call(&s, "bulk_read", json!({"paths": [".env"]}))["isError"], true);
        assert_eq!(call(&s, "bulk_read", json!({"paths": ["/etc/hosts"]}))["isError"], true);
        assert!(call(&s, "outline", json!({"path": "cfg.rs"}))["content"][0]["text"].as_str().unwrap().contains("pub fn a"));
    }

    #[test]
    fn the_real_backend_refuses_a_non_ollama_model_before_any_request() {
        let err = OllamaModel::new().unwrap().answer("claude-sonnet-5-5", "s", "u").unwrap_err();
        assert!(err.contains("only to Ollama"), "{err}");
    }
}
