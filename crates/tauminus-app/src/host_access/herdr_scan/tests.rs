// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use tokio::sync::mpsc;

use crate::ports::Terminator;

use super::*;

#[test]
fn reads_the_configured_socket_and_rejects_a_config_herdr_would_ignore() {
    assert_eq!(
        parse_config("socket = '/home/me/run/custom.sock'\nnotes_quiet = 3.5\n").unwrap(),
        Some("/home/me/run/custom.sock".into())
    );
    assert_eq!(parse_config("notes = false\n").unwrap(), None);
    assert!(parse_config("socket = '/home/me/run/custom.sock'\nnotes = 'off'").is_err());
    assert!(parse_config("socket = 12").is_err());
    assert!(parse_config("notes_quiet = inf").is_err());
}

#[test]
fn verifies_the_socket_type_and_ownership_from_raw_attributes() {
    let socket = RemoteMetadata {
        kind: EntryKind::Other,
        mode: Some(0o140_600),
        owner: Some(1000),
        len: None,
    };
    assert!(owned_socket(&socket, 1000));
    assert!(!owned_socket(&socket, 1001));
    assert!(!owned_socket(
        &RemoteMetadata {
            mode: Some(0o100_600),
            ..socket
        },
        1000
    ));
    assert!(!owned_socket(
        &RemoteMetadata {
            mode: None,
            ..socket
        },
        1000
    ));
}

#[test]
fn only_trusted_owners_and_sticky_shared_parents_can_protect_a_socket() {
    let dir = RemoteMetadata {
        kind: EntryKind::Dir,
        mode: Some(0o40_755),
        owner: Some(0),
        len: None,
    };
    assert!(trusted_directory(&dir, 1000));
    for (mode, owner, allowed) in [
        (0o40_700, 1000, true),
        (0o41_777, 0, true),
        (0o40_777, 1000, false),
        (0o40_775, 0, false),
        (0o41_777, 1001, false),
    ] {
        assert_eq!(
            trusted_directory(
                &RemoteMetadata {
                    mode: Some(mode),
                    owner: Some(owner),
                    ..dir
                },
                1000,
            ),
            allowed,
        );
    }
}

#[test]
fn accepts_only_plain_generation_one_from_a_supported_core() {
    let hello = Hello {
        generation: 1,
        version: "0.1.22".into(),
        framed: false,
        core: Core {
            id: "fixture_core".into(),
        },
    };
    assert_eq!(hello.instance().unwrap().as_str(), "herdr:fixture_core");
    for unsupported in ["0.1.21", "0.01.22", "hc 0.1.22", "0.1.22.3"] {
        assert!(!supported_version(unsupported));
    }
    for supported in ["0.1.22", "0.2.0", "1.0.0"] {
        assert!(supported_version(supported));
    }
    assert!(
        Hello {
            generation: 2,
            ..hello
        }
        .instance()
        .is_err()
    );
}

#[test]
fn builds_local_session_keys_and_leaves_relayed_sessions_with_their_machine() {
    let host = HostId::parse("work").unwrap();
    let instance = RuntimeInstance::herdr("fixture").unwrap();
    let parse = |addresses: [&str; 2]| {
        let terminals = addresses.map(|address| {
            serde_json::json!({
                "address": address,
                "created_ms": 1234,
                "name": "editor",
                "cwd": "/home/me/work",
                "labels": {"project": "work"},
                "state": "live"
            })
        });
        serde_json::from_value::<Listing>(serde_json::json!({"terminals": terminals}))
            .unwrap()
            .sessions(&host, &instance)
    };
    let sessions = parse(["t7", "lab/t7"]).unwrap();
    let [session] = sessions.as_slice() else {
        panic!("expected one host-local session");
    };
    assert_eq!(session.key.host, HostRef::Saved(host.clone()));
    assert_eq!(session.key.instance, instance);
    assert_eq!(session.key.runtime_id.as_str(), "t7");
    assert_eq!(session.created_ms, 1234);
    assert!(parse(["t7", "t7"]).is_err());
    assert!(parse(["t7", "invalid"]).is_err());
}

struct Noop;

impl Terminator for Noop {
    fn terminate(&self) {}
}

async fn response(chunks: &[&[u8]], limit: usize) -> Result<u32, ExecError> {
    let (input, mut requests) = mpsc::channel(1);
    let (outputs, events) = mpsc::channel(chunks.len().max(1));
    for chunk in chunks {
        outputs
            .try_send(TerminalEvent::Output(chunk.to_vec()))
            .unwrap();
    }
    drop(outputs);
    let mut stream = TerminalStream {
        input,
        events,
        terminator: Box::new(Noop),
    };
    let reply = rpc(&mut stream, 1, HELLO, limit).await;
    assert_eq!(
        requests.try_recv().unwrap(),
        TerminalInput::Data(HELLO.as_bytes().to_vec())
    );
    reply
}

#[tokio::test]
async fn accepts_one_fragmented_rpc_line_and_rejects_unmatched_or_incomplete_replies() {
    let head: &[u8] = br#"{"jsonrpc":"2.0","id":1,"result":"#;
    assert_eq!(response(&[head, b"42}\n"], 64).await.unwrap(), 42);
    assert!(response(&[head, b"42}"], 64).await.is_err());
    assert!(response(&[head, b"42}\n"], 20).await.is_err());
    assert!(response(&[head, b"42}\n{}\n"], 64).await.is_err());
    assert!(
        response(&[b"{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":42}\n"], 64)
            .await
            .is_err()
    );
}
