//! systemd's readiness protocol (`sd_notify`), with no library: one datagram per state to `$NOTIFY_SOCKET`. A run
//! started by its unit says `READY=1` once it is resuming and `WATCHDOG=1` while it is alive, so a hung run is
//! restarted (as a resume) instead of sitting there.

use std::io;
use std::os::unix::net::UnixDatagram;
use std::path::Path;
use std::time::Duration;

/// Where systemd listens, if this process was started by a `Type=notify` unit.
pub fn socket_from_env() -> Option<String> {
    std::env::var("NOTIFY_SOCKET").ok().filter(|s| !s.is_empty())
}

/// How often to say `WATCHDOG=1`: half of `$WATCHDOG_USEC`, when set.
pub fn watchdog_every() -> Option<Duration> {
    let usec: u64 = std::env::var("WATCHDOG_USEC").ok()?.parse().ok()?;
    (usec > 0).then(|| Duration::from_micros(usec / 2))
}

/// Send `state` (`READY=1`, `WATCHDOG=1`, `STATUS=…`) to `socket`. An abstract socket (`@name`) works on Linux only.
pub fn send(socket: &str, state: &str) -> io::Result<()> {
    let datagram = UnixDatagram::unbound()?;
    if let Some(name) = socket.strip_prefix('@') {
        #[cfg(target_os = "linux")]
        {
            use std::os::linux::net::SocketAddrExt;
            let addr = std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes())?;
            return datagram.send_to_addr(state.as_bytes(), &addr).map(drop);
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = name;
            return Err(io::Error::new(io::ErrorKind::Unsupported, "abstract notify sockets are Linux only"));
        }
    }
    datagram.send_to(state.as_bytes(), Path::new(socket)).map(drop)
}

pub fn ready(socket: &str) -> io::Result<()> {
    send(socket, "READY=1")
}

pub fn alive(socket: &str) -> io::Result<()> {
    send(socket, "WATCHDOG=1")
}
