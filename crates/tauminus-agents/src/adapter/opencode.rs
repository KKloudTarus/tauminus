// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::{Client, Method, RequestBuilder, Response, StatusCode};
use tauminus_domain::agent_call::{AgentEvent, MAX_REPORT_CHARS, Reason};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::time::{Instant, timeout, timeout_at};

use serde_json::{Value, json};
use tauminus_app::ports::{
    AgentAdapter, AgentEvents, BoxFuture, Delivery, HeadlessOutput, Hook, HookReply, LaunchCtx,
    LaunchParts,
};

use super::ServerIo;

const MAX_BODY: usize = 2 * 1024 * 1024;
const MAX_LINE: usize = 256 * 1024;
type Starter = dyn Fn(&[String], &str, &str) -> Result<ServerIo, String> + Send + Sync;

/// One `OpenCode` launch.
pub struct OpenCode {
    events: AgentEvents,
    start: Box<Starter>,
    server: Mutex<Option<Connection>>,
    closed: tokio::sync::watch::Sender<bool>,
    check: Arc<Mutex<Check>>,
}

impl fmt::Debug for OpenCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenCode").finish_non_exhaustive()
    }
}

impl OpenCode {
    /// Whether Settings' test reached the inbox and that exact turn supplied an answer.
    pub fn check(&self) -> (bool, bool) {
        let check = self
            .check
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (check.turn.is_some(), check.answered)
    }

    /// The starter takes server arguments, working directory and the password for the environment.
    pub fn new(
        events: AgentEvents,
        start: impl Fn(&[String], &str, &str) -> Result<ServerIo, String> + Send + Sync + 'static,
    ) -> Self {
        Self {
            events,
            start: Box::new(start),
            server: Mutex::default(),
            closed: tokio::sync::watch::Sender::new(false),
            check: Arc::default(),
        }
    }
}

fn session_id(id: &str) -> bool {
    id.len() <= 128
        && id.strip_prefix("ses_").is_some_and(|s| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        })
}

fn decode(output: Option<String>, conversation: Option<&str>) -> Result<HeadlessOutput, String> {
    const INVALID: &str = "Missing, incomplete or invalid OpenCode JSON output";
    let output = output.filter(|s| s.len() <= MAX_BODY).ok_or(INVALID)?;
    let mut session = None;
    let mut parts = Vec::new();
    let mut error = None;
    for line in output.lines().filter(|line| !line.trim().is_empty()) {
        if line.len() > MAX_LINE {
            return Err(INVALID.into());
        }
        let event: Value = serde_json::from_str(line).map_err(|_| INVALID)?;
        let kind = event["type"].as_str().ok_or(INVALID)?;
        // OpenCode 2.6.3 also stamps steps, tools, retries and errors.
        if let Some(value) = event.get("sessionID") {
            let id = value.as_str().ok_or(INVALID)?;
            // reportRunError uses an empty string before a session exists.
            if !(kind == "error" && id.is_empty())
                && (!session_id(id)
                    || conversation.is_some_and(|expected| expected != id)
                    || session.get_or_insert_with(|| id.to_owned()) != id)
            {
                return Err(INVALID.into());
            }
        } else if kind == "text" {
            return Err(INVALID.into());
        }
        match kind {
            "error" if error.is_none() => {
                let message = event["error"]["message"]
                    .as_str()
                    .filter(|text| !text.trim().is_empty())
                    .unwrap_or(FAILED);
                error = Some(message.chars().take(MAX_REPORT_CHARS).collect());
            }
            "text" => parts.push(event["part"]["text"].as_str().ok_or(INVALID)?.to_owned()),
            _ => {}
        }
    }
    let answer = if let Some(message) = error {
        Err(message)
    } else {
        session.as_ref().ok_or(INVALID)?;
        Ok((!parts.is_empty()).then(|| parts.join("\n")))
    };
    Ok(HeadlessOutput {
        conversation: session,
        answer,
    })
}

impl AgentAdapter for OpenCode {
    fn launch<'a>(&'a self, ctx: &'a LaunchCtx) -> BoxFuture<'a, Result<LaunchParts, String>> {
        Box::pin(async move {
            if !ctx.headless {
                let mut closed = self.closed.subscribe();
                return tokio::select! {
                    biased;
                    _ = closed.wait_for(|done| *done) => Err(LOST.into()),
                    result = timeout(DEADLINE, self.terminal(ctx)) => result.map_err(|_| {
                        format!("OpenCode server startup timed out after {} seconds", DEADLINE.as_secs())
                    })?,
                };
            }
            let mut args = vec!["run".into()];
            if let Some(id) = &ctx.resume {
                if !session_id(id) {
                    return Err("Invalid OpenCode session ID".into());
                }
                args.extend(["--session".into(), id.clone()]);
            }
            args.extend([
                "--format".into(),
                "json".into(),
                ctx.task.clone().ok_or("Missing headless task")?,
            ]);
            Ok(LaunchParts {
                args,
                task_in_args: true,
                ..LaunchParts::default()
            })
        })
    }

    fn headless_output(
        &self,
        output: Option<String>,
        conversation: Option<&str>,
    ) -> HeadlessOutput {
        decode(output, conversation).unwrap_or_else(|error| HeadlessOutput {
            conversation: None,
            answer: Err(error),
        })
    }

    fn close(&self) {
        self.closed.send_replace(true);
        self.server.lock().unwrap().take();
    }

    fn hook(&self, _: &Hook, _: &str, _: &[String]) -> Result<HookReply, String> {
        Ok(HookReply::default())
    }

    fn deliver<'a>(&'a self, text: &'a str) -> BoxFuture<'a, Result<Delivery, String>> {
        Box::pin(async move {
            let api = self
                .server
                .lock()
                .unwrap()
                .as_ref()
                .filter(|c| !c.task.is_finished())
                .map(|c| Arc::clone(&c.api))
                .ok_or(LOST)?;
            api.deliver(text).await
        })
    }
}

const DEADLINE: Duration = Duration::from_secs(10);
const REQUIRED: &str = "OpenCode 2.6.3 with serve --stdio is required";
const LOST: &str = "OpenCode server connection lost";
const FAILED: &str = "OpenCode execution failed";

#[derive(Default)]
struct Check {
    inbox: Option<String>,
    turn: Option<String>,
    answered: bool,
}

#[derive(Default)]
struct Progress {
    generation: u64,
    accepted: Option<String>,
    lost: bool,
}

impl Progress {
    fn advance(&mut self) {
        self.generation += 1;
        self.accepted = None;
    }
}

struct Api {
    progress: Mutex<Progress>,
    check: Arc<Mutex<Check>>,
    client: Client,
    base: String,
    password: String,
    session: String,
}

struct Connection {
    api: Arc<Api>,
    _input: Box<dyn tokio::io::AsyncWrite + Unpin + Send>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Api {
    fn request(&self, method: Method, path: &str) -> RequestBuilder {
        self.client
            .request(method, format!("{}/api/{path}", self.base))
            .basic_auth("opencode", Some(&self.password))
    }

    async fn send(request: RequestBuilder) -> Result<Response, String> {
        let response = request.send().await.map_err(|_| LOST)?;
        if !response.status().is_success() {
            return Err(format!(
                "OpenCode refused the request (HTTP {})",
                response.status().as_u16()
            ));
        }
        Ok(response)
    }

    async fn body(request: RequestBuilder) -> Result<Vec<u8>, String> {
        let mut response = Self::send(request.timeout(DEADLINE)).await?;
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| LOST)? {
            if chunk.len() > MAX_BODY - bytes.len() {
                return Err("OpenCode response too large".into());
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    async fn deliver(&self, text: &str) -> Result<Delivery, String> {
        let sender = text
            .strip_prefix("[tauminus from ")
            .and_then(|s| s.split_once("]\n"))
            .map(|(id, _)| id)
            .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric()))
            .ok_or("Missing Tauminus sender")?;
        let id = format!(
            "msg_{}",
            crate::runtime::plain_launch_token()
                .map_err(|_| "Cannot create message ID")?
                .as_str()
        );
        if sender == "Settings" {
            *self.check.lock().unwrap() = Check {
                inbox: Some(id.clone()),
                ..Check::default()
            };
        }
        let request = self
            .request(Method::POST, &format!("session/{}/synthetic", self.session))
            .json(&json!({
                "id": id,
                "text": text,
                "description": format!("Message from {sender}"),
                "delivery": "queue"
            }));
        let generation = self.progress.lock().unwrap().generation;
        let response = Self::send(request.timeout(DEADLINE)).await?;
        if response.status() != StatusCode::OK {
            return Err("OpenCode did not accept the message".into());
        }
        let mut progress = self.progress.lock().unwrap();
        if progress.lost {
            return Err(LOST.into());
        }
        // A start or stop may already have crossed the HTTP response.
        if progress.generation == generation {
            progress.accepted = Some(id);
        }
        Ok(Delivery::Delivered)
    }
}

fn client() -> Result<Client, String> {
    // Workspace reqwest uses rustls without a process-wide provider. This client only speaks HTTP.
    #[expect(deprecated, reason = "workspace rustls uses ring until #1155")]
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|_| "Could not configure OpenCode client")?
    .with_root_certificates(rustls::RootCertStore::empty())
    .with_no_client_auth();
    Client::builder()
        .tls_backend_preconfigured(tls)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(DEADLINE)
        .build()
        .map_err(|_| "Cannot create OpenCode client".to_owned())
}

async fn greeting(
    output: impl tokio::io::AsyncRead + Unpin,
) -> Result<std::net::SocketAddr, String> {
    let mut line = Vec::new();
    BufReader::new(output.take(4097))
        .read_until(b'\n', &mut line)
        .await
        .map_err(|_| REQUIRED)?;
    if line.len() > 4096 || !line.ends_with(b"\n") {
        return Err(REQUIRED.into());
    }
    let hello: Value = serde_json::from_slice(&line).map_err(|_| REQUIRED)?;
    let url = hello["url"].as_str().ok_or(REQUIRED)?;
    let endpoint: std::net::SocketAddr = url
        .strip_prefix("http://")
        .and_then(|s| s.trim_end_matches('/').parse().ok())
        .filter(|addr: &std::net::SocketAddr| addr.ip().is_loopback() && addr.port() != 0)
        .ok_or("Expected a loopback OpenCode server URL")?;
    Ok(endpoint)
}

impl OpenCode {
    async fn terminal(&self, ctx: &LaunchCtx) -> Result<LaunchParts, String> {
        if ctx.host != tauminus_domain::HostRef::Local {
            return Err("OpenCode server requires a local launch".into());
        }
        let password = crate::runtime::plain_launch_token()
            .map_err(|_| "Cannot create OpenCode password")?
            .as_str()
            .to_owned();
        let args =
            ["serve", "--stdio", "--hostname", "127.0.0.1", "--port", "0"].map(str::to_owned);
        let (input, output) = (self.start)(&args, &ctx.folder, &password)
            .map_err(|_| "Could not start the OpenCode server")?;
        let endpoint = greeting(output).await?;
        let client = client()?;
        let mut api = Api {
            progress: Mutex::default(),
            check: Arc::clone(&self.check),
            client,
            base: format!("http://{endpoint}"),
            password,
            session: String::new(),
        };
        let request = api.request(Method::POST, "session").json(&json!({
            "id": format!("ses_tm{}", ctx.token.as_str()),
            "location": {"directory": ctx.folder}
        }));
        let body = Api::body(request).await?;
        let created: Value =
            serde_json::from_slice(&body).map_err(|_| "Invalid OpenCode session")?;
        api.session = created["data"]["id"]
            .as_str()
            .filter(|s| session_id(s) && !s.contains(&api.password))
            .ok_or("Invalid OpenCode session ID")?
            .to_owned();
        let instructions = api
            .request(
                Method::PUT,
                &format!(
                    "experimental/session/{}/instructions/entries/tauminus",
                    api.session
                ),
            )
            .json(&json!({"value":ctx.intro}));
        Api::body(instructions).await?;
        let stream = Api::send(
            api.request(Method::GET, "event")
                .header("Accept", "text/event-stream"),
        )
        .await?;
        if stream
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_none_or(|s| s.split(';').next() != Some("text/event-stream"))
        {
            return Err("Expected an OpenCode event stream".into());
        }
        let parts = LaunchParts {
            args: vec![
                "--server".into(),
                api.base.clone(),
                "--session".into(),
                api.session.clone(),
            ],
            env: vec![("OPENCODE_PASSWORD", api.password.clone())],
            ..LaunchParts::default()
        };
        let api = Arc::new(api);
        let (ready, started) = tokio::sync::oneshot::channel();
        {
            let mut server = self.server.lock().unwrap();
            if *self.closed.borrow() {
                return Err(LOST.into());
            }
            let stream_api = Arc::clone(&api);
            let events = Arc::clone(&self.events);
            let closed = self.closed.subscribe();
            let task = tokio::spawn(async move {
                if started.await.is_ok() {
                    stream_api.follow(stream, events, closed).await;
                }
            });
            *server = Some(Connection {
                api: Arc::clone(&api),
                _input: input,
                task,
            });
        }
        // Started may release the first delivery. Run callbacks outside the server lock.
        (self.events)(AgentEvent::Started(api.session.clone()), None);
        ready.send(()).map_err(|()| LOST)?;
        Ok(parts)
    }
}

// OpenCode 2.6.3 numbers durable events within a session. A delivered inbox item
// can precede the execution start or steer a turn that already has one.
#[derive(Default)]
struct Execution {
    seq: Option<u64>,
    turn: Option<String>,
    started: bool,
}

impl Api {
    async fn follow(
        &self,
        mut stream: Response,
        events: AgentEvents,
        closed: tokio::sync::watch::Receiver<bool>,
    ) {
        // The server sends a heartbeat every 15s. Bound a whole frame, even on a slow drip.
        const FRAME_TIMEOUT: Duration = Duration::from_secs(60);
        let mut execution = Execution::default();
        let mut line = Vec::new();
        let mut frame = Vec::new();
        let mut deadline = Instant::now() + FRAME_TIMEOUT;
        'stream: while let Ok(Ok(Some(chunk))) = timeout_at(deadline, stream.chunk()).await {
            for part in chunk.split_inclusive(|b| *b == b'\n') {
                if part.len() > MAX_LINE - line.len() {
                    break 'stream;
                }
                line.extend_from_slice(part);
                if !line.ends_with(b"\n") {
                    continue;
                }
                line.pop();
                if line.ends_with(b"\r") {
                    line.pop();
                }
                if line.is_empty() {
                    if !frame.is_empty() {
                        let Ok(event) = serde_json::from_slice::<Value>(&frame) else {
                            break 'stream;
                        };
                        self.event(&event, &mut execution, &events).await;
                        frame.clear();
                    }
                    deadline = Instant::now() + FRAME_TIMEOUT;
                } else if let Some(data) = line.strip_prefix(b"data:") {
                    if frame.len() + data.len() + 1 > MAX_LINE {
                        break 'stream;
                    }
                    frame.extend_from_slice(data);
                    frame.push(b'\n');
                }
                line.clear();
            }
        }
        let pending = {
            let mut progress = self.progress.lock().unwrap();
            progress.lost = true;
            progress.accepted.take()
        };
        if *closed.borrow() {
            return;
        }
        // AgentCalls accepts a tagged stop only after Working with the same ID.
        if execution.turn.is_none()
            && let Some(inbox) = pending
        {
            events(AgentEvent::Working, Some(&inbox));
            execution.turn = Some(inbox);
        }
        if let Some(turn) = execution.turn {
            events(
                AgentEvent::Stopped(Reason::Error(LOST.into()), None),
                Some(&turn),
            );
        }
    }

    async fn event(&self, event: &Value, run: &mut Execution, events: &AgentEvents) {
        let data = &event["data"];
        if data["sessionID"] != self.session {
            return;
        }
        let Some(seq) = event["durable"]["seq"].as_u64() else {
            return;
        };
        if run.seq.is_some_and(|last| seq <= last) {
            return;
        }
        run.seq = Some(seq);
        let Some(id) = event["id"]
            .as_str()
            .filter(|id| id.starts_with("evt_") && id.len() <= 128 && !id.contains(&self.password))
        else {
            return;
        };
        let kind = event["type"].as_str().unwrap_or_default();
        let reason = match kind {
            "session.inbox.delivered" | "session.execution.started" => {
                let start = kind == "session.execution.started";
                if run.turn.is_none() || (start && run.started) {
                    run.turn = Some(id.to_owned());
                }
                run.started |= start;
                if !start && let Some(inbox) = data["inboxID"].as_str() {
                    let mut check = self.check.lock().unwrap();
                    if check.inbox.as_deref() == Some(inbox) {
                        check.inbox = None;
                        check.turn.clone_from(&run.turn);
                    }
                }
                self.progress.lock().unwrap().advance();
                events(AgentEvent::Working, run.turn.as_deref());
                return;
            }
            "session.execution.succeeded" => Reason::Finished,
            "session.execution.interrupted" => Reason::Esc,
            "session.execution.failed" => Reason::Error(FAILED.into()),
            _ => return,
        };
        let Some(turn) = run.turn.take() else {
            return;
        };
        run.started = false;
        let stopped = if matches!(reason, Reason::Esc) {
            AgentEvent::Stopped(reason, None)
        } else {
            self.result(id, reason).await
        };
        if matches!(stopped, AgentEvent::Stopped(Reason::Finished, Some(_))) {
            let mut check = self.check.lock().unwrap();
            if check.turn.as_ref() == Some(&turn) {
                check.answered = true;
            }
        }
        self.progress.lock().unwrap().advance();
        events(stopped, Some(&turn));
    }

    async fn result(&self, id: &str, reason: Reason) -> AgentEvent {
        let request = self.request(
            Method::GET,
            &format!("session/{}/message?order=desc", self.session),
        );
        let Ok(bytes) = Self::body(request).await else {
            return AgentEvent::Stopped(
                Reason::Error("Cannot read OpenCode messages".into()),
                None,
            );
        };
        let Ok(page) = serde_json::from_slice::<Value>(&bytes) else {
            return AgentEvent::Stopped(Reason::Error("Invalid OpenCode messages".into()), None);
        };
        // Each idle marker is the terminal event's id with evt_ replaced by msg_.
        let marker = id.replacen("evt_", "msg_", 1);
        let mut items = page["data"].as_array().into_iter().flatten();
        let Some(idle) = items.find(|item| item["type"] == "idle" && item["id"] == marker) else {
            return AgentEvent::Stopped(reason, None);
        };
        if matches!(reason, Reason::Error(_)) {
            let detail = idle["error"]["message"]
                .as_str()
                .filter(|s| !s.is_empty() && !s.contains(&self.password))
                .map_or(reason, |s| {
                    Reason::Error(s.chars().take(MAX_REPORT_CHARS).collect())
                });
            return AgentEvent::Stopped(detail, None);
        }
        let answer = items
            .take_while(|m| m["type"] != "idle")
            .find(|m| m["type"] == "assistant" && m["finish"] == "stop")
            .and_then(|m| m["content"].as_array())
            .map(|parts| {
                parts
                    .iter()
                    .filter(|p| p["type"] == "text")
                    .filter_map(|p| p["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .filter(|s| !s.is_empty() && !s.contains(&self.password));
        AgentEvent::Stopped(reason, answer)
    }
}
