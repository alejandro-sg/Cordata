//! ntfy from a box to the phone (harness RFC R3, R-05). A message says which run and what state, nothing else: no
//! question, no step, no path, no output. It may carry one `view` action (open a link); never an `http` action, which
//! would be a pre-signed capability anyone holding the notification could replay. Answers go back over SSH, into the
//! box's allowlist, with a single-use ask id.
//!
//! The access token is the host's (in memory on the box); it is handed to `curl` on stdin, never in argv.

use std::io::Write as _;
use std::process::{Command, Stdio};

use serde_json::{Value, json};

/// Where messages go: the box's own ntfy, bound to the tailnet address, and one topic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub server: String,
    pub topic: String,
}

/// A publish request: the URL to POST to and the JSON body. The token goes in a header the sender adds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Publish {
    pub url: String,
    pub body: String,
}

/// The states a message may name (the run states a person acts on).
pub const STATES: [&str; 6] = ["needs_you", "plan_awaits", "to_review", "done", "failed", "stalled"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NtfyError {
    Invalid(String),
    Send(String),
}

impl std::fmt::Display for NtfyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(why) => write!(f, "ntfy: {why}"),
            Self::Send(why) => write!(f, "ntfy: could not send: {why}"),
        }
    }
}

impl std::error::Error for NtfyError {}

fn plain(text: &str, max: usize) -> bool {
    (1..=max).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

/// The message for one run's state. With `view`, one `view` action opens the run in Cordata (`cordata://run/<id>`):
/// the link is built here from the run id, never passed in, so nothing else can ride on it.
pub fn publish(target: &Target, run_id: &str, state: &str, tag: &str, view: bool) -> Result<Publish, NtfyError> {
    if !target.server.starts_with("https://") || target.server.contains(char::is_whitespace) {
        return Err(NtfyError::Invalid("the server is an https:// URL".into()));
    }
    if !plain(&target.topic, 64) {
        return Err(NtfyError::Invalid("a topic is 1-64 of a-z 0-9 - _".into()));
    }
    let run_ok = (1..=128).contains(&run_id.len()) && run_id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !run_ok {
        return Err(NtfyError::Invalid(format!("not a run id: {run_id:?}")));
    }
    if !STATES.contains(&state) {
        return Err(NtfyError::Invalid(format!("not a state a message may name: {state:?}")));
    }
    if !plain(tag, 32) {
        return Err(NtfyError::Invalid("a tag is 1-32 of a-z 0-9 - _".into()));
    }
    let mut body = json!({"topic": target.topic, "message": format!("{run_id} {state}"), "tags": [tag]});
    if view {
        body["actions"] = json!([{"action": "view", "label": "Open", "url": format!("cordata://run/{run_id}")}]);
    }
    Ok(Publish { url: target.server.trim_end_matches('/').to_owned(), body: body.to_string() })
}

/// Every key a message may carry, for a check on the far side or in a test.
pub fn minimal(body: &Value) -> bool {
    let Some(map) = body.as_object() else { return false };
    let keys_ok = map.keys().all(|k| matches!(k.as_str(), "topic" | "message" | "tags" | "actions"));
    let run = map.get("message").and_then(Value::as_str).and_then(|m| m.split(' ').next()).unwrap_or_default();
    let actions_ok = map.get("actions").is_none_or(|a| {
        a.as_array().is_some_and(|a| a.len() <= 1 && a.iter().all(|x| x["action"] == "view" && x["url"] == format!("cordata://run/{run}").as_str()))
    });
    let message_ok = map.get("message").and_then(Value::as_str).is_some_and(|m| m.split(' ').count() == 2 && STATES.contains(&m.split(' ').nth(1).unwrap_or_default()));
    keys_ok && actions_ok && message_ok
}

/// Send with `curl` (or a program in its place): the URL and token go in a config on stdin, never in argv.
pub fn send_with(program: &str, publish: &Publish, token: &str) -> Result<(), NtfyError> {
    if token.is_empty() || token.contains(['"', '\n', '\r', '\\']) {
        return Err(NtfyError::Invalid("an access token is one line with no quotes".into()));
    }
    let mut child = Command::new(program)
        // `-q` first: no ~/.curlrc (a trace or proxy there would see the token).
        .args(["-q", "--silent", "--show-error", "--fail", "--max-time", "10", "--config", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| NtfyError::Send(e.to_string()))?;
    // One config on stdin carries the URL, the token and the body (escaped as curl's config quoting wants).
    let quote = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let input = format!(
        "url = \"{}\"\nheader = \"Authorization: Bearer {token}\"\nheader = \"Content-Type: application/json\"\ndata-binary = \"{}\"\n",
        quote(&publish.url),
        quote(&publish.body)
    );
    child.stdin.take().expect("piped").write_all(input.as_bytes()).map_err(|e| NtfyError::Send(e.to_string()))?;
    let out = child.wait_with_output().map_err(|e| NtfyError::Send(e.to_string()))?;
    if out.status.success() { Ok(()) } else { Err(NtfyError::Send(String::from_utf8_lossy(&out.stderr).trim().to_owned())) }
}
