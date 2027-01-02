// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tauminus_agents::adapter::{OpenCode, ServerIo};
use tauminus_app::ports::{AgentAdapter, AgentEvents, Delivery, LaunchParts};
use tauminus_domain::agent_call::{AgentEvent, Reason};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::timeout;

use super::context;

const WAIT: Duration = Duration::from_secs(3);
pub(super) const SESSION: &str = "ses_returned";

struct Server {
    http: TcpListener,
    stdin: DuplexStream,
    adapter: Arc<OpenCode>,
    reports: mpsc::UnboundedReceiver<(AgentEvent, Option<String>)>,
}

pub(super) fn pipes(
    url: String,
    stdin: DuplexStream,
) -> impl Fn(&[String], &str, &str) -> Result<ServerIo, String> + Send + Sync {
    let stdin = std::sync::Mutex::new(Some(stdin));
    move |args, cwd, password| {
        assert_eq!(
            args,
            ["serve", "--stdio", "--hostname", "127.0.0.1", "--port", "0"]
        );
        assert_eq!(cwd, context().folder);
        assert!(password.len() >= 32 && !args.iter().any(|arg| arg.contains(password)));
        let greeting = format!("{}\n", json!({"url":url}));
        Ok((
            Box::new(stdin.lock().unwrap().take().unwrap()),
            Box::new(std::io::Cursor::new(greeting.into_bytes())),
        ))
    }
}

pub(super) async fn request(listener: &TcpListener, expected: &str) -> (TcpStream, Value) {
    let (socket, _) = timeout(WAIT, listener.accept())
        .await
        .expect("missing HTTP request")
        .unwrap();
    let mut reader = BufReader::new(socket);
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    assert_eq!(line, format!("{expected} HTTP/1.1\r\n"));
    let mut auth = false;
    let mut len = 0;
    loop {
        line.clear();
        assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        // Base64 of the complete username and colon, before the password.
        if line.starts_with("authorization: Basic b3BlbmNvZGU6") {
            auth = true;
        }
        if let Some(size) = line.strip_prefix("content-length: ") {
            len = size.trim().parse().unwrap();
        }
    }
    assert!(auth);
    let mut bytes = vec![0; len];
    reader.read_exact(&mut bytes).await.unwrap();
    (
        reader.into_inner(),
        if len == 0 {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        },
    )
}

pub(super) async fn respond(mut socket: TcpStream, status: u16, body: &str) {
    let response = format!(
        "HTTP/1.1 {status} Response\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    socket.write_all(response.as_bytes()).await.unwrap();
}

pub(super) async fn handshake(
    http: &TcpListener,
    token: &str,
    intro: Option<&str>,
    session: &str,
) -> TcpStream {
    let (socket, body) = request(http, "POST /api/session").await;
    assert_eq!(
        body,
        json!({"id":format!("ses_tm{token}"),"location":{"directory":context().folder}})
    );
    respond(socket, 200, &json!({"data":{"id":session}}).to_string()).await;
    let (socket, body) = request(
        http,
        &format!("PUT /api/experimental/session/{session}/instructions/entries/tauminus"),
    )
    .await;
    if let Some(intro) = intro {
        assert_eq!(body, json!({"value":intro}));
    } else {
        assert_ne!(body["value"].as_str().unwrap(), "");
    }
    respond(socket, 200, "{}").await;
    let (mut stream, _) = request(http, "GET /api/event").await;
    stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n: hello\n\n").await.unwrap();
    stream
}

impl Server {
    async fn new() -> Self {
        let http = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", http.local_addr().unwrap());
        let (input, stdin) = tokio::io::duplex(64);
        let (tx, reports) = mpsc::unbounded_channel();
        let events: AgentEvents = Arc::new(move |event, turn| {
            let _ = tx.send((event, turn.map(str::to_string)));
        });
        let adapter = Arc::new(OpenCode::new(events, pipes(url, input)));
        Self {
            http,
            stdin,
            adapter,
            reports,
        }
    }

    async fn open(&mut self) -> (TcpStream, LaunchParts) {
        self.open_as(SESSION).await
    }

    async fn open_as(&mut self, session: &str) -> (TcpStream, LaunchParts) {
        let ctx = context();
        let launch = self.adapter.launch(&ctx);
        let replies = handshake(&self.http, ctx.token.as_str(), Some(&ctx.intro), session);
        let (parts, stream) = tokio::join!(launch, replies);
        let parts = parts.unwrap();
        assert_eq!(
            parts.args,
            [
                "--server",
                &format!("http://{}", self.http.local_addr().unwrap()),
                "--session",
                session
            ]
        );
        assert!(parts.files.is_empty() && !parts.task_in_args);
        let [(key, password)] = parts.env.as_slice() else {
            panic!()
        };
        assert_eq!(*key, "OPENCODE_PASSWORD");
        assert!(!format!("{parts:?}{:?}", self.adapter).contains(password));
        assert!(!parts.args.iter().any(|arg| arg.contains(password)));
        assert_eq!(
            self.next().await,
            (AgentEvent::Started(session.into()), None)
        );
        (stream, parts)
    }

    async fn next(&mut self) -> (AgentEvent, Option<String>) {
        timeout(WAIT, self.reports.recv()).await.unwrap().unwrap()
    }

    async fn deliver(&self, status: u16) -> (String, Result<Delivery, String>) {
        let text = context().task.unwrap();
        let post = async {
            let (socket, body) = request(
                &self.http,
                &format!("POST /api/session/{SESSION}/synthetic"),
            )
            .await;
            let id = body["id"].as_str().unwrap();
            assert!(id.starts_with("msg_"));
            assert_eq!(
                body,
                json!({"id":id,"text":text,"description":"Message from 1234abcd","delivery":"queue"})
            );
            respond(socket, status, "{}").await;
            id.to_owned()
        };
        tokio::join!(post, self.adapter.deliver(&text))
    }
}

#[tokio::test]
async fn opencode_subscribes_before_open_and_queues_each_message_once() {
    let mut server = Server::new().await;
    let (_stream, _parts) = server.open().await;
    let (first, outcome) = server.deliver(200).await;
    assert_eq!(outcome, Ok(Delivery::Delivered));
    let (second, outcome) = server.deliver(200).await;
    assert_eq!(outcome, Ok(Delivery::Delivered));
    assert_ne!(first, second);
    assert!(server.reports.try_recv().is_err());
    assert!(server.deliver(403).await.1.is_err());
    assert!(
        timeout(Duration::from_millis(20), server.stdin.read_u8())
            .await
            .is_err()
    );
    drop(server.adapter);
    assert_eq!(
        timeout(WAIT, server.stdin.read(&mut [0]))
            .await
            .unwrap()
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn opencode_rejects_wrong_credentials_and_drops_stdin() {
    let mut server = Server::new().await;
    let ctx = context();
    let refuse = async {
        let (socket, _) = request(&server.http, "POST /api/session").await;
        respond(socket, 401, "never show this response").await;
    };
    let (result, ()) = tokio::join!(server.adapter.launch(&ctx), refuse);
    let error = result.unwrap_err();
    assert!(error.contains("401") && !error.contains("never show"));
    assert_eq!(
        timeout(WAIT, server.stdin.read(&mut [0]))
            .await
            .unwrap()
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn opencode_refuses_untrusted_or_missing_greetings() {
    for address in [
        "https://127.0.0.1:9",
        "http://user:private@127.0.0.1:9",
        "http://localhost:9",
        "http://192.0.2.1:9",
        "http://127.0.0.1:9/path",
    ] {
        let (input, _) = tokio::io::duplex(64);
        let adapter = OpenCode::new(Arc::new(|_, _| panic!()), pipes(address.into(), input));
        let error = adapter.launch(&context()).await.unwrap_err();
        assert!(
            error.contains("loopback") && !error.contains("private"),
            "{error}"
        );
    }
    for greeting in ["", "wrong greeting\n", "{}\n"] {
        let adapter = OpenCode::new(Arc::new(|_, _| panic!()), move |_, _, _| {
            Ok((Box::new(tokio::io::sink()), Box::new(greeting.as_bytes())))
        });
        let error = adapter.launch(&context()).await.unwrap_err();
        assert_eq!(error, "OpenCode 2.6.3 with serve --stdio is required");
    }
}

#[tokio::test]
async fn start_failure_omits_the_program_path_and_password() {
    let adapter = OpenCode::new(Arc::new(|_, _| panic!()), |_, folder, password| {
        Err(format!("cannot spawn {folder}/opencode with {password}"))
    });
    let error = adapter.launch(&context()).await.unwrap_err();
    let safe = error == "Could not start the OpenCode server";
    assert!(safe);
}

#[tokio::test(start_paused = true)]
async fn start_timeout_names_the_deadline_and_closes_stdin() {
    let (child, mut stdin) = tokio::io::duplex(64);
    let (output, _silent) = tokio::io::duplex(64);
    let pipes = std::sync::Mutex::new(Some((child, output)));
    let adapter = OpenCode::new(Arc::new(|_, _| panic!()), move |_, _, _| {
        let (input, output) = pipes.lock().unwrap().take().unwrap();
        Ok((Box::new(input), Box::new(output)))
    });
    let start = tokio::time::Instant::now();
    let error = adapter.launch(&context()).await.unwrap_err();
    assert_eq!(error, "OpenCode server startup timed out after 10 seconds");
    assert_eq!(start.elapsed(), Duration::from_secs(10));
    assert_eq!(stdin.read(&mut [0]).await.unwrap(), 0);
}

async fn event(stream: &mut TcpStream, kind: &str, seq: u64, data: Value) {
    let payload = json!({"id":format!("evt_{seq}"),"type":kind,"data":data,"durable":{"seq":seq,"aggregateID":data["sessionID"],"version":1}});
    stream
        .write_all(format!("data: {payload}\r\n\r\n").as_bytes())
        .await
        .unwrap();
}

pub(super) async fn execution(stream: &mut TcpStream, name: &str, seq: u64) {
    event(
        stream,
        &format!("session.execution.{name}"),
        seq,
        json!({"sessionID":SESSION}),
    )
    .await;
}

fn working(id: &str) -> (AgentEvent, Option<String>) {
    (AgentEvent::Working, Some(id.into()))
}

async fn messages(server: &Server, rows: Value) {
    let (socket, _) = request(
        &server.http,
        &format!("GET /api/session/{SESSION}/message?order=desc"),
    )
    .await;
    respond(socket, 200, &json!({"data":rows}).to_string()).await;
}

#[tokio::test]
async fn only_the_current_execution_of_our_session_can_answer() {
    let mut server = Server::new().await;
    let (mut stream, _) = server.open().await;
    event(
        &mut stream,
        "session.execution.started",
        99,
        json!({"sessionID":"ses_other"}),
    )
    .await;
    execution(&mut stream, "started", 1).await;
    assert_eq!(server.next().await, working("evt_1"));
    execution(&mut stream, "started", 4).await;
    assert_eq!(server.next().await, working("evt_4"));
    execution(&mut stream, "failed", 3).await;
    event(
        &mut stream,
        "session.execution.succeeded",
        100,
        json!({"sessionID":"ses_other"}),
    )
    .await;
    for seq in [5, 6] {
        let (id, outcome) = server.deliver(200).await;
        assert_eq!(outcome, Ok(Delivery::Delivered));
        event(
            &mut stream,
            "session.inbox.delivered",
            seq,
            json!({"sessionID":SESSION,"inboxID":id}),
        )
        .await;
        assert_eq!(server.next().await, working("evt_4"));
    }
    execution(&mut stream, "succeeded", 7).await;
    let rows = json!([
        {"type":"assistant","finish":"stop","content":[{"type":"text","text":"later"}]},
        {"id":"msg_7","type":"idle","outcome":"succeeded"},
        {"type":"assistant","finish":"tool-calls","content":[]},
        {"type":"assistant","finish":"stop","content":[{"type":"text","text":"answer"},{"type":"tool","text":"hidden"},{"type":"text","text":"文"}]},
        {"type":"assistant","finish":"stop","content":[{"type":"text","text":"early"}]},
        {"id":"msg_3","type":"idle","outcome":"failed"}
    ]);
    messages(&server, rows.clone()).await;
    assert_eq!(
        server.next().await,
        (
            AgentEvent::Stopped(Reason::Finished, Some("answer\n文".into())),
            Some("evt_4".into())
        )
    );
    execution(&mut stream, "succeeded", 7).await;
    execution(&mut stream, "started", 8).await;
    assert_eq!(server.next().await, working("evt_8"));
    execution(&mut stream, "succeeded", 9).await;
    messages(
        &server,
        json!([{"id":"msg_9","type":"idle","outcome":"succeeded"},rows[1],rows[3]]),
    )
    .await;
    assert_eq!(
        server.next().await,
        (
            AgentEvent::Stopped(Reason::Finished, None),
            Some("evt_8".into())
        )
    );
}

#[tokio::test]
async fn interruption_failure_and_lost_server_never_repeat_an_answer() {
    let mut server = Server::new().await;
    let (mut stream, parts) = server.open().await;
    execution(&mut stream, "started", 1).await;
    assert_eq!(server.next().await, working("evt_1"));
    execution(&mut stream, "interrupted", 2).await;
    assert_eq!(
        server.next().await,
        (AgentEvent::Stopped(Reason::Esc, None), Some("evt_1".into()))
    );
    for (seq, detail) in [(3, "model failed"), (5, parts.env[0].1.as_str())] {
        execution(&mut stream, "started", seq).await;
        let id = format!("evt_{seq}");
        assert_eq!(server.next().await, working(&id));
        execution(&mut stream, "failed", seq + 1).await;
        messages(&server,json!([{"id":format!("msg_{}",seq+1),"type":"idle","outcome":"failed","error":{"message":detail}}])).await;
        let (AgentEvent::Stopped(Reason::Error(message), None), turn) = server.next().await else {
            panic!()
        };
        assert_eq!(turn, Some(id));
        if seq == 3 {
            assert_eq!(message, "model failed");
        }
        assert!(!message.contains(&parts.env[0].1));
    }
    stream.shutdown().await.unwrap();
    server.lost(&mut stream).await;
    assert!(server.reports.try_recv().is_err());
}

impl Server {
    async fn working_stream(&mut self) -> TcpStream {
        let (mut stream, _) = self.open().await;
        execution(&mut stream, "started", 1).await;
        assert_eq!(self.next().await, working("evt_1"));
        stream
    }

    async fn lost_during_turn(&mut self, stream: &mut TcpStream) {
        self.lost(stream).await;
        assert_eq!(
            self.reports.try_recv().unwrap(),
            (
                AgentEvent::Stopped(
                    Reason::Error("OpenCode server connection lost".into()),
                    None
                ),
                Some("evt_1".into())
            )
        );
        assert!(self.reports.try_recv().is_err());
    }

    async fn lost(&self, stream: &mut TcpStream) {
        let end = timeout(WAIT, stream.read(&mut [0])).await.unwrap();
        assert!(matches!(end, Ok(0) | Err(_)));
        let task = context().task.unwrap();
        let error = timeout(WAIT, self.adapter.deliver(&task))
            .await
            .unwrap()
            .unwrap_err();
        assert!(error.contains("connection lost"));
    }
}

#[tokio::test]
async fn stream_loss_stops_an_open_turn_once() {
    for payload in [Vec::new(), b"data: {\n\n".to_vec(), vec![b'x'; 300_000]] {
        let mut server = Server::new().await;
        let mut stream = server.working_stream().await;
        if payload.is_empty() {
            stream.shutdown().await.unwrap();
        } else {
            let _ = stream.write_all(&payload).await;
        }
        server.lost_during_turn(&mut stream).await;
    }
}

async fn send_check(server: &Server) -> Value {
    let task = "[tauminus from Settings]\nReply with the word OK. Do not use any tools.";
    let post = async {
        let (socket, body) = request(
            &server.http,
            &format!("POST /api/session/{SESSION}/synthetic"),
        )
        .await;
        respond(socket, 200, "{}").await;
        body["id"].clone()
    };
    let (id, result) = tokio::join!(post, server.adapter.deliver(task));
    assert_eq!(result, Ok(Delivery::Delivered));
    assert_eq!(server.adapter.check(), (false, false));
    id
}

#[tokio::test]
async fn only_the_checked_inbox_and_its_answer_count_as_settings_evidence() {
    let mut server = Server::new().await;
    let (mut stream, _) = server.open().await;
    let id = send_check(&server).await;
    event(
        &mut stream,
        "session.inbox.delivered",
        1,
        json!({"sessionID":SESSION,"inboxID":"other"}),
    )
    .await;
    assert_eq!(server.next().await, working("evt_1"));
    assert_eq!(server.adapter.check(), (false, false));
    event(
        &mut stream,
        "session.inbox.delivered",
        2,
        json!({"sessionID":SESSION,"inboxID":id}),
    )
    .await;
    assert_eq!(server.next().await, working("evt_1"));
    assert_eq!(server.adapter.check(), (true, false));
    execution(&mut stream, "started", 3).await;
    assert_eq!(server.next().await, working("evt_1"));
    execution(&mut stream, "succeeded", 4).await;
    messages(&server,json!([{"type":"idle","id":"msg_4","outcome":"succeeded"},{"type":"assistant","finish":"stop","content":[{"type":"text","text":"OK"}]}])).await;
    assert_eq!(
        server.next().await,
        (
            AgentEvent::Stopped(Reason::Finished, Some("OK".into())),
            Some("evt_1".into())
        )
    );
    assert_eq!(server.adapter.check(), (true, true));
}

#[tokio::test]
async fn an_ended_launch_closes_stdin_even_if_the_card_stays() {
    let mut server = Server::new().await;
    let mut stream = server.working_stream().await;
    server.adapter.close();
    server.lost(&mut stream).await;
    assert!(server.reports.try_recv().is_err());
    assert_eq!(
        timeout(WAIT, server.stdin.read(&mut [0]))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    assert!(server.adapter.deliver("x").await.is_err());
}

#[tokio::test]
async fn closing_during_handshake_cancels_it_and_releases_stdin() {
    let mut server = Server::new().await;
    let ctx = context();
    let close = async {
        let (_pending, _) = request(&server.http, "POST /api/session").await;
        server.adapter.close();
        assert_eq!(
            timeout(WAIT, server.stdin.read(&mut [0]))
                .await
                .unwrap()
                .unwrap(),
            0
        );
    };
    let (launch, ()) = tokio::join!(server.adapter.launch(&ctx), close);
    assert!(launch.is_err());
    assert!(server.reports.try_recv().is_err());
    assert!(server.adapter.launch(&ctx).await.is_err());
}

#[tokio::test]
async fn a_redirect_or_an_oversized_session_reply_fails_before_open() {
    for redirect in [true, false] {
        let mut server = Server::new().await;
        let ctx = context();
        let reply = async {
            let (mut socket, _) = request(&server.http, "POST /api/session").await;
            if redirect {
                let location = format!("http://{}/other", server.http.local_addr().unwrap());
                let redirect = format!(
                    "HTTP/1.1 307 Redirect\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n"
                );
                socket.write_all(redirect.as_bytes()).await.unwrap();
            } else {
                respond(socket, 200, &" ".repeat(2 * 1024 * 1024 + 1)).await;
            }
        };
        let (result, ()) = tokio::join!(timeout(WAIT, server.adapter.launch(&ctx)), reply);
        let error = result.unwrap().unwrap_err();
        assert!(error.contains(if redirect { "307" } else { "too large" }));
        assert!(server.reports.try_recv().is_err());
        assert_eq!(server.stdin.read(&mut [0]).await.unwrap(), 0);
    }
}

#[tokio::test]
async fn slow_partial_frames_have_a_deadline() {
    let mut server = Server::new().await;
    let mut stream = server.working_stream().await;
    tokio::time::pause();
    for _ in 0..4 {
        stream.write_all(b"data: ").await.unwrap();
        tokio::time::sleep(Duration::from_secs(16)).await;
    }
    tokio::time::resume();
    server.lost_during_turn(&mut stream).await;
}

#[tokio::test]
async fn simultaneous_sessions_filter_the_same_events_independently() {
    let (mut left, mut right) = tokio::join!(Server::new(), Server::new());
    let ((mut a, first), (mut b, second)) = tokio::join!(left.open(), right.open_as("ses_second"));
    let reused_password = first.env[0].1 == second.env[0].1;
    assert!(!reused_password);
    for stream in [&mut a, &mut b] {
        execution(stream, "started", 1).await;
        event(
            stream,
            "session.execution.started",
            2,
            json!({"sessionID":"ses_second"}),
        )
        .await;
        execution(stream, "interrupted", 3).await;
        event(
            stream,
            "session.execution.interrupted",
            4,
            json!({"sessionID":"ses_second"}),
        )
        .await;
    }
    for (server, id) in [(&mut left, "evt_1"), (&mut right, "evt_2")] {
        assert_eq!(server.next().await, working(id));
        assert_eq!(
            server.next().await,
            (AgentEvent::Stopped(Reason::Esc, None), Some(id.into()))
        );
    }
}

#[tokio::test]
async fn an_answer_in_a_later_turn_cannot_complete_a_settings_check() {
    let mut server = Server::new().await;
    let (mut stream, _) = server.open().await;
    let id = send_check(&server).await;
    event(
        &mut stream,
        "session.inbox.delivered",
        1,
        json!({"sessionID":SESSION,"inboxID":id}),
    )
    .await;
    assert_eq!(server.next().await, working("evt_1"));
    execution(&mut stream, "interrupted", 2).await;
    assert_eq!(
        server.next().await,
        (AgentEvent::Stopped(Reason::Esc, None), Some("evt_1".into()))
    );
    execution(&mut stream, "started", 3).await;
    assert_eq!(server.next().await, working("evt_3"));
    execution(&mut stream, "succeeded", 4).await;
    messages(
        &server,
        json!([
            {"type":"idle","id":"msg_4","outcome":"succeeded"},
            {"type":"assistant","finish":"stop","content":[{"type":"text","text":"OK"}]}
        ]),
    )
    .await;
    assert_eq!(
        server.next().await,
        (
            AgentEvent::Stopped(Reason::Finished, Some("OK".into())),
            Some("evt_3".into())
        )
    );
    assert_eq!(server.adapter.check(), (true, false));
}

#[tokio::test]
async fn only_pending_acceptance_supplies_a_turn_on_disconnect() {
    let mut server = Server::new().await;
    let (mut stream, _) = server.open().await;
    let (id, result) = server.deliver(200).await;
    result.unwrap();
    stream.shutdown().await.unwrap();
    assert_eq!(server.next().await, working(&id));
    assert_eq!(
        server.next().await,
        (
            AgentEvent::Stopped(
                Reason::Error("OpenCode server connection lost".into()),
                None
            ),
            Some(id)
        )
    );
    server.lost(&mut stream).await;
    assert!(server.reports.try_recv().is_err());

    let mut server = Server::new().await;
    let (mut stream, _) = server.open().await;
    server.deliver(200).await.1.unwrap();
    execution(&mut stream, "started", 1).await;
    assert_eq!(server.next().await, working("evt_1"));
    execution(&mut stream, "interrupted", 2).await;
    assert_eq!(
        server.next().await,
        (AgentEvent::Stopped(Reason::Esc, None), Some("evt_1".into()))
    );
    assert!(server.deliver(403).await.1.is_err());
    stream.shutdown().await.unwrap();
    server.lost(&mut stream).await;
    assert!(server.reports.try_recv().is_err());
}

#[tokio::test]
async fn a_late_acceptance_cannot_reopen_a_completed_execution() {
    let mut server = Server::new().await;
    let (mut stream, _) = server.open().await;
    let adapter = Arc::clone(&server.adapter);
    let text = context().task.unwrap();
    let accept = async {
        let (socket, _) = request(
            &server.http,
            &format!("POST /api/session/{SESSION}/synthetic"),
        )
        .await;
        execution(&mut stream, "started", 1).await;
        execution(&mut stream, "interrupted", 2).await;
        assert_eq!(server.next().await, working("evt_1"));
        assert_eq!(
            server.next().await,
            (AgentEvent::Stopped(Reason::Esc, None), Some("evt_1".into()))
        );
        respond(socket, 200, "{}").await;
    };
    let (result, ()) = tokio::join!(adapter.deliver(&text), accept);
    result.unwrap();
    stream.shutdown().await.unwrap();
    server.lost(&mut stream).await;
    assert!(server.reports.try_recv().is_err());
}
