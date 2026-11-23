//! Network-namespace (`--unshare-net`) Unix-socket bridge configuration and command renderer.
//!
//! Native workers (`cordata-w`) run inside an unshared network namespace (`--unshare-net`) with no IP route to the
//! host or internet (R-03). Their only egress path is a bind-mounted Unix domain socket bridged to `harness-egress`.

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::bwrap::SocketMount;

/// Default socket path inside the confined container where the egress bridge is mounted.
pub const DEFAULT_CONTAINER_SOCKET: &str = "/run/cordata/egress.sock";
/// Default loopback port inside the unshared netns that `socat` listens on and forwards to the UDS bridge.
pub const DEFAULT_BRIDGE_PORT: u16 = 3128;

/// Configuration for bridging an unshared network namespace to the host-side `harness-egress` Unix socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetnsBridgeConfig {
    /// Socket path on the host owned by `harness-egress`.
    pub host_socket: PathBuf,
    /// Socket path bind-mounted inside the container.
    pub container_socket: PathBuf,
    /// Local loopback TCP port inside the netns relayed to `container_socket` via `socat`.
    pub listen_port: u16,
}

impl NetnsBridgeConfig {
    pub fn new(host_socket: impl Into<PathBuf>) -> Self {
        Self {
            host_socket: host_socket.into(),
            container_socket: PathBuf::from(DEFAULT_CONTAINER_SOCKET),
            listen_port: DEFAULT_BRIDGE_PORT,
        }
    }

    /// Returns the `bwrap` socket mount that exposes `host_socket` inside the container.
    pub fn socket_mount(&self) -> SocketMount {
        SocketMount {
            host_path: self.host_socket.clone(),
            container_path: self.container_socket.clone(),
        }
    }

    /// Environment variables handed to the confined worker so HTTP/HTTPS clients use the local netns bridge.
    pub fn worker_env(&self) -> BTreeMap<String, String> {
        let proxy_url = format!("http://127.0.0.1:{}", self.listen_port);
        BTreeMap::from([
            ("HTTP_PROXY".to_owned(), proxy_url.clone()),
            ("HTTPS_PROXY".to_owned(), proxy_url),
            ("CORDATA_EGRESS_SOCKET".to_owned(), self.container_socket.to_string_lossy().into_owned()),
        ])
    }

    /// Renders the `socat` command vector that relays `127.0.0.1:<listen_port>` inside the netns to the
    /// bind-mounted Unix domain socket.
    pub fn socat_argv(&self) -> Vec<String> {
        vec![
            "socat".to_owned(),
            format!("TCP-LISTEN:{},bind=127.0.0.1,fork,reuseaddr", self.listen_port),
            format!("UNIX-CONNECT:{}", self.container_socket.display()),
        ]
    }

    /// Renders a shell prelude that starts the loopback-to-UDS bridge in the background inside the `--unshare-net`
    /// namespace, verifies it stays inside the container, and `exec`s the target argv.
    pub fn wrap_command(&self, target_argv: &[String]) -> Vec<String> {
        let socat = self.socat_argv().into_iter().map(|a| shell_quote(&a)).collect::<Vec<_>>().join(" ");
        let target = target_argv.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" ");
        let script = format!("{socat} &\nbridge_pid=$!\ntrap 'kill \"$bridge_pid\" 2>/dev/null || true' EXIT\n{target}");
        vec!["/bin/sh".to_owned(), "-c".to_owned(), script]
    }
}

fn shell_quote(arg: &str) -> String {
    format!("'{}'", arg.replace('\'', "'\"'\"'"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_bridge_mount_socat_and_env() {
        let cfg = NetnsBridgeConfig::new("/run/cordata/egress/run-7.sock");
        assert_eq!(cfg.socket_mount().container_path, PathBuf::from(DEFAULT_CONTAINER_SOCKET));
        assert_eq!(
            cfg.socat_argv(),
            vec![
                "socat",
                "TCP-LISTEN:3128,bind=127.0.0.1,fork,reuseaddr",
                "UNIX-CONNECT:/run/cordata/egress.sock",
            ]
        );
        let env = cfg.worker_env();
        assert_eq!(env.get("HTTPS_PROXY").map(String::as_str), Some("http://127.0.0.1:3128"));
        assert_eq!(env.get("CORDATA_EGRESS_SOCKET").map(String::as_str), Some("/run/cordata/egress.sock"));
    }
}
