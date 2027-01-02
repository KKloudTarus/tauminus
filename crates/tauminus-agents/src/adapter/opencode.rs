// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::{Client, Method, RequestBuilder, Response, StatusCode};
use tauminus_domain::agent_call::AgentEvent;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::time::timeout;

use serde_json::{Value, json};
use tauminus_app::ports::{
    AgentAdapter, AgentEvents, BoxFuture, Delivery, Hook, HookReply, LaunchCtx, LaunchParts,
};

use super::ServerIo;

const MAX_BODY: usize = 2 * 1024 * 1024;
const MAX_LINE: usize = 256 * 1024;
type Starter = dyn Fn(&[String], &str, &str) -> Result<ServerIo, String> + Send + Sync;

/// One OpenCode launch.
pub struct OpenCode {
    events: AgentEvents,
    start: Box<Starter>,
    server: Mutex<Option<Connection>>,
}

impl fmt::Debug for OpenCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenCode").finish_non_exhaustive()
    }
}

impl OpenCode {
    /// The starter takes server arguments, working directory and the password for the environment.
    pub fn new(
        events: AgentEvents,
        start: impl Fn(&[String], &str, &str) -> Result<ServerIo, String> + Send + Sync + 'static,
    ) -> Self {
        Self {
            events,
            start: Box::new(start),
            server: Mutex::default(),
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

impl AgentAdapter for OpenCode {
    fn launch<'a>(&'a self, ctx: &'a LaunchCtx) -> BoxFuture<'a, Result<LaunchParts, String>> {
        Box::pin(async move {
            if !ctx.headless {
                return timeout(DEADLINE, self.terminal(ctx))
                    .await
                    .map_err(|_| REQUIRED)?;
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
    ) -> Result<(Option<String>, Option<String>), String> {
        const INVALID: &str = "Missing, incomplete or invalid OpenCode JSON output";
        let output = output.filter(|s| s.len() <= MAX_BODY).ok_or(INVALID)?;
        let mut session = None;
        let mut parts = Vec::new();
        for line in output.lines().filter(|line| !line.trim().is_empty()) {
            if line.len() > MAX_LINE {
                return Err(INVALID.into());
            }
            let event: Value = serde_json::from_str(line).map_err(|_| INVALID)?;
            if event["type"].as_str().ok_or(INVALID)? != "text" {
                continue;
            }
            let id = event["sessionID"]
                .as_str()
                .filter(|id| session_id(id))
                .ok_or(INVALID)?;
            if session.get_or_insert_with(|| id.to_owned()) != id {
                return Err(INVALID.into());
            }
            parts.push(event["part"]["text"].as_str().ok_or(INVALID)?.to_owned());
        }
        Ok((Some(session.ok_or(INVALID)?), Some(parts.join("\n"))))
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

struct Api {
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
        let request = self.request(Method::POST, &format!("session/{}/synthetic", self.session))
            .json(&json!({"id":id,"text":text,"description":format!("Message from {sender}"),"delivery":"queue"}));
        let response = Self::send(request.timeout(DEADLINE)).await?;
        if response.status() != StatusCode::OK {
            return Err("OpenCode did not accept the message".into());
        }
        Ok(Delivery::Delivered)
    }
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
        let args = ["serve", "--stdio", "--port", "0"].map(str::to_owned);
        let (input, output) = (self.start)(&args, &ctx.folder, &password).map_err(|_| REQUIRED)?;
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
        // Workspace reqwest uses rustls without a process-wide provider. This client only speaks HTTP.
        #[expect(deprecated, reason = "workspace rustls uses ring until #1155")]
        let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|_| "Could not configure OpenCode client")?
        .with_root_certificates(rustls::RootCertStore::empty())
        .with_no_client_auth();
        let client = Client::builder()
            .tls_backend_preconfigured(tls)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(DEADLINE)
            .read_timeout(Duration::from_secs(60))
            .build()
            .map_err(|_| "Cannot create OpenCode client")?;
        let mut api = Api {
            client,
            base: format!("http://{endpoint}"),
            password,
            session: String::new(),
        };
        let request = api.request(Method::POST,"session")
            .json(&json!({"id":format!("ses_tm{}",ctx.token.as_str()),"location":{"directory":ctx.folder}}));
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
        let mut stream = Api::send(
            api.request(Method::GET, "event")
                .header("Accept", "text/event-stream"),
        )
        .await?;
        if !stream
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|s| s.split(';').next() == Some("text/event-stream"))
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
        (self.events)(AgentEvent::Started(api.session.clone()), None);
        let api = Arc::new(api);
        let task = tokio::spawn(async move { while let Ok(Some(_)) = stream.chunk().await {} });
        *self.server.lock().unwrap() = Some(Connection {
            api,
            _input: input,
            task,
        });
        Ok(parts)
    }
}
