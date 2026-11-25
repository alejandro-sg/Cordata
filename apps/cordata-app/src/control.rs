//! `cordata-app status`, `cordata-app ls` and `cordata-app do <command> [arg]`: drive the open window from a shell
//! (scripts, agents, tests) over a Unix socket using the typed `harness-protocol` NDJSON stream (`Hello` handshake
//! first, then typed [`AppCommand`] / [`AppResponse`] frames).
//!
//! Only a process of the same user may connect (`getpeereid`), and the chat sandbox cannot reach the socket at all.
//! `CORDATA_APP_CONTROL=off` keeps the window from listening.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::time::Duration;

use harness_protocol::{
    AppAction, AppCommand, AppResponse, Hello, PeerKind, decode_ndjson_line, encode_ndjson_line,
};
use tokio::sync::{mpsc, oneshot};

/// A request line is small; anything longer is refused rather than read without end.
const MAX_LINE: u64 = 64 * 1024;

pub struct Request {
    pub command: AppCommand,
    pub reply: oneshot::Sender<AppResponse>,
}

/// `~/Library/Application Support/Cordata/cordata-app.sock`, beside the prefs (`CORDATA_APP_PREFS_DIR` moves both).
pub fn socket_path() -> Option<PathBuf> {
    crate::prefs::path().and_then(|p| p.parent().map(|dir| dir.join("cordata-app.sock")))
}

pub fn enabled() -> bool {
    std::env::var_os("CORDATA_APP_CONTROL").is_none_or(|v| v != "off")
}

/// The peer's user is this process's user. A socket file's mode is advisory; kernel peer credentials are not.
#[cfg(target_os = "macos")]
fn same_user(stream: &UnixStream) -> bool {
    use std::os::fd::AsRawFd;
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: getpeereid only writes the two out-parameters for a valid connected socket descriptor.
    let ok = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } == 0;
    // SAFETY: getuid has no preconditions.
    ok && uid == unsafe { libc::getuid() }
}

#[cfg(target_os = "linux")]
fn same_user(stream: &UnixStream) -> bool {
    use std::os::fd::AsRawFd;
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: getsockopt(SO_PEERCRED) writes a `libc::ucred` into `cred` of size `len`.
    let ok = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast::<libc::c_void>(),
            &raw mut len,
        )
    } == 0;
    // SAFETY: getuid has no preconditions.
    ok && cred.uid == unsafe { libc::getuid() }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn same_user(_stream: &UnixStream) -> bool {
    false
}

/// Serves the socket for this window. A socket that answers means another window owns it: `cordata-app do` goes there.
pub fn listen(tx: mpsc::UnboundedSender<Request>) {
    let Some(path) = socket_path() else { return };
    if UnixStream::connect(&path).is_ok() {
        eprintln!("cordata: another window serves {}; `cordata-app do` goes there", path.display());
        return;
    }
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        }
    }
    let _ = std::fs::remove_file(&path);
    let listener = match UnixListener::bind(&path) {
        Ok(listener) => listener,
        Err(error) => return eprintln!("cordata: cannot serve {}: {error}", path.display()),
    };
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    let _ = std::thread::Builder::new().name("cordata-control".into()).spawn(move || {
        for stream in listener.incoming().flatten() {
            let tx = tx.clone();
            std::thread::spawn(move || serve(stream, &tx));
        }
    });
}

fn write_response(stream: &mut UnixStream, response: &AppResponse) {
    if let Ok(line) = encode_ndjson_line(response) {
        let _ = stream.write_all(line.as_bytes());
        let _ = stream.flush();
    }
}

fn serve(mut stream: UnixStream, tx: &mpsc::UnboundedSender<Request>) {
    if !same_user(&stream) {
        return write_response(&mut stream, &AppResponse::err("another user's process"));
    }
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));

    let local_hello = Hello::new(PeerKind::App, "localhost", [0; 16]);
    if stream.write_all(local_hello.to_ndjson_line().as_bytes()).is_err() || stream.flush().is_err() {
        return;
    }

    let mut reader = BufReader::new((&stream).take(MAX_LINE));
    let mut hello_line = String::new();
    let n = reader.read_line(&mut hello_line).unwrap_or(0);
    if n == 0 {
        return write_response(&mut stream, &AppResponse::err("handshake failed: unexpected EOF"));
    }
    let peer_hello = match Hello::from_ndjson_line(&hello_line).and_then(|h| local_hello.negotiate(&h).map(|()| h)) {
        Ok(h) => h,
        Err(e) => return write_response(&mut stream, &AppResponse::err(format!("handshake failed: {e}"))),
    };
    let _ = peer_hello;

    let mut line = String::new();
    let read = reader.read_line(&mut line);
    let command = match read.ok().filter(|n| *n > 0).and_then(|_| decode_ndjson_line::<AppCommand>(&line).ok()) {
        Some(cmd) => cmd,
        None => return write_response(&mut stream, &AppResponse::err("send one typed harness-protocol AppCommand JSON line")),
    };
    let (reply, rx) = oneshot::channel();
    if tx.send(Request { command, reply }).is_err() {
        return write_response(&mut stream, &AppResponse::err("the window is closing"));
    }
    let response = rx.blocking_recv().unwrap_or_else(|_| AppResponse::err("no answer"));
    write_response(&mut stream, &response);
}

/// The typed request for a command line: `status`, `ls`, `read`, `do <command> [arg…]`.
pub fn request_for(args: &[String]) -> Option<AppCommand> {
    match args.first().map(String::as_str)? {
        "status" if args.len() == 1 => Some(AppCommand::Status),
        "read" if args.len() == 1 => Some(AppCommand::Read),
        "ls" if args.len() == 1 => Some(AppCommand::Ls),
        "do" if args.len() >= 2 => {
            let rest = (args.len() > 2).then(|| args[2..].join(" "));
            let action = match (args[1].as_str(), rest) {
                ("new", None) => AppAction::New,
                ("close", None) => AppAction::Close,
                ("next", None) => AppAction::Next,
                ("prev", None) => AppAction::Prev,
                ("attention", None) => AppAction::Attention,
                ("focus", None) => AppAction::Focus,
                ("switch", Some(n)) => AppAction::Switch { slot: n.parse::<usize>().ok()? },
                ("prompt", Some(text)) if !text.trim().is_empty() => AppAction::Prompt { text },
                ("run", Some(command)) if !command.trim().is_empty() => AppAction::Run { command },
                _ => return None,
            };
            Some(AppCommand::Do { action })
        }
        _ => None,
    }
}

/// `cordata-app status|ls|read|do …` as a client over the typed `harness-protocol` NDJSON stream.
pub fn client(args: &[String]) -> i32 {
    let Some(command) = request_for(args) else {
        eprintln!("usage: cordata-app status | ls | read | do <new|close|next|prev|switch N|attention|prompt TEXT|run COMMAND|focus>");
        return 2;
    };
    let Some(path) = socket_path() else {
        eprintln!("cordata-app: no home folder");
        return 1;
    };
    let mut stream = match UnixStream::connect(&path) {
        Ok(stream) => stream,
        Err(error) => {
            eprintln!("cordata-app: no Cordata window at {}: {error}", path.display());
            return 1;
        }
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let local_hello = Hello::new(PeerKind::Terminal, "localhost", [0; 16]);
    if stream.write_all(local_hello.to_ndjson_line().as_bytes()).is_err() || stream.flush().is_err() {
        return 1;
    }

    let mut reader = BufReader::new(&stream);
    let mut hello_line = String::new();
    if reader.read_line(&mut hello_line).unwrap_or(0) == 0 {
        eprintln!("cordata-app: handshake failed: unexpected EOF");
        return 1;
    }
    match Hello::from_ndjson_line(&hello_line).and_then(|h| local_hello.negotiate(&h)) {
        Ok(()) => {}
        Err(e) => {
            eprintln!("cordata-app: handshake failed: {e}");
            return 1;
        }
    }

    let Ok(cmd_line) = encode_ndjson_line(&command) else { return 1 };
    if (&stream).write_all(cmd_line.as_bytes()).is_err() || (&stream).flush().is_err() {
        return 1;
    }

    let mut line = String::new();
    let _ = reader.read_line(&mut line);
    let response = decode_ndjson_line::<AppResponse>(&line).unwrap_or_else(|_| AppResponse::err("no answer"));
    println!("{}", serde_json::to_string_pretty(&response).unwrap_or_default());
    if response.ok { 0 } else { 1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn command_lines_become_typed_app_commands() {
        assert_eq!(request_for(&args(&["status"])), Some(AppCommand::Status));
        assert_eq!(request_for(&args(&["ls"])), Some(AppCommand::Ls));
        assert_eq!(request_for(&args(&["read"])), Some(AppCommand::Read));
        assert_eq!(request_for(&args(&["do", "switch", "2"])), Some(AppCommand::Do { action: AppAction::Switch { slot: 2 } }));
        assert_eq!(request_for(&args(&["do", "prompt", "fix", "the", "test"])), Some(AppCommand::Do { action: AppAction::Prompt { text: "fix the test".into() } }));
        assert_eq!(request_for(&args(&["do", "run", "cargo", "test"])), Some(AppCommand::Do { action: AppAction::Run { command: "cargo test".into() } }));
        assert_eq!(request_for(&args(&["do", "attention"])), Some(AppCommand::Do { action: AppAction::Attention }));
        assert_eq!(request_for(&args(&["do", "switch", "abc"])), None);
        assert_eq!(request_for(&args(&["do"])), None);
        assert_eq!(request_for(&args(&["status", "x"])), None);
        assert_eq!(request_for(&args(&[])), None);
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn a_connection_from_this_user_is_this_user() {
        let (a, _b) = UnixStream::pair().unwrap();
        assert!(same_user(&a));
    }

    #[test]
    fn typed_ndjson_handshake_round_trips_and_rejects_bad_version_or_frame() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (mut client, server) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || serve(server, &tx));

        let local = Hello::new(PeerKind::Terminal, "test", [5; 16]);
        let mut reader = BufReader::new(client.try_clone().unwrap());
        let mut server_hello = String::new();
        reader.read_line(&mut server_hello).unwrap();
        let remote = Hello::from_ndjson_line(&server_hello).unwrap();
        local.negotiate(&remote).unwrap();

        client.write_all(local.to_ndjson_line().as_bytes()).unwrap();
        client.write_all(encode_ndjson_line(&AppCommand::Status).unwrap().as_bytes()).unwrap();
        client.flush().unwrap();

        let request = rx.blocking_recv().unwrap();
        assert_eq!(request.command, AppCommand::Status);
        request.reply.send(AppResponse::ok(serde_json::json!({"threads": 1}))).unwrap();

        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let resp: AppResponse = decode_ndjson_line(&line).unwrap();
        assert!(resp.ok);
        assert_eq!(resp.data.get("threads"), Some(&serde_json::json!(1)));
        worker.join().unwrap();

        // Incompatible Hello version is refused.
        let (tx, _rx) = mpsc::unbounded_channel();
        let (mut client, server) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || serve(server, &tx));
        let mut reader = BufReader::new(client.try_clone().unwrap());
        let mut server_hello = String::new();
        reader.read_line(&mut server_hello).unwrap();
        let bad_hello = Hello { schema_version: harness_protocol::SCHEMA_VERSION + 1, peer: PeerKind::Terminal, host: "old".into(), nonce: [0; 16] };
        client.write_all(bad_hello.to_ndjson_line().as_bytes()).unwrap();
        client.flush().unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let resp: AppResponse = decode_ndjson_line(&line).unwrap();
        assert!(!resp.ok);
        assert!(resp.error.as_deref().unwrap_or("").contains("incompatible schema_version"));
        worker.join().unwrap();

        // Untyped / unknown command after valid Hello is refused.
        let (tx, _rx) = mpsc::unbounded_channel();
        let (mut client, server) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || serve(server, &tx));
        let mut reader = BufReader::new(client.try_clone().unwrap());
        let mut server_hello = String::new();
        reader.read_line(&mut server_hello).unwrap();
        client.write_all(local.to_ndjson_line().as_bytes()).unwrap();
        client.write_all(b"{\"cmd\":\"do\",\"action\":\"bogus\"}\n").unwrap();
        client.flush().unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let resp: AppResponse = decode_ndjson_line(&line).unwrap();
        assert!(!resp.ok);
        worker.join().unwrap();
    }
}
