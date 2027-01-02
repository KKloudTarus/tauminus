// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tauminus_agents::adapter::{OpenCode, ServerIo};
use tauminus_app::ports::{AgentAdapter, AgentEvents, Delivery, LaunchParts};
use tauminus_domain::agent_call::AgentEvent;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::timeout;

use super::context;

const WAIT: Duration = Duration::from_secs(3);
const SESSION: &str = "ses_returned";

struct Server {
    http: TcpListener,
    stdin: DuplexStream,
    adapter: Arc<OpenCode>,
    reports: mpsc::UnboundedReceiver<(AgentEvent, Option<String>)>,
}

fn pipes(
    url: String,
    stdin: DuplexStream,
) -> impl Fn(&[String], &str, &str) -> Result<ServerIo, String> + Send + Sync {
    let stdin = std::sync::Mutex::new(Some(stdin));
    move |args, cwd, password| {
        assert_eq!(args, ["serve", "--stdio", "--port", "0"]);
        assert_eq!(cwd, context().folder);
        assert!(password.len() >= 32 && !args.iter().any(|arg| arg.contains(password)));
        let greeting = format!("{}\n", json!({"url":url}));
        Ok((
            Box::new(stdin.lock().unwrap().take().unwrap()),
            Box::new(std::io::Cursor::new(greeting.into_bytes())),
        ))
    }
}

async fn request(listener: &TcpListener, expected: &str) -> (TcpStream, Value) {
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
        if line.starts_with("authorization: Basic ") {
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

async fn respond(mut socket: TcpStream, status: u16, body: &str) {
    let response = format!(
        "HTTP/1.1 {status} Response\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    socket.write_all(response.as_bytes()).await.unwrap();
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
        let ctx = context();
        let launch = self.adapter.launch(&ctx);
        let replies = async {
            let (socket, body) = request(&self.http, "POST /api/session").await;
            assert_eq!(
                body,
                json!({"id":format!("ses_tm{}",ctx.token.as_str()),"location":{"directory":ctx.folder}})
            );
            respond(socket, 200, &json!({"data":{"id":SESSION}}).to_string()).await;
            let (socket, body) = request(
                &self.http,
                &format!("PUT /api/experimental/session/{SESSION}/instructions/entries/tauminus"),
            )
            .await;
            assert_eq!(body, json!({"value":ctx.intro}));
            respond(socket, 200, "{}").await;
            let (mut stream, _) = request(&self.http, "GET /api/event").await;
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n: hello\n\n").await.unwrap();
            stream
        };
        let (parts, stream) = tokio::join!(launch, replies);
        let parts = parts.unwrap();
        assert_eq!(
            parts.args,
            [
                "--server",
                &format!("http://{}", self.http.local_addr().unwrap()),
                "--session",
                SESSION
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
            (AgentEvent::Started(SESSION.into()), None)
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
    let adapter = OpenCode::new(Arc::new(|_, _| panic!()), |_, _, password| {
        Err(password.to_owned())
    });
    let error = adapter.launch(&context()).await.unwrap_err();
    assert!(error.contains("2.6.3"));
}
