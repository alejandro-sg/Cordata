//! M9c gate: the H-09 egress rules compile to Seatbelt network rules that are pinned byte for byte, a rule set that
//! ties or does not parse compiles to nothing, the open loopback of the offline profile is replaced by the one proxy
//! route, and (where `sandbox-exec` works) the compiled profile loads, refuses a direct connection and a loopback
//! listener, and keeps the proxy route open.

use std::path::{Path, PathBuf};

use sandbox_seatbelt::chat;
use sandbox_seatbelt::egress::{EgressCompileError, EgressRules, ProxyEndpoint, egress_profile};

const HOME: &str = "/Users/golden";
const PROJECT: &str = "/nonexistent/golden/project";
const RULES: [&str; 3] = ["api.anthropic.com:443", "*.githubusercontent.com", "Registry.npmjs.org:443"];
const LOOPBACK_ALLOW: &str = r#"(allow network-outbound (remote ip "localhost:*"))"#;
/// A socket path whose folder exists and is already resolved on every Mac.
const GOLDEN_SOCKET: &str = "/private/var/run/cordata-egress.sock";

fn golden(name: &str) -> String {
    std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden").join(name)).unwrap()
}

/// `UPDATE_GOLDEN=1` re-records.
fn check(name: &str, text: &str) {
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::write(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden").join(name), text).unwrap();
    }
    assert_eq!(text, golden(name), "{name}");
}

/// The offline profile without its open loopback: what every egress profile starts with.
fn offline_shut() -> String {
    let offline = chat::profile(HOME, &chat::Confinement { project: Path::new(PROJECT), network: false, writable: &[] });
    assert!(offline.contains(&format!("{LOOPBACK_ALLOW}\n")));
    offline.replace(&format!("{LOOPBACK_ALLOW}\n"), "")
}

#[test]
fn compiled_rules_keep_their_bytes() {
    let tcp = EgressRules::load(&RULES, ProxyEndpoint::Tcp(3128)).unwrap();
    check("egress-tcp.sb", &egress_profile(HOME, Path::new(PROJECT), &[], &tcp));
    let unix = EgressRules::load(&RULES, ProxyEndpoint::Unix(PathBuf::from(GOLDEN_SOCKET))).unwrap();
    check("egress-unix.sb", &egress_profile(HOME, Path::new(PROJECT), &[], &unix));
}

#[test]
fn the_compiled_profile_is_the_shut_offline_one_plus_the_proxy_route() {
    for (proxy, route) in [
        (ProxyEndpoint::Unix(GOLDEN_SOCKET.into()), format!(r#"(allow network-outbound (remote unix-socket (path-literal "{GOLDEN_SOCKET}")))"#)),
        (ProxyEndpoint::Tcp(3128), r#"(allow network-outbound (remote ip "localhost:3128"))"#.to_owned()),
    ] {
        let rules = EgressRules::load(&RULES, proxy).unwrap();
        let text = egress_profile(HOME, Path::new(PROJECT), &[], &rules);
        assert!(!text.contains(LOOPBACK_ALLOW), "no loopback port but the proxy's");
        let extra = text.strip_prefix(&offline_shut()).expect("starts with the shut offline profile");
        let allows: Vec<&str> = extra.lines().filter(|l| l.starts_with("(allow")).collect();
        assert_eq!(allows, [route.as_str()]);
        assert!(!text.contains(r#"(remote ip "*:"#) && !text.contains(r#"(remote tcp "*:"#), "no route to any host");
        assert!(!extra.lines().any(|l| l.contains("mDNSResponder")), "DNS stays shut: the proxy resolves");
        for rule in ["api.anthropic.com:443", "*.githubusercontent.com", "registry.npmjs.org:443"] {
            assert!(extra.contains(&format!("; allow {rule}\n")), "{rule}");
        }
    }
}

#[test]
fn an_empty_rule_set_adds_no_route() {
    let none = EgressRules::load::<&str>(&[], ProxyEndpoint::Tcp(3128)).unwrap();
    let text = egress_profile(HOME, Path::new(PROJECT), &[], &none);
    let extra = text.strip_prefix(&offline_shut()).unwrap();
    assert!(extra.lines().all(|l| l.starts_with(';')), "{extra}");
}

/// H-09: ties are rejected at load. The Linux box proxy loads the same grammar (`harness-egress` config).
#[test]
fn ties_and_bad_rules_compile_to_nothing() {
    for tie in [&["a.example.com", "A.example.com"][..], &["*.example.com:443", "*.EXAMPLE.com:443"], &["a.example.com:443", " a.example.com:443 "]] {
        assert!(matches!(EgressRules::load(tie, ProxyEndpoint::Tcp(3128)), Err(EgressCompileError::Rule(_))), "{tie:?}");
    }
    for bad in ["*", "10.0.0.1", "[::1]:443", "a.*.com", "a.com:0", "a.com:99999", ""] {
        assert!(EgressRules::load(&["ok.example.com", bad], ProxyEndpoint::Tcp(3128)).is_err(), "{bad:?}");
    }
    // Distinct ports, or a wildcard beside its apex, are not ties.
    assert!(EgressRules::load(&["a.example.com:443", "a.example.com:8443", "a.example.com", "*.a.example.com"], ProxyEndpoint::Tcp(1)).is_ok());
}

/// A route is appended last and wins, so it may not name a socket every profile shuts, and it names the resolved path
/// Seatbelt matches.
#[test]
fn proxy_endpoints_are_checked_and_resolved() {
    for proxy in [
        ProxyEndpoint::Tcp(0),
        ProxyEndpoint::Unix("relative.sock".into()),
        ProxyEndpoint::Unix("/a\nb".into()),
        ProxyEndpoint::Unix("/nonexistent/dir/egress.sock".into()),
        ProxyEndpoint::Unix(chat::MDNS_SOCKET.into()),
        ProxyEndpoint::Unix("/var/run/mDNSResponder".into()),
        ProxyEndpoint::Unix("/var/run/docker.sock".into()),
        ProxyEndpoint::Unix("/private/tmp/com.apple.launchd.abc/Listeners".into()),
    ] {
        assert!(matches!(EgressRules::load(&RULES, proxy.clone()), Err(EgressCompileError::Proxy(_))), "{proxy:?}");
    }
    let rules = EgressRules::load(&RULES, ProxyEndpoint::Unix("/var/run/cordata-egress.sock".into())).unwrap();
    assert_eq!(rules.proxy(), &ProxyEndpoint::Unix(GOLDEN_SOCKET.into()), "/var is /private/var to Seatbelt");
}

/// The profile is valid SBPL and does what it says: a direct connection to an outside address (192.0.2.1 is TEST-NET,
/// so no packet would leave) and a loopback listener are refused by the sandbox, and the proxy socket is reachable.
#[test]
fn seatbelt_loads_it_and_refuses_a_direct_connection() {
    if !chat::available() {
        return eprintln!("skipped: sandbox-exec cannot be applied here");
    }
    let project = tempfile::tempdir().unwrap();
    // A socket outside every writable root (temp folders are roots), so only the compiled route reaches it. Socket
    // paths are short (SUN_LEN), so not under target/; /Users/Shared is world-writable on macOS.
    let Ok(dir) = tempfile::tempdir_in("/Users/Shared") else { return eprintln!("skipped: /Users/Shared is not writable") };
    let sock = dir.path().join("egress.sock");
    let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    let loopback = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let rules = EgressRules::load(&RULES, ProxyEndpoint::Unix(sock.clone())).unwrap();
    let text = egress_profile("/nonexistent/home", project.path(), &[], &rules);
    let run = |profile: &str, script: &str| std::process::Command::new("/usr/bin/sandbox-exec").args(["-p", profile, "/bin/sh", "-c", script]).output().unwrap();
    let refused = |out: std::process::Output| {
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(!out.status.success() && err.contains("Operation not permitted"), "{err}");
    };
    refused(run(&text, "/usr/bin/nc -vz -G 2 192.0.2.1 443"));
    refused(run(&text, &format!("/usr/bin/nc -vz -G 2 127.0.0.1 {}", loopback.local_addr().unwrap().port())));
    // macOS nc cannot probe a Unix socket with -z; perl connects and says why it could not.
    let reach = format!(r#"/usr/bin/perl -MIO::Socket::UNIX -e 'IO::Socket::UNIX->new(Peer => shift) or die "$!\n"' {}"#, sock.display());
    let routed = run(&text, &reach);
    assert!(routed.status.success(), "the proxy route: {}", String::from_utf8_lossy(&routed.stderr));
    // Control, with the listener still up: without the route the same socket is shut.
    let route = rules.lines().pop().unwrap();
    let without = text.replace(&format!("{route}\n"), "");
    assert_ne!(without, text);
    refused(run(&without, &reach));
    drop((listener, loopback));
}
