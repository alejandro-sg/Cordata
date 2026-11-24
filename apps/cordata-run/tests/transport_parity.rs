//! M7: the in-process `RunHandle` and the NDJSON transport deliver identical typed events and identical control
//! handling. One scripted driver runs both ways; the event lists and the controls it saw must match.

use std::sync::Arc;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use harness_orchestra::transport::{Channel, RunControls, RunHandle, StreamTransport};
use harness_protocol::{ControlCommand, Decision, Hello, PeerKind, Place, RunEvent, RunEventKind, decode_ndjson_line, encode_ndjson_line};
use serde_json::json;

fn script() -> Vec<ControlCommand> {
    vec![
        ControlCommand::Pause { now: false, restore: false, by: "t".into() },
        ControlCommand::Say { step: Some("s1".into()), text: Some("hi".into()), by: "t".into() },
        ControlCommand::Permission { step: "s1".into(), decision: Decision::Allow, by: "t".into() },
        ControlCommand::Cancel { now: true, restore: true, by: "t".into() },
    ]
}

/// Emits `state`, then echoes every control it sees as a `paused` event carrying what the kernel would act on.
fn start_run() -> RunHandle {
    harness_orchestra::start(|on_event, controls: Arc<dyn RunControls>| async move {
        on_event(RunEvent::to_value(RunEventKind::State, "run-p", json!({"state": "plan"})));
        let mut seen = 0;
        while seen < 4 {
            match controls.pending() {
                Some(req) => {
                    controls.clear();
                    seen += 1;
                    on_event(RunEvent::to_value(
                        RunEventKind::Paused,
                        "run-p",
                        json!({"cmd": req.kind, "by": req.by, "restore": req.restore, "step": req.step, "text": req.text, "allowed": req.allowed}),
                    ));
                }
                None => tokio::time::sleep(Duration::from_millis(2)).await,
            }
        }
        on_event(RunEvent::to_value(RunEventKind::State, "run-p", json!({"state": "cancelled"})));
    })
}

async fn drive(mut handle: RunHandle) -> Vec<RunEvent> {
    let first = handle.events.next().await.expect("first event");
    let mut got = vec![first];
    for cmd in script() {
        handle.control.send(cmd).await.unwrap();
    }
    while let Some(ev) = tokio::time::timeout(Duration::from_secs(10), handle.events.next()).await.expect("event in time") {
        got.push(ev);
    }
    got
}

#[tokio::test]
async fn in_process_and_ndjson_transport_deliver_identical_events_and_controls() {
    let direct = drive(start_run()).await;

    let (client_io, server_io) = tokio::io::duplex(1 << 16);
    let server = tokio::spawn(serve_events(start_run(), server_io));
    let (r, w) = tokio::io::split(client_io);
    let transport = StreamTransport::from_pair(Hello::new(PeerKind::Terminal, "client", [1; 16]), r, w);
    let remote = drive(transport.connect_run(&Place::Local).await.unwrap()).await;
    server.await.unwrap();

    assert_eq!(transport.peer_hello().unwrap().peer, PeerKind::Runner);
    assert_eq!(direct, remote, "typed events must match across transports");
    let kinds: Vec<_> = direct.iter().map(|e| e.fields.get("cmd").and_then(|v| v.as_str()).unwrap_or("")).collect();
    assert_eq!(kinds, ["", "pause", "say", "permission", "cancel", ""]);
    assert_eq!(direct[3].fields["allowed"], json!(true));
    assert_eq!(direct[4].fields["restore"], json!(true));
}

/// Serves a `RunHandle` over one end of a byte pipe, the way `attach --json` does.
async fn serve_events(handle: RunHandle, io: tokio::io::DuplexStream) {
    let (r, w) = tokio::io::split(io);
    let (_, ch) = Channel::handshake(r, w, Hello::new(PeerKind::Runner, "server", [2; 16])).await.unwrap();
    let Channel { events: mut lines, commands: mut out } = ch;
    let RunHandle { mut events, mut control } = handle;
    tokio::spawn(async move {
        while let Some(Ok(line)) = lines.next().await {
            let cmd = decode_ndjson_line::<ControlCommand>(&line).unwrap();
            if control.send(cmd).await.is_err() {
                break;
            }
        }
    });
    while let Some(ev) = events.next().await {
        out.send(encode_ndjson_line(&ev).unwrap()).await.unwrap();
    }
}
