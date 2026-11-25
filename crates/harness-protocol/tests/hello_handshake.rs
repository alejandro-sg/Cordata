//! Integration test for the `harness-protocol` `Hello` handshake, version negotiation/rejection,
//! and typed NDJSON frame round-trip (harness RFC M7).

use std::io::{BufRead, BufReader, Cursor, Write};

use harness_protocol::{
    AppAction, AppCommand, AppResponse, ControlCommand, ControlLine, Decision, HandshakeError, Hello, PeerKind,
    RunEvent, RunEventKind, SCHEMA_VERSION, decode_ndjson_line, encode_ndjson_line,
};
use serde_json::json;

fn read_hello(reader: &mut impl BufRead, local: &Hello) -> Result<Hello, HandshakeError> {
    let mut line = String::new();
    let n = reader
        .read_line(&mut line)
        .map_err(|e| HandshakeError::InvalidFrame(e.to_string()))?;
    if n == 0 {
        return Err(HandshakeError::UnexpectedEof);
    }
    let remote = Hello::from_ndjson_line(&line)?;
    local.negotiate(&remote)?;
    Ok(remote)
}

#[test]
fn hello_handshake_matches_version_and_exchanges_peer_metadata() {
    let client = Hello::new(PeerKind::Terminal, "laptop.local", [1; 16]);
    let server = Hello::new(PeerKind::Runner, "box.local", [2; 16]);

    let mut client_to_server = Vec::new();
    client_to_server.write_all(client.to_ndjson_line().as_bytes()).unwrap();

    let mut server_to_client = Vec::new();
    server_to_client.write_all(server.to_ndjson_line().as_bytes()).unwrap();

    let got_client = read_hello(&mut BufReader::new(Cursor::new(&client_to_server)), &server).unwrap();
    let got_server = read_hello(&mut BufReader::new(Cursor::new(&server_to_client)), &client).unwrap();

    assert_eq!(got_client, client);
    assert_eq!(got_server, server);
    assert_eq!(got_client.schema_version, SCHEMA_VERSION);
    assert!(got_client.compatible() && got_server.compatible());
}

#[test]
fn hello_handshake_rejects_incompatible_versions_and_bad_frames() {
    let local = Hello::new(PeerKind::App, "mac", [9; 16]);

    for bad_version in [0, SCHEMA_VERSION + 1, 999] {
        let remote = Hello { schema_version: bad_version, peer: PeerKind::Terminal, host: "old".into(), nonce: [0; 16] };
        let wire = remote.to_ndjson_line();
        let err = read_hello(&mut BufReader::new(Cursor::new(wire.as_bytes())), &local).unwrap_err();
        assert_eq!(err, HandshakeError::VersionMismatch { expected: SCHEMA_VERSION, got: bad_version });
    }

    let err_eof = read_hello(&mut BufReader::new(Cursor::new(b"")), &local).unwrap_err();
    assert_eq!(err_eof, HandshakeError::UnexpectedEof);

    let err_garbage = read_hello(&mut BufReader::new(Cursor::new(b"{not valid json}\n")), &local).unwrap_err();
    assert!(matches!(err_garbage, HandshakeError::InvalidFrame(_)), "{err_garbage:?}");

    let err_wrong_shape = read_hello(&mut BufReader::new(Cursor::new(b"{\"kind\":\"state\"}\n")), &local).unwrap_err();
    assert!(matches!(err_wrong_shape, HandshakeError::InvalidFrame(_)), "{err_wrong_shape:?}");
}

#[test]
fn ndjson_frames_round_trip_after_hello() {
    let hello = Hello::new(PeerKind::Runner, "localhost", [3; 16]);
    let events = vec![
        RunEvent::new(RunEventKind::State, "run-1", json!({"state": "plan"})),
        RunEvent::new(RunEventKind::StepDispatch, "run-1", json!({"step_id": "s1", "worker": "claude_code:sonnet"})),
        RunEvent::new(RunEventKind::NeedsYou, "run-1", json!({"step_id": "s1", "question": "line1\nline2"})),
    ];
    let commands = vec![
        ControlCommand::Pause { now: false, restore: false, by: "terminal".into() },
        ControlCommand::Answer { step: Some("s1".into()), text: "use sqlite".into(), by: "me".into() },
        ControlCommand::Permission { step: "s1".into(), decision: Decision::Allow, by: "app".into() },
        ControlCommand::Cancel { now: true, restore: true, by: "cli".into() },
    ];
    let app_cmds = vec![
        AppCommand::Status,
        AppCommand::Do { action: AppAction::Switch { slot: 3 } },
        AppCommand::Do { action: AppAction::Prompt { text: "hello\nworld".into() } },
    ];

    // Write Hello followed by typed RunEvent NDJSON frames.
    let mut event_wire = String::new();
    event_wire.push_str(&hello.to_ndjson_line());
    for ev in &events {
        let line = encode_ndjson_line(ev).unwrap();
        assert_eq!(line.matches('\n').count(), 1, "each NDJSON frame must be one line");
        event_wire.push_str(&line);
    }

    let mut reader = BufReader::new(Cursor::new(event_wire.as_bytes()));
    assert_eq!(read_hello(&mut reader, &hello).unwrap(), hello);

    let mut decoded_events = Vec::new();
    for line in reader.lines() {
        let line = line.unwrap();
        decoded_events.push(decode_ndjson_line::<RunEvent>(&line).unwrap());
    }
    assert_eq!(decoded_events, events);

    // Control commands and ControlLines round-trip.
    for cmd in &commands {
        let wire = encode_ndjson_line(cmd).unwrap();
        assert_eq!(decode_ndjson_line::<ControlCommand>(&wire).unwrap(), *cmd);

        let cl = ControlLine { command: cmd.clone(), at: 1234.5 };
        let cl_wire = encode_ndjson_line(&cl).unwrap();
        assert_eq!(decode_ndjson_line::<ControlLine>(&cl_wire).unwrap(), cl);
    }

    // App commands and responses round-trip.
    for ac in &app_cmds {
        let wire = encode_ndjson_line(ac).unwrap();
        assert_eq!(decode_ndjson_line::<AppCommand>(&wire).unwrap(), *ac);
    }
    let resp = AppResponse::ok(json!({"threads": 1}));
    assert_eq!(decode_ndjson_line::<AppResponse>(&encode_ndjson_line(&resp).unwrap()).unwrap(), resp);

    // Unknown event kinds and commands are rejected.
    assert!(decode_ndjson_line::<RunEvent>(r#"{"kind":"unknown_kind","run_id":"run-1"}"#).is_err());
    assert!(decode_ndjson_line::<ControlCommand>(r#"{"cmd":"unknown_cmd"}"#).is_err());
    assert!(decode_ndjson_line::<AppCommand>(r#"{"cmd":"do","action":"bogus"}"#).is_err());
}

/// Each bump refuses the peer before it at `Hello`, both ways: 2 (M8c: `progress`, `PostKind`), 3 (R2: `awaiting_secrets`).
#[test]
fn a_peer_on_the_schema_before_the_run_board_is_refused() {
    assert_eq!(SCHEMA_VERSION, 3);
    let current = Hello::new(PeerKind::Terminal, "laptop.local", [1; 16]);
    let old = Hello { schema_version: 2, ..Hello::new(PeerKind::Runner, "box.local", [2; 16]) };
    assert!(matches!(current.negotiate(&old), Err(HandshakeError::VersionMismatch { expected: 3, got: 2 })));
    assert!(old.negotiate(&current).is_err());
    assert!(RunEvent::from_value(json!({"kind": "progress", "run_id": "r", "step_id": "s1", "n": 3})).is_ok());
}
