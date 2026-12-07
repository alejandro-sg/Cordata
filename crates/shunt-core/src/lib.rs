//! Deny-only policy for a subscription CLI's PreToolUse hook (shunt plan S5).
//!
//! The crate does no I/O and spawns nothing. The caller normalizes the host's event ([`Event::from_host`]), asks
//! which files the call would put into the model's context ([`reads`]), measures those files itself, and passes the
//! measurements and any outline text to [`decide`]. There is no rewrite and no replace: a call is allowed or denied.
//!
//! What counts as "into the context": a `Read` without `offset` or `limit`, and a `cat` / `head` / `tail` / `less` /
//! `more` / `bat` / `nl` / `tac` segment of a shell command whose output reaches the caller (not piped onward, not
//! redirected to a file). `head -n N` and `tail -N` bound the read to `N` lines. `offset` or `limit` on a `Read` is a
//! targeted read and is always allowed: it is how the model re-reads the part it needs to edit.

mod map;
mod outline;
pub mod prompt;
pub mod shell;

pub use map::{Host, hook};
pub use outline::outline;
pub use shell::{Segment, parse};

use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Deny { reason: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    pub max_bytes: usize,
    pub max_lines: usize,
    pub max_tokens: usize,
}

impl Default for Policy {
    /// 1,200 lines: the same line where the native engine's `read_file` starts returning an outline.
    fn default() -> Self {
        Self { max_bytes: 200_000, max_lines: 1_200, max_tokens: 48_000 }
    }
}

impl Policy {
    /// A line threshold from text (a setting or an environment value). Not a positive whole number keeps `fallback`.
    pub fn lines_from(text: Option<&str>, fallback: usize) -> usize {
        text.and_then(|t| t.trim().parse::<usize>().ok()).filter(|n| *n > 0).unwrap_or(fallback)
    }

    fn over(&self, m: Measurement) -> bool {
        m.bytes.is_some_and(|n| n > self.max_bytes || n / 4 > self.max_tokens) || m.lines.is_some_and(|n| n > self.max_lines)
    }
}

/// Sizes the caller measured. `None` means it did not measure, which is not the same as zero.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Measurement {
    pub bytes: Option<usize>,
    pub lines: Option<usize>,
}

impl Measurement {
    /// The part of the file a bounded read takes. A line cap also shrinks the bytes, in proportion (the file's average
    /// line length), so `head -n 200` of a large log is not judged by the whole log's bytes.
    pub fn capped(self, read: &ReadTarget) -> Self {
        let lines = match (self.lines, read.cap_lines) {
            (Some(l), Some(c)) => Some(l.min(c)),
            (l, _) => l,
        };
        let by_lines = match (self.bytes, self.lines, lines) {
            (Some(b), Some(total), Some(kept)) if total > 0 && kept < total => Some((b as u128 * kept as u128).div_ceil(total as u128) as usize),
            (b, _, _) => b,
        };
        let bytes = match (by_lines, read.cap_bytes) {
            (Some(b), Some(c)) => Some(b.min(c)),
            (b, _) => b,
        };
        Self { bytes, lines }
    }
}

/// What kind of tool a host's event names, across hosts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tool {
    Read,
    Shell,
    Edit,
    Search,
    Other,
}

impl Tool {
    /// Tool names by host. Claude's are documented. Grok 2.0.13's (`read_file`, `run_terminal_cmd`, `search_replace`,
    /// `list_dir`) are from the docs embedded in its binary. Antigravity's are from fetched docs and not verified.
    pub fn from_name(name: &str) -> Self {
        match name {
            "Read" | "read_file" | "view_file" | "ReadFile" | "read" => Tool::Read,
            "Bash" | "run_shell_command" | "run_command" | "shell" | "bash" | "execute_command" | "run_terminal_cmd"
            | "run_terminal_command" => Tool::Shell,
            "Write" | "Edit" | "MultiEdit" | "NotebookEdit" | "write_file" | "edit_file" | "replace" | "write_to_file"
            | "replace_file_content" | "search_replace" => Tool::Edit,
            "Grep" | "Glob" | "grep" | "glob" | "search_files" | "grep_search" | "list_dir" => Tool::Search,
            _ => Tool::Other,
        }
    }
}

/// A host's PreToolUse event, normalized.
#[derive(Debug, Clone)]
pub struct Event {
    pub tool: Tool,
    pub input: Value,
    pub cwd: Option<String>,
}

impl Event {
    /// Claude sends `tool_name` and `tool_input`. Other spellings are accepted for Antigravity and Grok.
    pub fn from_host(doc: &Value) -> Self {
        let name = ["tool_name", "toolName", "tool", "name"].iter().find_map(|k| doc.get(*k).and_then(Value::as_str)).unwrap_or("");
        let input =
            ["tool_input", "toolInput", "input", "args", "arguments"].iter().find_map(|k| doc.get(*k)).cloned().unwrap_or(Value::Null);
        let cwd = doc.get("cwd").and_then(Value::as_str).map(str::to_owned);
        Self { tool: Tool::from_name(name), input, cwd }
    }

    fn field(&self, keys: &[&str]) -> Option<&str> {
        keys.iter().find_map(|k| self.input.get(*k).and_then(Value::as_str)).filter(|s| !s.is_empty())
    }

    pub fn path(&self) -> Option<&str> {
        self.field(&["file_path", "path", "absolute_path", "AbsolutePath", "TargetFile", "notebook_path", "filePath", "target_file"])
    }

    pub fn command(&self) -> Option<&str> {
        self.field(&["command", "cmd", "CommandLine", "commandLine"])
    }

    /// `offset` or `limit` present, any value: a targeted read.
    fn targeted(&self) -> bool {
        ["offset", "limit", "start_line", "end_line", "StartLine", "EndLine"].iter().any(|k| self.input.get(*k).is_some_and(|v| !v.is_null()))
    }
}

/// One file a call would put into the model's context, and how much of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadTarget {
    pub path: String,
    pub cap_lines: Option<usize>,
    pub cap_bytes: Option<usize>,
}

const BULK_READ: &[&str] = &["cat", "head", "tail", "less", "more", "bat", "nl", "tac"];
const SECRET_NAMES: &[&str] = &["id_rsa", "id_ed25519", "id_ecdsa", "credentials.json", ".netrc", ".npmrc", ".pypirc"];

/// File names that must not be read or written through a subscription tool. The plan's deny globs are `.env*` and
/// key material.
pub fn is_secret(path: &str) -> bool {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    name.starts_with(".env")
        || SECRET_NAMES.contains(&name)
        || [".pem", ".key", ".pfx", ".p12"].iter().any(|ext| name.ends_with(ext))
}

/// The files a call would read into the model's context.
pub fn reads(event: &Event) -> Vec<ReadTarget> {
    match event.tool {
        Tool::Read if !event.targeted() => {
            event.path().map(|p| vec![ReadTarget { path: p.to_owned(), cap_lines: None, cap_bytes: None }]).unwrap_or_default()
        }
        Tool::Shell => event.command().map(shell_reads).unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn shell_reads(command: &str) -> Vec<ReadTarget> {
    let mut out = Vec::new();
    for seg in parse(command) {
        if !seg.prints() {
            continue;
        }
        let Some(name) = seg.argv0().map(|a| a.rsplit('/').next().unwrap_or(a)) else {
            continue;
        };
        if !BULK_READ.contains(&name) {
            continue;
        }
        let counted = matches!(name, "head" | "tail");
        let (mut cap_lines, mut cap_bytes) = (None, None);
        let mut files = Vec::new();
        let mut args = seg.args().iter().peekable();
        while let Some(arg) = args.next() {
            if arg == "--" {
                files.extend(args.by_ref().cloned());
                break;
            }
            if counted {
                let number = |s: &str| s.trim_start_matches('+').parse::<usize>().ok();
                if let Some(n) = arg.strip_prefix("--lines=").and_then(number) {
                    cap_lines = Some(n);
                    continue;
                }
                if let Some(n) = arg.strip_prefix("--bytes=").and_then(number) {
                    cap_bytes = Some(n);
                    continue;
                }
                if arg == "-n" || arg == "--lines" || arg == "-c" || arg == "--bytes" {
                    let value = args.next().and_then(|v| number(v));
                    if arg.contains('c') || arg.contains("bytes") { cap_bytes = value } else { cap_lines = value }
                    continue;
                }
                if let Some(n) = arg.strip_prefix("-n").and_then(number) {
                    cap_lines = Some(n);
                    continue;
                }
                if let Some(n) = arg.strip_prefix("-c").and_then(number) {
                    cap_bytes = Some(n);
                    continue;
                }
                if let Some(n) = arg.strip_prefix('-').and_then(number) {
                    cap_lines = Some(n);
                    continue;
                }
            }
            if arg.starts_with('-') && arg.len() > 1 {
                continue;
            }
            files.push(arg.clone());
        }
        files.extend(seg.inputs.iter().cloned());
        out.extend(files.into_iter().map(|path| ReadTarget { path, cap_lines, cap_bytes }));
    }
    out
}

/// Every path a call names, for the credential check: the file of a read or an edit, and every argument and input
/// file of a shell command other than `echo` / `printf` text.
pub fn referenced(event: &Event) -> Vec<String> {
    match event.tool {
        Tool::Read | Tool::Edit => event.path().map(|p| vec![p.to_owned()]).unwrap_or_default(),
        Tool::Shell => event
            .command()
            .map(|c| {
                parse(c)
                    .into_iter()
                    .filter(|s| !matches!(s.argv0(), Some("echo" | "printf")))
                    .flat_map(|s| {
                        let mut v: Vec<String> = s.args().to_vec();
                        v.extend(s.inputs);
                        v
                    })
                    .collect()
            })
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// The longest deny reason sent. Claude caps `additionalContext` at 10,000 characters; no cap is documented for
/// `permissionDecisionReason`, so the reason is budgeted under that anyway.
pub const REASON_BUDGET: usize = 9_000;

/// Allow or deny. `measure` reports a file's size (`None` when the file does not exist or is not a regular file);
/// `outline` gives the outline text for a file that is denied. Both are the caller's I/O.
pub fn decide(
    policy: Policy,
    event: &Event,
    measure: impl Fn(&str) -> Option<Measurement>,
    outline: impl Fn(&str) -> Option<String>,
) -> Decision {
    if let Some(path) = referenced(event).into_iter().find(|p| is_secret(p)) {
        return Decision::Deny { reason: format!("denied: {path} is a credential file; Cordata's shunt does not let a subscription tool read or write it") };
    }
    for read in reads(event) {
        let Some(size) = measure(&read.path).map(|m| m.capped(&read)) else {
            continue;
        };
        if policy.over(size) {
            return Decision::Deny { reason: deny_reason(policy, &read.path, size, outline(&read.path)) };
        }
    }
    Decision::Allow
}

fn deny_reason(policy: Policy, path: &str, size: Measurement, outline: Option<String>) -> String {
    let what = match (size.lines, size.bytes) {
        (Some(l), _) if l > policy.max_lines => format!("{l} lines (limit {})", policy.max_lines),
        (_, Some(b)) => format!("{b} bytes (limit {} bytes, about {} tokens)", policy.max_bytes, policy.max_tokens),
        _ => "over the shunt limit".to_owned(),
    };
    let mut reason = format!(
        "{path} is {what}. Read only the part you need with offset and limit (that is always allowed), or ask the \
         cordata_shunt MCP tool bulk_read a question about it: {{\"question\": \"…\", \"paths\": [{path:?}]}}."
    );
    if let Some(outline) = outline.filter(|o| !o.trim().is_empty()) {
        reason.push_str("\nOutline (line number, definition):\n");
        reason.push_str(&outline);
    }
    if reason.len() > REASON_BUDGET {
        let mut cut = REASON_BUDGET;
        while !reason.is_char_boundary(cut) {
            cut -= 1;
        }
        reason.truncate(cut);
        reason.push_str("\n… (outline cut)");
    }
    reason
}

#[cfg(test)]
mod tests;
