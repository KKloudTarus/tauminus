// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What a page does to find its sessions again after a reload.

use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::time::Duration;

use serde_json::{Value, json};
use tauminus_app::SessionManager;
use tauminus_app::ports::TerminalEvent;
use tauminus_domain::{HostId, SessionKind, SessionMeta};
use tauri::Manager as _;
use tauri::ipc::{CallbackFn, Channel, InvokeResponseBody};
use tauri::test::mock_builder;

use super::{NO_SESSION, app_with_builder, attach_terminal, call};

/// A message on one of the page's channels: raw bytes, or JSON.
type Message = (u32, Result<Vec<u8>, Value>);

fn next(messages: &Receiver<Message>) -> Message {
    messages
        .recv_timeout(Duration::from_secs(10))
        .expect("a message to the page")
}

/// Output as the page gets it: the offset of its first byte, then the bytes.
fn frame(at: u64, bytes: &[u8]) -> Vec<u8> {
    [&at.to_le_bytes()[..], bytes].concat()
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one session through three pages, step by step"
)]
fn a_reloaded_page_finds_its_session_attaches_and_goes_on() {
    let (send, messages) = std::sync::mpsc::channel();
    let builder = mock_builder().channel_interceptor(move |_, CallbackFn(id), _, body| {
        let message = match body {
            InvokeResponseBody::Raw(bytes) => Ok(bytes.clone()),
            InvokeResponseBody::Json(text) => Err(serde_json::from_str(text).unwrap()),
        };
        let _ = send.send((id, message));
        true
    });
    let (app, _scratch) = app_with_builder("live-sessions", |_| {}, builder);
    let sessions = Arc::clone(&app.state::<Arc<SessionManager>>());
    let (id, output, mut writer) = tauri::async_runtime::block_on(async {
        attach_terminal(
            &sessions,
            SessionMeta::of(SessionKind::Ssh),
            Channel::new(|_| Ok(())),
        )
    });
    let print = |text: &str| {
        let event = TerminalEvent::Output(text.as_bytes().to_vec());
        output.blocking_send(event).unwrap();
    };
    call(
        &app,
        "agent_input_changed",
        json!({"session": id.hex(), "epoch": 4}),
    )
    .unwrap();
    print("\x1b]2;deploy\x07\x1b]7;file://web/srv\x07\x1b]133;A\x07$ \x1b]133;B\x07");
    let printed = sessions_received(&sessions, id, 48);

    crate::host_opens::page_reloaded(app.get_webview_window("main").unwrap().as_ref());
    print("unwatched-output-000");
    let printed = sessions_received(&sessions, id, printed + 20);

    let listed = call(&app, "session_list", json!({})).unwrap();
    assert_eq!(
        listed,
        json!({"complete": true, "sessions": [{
            "id": id.hex(), "kind": "ssh", "hostId": null, "outlives": false, "runsAgent": false,
            "agent": null,
            "end": null, "seen": false,
        }]})
    );
    let attach = |id: &str, output: u32| {
        call(
            &app,
            "session_attach",
            json!({
                "id": id,
                "onOutput": format!("__CHANNEL__:{output}"),
                "onExit": format!("__CHANNEL__:{}", output + 1),
            }),
        )
    };
    let missing = attach(NO_SESSION, 50).unwrap_err();
    assert_eq!(missing["code"], "not_found");

    let attached = attach(&id.hex(), 60).unwrap();
    assert_eq!(attached["view"], 2);
    assert_eq!(attached["at"], printed);
    assert_eq!(attached["end"], Value::Null);
    assert_eq!(attached["recovery"], false);
    assert_eq!(attached["inputEpoch"], 4);
    let shell = &attached["shell"];
    assert_eq!(shell["title"], "deploy");
    assert_eq!(shell["firstFolder"], "file://web/srv");
    let marks: Vec<_> = shell["marks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|mark| (mark["data"].clone(), mark["at"].clone()))
        .collect();
    assert_eq!(
        marks,
        [(json!("A"), json!([0, 0])), (json!("B"), json!([0, 2]))]
    );
    let (channel, screen) = next(&messages);
    let screen = screen.unwrap_err();
    assert_eq!((channel, &screen["at"]), (60, &json!(printed)));
    assert!(
        screen["screenSnapshot"]
            .as_str()
            .unwrap()
            .contains("unwatched-output-0"),
        "{screen}"
    );
    print("live");
    assert_eq!(next(&messages), (60, Ok(frame(printed, b"live"))));

    // A second page: the one before gets nothing more.
    assert_eq!(attach(&id.hex(), 70).unwrap()["view"], 3);
    assert_eq!(next(&messages).0, 70);
    call(
        &app,
        "session_acknowledge",
        json!({"id": id.hex(), "view": 3, "bytes": 0}),
    )
    .unwrap();
    call(
        &app,
        "session_write",
        json!({"id": id.hex(), "data": "exit\r"}),
    )
    .unwrap();
    assert!(writer.blocking_recv().is_some());
    let end = TerminalEvent::Exited {
        code: Some(7),
        signal: None,
    };
    output.blocking_send(end).unwrap();
    let ended = json!({"exitCode": 7, "lost": false, "outputBytes": 0, "checkpoints": 1});
    assert_eq!(next(&messages), (71, Err(ended.clone())));

    // It ended while shown. Its tab still finds how after another reload,
    // and once the tab closes it is gone. The view hears of the end a moment
    // before it is recorded.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while call(&app, "session_list", json!({})).unwrap()["sessions"][0]["end"].is_null() {
        assert!(std::time::Instant::now() < deadline, "the end is recorded");
        std::thread::park_timeout(Duration::from_millis(5));
    }
    crate::host_opens::page_reloaded(app.get_webview_window("main").unwrap().as_ref());
    let listed = call(&app, "session_list", json!({})).unwrap();
    assert_eq!(listed["sessions"][0]["seen"], true);
    let attached = attach(&id.hex(), 80).unwrap();
    assert_eq!(attached["end"], json!({"exitCode": 7, "lost": false}));
    assert_eq!(next(&messages).0, 80);
    assert_eq!(next(&messages), (81, Err(ended)));
    call(&app, "session_close", json!({"id": id.hex()})).unwrap();
    assert_eq!(
        call(&app, "session_list", json!({})).unwrap(),
        json!({"sessions": [], "complete": true})
    );
    assert_eq!(attach(&id.hex(), 90).unwrap_err()["code"], "not_found");
}

/// An agent that ended has no row any more, and its tab may not have been
/// saved as an agent's.
#[test]
fn a_session_says_that_it_ran_an_agent_after_the_agent_is_gone() {
    let (app, _scratch) = app_with_builder("ended-agent", |_| {}, mock_builder());
    let sessions = Arc::clone(&app.state::<Arc<SessionManager>>());
    let host = HostId::parse("0c7f3f1e-6d0e-4c39-8f0e-2b9f4a1d7c55").unwrap();
    let open = |agent| {
        let meta = SessionMeta {
            opened_from: Some(host.clone()),
            agent,
            ..SessionMeta::of(SessionKind::Local)
        };
        let (id, output, _writer) = tauri::async_runtime::block_on(async {
            attach_terminal(&sessions, meta, Channel::new(|_| Ok(())))
        });
        let end = TerminalEvent::Exited {
            code: Some(0),
            signal: None,
        };
        output.blocking_send(end).unwrap();
        call(
            &app,
            "session_attach",
            json!({"id": id.hex(), "onOutput": "__CHANNEL__:60", "onExit": "__CHANNEL__:61"}),
        )
        .unwrap()
    };
    let agent = open(true);
    assert_eq!(agent["agent"], Value::Null);
    assert_eq!(agent["runsAgent"], true);
    assert_eq!(agent["hostId"], host.as_str());
    assert_eq!(open(false)["runsAgent"], false);
}

/// Waits until the session took `bytes` bytes of output.
fn sessions_received(sessions: &SessionManager, id: tauminus_domain::SessionId, bytes: u64) -> u64 {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while sessions.received(id).unwrap() < bytes {
        assert!(std::time::Instant::now() < deadline, "the output arrives");
        // `sleep` is not allowed here; a park with a timeout waits the same.
        std::thread::park_timeout(Duration::from_millis(5));
    }
    assert_eq!(sessions.received(id).unwrap(), bytes);
    bytes
}

/// A local terminal shown again is told under the project its tab says, as
/// one opened now is, so a run found in it after a restart keeps it (#1182).
#[test]
fn an_attached_terminal_takes_its_project() {
    let (app, _scratch) = app_with_builder("live-sessions-project", |_| {}, mock_builder());
    let sessions = Arc::clone(&app.state::<Arc<SessionManager>>());
    let (id, _output, _writer) = tauri::async_runtime::block_on(async {
        attach_terminal(&sessions, SessionMeta::local(), Channel::new(|_| Ok(())))
    });
    assert_eq!(sessions.project(id), None);
    let attached = call(
        &app,
        "session_attach",
        json!({
            "id": id.hex(), "project": "home",
            "onOutput": "__CHANNEL__:1", "onExit": "__CHANNEL__:2",
        }),
    );
    assert!(attached.is_ok(), "{attached:?}");
    assert_eq!(
        sessions
            .project(id)
            .map(|p| p.as_str().to_owned())
            .as_deref(),
        Some("home")
    );
}
