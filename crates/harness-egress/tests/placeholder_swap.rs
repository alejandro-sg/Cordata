//! R0b: the placeholder swap, the refusals and the CONNECT pass-through, against a loopback fake upstream (no network).

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};

use harness_egress::{ConnectLog, Egress, Resolver};
use harness_security::credentials::MemoryCredentials;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UnixListener, UnixStream};

const SECRET: &str = "sk-live-0123456789abcdef";
const PLACEHOLDER: &str = "cordata-placeholder-0001";
const CONFIG: &str = r#"{
  "allow": ["api.example.com", "other.example.com", "rebind.example.com"],
  "swaps": [{"host": "api.example.com", "placeholder": "cordata-placeholder-0001", "credential": "model"}]
}"#;

/// A fake upstream: records every request it receives, answers with `reply(request_text)`.
struct Upstream {
    addr: SocketAddr,
    seen: Arc<Mutex<Vec<String>>>,
}

async fn upstream(reply: fn(&str) -> Vec<u8>) -> Upstream {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else { return };
            let log = log.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                while !String::from_utf8_lossy(&buf).contains("\r\n\r\n") {
                    let n = s.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let text = String::from_utf8_lossy(&buf).to_string();
                log.lock().unwrap().push(text.clone());
                let _ = s.write_all(&reply(&text)).await;
                let _ = s.shutdown().await;
            });
        }
    });
    Upstream { addr, seen }
}

/// Echoes the Authorization header into the body and into a response header, as a hostile or sloppy server might.
fn echo_auth(req: &str) -> Vec<u8> {
    let auth = req.lines().find_map(|l| l.strip_prefix("Authorization: ")).unwrap_or("none");
    let body = format!("you sent {auth}");
    format!("HTTP/1.1 200 OK\r\nX-Echo: {auth}\r\nContent-Length: {}\r\n\r\n{body}", body.len()).into_bytes()
}

fn echo_auth_chunked(req: &str) -> Vec<u8> {
    let auth = req.lines().find_map(|l| l.strip_prefix("Authorization: ")).unwrap_or("none");
    let (a, b) = auth.split_at(auth.len() / 2);
    format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{a}\r\n{:x}\r\n{b}\r\n0\r\n\r\n", a.len(), b.len()).into_bytes()
}

struct Rebind;
impl Resolver for Rebind {
    fn resolve<'a>(&'a self, _host: &'a str) -> harness_egress::BoxFuture<'a, std::io::Result<Vec<IpAddr>>> {
        Box::pin(async { Ok(vec!["93.184.216.34".parse().unwrap(), "127.0.0.1".parse().unwrap()]) })
    }
}

struct Rig {
    dir: tempfile::TempDir,
    log: Arc<Mutex<Vec<ConnectLog>>>,
    tcp: SocketAddr,
}

impl Rig {
    async fn start(up: SocketAddr) -> Rig {
        let creds = Arc::new(MemoryCredentials::new());
        creds.set("model", SECRET);
        let log = Arc::new(Mutex::new(Vec::new()));
        let sink = log.clone();
        let egress = Egress::from_json(CONFIG, creds)
            .unwrap()
            .with_resolver(Arc::new(Rebind))
            .with_log(move |e| sink.lock().unwrap().push(e.clone()))
            .with_test_upstream("api.example.com", up)
            .with_test_upstream("other.example.com", up);
        let egress = Arc::new(egress);
        let dir = tempfile::tempdir().unwrap();
        let uds = UnixListener::bind(dir.path().join("egress.sock")).unwrap();
        tokio::spawn(egress.clone().serve_uds(uds));
        let tcp_l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tcp = tcp_l.local_addr().unwrap();
        tokio::spawn(egress.serve_tcp(tcp_l));
        Rig { dir, log, tcp }
    }

    /// One request over the Unix socket; the whole response as text.
    async fn http(&self, host: &str, auth: &str) -> String {
        let mut s = UnixStream::connect(self.dir.path().join("egress.sock")).await.unwrap();
        let req = format!("POST /v1/chat HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {auth}\r\nContent-Length: 2\r\n\r\n{{}}");
        s.write_all(req.as_bytes()).await.unwrap();
        let mut out = Vec::new();
        s.read_to_end(&mut out).await.unwrap();
        String::from_utf8_lossy(&out).to_string()
    }
}

#[tokio::test]
async fn the_placeholder_is_swapped_for_the_matching_host_and_the_echo_is_scrubbed() {
    let up = upstream(echo_auth).await;
    let rig = Rig::start(up.addr).await;
    let resp = rig.http("api.example.com", PLACEHOLDER).await;
    let seen = up.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert!(seen[0].contains(&format!("Authorization: Bearer {SECRET}")), "upstream got the real key: {}", seen[0]);
    assert!(!seen[0].contains(PLACEHOLDER));
    assert!(seen[0].starts_with("POST /v1/chat HTTP/1.1\r\nHost: api.example.com\r\n"));
    assert!(resp.starts_with("HTTP/1.1 200 OK"), "{resp}");
    assert!(!resp.contains(SECRET), "the worker never sees the key: {resp}");
    assert!(resp.contains("you sent Bearer [redacted]") && resp.contains("X-Echo: Bearer [redacted]"), "{resp}");
    let logged = format!("{:?}", rig.log.lock().unwrap());
    assert!(!logged.contains(SECRET), "the log carries no key");
}

#[tokio::test]
async fn a_secret_split_across_chunks_is_scrubbed_too() {
    let up = upstream(echo_auth_chunked).await;
    let rig = Rig::start(up.addr).await;
    let resp = rig.http("api.example.com", PLACEHOLDER).await;
    assert!(!resp.contains(SECRET) && resp.contains("[redacted]"), "{resp}");
    assert!(!resp.to_ascii_lowercase().contains("transfer-encoding"), "re-framed with Content-Length");
}

#[tokio::test]
async fn another_allowed_host_gets_no_swap() {
    let up = upstream(echo_auth).await;
    let rig = Rig::start(up.addr).await;
    let resp = rig.http("other.example.com", PLACEHOLDER).await;
    let seen = up.seen.lock().unwrap().clone();
    assert!(seen[0].contains(&format!("Bearer {PLACEHOLDER}")), "placeholder travels unchanged: {}", seen[0]);
    assert!(!seen[0].contains(SECRET) && !resp.contains(SECRET));
}

#[tokio::test]
async fn loopback_metadata_and_disallowed_targets_are_refused() {
    let up = upstream(echo_auth).await;
    let rig = Rig::start(up.addr).await;
    for host in ["127.0.0.1:8080", "localhost", "169.254.169.254", "[fd00:ec2::254]", "[::1]:443", "10.0.0.5", "disallowed.example.org", "rebind.example.com.evil.org"] {
        let resp = rig.http(host, PLACEHOLDER).await;
        assert!(resp.starts_with("HTTP/1.1 403"), "{host}: {resp}");
    }
    // An allowed name whose DNS answer includes a loopback address is refused before any connection.
    let resp = rig.http("rebind.example.com", PLACEHOLDER).await;
    assert!(resp.starts_with("HTTP/1.1 403") && resp.contains("loopback"), "{resp}");
    assert!(up.seen.lock().unwrap().is_empty(), "nothing reached the upstream");
    let log = rig.log.lock().unwrap();
    assert!(log.iter().all(|e| !e.allowed) && log.len() >= 9);
}

#[tokio::test]
async fn connect_passes_bytes_through_and_refuses_the_rest() {
    // A byte echo server stands in for the real host.
    let echo = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let echo_addr = echo.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = echo.accept().await else { return };
            tokio::spawn(async move {
                let mut buf = [0u8; 256];
                while let Ok(n) = s.read(&mut buf).await {
                    if n == 0 || s.write_all(&buf[..n]).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    let rig = Rig::start(echo_addr).await;

    let mut c = TcpStream::connect(rig.tcp).await.unwrap();
    c.write_all(b"CONNECT api.example.com:443 HTTP/1.1\r\nHost: api.example.com:443\r\n\r\n\x16\x03\x01opaque").await.unwrap();
    let mut head = [0u8; 39];
    c.read_exact(&mut head).await.unwrap();
    assert_eq!(&head, b"HTTP/1.1 200 Connection Established\r\n\r\n");
    let mut echoed = [0u8; 9];
    c.read_exact(&mut echoed).await.unwrap();
    assert_eq!(&echoed, b"\x16\x03\x01opaque", "bytes sent with the CONNECT head and after it pass through unread");
    c.write_all(b"more").await.unwrap();
    let mut more = [0u8; 4];
    c.read_exact(&mut more).await.unwrap();
    assert_eq!(&more, b"more");
    drop(c);

    for target in ["1.1.1.1:443", "127.0.0.1:22", "169.254.169.254:80", "evil.example.org:443", "rebind.example.com:443"] {
        let mut c = TcpStream::connect(rig.tcp).await.unwrap();
        c.write_all(format!("CONNECT {target} HTTP/1.1\r\n\r\n").as_bytes()).await.unwrap();
        let mut out = String::new();
        c.read_to_string(&mut out).await.unwrap();
        assert!(out.starts_with("HTTP/1.1 403"), "{target}: {out}");
    }
    let mut c = TcpStream::connect(rig.tcp).await.unwrap();
    c.write_all(b"GET http://api.example.com/ HTTP/1.1\r\n\r\n").await.unwrap();
    let mut out = String::new();
    c.read_to_string(&mut out).await.unwrap();
    assert!(out.starts_with("HTTP/1.1 405"), "CONNECT only: {out}");

    let log = rig.log.lock().unwrap();
    let allowed: Vec<_> = log.iter().filter(|e| e.allowed).collect();
    assert_eq!((allowed.len(), allowed[0].host.as_str(), allowed[0].port, allowed[0].kind), (1, "api.example.com", 443, "connect"));
}

#[tokio::test]
async fn a_config_that_does_not_load_starts_no_proxy() {
    let creds = Arc::new(MemoryCredentials::new());
    for bad in ["", "{}", r#"{"allow":["a.com","a.com"]}"#, r#"{"allow":["127.0.0.1"]}"#, r#"{"allow":["a.com"],"swaps":[{"host":"b.com","placeholder":"cordata-placeholder-0001","credential":"m"}]}"#] {
        assert!(Egress::from_json(bad, creds.clone()).is_err(), "{bad}");
    }
}

#[tokio::test]
async fn a_hostile_dns_answer_sends_nothing_upstream() {
    let up = upstream(echo_auth).await;
    let creds = Arc::new(MemoryCredentials::new());
    creds.set("model", SECRET);
    // No test upstream for this host: DNS answers loopback, which is refused; with a public answer it would need TLS.
    let egress = Egress::from_json(CONFIG, creds).unwrap().with_resolver(Arc::new(Rebind));
    let (mut a, b) = tokio::io::duplex(8192);
    let task = tokio::spawn(async move { egress.handle_http(b).await });
    a.write_all(format!("GET / HTTP/1.1\r\nHost: api.example.com\r\nAuthorization: Bearer {PLACEHOLDER}\r\n\r\n").as_bytes()).await.unwrap();
    let mut out = String::new();
    a.read_to_string(&mut out).await.unwrap();
    task.await.unwrap().unwrap();
    assert!(out.starts_with("HTTP/1.1 403") && !out.contains(SECRET), "{out}");
    assert!(up.seen.lock().unwrap().is_empty());
}

/// Echoes the key back encoded: as a JSON string, percent-encoded, and inside a base64 blob with a prefix.
fn echo_encoded(req: &str) -> Vec<u8> {
    let auth = req.lines().find_map(|l| l.strip_prefix("Authorization: Bearer ")).unwrap_or("none");
    let json = serde_json::to_string(auth).unwrap();
    let pct: String = auth.bytes().map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
    let b64 = {
        const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let data = format!("user:{auth}").into_bytes();
        let mut out = String::new();
        for c in data.chunks(3) {
            let b = [c[0], *c.get(1).unwrap_or(&0), *c.get(2).unwrap_or(&0)];
            let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
            for i in 0..4 {
                out.push(if i <= c.len() { T[((n >> (18 - 6 * i)) & 63) as usize] as char } else { '=' });
            }
        }
        out
    };
    let body = format!("{{\"auth\":{json},\"url\":\"/cb?k={pct}\",\"basic\":\"{b64}\"}}");
    format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len()).into_bytes()
}

/// R0b review: a key reflected JSON-escaped, percent-encoded or base64-encoded is scrubbed too.
#[tokio::test]
async fn an_encoded_echo_of_the_key_is_scrubbed() {
    let up = upstream(echo_encoded).await;
    let rig = Rig::start(up.addr).await;
    let resp = rig.http("api.example.com", PLACEHOLDER).await;
    let seen = up.seen.lock().unwrap().clone();
    assert!(seen[0].contains(SECRET), "upstream got the real key");
    let body = resp.split("\r\n\r\n").nth(1).unwrap_or("");
    let value: serde_json::Value = serde_json::from_str(body).unwrap_or_else(|e| panic!("{e}: {body}"));
    let auth = value["auth"].as_str().unwrap();
    assert!(!auth.contains(SECRET), "{auth}");
    let pct: String = SECRET.bytes().map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
    assert!(!body.contains(&pct), "percent-encoded copy survived: {body}");
    // The base64 blob no longer decodes to anything containing the key.
    let basic = value["basic"].as_str().unwrap();
    assert!(basic.contains("[redacted]"), "{basic}");
}
