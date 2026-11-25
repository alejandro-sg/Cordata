//! Golden tests for `sandbox-linux` pure-Rust builders (harness RFC R0a):
//! * pure `bwrap` argv (offline & netns-bridged)
//! * `seccomp` syscall filter table (`x86_64` and `aarch64`)
//! * `nftables` egress + AWS IMDS metadata block rules (R-03, R-07)
//! * rendered `systemd` unit files (`MemoryMax`, `MemorySwapMax=0`, `TasksMax`, `OOMPolicy=kill`)

use std::collections::BTreeMap;
use std::path::PathBuf;

use harness_sandbox::{Confinement, ExecPlan, Sandbox, SandboxError};
use sandbox_linux::bwrap::{BwrapSpec, build_argv};
use sandbox_linux::netns::NetnsBridgeConfig;
use sandbox_linux::nftables::{IMDS_IPV4, IMDS_IPV6, NftablesConfig, render_ruleset};
use sandbox_linux::seccomp::{SeccompArch, SeccompPolicy, build_bpf, render_table};
use sandbox_linux::systemd::{claude_worker_unit, native_worker_unit, render_unit};
use sandbox_linux::{LinuxSandbox, LinuxSandboxConfig};

#[test]
fn bwrap_argv_offline_golden() {
    let mut spec = BwrapSpec::from_confinement(
        "/srv/cordata/work/run-42",
        vec![PathBuf::from("/srv/cordata/shared-cache")],
        "/srv/cordata/work/run-42",
        true,
        BTreeMap::from([
            ("HOME".to_owned(), "/home/cordata-w".to_owned()),
            ("PATH".to_owned(), "/usr/local/bin:/usr/bin:/bin".to_owned()),
        ]),
        vec!["/bin/sh".to_owned(), "-c".to_owned(), "cargo test".to_owned()],
    )
    .with_hidden_homes(
        Some(PathBuf::from("/home/cordata-w")),
        Some(PathBuf::from("/home/cordata-w/.cordata")),
    );
    spec.ro_binds = vec![
        PathBuf::from("/srv/cordata/work/run-42/.git/hooks"),
        PathBuf::from("/srv/cordata/work/run-42/.git/config"),
        PathBuf::from("/srv/cordata/work/run-42/.git/info/attributes"),
    ];
    spec.seccomp_fd = Some(7);

    let got = build_argv(&spec);
    let expected = [
        "--unshare-user",
        "--unshare-pid",
        "--unshare-net",
        "--unshare-ipc",
        "--die-with-parent",
        "--new-session",
        "--ro-bind",
        "/",
        "/",
        "--proc",
        "/proc",
        "--dev",
        "/dev",
        "--tmpfs",
        "/tmp",
        "--tmpfs",
        "/home/cordata-w",
        "--tmpfs",
        "/var/lib/cordata",
        "--tmpfs",
        "/home/cordata-w/.cordata",
        "--bind",
        "/srv/cordata/work/run-42",
        "/srv/cordata/work/run-42",
        "--bind",
        "/srv/cordata/shared-cache",
        "/srv/cordata/shared-cache",
        "--ro-bind",
        "/srv/cordata/work/run-42/.git/hooks",
        "/srv/cordata/work/run-42/.git/hooks",
        "--ro-bind",
        "/srv/cordata/work/run-42/.git/config",
        "/srv/cordata/work/run-42/.git/config",
        "--ro-bind",
        "/srv/cordata/work/run-42/.git/info/attributes",
        "/srv/cordata/work/run-42/.git/info/attributes",
        "--chdir",
        "/srv/cordata/work/run-42",
        "--clearenv",
        "--setenv",
        "HOME",
        "/home/cordata-w",
        "--setenv",
        "PATH",
        "/usr/local/bin:/usr/bin:/bin",
        "--seccomp",
        "7",
        "--",
        "/bin/sh",
        "-c",
        "cargo test",
    ];
    assert_eq!(got, expected);
}

#[test]
fn bwrap_argv_netns_bridge_golden() {
    let bridge = NetnsBridgeConfig::new("/run/cordata/egress/run-42.sock");
    let sandbox = LinuxSandbox::new(LinuxSandboxConfig {
        netns_bridge: Some(bridge),
        ..LinuxSandboxConfig::default()
    });
    let confinement = Confinement {
        project: PathBuf::from("/srv/cordata/work/run-42"),
        write_roots: vec![],
        network: true,
        timeout: std::time::Duration::from_secs(30),
    };
    let plan = ExecPlan::new("/srv/cordata/work/run-42", ["curl", "https://api.example.com"]);
    let spec = sandbox.build_bwrap_spec(&plan, &confinement, Some(9));
    let argv = build_argv(&spec);

    // Even with network=true, netns_bridge keeps --unshare-net active and bind-mounts the UDS bridge.
    assert!(argv.contains(&"--unshare-net".to_owned()));
    assert!(argv.windows(3).any(|w| {
        w == ["--bind", "/run/cordata/egress/run-42.sock", "/run/cordata/egress.sock"]
    }));
    assert!(argv.windows(3).any(|w| w == ["--setenv", "HTTPS_PROXY", "http://127.0.0.1:3128"]));
    assert!(argv.windows(2).any(|w| w == ["--seccomp", "9"]));
    let tail = &argv[argv.len() - 3..];
    assert_eq!(tail[0], "/bin/sh");
    assert_eq!(tail[1], "-c");
    assert!(tail[2].contains("'socat' 'TCP-LISTEN:3128,bind=127.0.0.1,fork,reuseaddr' 'UNIX-CONNECT:/run/cordata/egress.sock'"));
}

#[test]
fn seccomp_table_golden() {
    let x86 = render_table(&SeccompPolicy::strict(SeccompArch::X8664));
    let expected_x86 = "\
arch=x86_64 errno=1
io_uring: io_uring_setup(425)
io_uring: io_uring_enter(426)
io_uring: io_uring_register(427)
ptrace: ptrace(101)
ptrace: process_vm_readv(310)
ptrace: process_vm_writev(311)
mount: mount(165)
mount: umount2(166)
mount: pivot_root(155)
mount: open_tree(428)
mount: move_mount(429)
mount: fsopen(430)
mount: fsmount(432)
bpf: bpf(321)
keyctl: keyctl(250)
keyctl: add_key(248)
keyctl: request_key(249)
kernel: init_module(175)
kernel: finit_module(313)
kernel: delete_module(176)
kernel: kexec_load(246)
kernel: kexec_file_load(320)
socket: socket(41) arg0=AF_VSOCK (40)
socket: socket(41) arg0=AF_UNIX (1)
";
    assert_eq!(x86, expected_x86);

    let arm = render_table(&SeccompPolicy::strict(SeccompArch::Aarch64));
    let expected_arm = "\
arch=aarch64 errno=1
io_uring: io_uring_setup(425)
io_uring: io_uring_enter(426)
io_uring: io_uring_register(427)
ptrace: ptrace(117)
ptrace: process_vm_readv(270)
ptrace: process_vm_writev(271)
mount: mount(40)
mount: umount2(39)
mount: pivot_root(41)
mount: open_tree(428)
mount: move_mount(429)
mount: fsopen(430)
mount: fsmount(432)
bpf: bpf(280)
keyctl: keyctl(219)
keyctl: add_key(217)
keyctl: request_key(218)
kernel: init_module(105)
kernel: finit_module(273)
kernel: delete_module(106)
kernel: kexec_load(104)
kernel: kexec_file_load(294)
socket: socket(198) arg0=AF_VSOCK (40)
socket: socket(198) arg0=AF_UNIX (1)
";
    assert_eq!(arm, expected_arm);

    assert!(!build_bpf(&SeccompPolicy::strict(SeccompArch::X8664)).is_empty());
    assert!(!build_bpf(&SeccompPolicy::strict(SeccompArch::Aarch64)).is_empty());
}

#[test]
fn nftables_rules_golden_includes_metadata_block() {
    let rules = render_ruleset(&NftablesConfig::default());
    let expected = format!(
        "\
table inet cordata_egress {{
  chain output {{
    type filter hook output priority 0; policy accept;

    # R-07: Instance metadata (IPv4 + IPv6) is unreachable from agent uids and the egress proxy.
    meta skuid {{ \"cordata-w\", \"cordata-claude\", \"cordata-agy\", \"cordata-egress\" }} ip daddr {IMDS_IPV4} counter drop
    meta skuid {{ \"cordata-w\", \"cordata-claude\", \"cordata-agy\", \"cordata-egress\" }} ip6 daddr {IMDS_IPV6} counter drop
    meta skuid {{ \"cordata-w\", \"cordata-claude\", \"cordata-agy\" }} ip daddr 169.254.0.0/16 counter drop
    meta skuid {{ \"cordata-w\", \"cordata-claude\", \"cordata-agy\" }} ip6 daddr fe80::/10 counter drop

    # R-03: Native workers run in netns + UDS bridge; drop all non-loopback host output.
    meta skuid \"cordata-w\" ip daddr != 127.0.0.0/8 counter drop
    meta skuid \"cordata-w\" ip6 daddr != ::1 counter drop

    # C-3: cordata-claude may only talk to the CONNECT proxy (127.0.0.1:3128) and loopback.
    meta skuid \"cordata-claude\" ip daddr 127.0.0.1 tcp dport 3128 counter accept
    meta skuid \"cordata-claude\" ip daddr 127.0.0.0/8 counter accept
    meta skuid \"cordata-claude\" ip6 daddr ::1 counter accept
    meta skuid \"cordata-claude\" counter drop

    # C-3: cordata-agy may only talk to the CONNECT proxy (127.0.0.1:3128) and loopback.
    meta skuid \"cordata-agy\" ip daddr 127.0.0.1 tcp dport 3128 counter accept
    meta skuid \"cordata-agy\" ip daddr 127.0.0.0/8 counter accept
    meta skuid \"cordata-agy\" ip6 daddr ::1 counter accept
    meta skuid \"cordata-agy\" counter drop
  }}
}}
"
    );
    assert_eq!(rules, expected);
}

#[test]
fn systemd_unit_files_golden() {
    let native = render_unit(&native_worker_unit("/usr/local/bin/cordata-run worker --step %i")).unwrap();
    let expected_native = "\
[Unit]
Description=Cordata confined native worker (%i)
After=network.target

[Service]
Type=simple
User=cordata-w
Group=cordata-w
WorkingDirectory=/srv/cordata/work/%i
ExecStart=/usr/local/bin/cordata-run worker --step %i
MemoryMax=1.5G
MemorySwapMax=0
TasksMax=512
CPUQuota=200%
OOMPolicy=kill
NoNewPrivileges=yes
PrivateTmp=yes
ProtectSystem=strict
ReadWritePaths=/srv/cordata/work/%i
InaccessiblePaths=/var/lib/cordata
";
    assert_eq!(native, expected_native);

    let claude = render_unit(&claude_worker_unit("/usr/local/bin/claude --print", 3128)).unwrap();
    let expected_claude = "\
[Unit]
Description=Cordata confined Claude worker (%i)
After=network.target

[Service]
Type=simple
User=cordata-claude
Group=cordata-claude
WorkingDirectory=/srv/cordata/work/%i
ExecStart=/usr/local/bin/claude --print
MemoryMax=1.5G
MemorySwapMax=0
TasksMax=512
CPUQuota=200%
OOMPolicy=kill
NoNewPrivileges=yes
PrivateTmp=yes
ProtectSystem=strict
ReadWritePaths=/srv/cordata/work/%i /home/cordata-claude/.claude
InaccessiblePaths=/var/lib/cordata
Environment=HTTPS_PROXY=http://127.0.0.1:3128
";
    assert_eq!(claude, expected_claude);
}

#[tokio::test]
async fn fail_closed_when_unavailable() {
    let sandbox = LinuxSandbox::new(LinuxSandboxConfig {
        bwrap_bin: PathBuf::from("/nonexistent/bwrap"),
        ..LinuxSandboxConfig::default()
    });
    assert!(sandbox.probe().is_err());
    let dir = tempfile::tempdir().unwrap();
    let confinement = Confinement {
        project: dir.path().to_path_buf(),
        write_roots: vec![],
        network: false,
        timeout: std::time::Duration::from_secs(5),
    };
    let plan = ExecPlan::new(dir.path(), ["/bin/true"]);
    assert!(matches!(sandbox.run(plan, &confinement).await, Err(SandboxError::Unavailable(_))));
}
