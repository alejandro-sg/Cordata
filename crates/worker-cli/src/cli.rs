//! What the two subprocess workers share: spawn, confine, stream, meter, stop.
//!
//! The flow for one task, the same for both CLIs — only the argv and the event dialect differ ([`Dialect`]):
//!
//! 1. **Refuse early, as a result.** An empty or oversized prompt, a bad model name, a scope entry that is absolute,
//!    leaves the project or names a secrets file, a missing CLI, or a vault that is off or down end the run with
//!    `status: failed` and the reason, before anything is spawned.
//! 2. **Egress through the vault, or not at all** ([`Egress`]); the child gets an allowlisted environment, never a
//!    provider key.
//! 3. **Confined writes.** A Seatbelt profile denies every write inside the project except the task's writable scope
//!    (none for plan/audit), and `.env` / credential files everywhere. Fail closed when it cannot be applied.
//! 4. **Metered while it runs.** Every event is folded into tokens and dollars; a task that passes its own budget is
//!    killed there and ends `quota_limit`. A provider limit also ends `quota_limit`, with `rate_limited`.
//! 5. **Stoppable.** [`CliWorker::cancel`] kills the process group; the run ends `cancelled`.
//! 6. **Accounted after.** Snapshot diff → `files_changed`, `git diff --stat`, and `out_of_scope`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use super::vault::Egress;
use super::{prompting, scope as seatbelt_scope, tree};
use harness_orchestra::worker::{
    EventSink, GAVE_UP, TaskPacket, Worker, WorkerEvent, WorkerResult,
};
use harness_orchestra::{Role, scope};
use harness_security::redact;

pub const MAX_PROMPT_CHARS: usize = 60_000;
pub const MAX_OUTPUT_CHARS: usize = 60_000;
pub const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";
const SEATBELT_ENV: &str = "CORDATA_SANDBOX_SEATBELT";
const ENV_ALLOW: [&str; 13] = [
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TMPDIR",
    "TERM",
    "LANG",
    "TZ",
    "LC_ALL",
    "LC_CTYPE",
    "COLORTERM",
    "NO_COLOR",
];

/// Provider wording for "you are out of quota", across Anthropic, Google and OpenAI-compatible errors. Only phrases
/// a provider uses for a limit count: a bare "quota", "limit reached" or "429" in a compiler or test message (this
/// repository has a `cordata-quota` crate) is not one, and a transient "overloaded" is retried, not a limit (R7).
pub fn rate_limit(text: &str) -> bool {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)usage limit|rate[ _-]?limit(ed|_error| exceeded| reached)?\b|too many requests|",
            r"(http|status|error|code)[ :=]*429\b|\b429 too many|quota (exceeded|exhausted)|exceeded (your |the )?(current )?quota|",
            r"insufficient_quota|resource[_ ]exhausted|(session|weekly|daily|hourly|5-hour|plan) limit"
        ))
        .expect("static")
    });
    RE.is_match(text)
}

/// A provider saying it is busy right now (Anthropic's 529, "overloaded"): worth the same worker again shortly.
pub fn overloaded(text: &str) -> bool {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)overloaded|\b529\b").expect("static"));
    RE.is_match(text)
}

/// Waits before each retry of an overloaded provider.
const OVERLOAD_BACKOFF_S: [u64; 2] = [10, 30];

/// Largest spool a confined worker may hand back; more is not a ledger, and is not read (M4).
const MAX_SPOOL_BYTES: u64 = 4 << 20;

fn model_name_ok(model: &str) -> bool {
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._:\[\]-]{0,80}$").expect("static"));
    RE.is_match(model)
}

/// Line-splitting plus the totals a run adds up to.
#[derive(Debug, Default)]
pub struct ParserState {
    pub session_handle: Option<String>,
    pub model: Option<String>,
    pub text: String,
    pub structured: Option<Value>,
    pub cost_usd: f64,
    pub tokens_in: i64,
    pub tokens_out: i64,
    pub requests: i64,
    pub rate_limited: bool,
    pub budget_exhausted: bool,
    pub error: Option<String>,
    /// What the CLI's own final event said.
    pub ok: Option<bool>,
    pub denied: Vec<String>,
    pub quota_info: Value,
    buffer: Vec<u8>,
}

impl ParserState {
    pub fn note_error(&mut self, text: &str) {
        self.error = Some(text.to_owned());
        if rate_limit(text) {
            self.rate_limited = true;
        }
    }

    fn parse_line(line: &[u8]) -> Option<Value> {
        let text = String::from_utf8_lossy(line);
        serde_json::from_str::<Value>(text.trim())
            .ok()
            .filter(Value::is_object)
    }

    /// Complete JSON-object lines in `chunk` (partial trailing data is kept for the next call).
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<Value> {
        self.buffer.extend_from_slice(chunk);
        let mut events = Vec::new();
        while let Some(end) = self.buffer.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.buffer.drain(..=end).collect();
            events.extend(Self::parse_line(&line[..line.len() - 1]));
        }
        events
    }

    pub fn flush(&mut self) -> Vec<Value> {
        let line = std::mem::take(&mut self.buffer);
        Self::parse_line(&line).into_iter().collect()
    }
}

/// One CLI's event dialect for a single run.
pub trait LineParser: Send {
    fn st(&mut self) -> &mut ParserState;
    fn apply(&mut self, event: &Value) -> Vec<WorkerEvent>;
}

/// What differs between the CLIs: names, argv, stdin, and how to read their stream.
pub trait Dialect: Send + Sync {
    fn family(&self) -> &'static str;
    fn models(&self) -> &'static [&'static str];
    fn model_family(&self) -> &'static str;
    fn binary_env(&self) -> &'static str;
    fn binary_name(&self) -> &'static str;
    /// The CLI enforces a JSON Schema itself (`--json-schema`); otherwise the prompt asks for JSON.
    fn native_schema(&self) -> bool {
        true
    }
    /// False when the CLI refuses every shell command in headless mode (agy), so the prompt says so.
    fn can_run_commands(&self) -> bool {
        true
    }
    /// Seatbelt rules appended to this CLI's profile for its own state under an otherwise denied home folder.
    fn home_rules(&self, _home: &str) -> Vec<String> {
        Vec::new()
    }
    fn build_argv(
        &self,
        binary: &str,
        task: &TaskPacket,
        resume: Option<&str>,
        model: Option<&str>,
    ) -> Vec<String>;
    fn build_stdin(&self, task: &TaskPacket, prompt: &str) -> Option<String>;
    fn new_parser(&self) -> Box<dyn LineParser>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seatbelt {
    Auto,
    On,
    Off,
}

/// Can `sandbox-exec` apply a profile *here*? It fails (exit 71) when this process is already inside a sandbox.
pub fn seatbelt_works() -> bool {
    static PROBE: OnceLock<bool> = OnceLock::new();
    *PROBE.get_or_init(|| {
        Path::new(SANDBOX_EXEC).exists()
            && std::process::Command::new(SANDBOX_EXEC)
                .args(["-p", "(version 1)(allow default)", "/usr/bin/true"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
    })
}

struct Running {
    pid: Option<u32>,
    cancelled: bool,
    stdin_tx: Option<tokio::sync::mpsc::UnboundedSender<String>>,
}

#[derive(Default)]
struct Outcome {
    exit_code: Option<i32>,
    stderr: String,
    timed_out: bool,
    budget_reason: String,
    spawn_error: String,
}

/// Moves the shunt's ledger lines a confined worker wrote to `spool` into `ledger`. A worker can write that file too,
/// so only lines that parse as an object with a string `kind` are kept; the ledger is shown, never acted on.
/// The spool is opened without following a link (a worker could point it at any file it can name) and must be a
/// regular file; at most [`MAX_SPOOL_BYTES`] of it are read.
fn fold_spool(spool: &std::path::Path, ledger: &std::path::Path) -> std::io::Result<usize> {
    use std::io::{Read as _, Write as _};
    use std::os::unix::fs::OpenOptionsExt as _;
    let file = match std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(spool) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "the spool is not a regular file"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_SPOOL_BYTES).read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text
        .lines()
        .take(10_000)
        .filter(|l| serde_json::from_str::<Value>(l).is_ok_and(|v| v.get("kind").is_some_and(Value::is_string)))
        .collect();
    if lines.is_empty() {
        return Ok(0);
    }
    if let Some(dir) = ledger.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(ledger)?;
    for line in &lines {
        writeln!(file, "{line}")?;
    }
    Ok(lines.len())
}

pub struct CliWorker {
    dialect: Arc<dyn Dialect>,
    worker_id: String,
    binary: Option<String>,
    egress: Arc<dyn Egress>,
    environ: HashMap<String, String>,
    extra_env: Vec<(String, String)>,
    seatbelt: Seatbelt,
    default_model: Option<String>,
    allow_fable: bool,
    shunt: Option<crate::claude::ShuntGrant>,
    running: Mutex<HashMap<String, Running>>,
    last_quota: Mutex<Value>,
}

fn kill_group(pid: Option<u32>) {
    if let Some(pid) = pid.filter(|p| *p > 0) {
        // SAFETY: killpg only sends a signal; a stale or foreign pgid fails with ESRCH/EPERM, which is ignored.
        unsafe { libc::killpg(pid as i32, libc::SIGKILL) };
    }
}

/// Kills the CLI's whole process group when dropped: a run future dropped by Ctrl+C or SIGTERM takes the worker's
/// shell, builds and MCP servers with it (`kill_on_drop` alone reaches only the direct child) (R4).
struct GroupGuard(Option<u32>);

impl Drop for GroupGuard {
    fn drop(&mut self) {
        kill_group(self.0);
    }
}

impl CliWorker {
    pub fn new(dialect: Arc<dyn Dialect>, egress: Arc<dyn Egress>) -> Self {
        let worker_id = dialect.family().to_owned();
        Self {
            dialect,
            worker_id,
            binary: None,
            egress,
            environ: harness_security::env::vars(),
            extra_env: Vec::new(),
            seatbelt: Seatbelt::Auto,
            default_model: None,
            allow_fable: false,
            shunt: None,
            running: Mutex::new(HashMap::new()),
            last_quota: Mutex::new(Value::Null),
        }
    }

    pub fn binary(mut self, path: &str) -> Self {
        self.binary = Some(path.into());
        self
    }
    pub fn environ(mut self, environ: HashMap<String, String>) -> Self {
        self.environ = environ;
        self
    }
    pub fn extra_env(mut self, env: &[(&str, &str)]) -> Self {
        self.extra_env = env
            .iter()
            .map(|(k, v)| ((*k).into(), (*v).into()))
            .collect();
        self
    }
    pub fn seatbelt(mut self, mode: Seatbelt) -> Self {
        self.seatbelt = mode;
        self
    }
    pub fn default_model(mut self, model: &str) -> Self {
        self.default_model = Some(model.into());
        self
    }
    /// Lets a subscription Claude worker pass `fable`. Off unless `orchestrator.allowFable` is set.
    pub fn allow_fable(mut self, allow: bool) -> Self {
        self.allow_fable = allow;
        self
    }

    /// Hands every task the shunt's MCP server (shunt plan S8). Off unless `shunt.enabled` is set (decision 8).
    pub fn shunt(mut self, grant: Option<crate::claude::ShuntGrant>) -> Self {
        self.shunt = grant;
        self
    }

    /// `quota` events seen so far (the provider's own window readings).
    pub fn last_quota(&self) -> Value {
        self.last_quota.lock().unwrap().clone()
    }

    pub fn find_binary(&self) -> Option<String> {
        let from_env = self
            .environ
            .get(self.dialect.binary_env())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let on_path = || {
            self.environ.get("PATH").and_then(|p| {
                // A relative entry (`.`, `bin`) would resolve against whatever folder this runs in (L3).
                p.split(':')
                    .filter(|d| d.starts_with('/'))
                    .map(|d| Path::new(d).join(self.dialect.binary_name()))
                    .find(|c| c.is_file())
            })
        };
        let fallback = || {
            self.environ
                .get("HOME")
                .map(|h| {
                    Path::new(h)
                        .join(".local/bin")
                        .join(self.dialect.binary_name())
                })
                .filter(|p| p.exists())
        };
        let candidate = self
            .binary
            .clone()
            .or(from_env)
            .or_else(|| on_path().map(|p| p.to_string_lossy().into_owned()))
            .or_else(|| fallback().map(|p| p.to_string_lossy().into_owned()))?;
        Path::new(&candidate).exists().then_some(candidate)
    }

    fn model(&self, task: &TaskPacket) -> Option<String> {
        task.model.clone().or_else(|| self.default_model.clone())
    }

    /// `CORDATA_CLAUDE_VERSION`, or `claude --version` when the task asks for `best`. Other models do not spawn.
    fn claude_version_text(&self, model: Option<&str>) -> Option<String> {
        if self.dialect.family() != "claude_code" {
            return None;
        }
        if let Some(v) = self
            .environ
            .get("CORDATA_CLAUDE_VERSION")
            .filter(|s| !s.trim().is_empty())
        {
            return Some(v.clone());
        }
        if !model.is_some_and(|m| m.eq_ignore_ascii_case("best")) {
            return None;
        }
        let binary = self.find_binary()?;
        let out = std::process::Command::new(binary)
            .arg("--version")
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        let text = if text.trim().is_empty() {
            String::from_utf8_lossy(&out.stderr).into_owned()
        } else {
            text.into_owned()
        };
        (!text.trim().is_empty()).then_some(text)
    }

    pub fn validate(&self, task: &TaskPacket) -> Option<String> {
        if !matches!(
            task.role,
            Role::Plan | Role::Execute | Role::Harden | Role::Audit
        ) {
            return Some(format!(
                "unknown role {}",
                scope::py_repr(task.role.as_str())
            ));
        }
        if task.prompt.trim().is_empty() {
            return Some("the task has no prompt".into());
        }
        let len = task.prompt.chars().count();
        if len > MAX_PROMPT_CHARS {
            return Some(format!(
                "the prompt is {len} characters; the limit is {MAX_PROMPT_CHARS}"
            ));
        }
        if let Some(model) = self.model(task).filter(|m| !model_name_ok(m)) {
            return Some(format!(
                "{} is not a valid model name",
                scope::py_repr(&model)
            ));
        }
        if self.dialect.family() == "claude_code" {
            let model = self.model(task);
            if let Some(why) = crate::claude::subscription_block(
                model.as_deref(),
                self.allow_fable,
                self.claude_version_text(model.as_deref()).as_deref(),
            ) {
                return Some(why);
            }
        }
        if let Some(effort) = task.effort.as_deref().filter(|e| !EFFORTS.contains(e)) {
            return Some(format!(
                "{} is not an effort level ({})",
                scope::py_repr(effort),
                EFFORTS.join(", ")
            ));
        }
        if !Path::new(&task.cwd).is_dir() {
            return Some(format!("{} is not a directory", scope::py_repr(&task.cwd)));
        }
        task.file_scope.iter().find_map(|entry| scope::valid(entry))
    }

    fn over_budget(task: &TaskPacket, st: &ParserState) -> String {
        if let Some(usd) = task.budget_usd.filter(|b| st.cost_usd > *b) {
            return format!(
                "spent ${:.4}, over the task budget of ${usd:.4}",
                st.cost_usd
            );
        }
        let used = st.tokens_in + st.tokens_out;
        if let Some(limit) = task.budget_tokens.filter(|b| used > *b) {
            return format!("used {used} tokens, over the task budget of {limit}");
        }
        String::new()
    }

    fn failed(
        &self,
        task: &TaskPacket,
        started: Instant,
        status: &str,
        error: &str,
    ) -> WorkerResult {
        let mut r = WorkerResult::new(&self.worker_id, status);
        r.duration_s = (started.elapsed().as_secs_f64() * 1000.0).round() / 1000.0;
        r.error_message = Some(error.to_owned());
        r.model = self.model(task);
        r.requests = 0;
        r.epoch = task.epoch;
        r
    }

    fn confinement_ok(&self) -> Result<bool, String> {
        let mode = match self
            .environ
            .get(SEATBELT_ENV)
            .map(|s| s.trim().to_lowercase())
            .as_deref()
        {
            Some("on") => Seatbelt::On,
            Some("off") => Seatbelt::Off,
            Some("auto") => Seatbelt::Auto,
            _ => self.seatbelt,
        };
        if mode == Seatbelt::Off {
            return Ok(false);
        }
        if seatbelt_works() {
            return Ok(true);
        }
        Err(format!(
            "the Seatbelt sandbox (sandbox-exec) cannot be applied here, so a child process could read .env files; refusing to run it unconfined. Run outside another sandbox, or set {SEATBELT_ENV}=off to accept that."
        ))
    }

    /// Runs `task` (or, with `resume`, continues a provider session). Never fails: errors are results.
    ///
    /// A CLI that cannot run commands (agy) still sometimes asks to, is refused, and ends its turn with nothing done
    /// (`worker::GAVE_UP`). Its conversation is resumed once with a note saying so, before the result counts as a failure.
    pub async fn execute(
        &self,
        mut task: TaskPacket,
        resume: Option<&str>,
        events: EventSink,
    ) -> WorkerResult {
        let spool = self.shunt.as_ref().map(|grant| {
            static CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let call = CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
            let spool = std::env::temp_dir().join(format!("cordata-shunt-{}-{call}-{nanos}.jsonl", std::process::id()));
            let config = grant.config.as_deref().and_then(|user| {
                let copy = spool.with_extension("toml");
                std::fs::copy(user, &copy).ok().map(|_| copy)
            });
            task.extensions.insert(crate::claude::ShuntGrant { spool: Some(spool.clone()), config, ..grant.clone() });
            spool
        });
        let first = self
            .attempt(task.clone(), resume, events.clone(), None)
            .await;
        let gave_up = first.status == "failed"
            && first
                .error_message
                .as_deref()
                .is_some_and(|e| e.starts_with(GAVE_UP));
        let handle = first.session_handle.clone().filter(|_| gave_up);
        let result = match handle {
            Some(handle) => {
                events(WorkerEvent {
                    event_type: "progress".into(),
                    payload: json!({"phase": "nudge", "denied": first.denied}),
                });
                let nudge = prompting::gave_up_nudge(&first.denied);
                let second = self
                    .attempt(task, Some(&handle), events.clone(), Some(&nudge))
                    .await;
                combine(first, second)
            }
            None => first,
        };
        if let (Some(spool), Some(ledger)) = (&spool, self.shunt.as_ref().and_then(|g| g.ledger.as_deref())) {
            let _ = fold_spool(spool, ledger);
        }
        if let Some(spool) = &spool {
            let _ = std::fs::remove_file(spool);
            let _ = std::fs::remove_file(spool.with_extension("toml"));
        }
        if result.status != "completed" {
            events(WorkerEvent {
                event_type: "error".into(),
                payload: json!({"message": result.error_message.clone().unwrap_or_else(|| result.status.clone())}),
            });
        }
        events(WorkerEvent {
            event_type: "done".into(),
            payload: serde_json::to_value(&result).unwrap_or(Value::Null),
        });
        result
    }

    /// One CLI call. `nudge`, on a resumed conversation, is sent as the whole message instead of the composed prompt.
    async fn attempt(
        &self,
        task: TaskPacket,
        resume: Option<&str>,
        events: EventSink,
        nudge: Option<&str>,
    ) -> WorkerResult {
        let started = Instant::now();
        let mut problem = self.validate(&task);
        let binary = if problem.is_none() {
            self.find_binary()
        } else {
            None
        };
        if problem.is_none() && binary.is_none() {
            problem = Some(format!(
                "the {} CLI was not found (set {} to its path)",
                self.dialect.binary_name(),
                self.dialect.binary_env()
            ));
        }
        let mut env = Vec::new();
        if problem.is_none() {
            match self.egress.env() {
                Ok(e) => env = e,
                Err(why) => problem = Some(why),
            }
        }
        if let Some(problem) = problem {
            return self.failed(&task, started, "failed", &problem);
        }
        let binary = binary.expect("checked above");
        env.extend(self.extra_env.clone());

        let root = std::fs::canonicalize(&task.cwd).unwrap_or_else(|_| PathBuf::from(&task.cwd));
        let root_str = root.to_string_lossy().into_owned();
        let writable = task.writable_scope();
        let prompt = nudge.map_or_else(
            || {
                prompting::compose(
                    &task,
                    self.dialect.native_schema(),
                    self.dialect.can_run_commands(),
                )
            },
            str::to_owned,
        );
        let model = self.model(&task);
        let argv = self
            .dialect
            .build_argv(&binary, &task, resume, model.as_deref());
        let stdin = self.dialect.build_stdin(&task, &prompt);
        let mut parser = self.dialect.new_parser();
        let mut outcome = Outcome::default();
        let before = tree::snapshot(&root);
        // Too large to walk whole: the scope alone is walked, so an edit is still seen (out-of-scope writes are not).
        let scoped = before.is_none() && !writable.is_empty();
        let before = if scoped { tree::snapshot_within(&root, &writable) } else { before };

        let confined = match self.confinement_ok() {
            // Egress rules are enforced by the profile: unconfined, the CLI would have a direct route out.
            Ok(false) if !self.egress.profile_lines().is_empty() => {
                outcome.spawn_error =
                    "egress rules need the Seatbelt sandbox, which is off or unavailable".into();
                None
            }
            Ok(c) => Some(c),
            Err(why) => {
                outcome.spawn_error = why;
                None
            }
        };
        events(WorkerEvent {
            event_type: "init".into(),
            payload: json!({"worker_id": self.worker_id, "role": task.role, "model": model, "scope": writable, "resume": resume,
                            "confinement": if confined == Some(true) { "seatbelt" } else { "none" }}),
        });
        if let Some(confined) = confined {
            self.stream(
                &task,
                &root,
                &root_str,
                &writable,
                &argv,
                stdin,
                env,
                confined,
                &mut *parser,
                &mut outcome,
                &events,
            )
            .await;
        }

        let cancelled = self
            .running
            .lock()
            .unwrap()
            .remove(&task.task_id)
            .is_some_and(|r| r.cancelled);
        let after = if scoped { tree::snapshot_within(&root, &writable) } else { tree::snapshot(&root) };
        let changes = tree::changed(before.as_ref(), after.as_ref());
        let changed = changes.clone().unwrap_or_default();
        let mut result = self.finish(
            &task,
            started,
            parser.st(),
            &outcome,
            cancelled,
            changed,
            &root,
            &root_str,
        );
        if changes.is_none() {
            let note = "the project is too large to list what changed";
            result.error_message = Some(match result.error_message.take() {
                Some(e) => format!("{e}; {note}"),
                None => note.to_owned(),
            });
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    async fn stream(
        &self,
        task: &TaskPacket,
        root: &Path,
        root_str: &str,
        writable: &[String],
        argv: &[String],
        stdin: Option<String>,
        env: Vec<(String, String)>,
        confined: bool,
        parser: &mut dyn LineParser,
        outcome: &mut Outcome,
        events: &EventSink,
    ) {
        let wrapped: Vec<String> = if confined {
            // Seatbelt matches resolved paths: a symlinked HOME would make every home deny miss.
            let home = self
                .environ
                .get("HOME")
                .map(|h| {
                    std::fs::canonicalize(h)
                        .map_or_else(|_| h.clone(), |p| p.to_string_lossy().into_owned())
                })
                .unwrap_or_default();
            let bus = task
                .extensions
                .get::<peer_bus::BusGrant>()
                .map(|b| b.socket.display().to_string());
            let mut profile =
                seatbelt_scope::scoped_profile_with_bus(root_str, writable, &home, bus.as_deref());
            let egress = self.egress.profile_lines();
            let sockets = if egress.is_empty() {
                Vec::new()
            } else {
                sandbox_seatbelt::worker::egress_socket_lines(root_str, bus.as_deref())
            };
            for rule in self
                .dialect
                .home_rules(&home)
                .into_iter()
                .chain(egress)
                .chain(sockets)
            {
                profile.push_str(&rule);
                profile.push('\n');
            }
            [SANDBOX_EXEC.to_owned(), "-p".into(), profile]
                .into_iter()
                .chain(argv.iter().cloned())
                .collect()
        } else {
            argv.to_vec()
        };
        let mut child_env: Vec<(String, String)> = ENV_ALLOW
            .iter()
            .filter_map(|k| self.environ.get(*k).map(|v| ((*k).to_owned(), v.clone())))
            .collect();
        if !child_env.iter().any(|(k, _)| k == "PATH") {
            child_env.push((
                "PATH".into(),
                "/usr/local/bin:/opt/homebrew/bin:/usr/bin:/bin".into(),
            ));
        }
        let bus_env = task
            .extensions
            .get::<peer_bus::BusGrant>()
            .map(peer_bus::BusGrant::env)
            .unwrap_or_default();
        for (k, v) in env.into_iter().chain(bus_env) {
            if !k.is_empty()
                && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                && !k.starts_with(|c: char| c.is_ascii_digit())
            {
                child_env.retain(|(existing, _)| *existing != k);
                child_env.push((k, v));
            }
        }
        let mut command = Command::new(&wrapped[0]);
        command
            .args(&wrapped[1..])
            .env_clear()
            .envs(child_env)
            .current_dir(root)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);
        let mut child = match command.spawn() {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                outcome.exit_code = Some(127);
                outcome.stderr = format!("{}: command not found", argv[0]);
                return;
            }
            Err(e) => {
                outcome.spawn_error = format!("could not start the CLI: {e}");
                return;
            }
        };
        let pid = child.id();
        let _group = GroupGuard(pid);
        // The bus serves this token only to this process and what it starts (its MCP server).
        if let (Some(bus), Some(pid)) = (task.extensions.get::<peer_bus::BusGrant>(), pid) {
            bus.pid.set(pid);
        }
        self.running.lock().unwrap().insert(
            task.task_id.clone(),
            Running {
                pid,
                cancelled: false,
                stdin_tx: None,
            },
        );
        if let (Some(mut pipe), Some(text)) = (child.stdin.take(), stdin) {
            tokio::spawn(async move {
                // The child may exit before reading its prompt; its exit code says why.
                let _ = pipe.write_all(text.as_bytes()).await;
                let _ = pipe.shutdown().await;
            });
        }
        let mut stderr_pipe = child.stderr.take().expect("piped");
        let stderr_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            let _ = (&mut stderr_pipe)
                .take(2_000_000)
                .read_to_end(&mut buf)
                .await;
            // Keep draining so a chatty child never blocks on a full pipe.
            let _ = tokio::io::copy(&mut stderr_pipe, &mut tokio::io::sink()).await;
            String::from_utf8_lossy(&buf).into_owned()
        });
        let mut stdout = child.stdout.take().expect("piped");
        let deadline = tokio::time::sleep(Duration::from_secs_f64(task.timeout_s.max(1.0)));
        tokio::pin!(deadline);
        let mut chunk = vec![0u8; 65_536];
        // killpg races with a fork in flight (a child being created at that instant can miss the signal), so after
        // the first kill the group is signalled again until the pipe closes, for a bounded grace period.
        let mut killing: Option<Instant> = None;
        let mut tick = tokio::time::interval(Duration::from_millis(100));
        loop {
            tokio::select! {
                read = stdout.read(&mut chunk) => {
                    let n = read.unwrap_or(0);
                    if n == 0 {
                        for raw in parser.st().flush() {
                            for event in parser.apply(&raw) {
                                events(event);
                            }
                        }
                        break;
                    }
                    for raw in parser.st().feed(&chunk[..n]) {
                        for event in parser.apply(&raw) {
                            if event.event_type == "quota" {
                                *self.last_quota.lock().unwrap() = event.payload.clone();
                            }
                            events(event);
                        }
                    }
                    if outcome.budget_reason.is_empty() {
                        outcome.budget_reason = Self::over_budget(task, parser.st());
                        if !outcome.budget_reason.is_empty() {
                            events(WorkerEvent { event_type: "quota".into(), payload: json!({"reason": "task_budget", "detail": outcome.budget_reason}) });
                            kill_group(pid);
                            killing.get_or_insert_with(Instant::now);
                        }
                    }
                }
                () = &mut deadline, if killing.is_none() => {
                    outcome.timed_out = true;
                    kill_group(pid);
                    killing = Some(Instant::now());
                }
                _ = tick.tick(), if killing.is_some() => {
                    kill_group(pid);
                    if killing.is_some_and(|since| since.elapsed() > Duration::from_secs(5)) {
                        break;
                    }
                }
            }
        }
        if outcome.timed_out {
            let _ = child.wait().await;
        } else if let Ok(status) = child.wait().await {
            use std::os::unix::process::ExitStatusExt;
            outcome.exit_code = Some(
                status
                    .code()
                    .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)),
            );
        }
        outcome.stderr = stderr_task.await.unwrap_or_default();
        kill_group(pid); // grandchildren that outlived the CLI
    }

    #[allow(clippy::too_many_arguments)]
    fn finish(
        &self,
        task: &TaskPacket,
        started: Instant,
        st: &mut ParserState,
        outcome: &Outcome,
        cancelled: bool,
        changed: Vec<String>,
        root: &Path,
        root_str: &str,
    ) -> WorkerResult {
        let text = redact::scrub(st.text.trim()).0;
        let mut structured = st.structured.clone();
        if task.json_schema.is_some() && structured.is_none() {
            structured = prompting::parse_json_answer(&st.text);
        }
        // H-10: the `harness.*` namespace is the harness's own; a worker's answer cannot set a field in it.
        if let Some(answer) = structured.as_mut() {
            harness_protocol::strip_harness_keys(answer);
        }
        let mut error: Option<String> = None;
        let mut status;
        if cancelled {
            (status, error) = ("cancelled", Some("cancelled — the CLI was stopped".into()));
        } else if !outcome.spawn_error.is_empty() {
            (status, error) = ("failed", Some(outcome.spawn_error.clone()));
        } else if !outcome.budget_reason.is_empty() || st.budget_exhausted {
            let why = if outcome.budget_reason.is_empty() {
                st.error
                    .clone()
                    .unwrap_or_else(|| "the task budget was exhausted".into())
            } else {
                outcome.budget_reason.clone()
            };
            (status, error) = ("quota_limit", Some(why));
        } else if st.rate_limited {
            (status, error) = (
                "quota_limit",
                Some(
                    st.error
                        .clone()
                        .unwrap_or_else(|| "the provider's usage limit was reached".into()),
                ),
            );
        } else if outcome.timed_out {
            (status, error) = (
                "failed",
                Some(format!("timed out after {}s", task.timeout_s)),
            );
        } else if outcome.exit_code == Some(0) && st.ok != Some(false) {
            status = "completed";
        } else {
            status = "failed";
            let stderr_tail: String = {
                let trimmed = outcome.stderr.trim();
                let start = trimmed.char_indices().rev().nth(1499).map_or(0, |(i, _)| i);
                redact::scrub(&trimmed[start..]).0
            };
            let code = outcome
                .exit_code
                .map_or("None".to_owned(), |c| c.to_string());
            error = Some(st.error.clone().unwrap_or_else(|| {
                format!(
                    "the CLI exited {code}{}",
                    if stderr_tail.is_empty() {
                        String::new()
                    } else {
                        format!(": {stderr_tail}")
                    }
                )
            }));
            if rate_limit(&stderr_tail) {
                status = "quota_limit";
                st.rate_limited = true;
            }
        }
        if status == "completed"
            && let Some(schema) = &task.json_schema
            && let Some(problem) = schema_problem(structured.as_ref(), schema)
        {
            (status, error) = (
                "failed",
                Some(format!("the answer does not match the schema: {problem}")),
            );
        }
        if status == "completed"
            && !task.writable_scope().is_empty()
            && changed.is_empty()
            && !st.denied.is_empty()
        {
            // The CLI said "success", changed nothing, and was refused something it asked for: it gave up, not finished.
            status = "failed";
            error = Some(format!(
                "{} {}: it stopped instead of finishing the step",
                GAVE_UP,
                st.denied
                    .iter()
                    .take(3)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        let out_of_scope = scope::out_of_scope(&changed, &task.writable_scope(), root_str);
        let mut r = WorkerResult::new(&self.worker_id, status);
        r.exit_code = outcome
            .exit_code
            .unwrap_or(if outcome.timed_out { 124 } else { 1 });
        r.duration_s = (started.elapsed().as_secs_f64() * 1000.0).round() / 1000.0;
        r.cost_usd = (st.cost_usd * 1e6).round() / 1e6;
        r.tokens_in = st.tokens_in;
        r.tokens_out = st.tokens_out;
        r.diff_stat = tree::diff_stat(root, &changed);
        r.files_changed = changed;
        r.raw_output = text.chars().take(MAX_OUTPUT_CHARS).collect();
        r.error_message = error;
        r.session_handle = st.session_handle.clone();
        r.model = st.model.clone().or_else(|| self.model(task));
        r.structured = structured;
        r.rate_limited = st.rate_limited;
        // The task's own budget stopped it (Cordata's kill or the CLI's `--max-budget-usd`), not the provider (H1).
        r.budget_stop = status == "quota_limit" && (!outcome.budget_reason.is_empty() || st.budget_exhausted);
        r.out_of_scope = out_of_scope;
        r.denied = st.denied.iter().take(50).cloned().collect();
        r.requests = st.requests.max(1);
        r.provider_quota = st.quota_info.clone();
        r.epoch = task.epoch;
        r
    }
}

/// A resumed attempt's result, carrying what both calls spent and everything the first was refused.
fn combine(first: WorkerResult, mut second: WorkerResult) -> WorkerResult {
    second.duration_s = ((first.duration_s + second.duration_s) * 1000.0).round() / 1000.0;
    second.cost_usd = ((first.cost_usd + second.cost_usd) * 1e6).round() / 1e6;
    second.tokens_in += first.tokens_in;
    second.tokens_out += first.tokens_out;
    second.requests += first.requests;
    second.session_handle = second.session_handle.or(first.session_handle);
    for d in first.denied {
        if !second.denied.contains(&d) {
            second.denied.push(d);
        }
    }
    second
}

/// Why `value` does not satisfy `schema`, or `None`.
pub fn schema_problem(value: Option<&Value>, schema: &Value) -> Option<String> {
    let Some(value) = value else {
        return Some("no JSON object in the answer".into());
    };
    match jsonschema::validate(schema, value) {
        Ok(()) => None,
        Err(e) => {
            let path = e.instance_path.to_string();
            let where_ = if path.is_empty() {
                "(root)".to_owned()
            } else {
                path.trim_start_matches('/').to_owned()
            };
            Some(format!(
                "{where_}: {}",
                e.to_string().chars().take(300).collect::<String>()
            ))
        }
    }
}

impl Worker for CliWorker {
    fn worker_id(&self) -> &str {
        &self.worker_id
    }

    fn run<'a>(&'a self, task: TaskPacket, events: EventSink) -> BoxFuture<'a, WorkerResult> {
        Box::pin(async move {
            let mut result = self.execute(task.clone(), None, events.clone()).await;
            // A busy provider is asked again, after a wait, when the attempt changed nothing (R7).
            for wait in OVERLOAD_BACKOFF_S {
                let busy = result.status == "failed" && result.files_changed.is_empty() && result.error_message.as_deref().is_some_and(overloaded);
                if !busy {
                    break;
                }
                events(WorkerEvent { event_type: "retry".into(), payload: json!({"reason": "provider_overloaded", "wait_s": wait}) });
                tokio::time::sleep(Duration::from_secs(wait)).await;
                result = combine(result, self.execute(task.clone(), None, events.clone()).await);
            }
            result
        })
    }

    fn can_run_commands(&self) -> bool {
        self.dialect.can_run_commands()
    }

    fn preflight(&self) -> Option<String> {
        if self.find_binary().is_none() {
            return Some(format!("the {} CLI is not installed (set {} to its path)", self.dialect.binary_name(), self.dialect.binary_env()));
        }
        self.confinement_ok().err()
    }

    fn cancel<'a>(&'a self, task_id: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            let mut running = self.running.lock().unwrap();
            let Some(r) = running.get_mut(task_id) else {
                return false;
            };
            r.cancelled = true;
            kill_group(r.pid);
            true
        })
    }

    fn send_input(&self, task_id: &str, text: &str) -> bool {
        let running = self.running.lock().unwrap();
        let Some(r) = running.get(task_id) else {
            return false;
        };
        let Some(tx) = &r.stdin_tx else { return false };
        let formatted = if self.dialect.family() == "claude_code" {
            if text.trim_start().starts_with('{') {
                format!("{}\n", text.trim())
            } else {
                let msg = json!({
                    "type": "user",
                    "message": {
                        "role": "user",
                        "content": text.trim(),
                    }
                });
                format!("{}\n", msg)
            }
        } else {
            if text.ends_with('\n') {
                text.to_owned()
            } else {
                format!("{text}\n")
            }
        };
        tx.send(formatted).is_ok()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_spool_folds_only_ledger_lines_into_the_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let spool = dir.path().join("spool.jsonl");
        let ledger = dir.path().join("home/shunt/ledger.jsonl");
        assert_eq!(super::fold_spool(&spool, &ledger).unwrap(), 0, "no spool, nothing to do");
        std::fs::write(&spool, "{\"kind\":\"deny\",\"avoided_est\":9}\nnot json\n{\"kind\":3}\n{\"kind\":\"bulk\"}\n").unwrap();
        assert_eq!(super::fold_spool(&spool, &ledger).unwrap(), 2);
        let text = std::fs::read_to_string(&ledger).unwrap();
        assert_eq!(text, "{\"kind\":\"deny\",\"avoided_est\":9}\n{\"kind\":\"bulk\"}\n");
    }

    #[test]
    fn a_spool_that_is_a_link_or_huge_is_not_followed_or_read_whole() {
        let dir = tempfile::tempdir().unwrap();
        let secret = dir.path().join("secret.txt");
        std::fs::write(&secret, "{\"kind\":\"leak\"}\n").unwrap();
        let spool = dir.path().join("spool.jsonl");
        std::os::unix::fs::symlink(&secret, &spool).unwrap();
        let ledger = dir.path().join("ledger.jsonl");
        assert!(super::fold_spool(&spool, &ledger).is_err(), "a link is refused");
        assert!(!ledger.exists());
        std::fs::remove_file(&spool).unwrap();
        let line = "{\"kind\":\"bulk\"}\n";
        std::fs::write(&spool, line.repeat((super::MAX_SPOOL_BYTES as usize / line.len()) + 100)).unwrap();
        let folded = super::fold_spool(&spool, &ledger).unwrap();
        assert!(folded <= 10_000, "{folded}");
    }

    #[test]
    fn only_a_providers_own_limit_wording_is_a_rate_limit() {
        for limit in ["Claude AI usage limit reached|1700000000", "rate_limit_error", "HTTP 429 Too Many Requests", "RESOURCE_EXHAUSTED", "You exceeded your current quota", "5-hour limit reached"] {
            assert!(super::rate_limit(limit), "{limit}");
        }
        for not in ["error[E0433]: failed to resolve: use of undeclared crate `cordata_quota`", "test quota::tests::spent ... FAILED", "a limit reached in the loop", "expected 429 items", "Overloaded"] {
            assert!(!super::rate_limit(not), "{not}");
        }
        assert!(super::overloaded("API Error: 529 {\"type\":\"overloaded_error\"}"));
    }
}
