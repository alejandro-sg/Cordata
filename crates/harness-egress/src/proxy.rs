//! The proxy itself: policy, proxy-side DNS, `CONNECT` pass-through and the placeholder swap.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use harness_security::policy::egress::{blocked_ip, EgressDecision};
use harness_security::CredentialSource;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::config::EgressConfig;
use crate::http::{self, Head};

const MAX_BODY: usize = 8 * 1024 * 1024;
const MAX_RESPONSE: usize = 16 * 1024 * 1024;
const DIAL_TIMEOUT: Duration = Duration::from_secs(10);
const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(120);
const REDACTED: &[u8] = b"[redacted]";

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

/// Proxy-side DNS. The worker never resolves anything.
pub trait Resolver: Send + Sync {
    fn resolve<'a>(&'a self, host: &'a str) -> BoxFuture<'a, io::Result<Vec<IpAddr>>>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SystemResolver;

impl Resolver for SystemResolver {
    fn resolve<'a>(&'a self, host: &'a str) -> BoxFuture<'a, io::Result<Vec<IpAddr>>> {
        Box::pin(async move { Ok(tokio::net::lookup_host((host, 0)).await?.map(|a| a.ip()).collect()) })
    }
}

/// Wraps the proxy's own upstream connection in TLS (the swap path only; `CONNECT` tunnels stay opaque).
pub trait UpstreamTls: Send + Sync {
    fn wrap<'a>(&'a self, host: &'a str, tcp: TcpStream) -> BoxFuture<'a, io::Result<Box<dyn Stream>>>;
}

/// One decision, as logged. Never carries a credential.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectLog {
    /// `"connect"` or `"http"`.
    pub kind: &'static str,
    pub host: String,
    pub port: u16,
    pub allowed: bool,
    pub detail: String,
}

type LogSink = Arc<dyn Fn(&ConnectLog) + Send + Sync>;

pub struct Egress {
    config: EgressConfig,
    creds: Arc<dyn CredentialSource>,
    resolver: Arc<dyn Resolver>,
    tls: Option<Arc<dyn UpstreamTls>>,
    log: LogSink,
    test_upstreams: HashMap<String, SocketAddr>,
}

/// Why a request was refused: the status and the reason (the reason is logged and shown, never a secret).
struct Refusal(u16, String);

impl Egress {
    pub fn new(config: EgressConfig, creds: Arc<dyn CredentialSource>) -> Self {
        let log: LogSink = Arc::new(|e| {
            eprintln!("egress {} {}:{} {} {}", e.kind, e.host, e.port, if e.allowed { "allow" } else { "deny" }, e.detail);
        });
        Self { config, creds, resolver: Arc::new(SystemResolver), tls: None, log, test_upstreams: HashMap::new() }
    }

    /// Load the config text or fail: no proxy runs on a config that does not load.
    pub fn from_json(text: &str, creds: Arc<dyn CredentialSource>) -> Result<Self, crate::ConfigError> {
        Ok(Self::new(EgressConfig::from_json(text)?, creds))
    }

    pub fn with_resolver(mut self, r: Arc<dyn Resolver>) -> Self {
        self.resolver = r;
        self
    }

    pub fn with_tls(mut self, t: Arc<dyn UpstreamTls>) -> Self {
        self.tls = Some(t);
        self
    }

    pub fn with_log(mut self, sink: impl Fn(&ConnectLog) + Send + Sync + 'static) -> Self {
        self.log = Arc::new(sink);
        self
    }

    /// Test-only: connect `host` (which must still pass the rules) to `addr`, skipping DNS and the blocked-range check
    /// for that host alone, and speak plain TCP to it on the swap path. For a loopback fake upstream.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_test_upstream(mut self, host: &str, addr: SocketAddr) -> Self {
        self.test_upstreams.insert(host.to_ascii_lowercase(), addr);
        self
    }

    fn note(&self, kind: &'static str, host: &str, port: u16, allowed: bool, detail: impl Into<String>) {
        (self.log)(&ConnectLog { kind, host: host.to_string(), port, allowed, detail: detail.into() });
    }

    /// Resolve `host` and connect, refusing if any resolved address is in a blocked range.
    async fn dial(&self, host: &str, port: u16) -> Result<TcpStream, Refusal> {
        if let Some(addr) = self.test_upstreams.get(host) {
            return connect_one(*addr).await.map_err(|e| Refusal(502, format!("connect failed: {e}")));
        }
        let ips = self.resolver.resolve(host).await.map_err(|e| Refusal(502, format!("DNS failed: {e}")))?;
        if ips.is_empty() {
            return Err(Refusal(502, "DNS returned no address".into()));
        }
        if let Some((ip, why)) = ips.iter().find_map(|ip| blocked_ip(*ip).map(|w| (*ip, w))) {
            return Err(Refusal(403, format!("{host} resolves to {ip}, which is {why}")));
        }
        let mut last = String::from("no address");
        for ip in ips {
            match connect_one(SocketAddr::new(ip, port)).await {
                Ok(s) => return Ok(s),
                Err(e) => last = e.to_string(),
            }
        }
        Err(Refusal(502, format!("connect failed: {last}")))
    }

    /// `CONNECT host:port`: an opaque tunnel after the rules and the DNS check pass.
    pub async fn handle_connect<S: Stream>(&self, mut client: S) -> io::Result<()> {
        let (head_text, leftover) = match http::read_head(&mut client).await {
            Ok(v) => v,
            Err(e) => {
                reply(&mut client, 400, &e.to_string()).await;
                return Err(e);
            }
        };
        let head = match Head::parse(&head_text) {
            Ok(h) => h,
            Err(e) => {
                reply(&mut client, 400, &e.to_string()).await;
                return Err(e);
            }
        };
        let parts: Vec<&str> = head.start.split(' ').collect();
        if parts.len() != 3 || !parts[0].eq_ignore_ascii_case("CONNECT") {
            self.note("connect", "-", 0, false, "not a CONNECT request");
            reply(&mut client, 405, "this proxy accepts CONNECT only").await;
            return Ok(());
        }
        let Some((host, port)) = http::split_authority(parts[1], None) else {
            self.note("connect", parts[1], 0, false, "bad authority");
            reply(&mut client, 400, "bad CONNECT target").await;
            return Ok(());
        };
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        if let EgressDecision::Deny(why) = self.config.policy.decide(&host, port) {
            self.note("connect", &host, port, false, &why);
            reply(&mut client, 403, &why).await;
            return Ok(());
        }
        let mut upstream = match self.dial(&host, port).await {
            Ok(s) => s,
            Err(Refusal(code, why)) => {
                self.note("connect", &host, port, false, &why);
                reply(&mut client, code, &why).await;
                return Ok(());
            }
        };
        self.note("connect", &host, port, true, "tunnel opened");
        client.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await?;
        if !leftover.is_empty() {
            upstream.write_all(&leftover).await?;
        }
        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
        Ok(())
    }

    /// One plain-HTTP request from a native worker: rules, DNS check, placeholder swap for the matching host, upstream
    /// over TLS (or the test upstream), echoed credentials scrubbed from the response.
    pub async fn handle_http<S: Stream>(&self, mut client: S) -> io::Result<()> {
        let outcome = self.http_inner(&mut client).await;
        match outcome {
            Ok(response) => {
                client.write_all(&response).await?;
                client.shutdown().await.ok();
                Ok(())
            }
            Err(Refusal(code, why)) => {
                reply(&mut client, code, &why).await;
                Ok(())
            }
        }
    }

    async fn http_inner<S: Stream>(&self, client: &mut S) -> Result<Vec<u8>, Refusal> {
        let bad = |m: &str| Refusal(400, m.to_string());
        let (head_text, mut body) = http::read_head(client).await.map_err(|e| bad(&e.to_string()))?;
        let head = Head::parse(&head_text).map_err(|e| bad(&e.to_string()))?;
        let parts: Vec<&str> = head.start.split(' ').collect();
        if parts.len() != 3 || !parts[2].starts_with("HTTP/1.") {
            return Err(bad("bad request line"));
        }
        let (method, target) = (parts[0], parts[1]);
        if !method.bytes().all(|b| b.is_ascii_uppercase()) || method == "CONNECT" {
            return Err(bad("unsupported method"));
        }
        if head.get("transfer-encoding").is_some() {
            return Err(Refusal(501, "request Transfer-Encoding is not supported; send Content-Length".into()));
        }
        let (authority, path) = match target.strip_prefix("http://").or_else(|| target.strip_prefix("https://")) {
            Some(rest) => match rest.find('/') {
                Some(i) => (rest[..i].to_string(), rest[i..].to_string()),
                None => (rest.to_string(), "/".to_string()),
            },
            None if target.starts_with('/') => {
                if head.count("host") != 1 {
                    return Err(bad("exactly one Host header is required"));
                }
                (head.get("host").unwrap_or("").to_string(), target.to_string())
            }
            None => return Err(bad("bad request target")),
        };
        let (host, port) = http::split_authority(&authority, Some(443)).ok_or_else(|| bad("bad host"))?;
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        let len = match (head.count("content-length"), head.get("content-length")) {
            (0, _) => 0,
            (1, Some(v)) => v.parse::<usize>().map_err(|_| bad("bad Content-Length"))?,
            _ => return Err(bad("bad Content-Length")),
        };
        if len > MAX_BODY {
            return Err(Refusal(413, "body too large".into()));
        }

        if let EgressDecision::Deny(why) = self.config.policy.decide(&host, port) {
            self.note("http", &host, port, false, &why);
            return Err(Refusal(403, why));
        }

        // Swap, only on the one configured host and port. Anywhere else the placeholder travels as it is.
        let mut secrets: Vec<Vec<u8>> = Vec::new();
        let mut out_headers: Vec<(String, String)> = Vec::new();
        let mut out_path = path;
        let active: Vec<_> = self.config.swaps.iter().filter(|s| s.host == host && s.port == port).collect();
        let mut swapped = false;
        let mut substitute = |text: &str| -> Result<String, Refusal> {
            let mut t = text.to_string();
            for rule in &active {
                if t.contains(&rule.placeholder) {
                    let secret = self.creds.get(&rule.credential).map_err(|_| Refusal(502, "credential unavailable".into()))?;
                    let value = secret.expose();
                    if value.contains(['\r', '\n', '\0']) {
                        return Err(Refusal(502, "credential is not header-safe".into()));
                    }
                    t = t.replace(&rule.placeholder, value);
                    swapped = true;
                    // Every form the key can echo back in, not only its raw bytes (R0b review).
                    secrets.extend(crate::echo::echo_forms(value.as_bytes()));
                }
            }
            Ok(t)
        };
        out_path = substitute(&out_path)?;
        const DROP: [&str; 10] = ["host", "connection", "keep-alive", "te", "upgrade", "accept-encoding", "content-length", "transfer-encoding", "proxy-authorization", "proxy-connection"];
        for (name, value) in &head.headers {
            if DROP.iter().any(|d| name.eq_ignore_ascii_case(d)) {
                continue;
            }
            out_headers.push((name.clone(), substitute(value)?));
        }
        drop(substitute);

        // The body: what the head did not carry.
        if body.len() < len {
            let mut rest = vec![0u8; len - body.len()];
            client.read_exact(&mut rest).await.map_err(|e| bad(&format!("body: {e}")))?;
            body.extend_from_slice(&rest);
        }
        body.truncate(len);

        let tcp = self.dial(&host, port).await.map_err(|r| {
            self.note("http", &host, port, false, &r.1);
            r
        })?;
        let mut upstream: Box<dyn Stream> = if self.test_upstreams.contains_key(&host) {
            Box::new(tcp)
        } else {
            match &self.tls {
                Some(t) => t.wrap(&host, tcp).await.map_err(|e| Refusal(502, format!("TLS to {host} failed: {e}")))?,
                None => return Err(Refusal(502, "no TLS connector: refusing to send plain HTTP upstream".into())),
            }
        };
        self.note("http", &host, port, true, if swapped { "forwarded, credential swapped" } else { "forwarded" });

        let mut req = format!("{method} {out_path} HTTP/1.1\r\nHost: {}\r\n", if port == 443 { host.clone() } else { format!("{host}:{port}") }).into_bytes();
        for (n, v) in &out_headers {
            req.extend_from_slice(format!("{n}: {v}\r\n").as_bytes());
        }
        req.extend_from_slice(format!("Content-Length: {}\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n", body.len()).as_bytes());
        req.extend_from_slice(&body);
        drop(body);

        let raw = tokio::time::timeout(UPSTREAM_TIMEOUT, async {
            upstream.write_all(&req).await?;
            upstream.flush().await?;
            let mut raw = Vec::new();
            (&mut upstream).take(MAX_RESPONSE as u64 + 1).read_to_end(&mut raw).await?;
            io::Result::Ok(raw)
        })
        .await
        .map_err(|_| Refusal(504, "upstream timed out".into()))?
        .map_err(|e| Refusal(502, format!("upstream failed: {e}")))?;
        if raw.len() > MAX_RESPONSE {
            return Err(Refusal(502, "response too large".into()));
        }
        build_response(&raw, &secrets)
    }
}

/// Re-frame an upstream response with every swapped credential scrubbed (head and body), as a `Content-Length` message.
fn build_response(raw: &[u8], secrets: &[Vec<u8>]) -> Result<Vec<u8>, Refusal> {
    let bad = |m: &str| Refusal(502, m.to_string());
    let scrub = |data: &[u8]| secrets.iter().fold(data.to_vec(), |acc, s| http::replace_all(&acc, s, REDACTED));
    let split = http::find(raw, b"\r\n\r\n").ok_or_else(|| bad("upstream sent no response head"))?;
    let head_text = String::from_utf8(scrub(&raw[..split])).map_err(|_| bad("upstream head is not UTF-8"))?;
    let head = Head::parse(&head_text).map_err(|_| bad("upstream head is malformed"))?;
    let mut body = raw[split + 4..].to_vec();
    if head.get("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked")) {
        body = http::dechunk(&body).ok_or_else(|| bad("upstream chunked body is malformed"))?;
    } else if let Some(n) = head.get("content-length").and_then(|v| v.parse::<usize>().ok()) {
        body.truncate(n);
    }
    if !secrets.is_empty() && head.get("content-encoding").is_some_and(|v| !v.eq_ignore_ascii_case("identity")) {
        return Err(bad("encoded response cannot be scrubbed"));
    }
    let body = scrub(&body);
    let mut out = format!("{}\r\n", head.start).into_bytes();
    for (n, v) in &head.headers {
        if ["connection", "keep-alive", "transfer-encoding", "content-length", "trailer"].iter().any(|d| n.eq_ignore_ascii_case(d)) {
            continue;
        }
        out.extend_from_slice(format!("{n}: {v}\r\n").as_bytes());
    }
    out.extend_from_slice(format!("Content-Length: {}\r\nConnection: close\r\n\r\n", body.len()).as_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

async fn connect_one(addr: SocketAddr) -> io::Result<TcpStream> {
    match tokio::time::timeout(DIAL_TIMEOUT, TcpStream::connect(addr)).await {
        Ok(r) => r,
        Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "connect timed out")),
    }
}

async fn reply<S: AsyncWrite + Unpin>(s: &mut S, code: u16, why: &str) {
    let reason = match code {
        400 => "Bad Request",
        403 => "Forbidden",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        501 => "Not Implemented",
        504 => "Gateway Timeout",
        _ => "Bad Gateway",
    };
    let body: String = why.chars().filter(|c| !c.is_control()).collect();
    let msg = format!("HTTP/1.1 {code} {reason}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    let _ = s.write_all(msg.as_bytes()).await;
    let _ = s.shutdown().await;
}

impl Egress {
    /// Accept loop for the loopback `CONNECT` listener (`127.0.0.1:3128` on a box).
    pub async fn serve_tcp(self: Arc<Self>, listener: tokio::net::TcpListener) -> io::Result<()> {
        loop {
            let (stream, _) = listener.accept().await?;
            let me = self.clone();
            tokio::spawn(async move {
                let _ = me.handle_connect(stream).await;
            });
        }
    }

    /// Accept loop for the native workers' Unix socket.
    #[cfg(unix)]
    pub async fn serve_uds(self: Arc<Self>, listener: tokio::net::UnixListener) -> io::Result<()> {
        loop {
            let (stream, _) = listener.accept().await?;
            let me = self.clone();
            tokio::spawn(async move {
                let _ = me.handle_http(stream).await;
            });
        }
    }
}
