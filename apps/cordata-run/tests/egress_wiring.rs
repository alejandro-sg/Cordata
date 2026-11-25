//! M9c wiring: `orchestrator.egress` rules replace the vault switch. The run serves its own allow-only proxy on a
//! loopback port, the CLIs get it in their environment, and the worker's Seatbelt profile leaves the proxy as the only
//! route out. All loopback: no network.

use std::io::{Read, Write};

use cordata_run::egress::start;

fn rules(list: &[&str]) -> Vec<String> {
    list.iter().map(|r| (*r).to_owned()).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_proxy_serves_the_rules_and_the_clis_are_pointed_at_it() {
    let proxy = start(&rules(&["api.example.test:443"])).expect("starts");
    let env = proxy.egress.env().unwrap();
    let url = format!("http://127.0.0.1:{}", proxy.port);
    assert!(env.contains(&("HTTPS_PROXY".to_owned(), url.clone())) && env.contains(&("HTTP_PROXY".to_owned(), url)), "{env:?}");
    let lines = proxy.egress.profile_lines();
    assert_eq!(lines[0], r#"(deny network-outbound (remote ip "*:*"))"#);
    assert!(lines.iter().any(|l| l.contains("mDNSResponder") && l.starts_with("(deny")), "DNS is shut: {lines:?}");
    assert_eq!(lines.last().unwrap(), &format!(r#"(allow network-outbound (remote ip "localhost:{}"))"#, proxy.port));
    // `localhost:PORT` in the profile matches `[::1]:PORT` too, so the proxy holds that side: nobody else can listen there.
    assert!(std::net::TcpListener::bind(("::1", proxy.port)).is_err(), "the IPv6 side of the proxy's port is taken by the proxy");

    // A host the rules do not allow is refused by the proxy, before any lookup.
    let port = proxy.port;
    let answer = tokio::task::spawn_blocking(move || {
        let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.write_all(b"CONNECT elsewhere.test:443 HTTP/1.1\r\nHost: elsewhere.test:443\r\n\r\n").unwrap();
        let mut buf = [0u8; 64];
        let n = s.read(&mut buf).unwrap();
        String::from_utf8_lossy(&buf[..n]).into_owned()
    })
    .await
    .unwrap();
    assert!(answer.starts_with("HTTP/1.1 403"), "{answer}");
}

#[tokio::test]
async fn rules_that_do_not_load_refuse_the_run() {
    assert!(start(&rules(&[""])).is_err());
    assert!(start(&rules(&["api.example.test:notaport"])).is_err());
}

/// Under the worker profile with the egress lines, the proxy's port is reachable and another loopback port is not.
/// Skips where `sandbox-exec` cannot apply a profile.
#[tokio::test(flavor = "multi_thread")]
async fn the_sandbox_leaves_the_proxy_as_the_only_route() {
    let sandbox_ok = std::process::Command::new("/usr/bin/sandbox-exec").args(["-p", "(version 1)(allow default)", "/usr/bin/true"]).status().is_ok_and(|s| s.success());
    if !sandbox_ok {
        eprintln!("skipped: sandbox-exec is not available");
        return;
    }
    let proxy = start(&rules(&["api.example.test:443"])).unwrap();
    let other = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let other_port = other.local_addr().unwrap().port();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_string_lossy().into_owned();
    let mut profile = sandbox_seatbelt::worker::profile("/nonexistent-home", &root, &[], None);
    for line in proxy.egress.profile_lines().into_iter().chain(sandbox_seatbelt::worker::egress_socket_lines(&root, None)) {
        profile.push_str(&line);
        profile.push('\n');
    }
    let reach = |port: u16| {
        let profile = profile.clone();
        move || std::process::Command::new("/usr/bin/sandbox-exec").args(["-p", &profile, "/usr/bin/nc", "-z", "-G", "2", "127.0.0.1", &port.to_string()]).status().is_ok_and(|s| s.success())
    };
    assert!(tokio::task::spawn_blocking(reach(proxy.port)).await.unwrap(), "the proxy is reachable");
    assert!(!tokio::task::spawn_blocking(reach(other_port)).await.unwrap(), "nothing else is");
    drop(other);

    // A daemon's socket in the temporary folders (tmux's default server lives there) is shut; the project's is not.
    let elsewhere = tempfile::tempdir().unwrap();
    let outside = elsewhere.path().join("daemon.sock");
    let inside = dir.path().join("project.sock");
    let _listeners = (std::os::unix::net::UnixListener::bind(&outside).unwrap(), std::os::unix::net::UnixListener::bind(&inside).unwrap());
    let reach_socket = |path: std::path::PathBuf| {
        let profile = profile.clone();
        // macOS `nc` cannot probe a Unix socket; curl's exit 7 is "could not connect" (a listener that never answers
        // times out instead, 28).
        move || std::process::Command::new("/usr/bin/sandbox-exec").args(["-p", &profile, "/usr/bin/curl", "-s", "--max-time", "1", "--unix-socket"]).arg(&path).arg("http://x/").status().is_ok_and(|s| s.code() != Some(7))
    };
    assert!(!tokio::task::spawn_blocking(reach_socket(outside)).await.unwrap(), "a temp-folder daemon socket is shut");
    assert!(tokio::task::spawn_blocking(reach_socket(inside)).await.unwrap(), "the project's own socket is reachable");
}
