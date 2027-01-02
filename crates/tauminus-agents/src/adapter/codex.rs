// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::HashSet;
use std::fmt;
use std::io::{ErrorKind, SeekFrom};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tauminus_app::ports::{
    AgentAdapter, AgentEvents, BoxFuture, Delivery, Hook, HookReply, LaunchCtx, LaunchParts,
};
use tauminus_domain::agent_call::{AgentEvent, Reason};
use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt, BufReader,
};

/// Piped stdin and stdout of the pinned Codex child. The starter supplies
/// the launch environment (including `CODEX_HOME`) and reaps the child on EOF.
pub type ServerIo = (
    Box<dyn AsyncWrite + Unpin + Send>,
    Box<dyn AsyncRead + Unpin + Send>,
);
type Starter = dyn Fn(&[String], &str) -> Result<ServerIo, String> + Send + Sync;

/// One Codex launch. The block starts with `exec` or `exec resume <id>`
/// for headless runs, then options and the marked task.
pub struct Codex {
    start: Box<Starter>,
    cwd: Mutex<Option<String>>,
    thread: Mutex<Option<String>>,
    events: AgentEvents,
    transcript: Mutex<Transcript>,
}

#[derive(Default)]
struct Transcript {
    path: String,
    offset: Arc<AtomicU64>,
    seen: HashSet<String>,
    active: Option<Turn>,
}

impl Transcript {
    fn prompt(&mut self, id: Option<&str>, path: Option<&str>, events: &AgentEvents) {
        // Older hooks without an ID must wait for Stop or exit. Never guess the turn.
        let Some(id) = id else {
            self.active = None;
            return;
        };
        // AgentCalls fits the reply before it discards late or repeated hooks.
        if !self.seen.insert(id.to_owned()) {
            return;
        }
        self.active = None;
        let Some(path) = path.filter(|p| !p.is_empty()) else {
            return;
        };
        let start = if self.path == path {
            self.offset.load(Ordering::Relaxed)
        } else {
            0
        };
        path.clone_into(&mut self.path);
        self.offset = Arc::new(AtomicU64::new(start));
        let offset = Arc::clone(&self.offset);
        let path = self.path.clone();
        let expected = id.to_owned();
        let events = Arc::downgrade(events);
        let task = tokio::spawn(async move {
            if let Ok(Some(message)) = follow(&path, &expected, &offset).await
                && let Some(events) = events.upgrade()
            {
                events(
                    AgentEvent::Stopped(Reason::Error(message), None),
                    Some(&expected),
                );
            }
        });
        self.active = Some(Turn {
            id: id.to_owned(),
            task,
        });
    }

    fn stop(&mut self, id: Option<&str>) {
        if let Some(id) = id {
            self.seen.insert(id.to_owned());
            if self.active.as_ref().is_some_and(|t| t.id != id) {
                return;
            }
        }
        self.active = None;
    }
}

struct Turn {
    id: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Turn {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl fmt::Debug for Codex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Codex").finish_non_exhaustive()
    }
}

const EVENTS: [&str; 4] = ["SessionStart", "UserPromptSubmit", "Stop", "Interrupt"];

fn command(helper: &str, event: &str) -> String {
    #[cfg(windows)]
    let quoted = format!("& '{}'", helper.replace('\'', "''"));
    #[cfg(not(windows))]
    let quoted = format!("'{}'", helper.replace('\'', "'\\''"));
    format!("{quoted} hook codex {event}")
}

fn hashes(data: &Value, cwd: &str, commands: &[String]) -> Result<String, String> {
    let mut states = toml::Table::new();
    let names = ["sessionStart", "userPromptSubmit", "stop", "interrupt"];
    for (command, event) in commands.iter().zip(names) {
        let mut matches = data["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|entry| entry["cwd"] == cwd)
            .flat_map(|entry| entry["hooks"].as_array().into_iter().flatten())
            .filter(|h| {
                h["source"] == "sessionFlags"
                    && h["eventName"] == event
                    && h["handlerType"] == "command"
                    && h["command"] == *command
            });
        let hook = matches.next().ok_or("Missing Codex hook hash")?;
        let key = hook["key"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or("Missing Codex hook key")?;
        let hash = hook["currentHash"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or("Missing Codex hook hash")?;
        if matches.next().is_some() || states.contains_key(key) {
            return Err("Ambiguous Codex hook hash".into());
        }
        states.insert(
            key.into(),
            toml::Value::Table(toml::Table::from_iter([(
                "trusted_hash".into(),
                toml::Value::String(hash.into()),
            )])),
        );
    }
    Ok(format!("hooks.state={}", toml::Value::Table(states)))
}

impl Codex {
    /// The starter receives arguments beginning with `app-server` and the actual cwd.
    pub fn new(
        events: AgentEvents,
        start: impl Fn(&[String], &str) -> Result<ServerIo, String> + Send + Sync + 'static,
    ) -> Self {
        Self {
            start: Box::new(start),
            cwd: Mutex::default(),
            thread: Mutex::default(),
            events,
            transcript: Mutex::default(),
        }
    }

    async fn request(
        &self,
        args: &[String],
        cwd: &str,
        method: &str,
        params: Value,
    ) -> Result<Value, String> {
        let (mut input, output) = (self.start)(args, cwd)?;
        let mut output = BufReader::new(output);
        let request = async {
            let init = json!({"id":1,"method":"initialize","params":{
                "clientInfo":{"name":"tauminus","title":null,"version":"0.0.0"},
                "capabilities":{"experimentalApi":true}
            }});
            let initialized = json!({"method":"initialized"});
            let call = json!({"id":2,"method":method,"params":params});
            for (id, message) in [
                (1, format!("{init}\n")),
                (2, format!("{initialized}\n{call}\n")),
            ] {
                input
                    .write_all(message.as_bytes())
                    .await
                    .map_err(|_| "Could not write to Codex app-server")?;
                input
                    .flush()
                    .await
                    .map_err(|_| "Could not flush Codex request")?;
                loop {
                    let mut line = Vec::new();
                    (&mut output)
                        .take(1_048_576)
                        .read_until(b'\n', &mut line)
                        .await
                        .map_err(|_| "Could not read Codex reply")?;
                    if !line.ends_with(b"\n") {
                        return Err("Missing or oversized Codex reply".into());
                    }
                    let mut reply: Value =
                        serde_json::from_slice(&line).map_err(|_| "Invalid Codex reply")?;
                    if reply["id"] != id {
                        continue;
                    }
                    if !reply["result"].is_object() || !reply["error"].is_null() {
                        return Err(format!(
                            "Codex rejected {}",
                            if id == 1 { "initialize" } else { method }
                        ));
                    }
                    if id == 2 {
                        return Ok(reply["result"].take());
                    }
                    break;
                }
            }
            unreachable!()
        };
        tokio::time::timeout(Duration::from_secs(10), request)
            .await
            .map_err(|_| "Codex app-server timed out")?
    }
}

impl AgentAdapter for Codex {
    fn launch<'a>(&'a self, ctx: &'a LaunchCtx) -> BoxFuture<'a, Result<LaunchParts, String>> {
        Box::pin(async move {
            let mut args = Vec::new();
            if ctx.headless {
                if ctx.task.is_none() {
                    return Err("Missing headless task".into());
                }
                args.push("exec".into());
            }
            if let Some(id) = &ctx.resume {
                if !crate::is_conversation_uuid(id) {
                    return Err("Invalid Codex thread ID".into());
                }
                args.extend(["resume".into(), id.clone()]);
            }
            if ctx.headless {
                args.push("--skip-git-repo-check".into());
            }
            let commands = EVENTS.map(|event| command(&ctx.helper, event));
            let mut server = vec!["app-server".into()];
            for (event, cmd) in EVENTS.iter().zip(&commands) {
                let cmd = toml::Value::String(cmd.clone());
                // Codex 0.180 clamps Interrupt to three seconds and warns on longer timeouts.
                let timeout = if *event == "Interrupt" { 3 } else { 5 };
                server.extend([
                    "-c".into(),
                    format!(
                        "hooks.{event}=[{{hooks=[{{type=\"command\",command={cmd},timeout={timeout}}}]}}]"
                    ),
                ]);
            }
            let hooks = self
                .request(
                    &server,
                    &ctx.folder,
                    "hooks/list",
                    json!({"cwds":[ctx.folder]}),
                )
                .await?;
            args.extend(server.into_iter().skip(1));
            args.extend(["-c".into(), hashes(&hooks, &ctx.folder, &commands)?]);
            args.extend(ctx.task.clone());
            *self.cwd.lock().unwrap() = Some(ctx.folder.clone());
            Ok(LaunchParts {
                args,
                task_in_args: true,
                ..LaunchParts::default()
            })
        })
    }

    fn hook(&self, hook: &Hook, intro: &str, _: &[String]) -> Result<HookReply, String> {
        let reply = super::reply(hook, intro)?;
        let mut transcript = self.transcript.lock().unwrap();
        match &reply.event {
            Some(AgentEvent::Started(id)) => {
                let mut thread = self.thread.lock().unwrap();
                if thread.as_ref() != Some(id) {
                    transcript.active = None;
                    *thread = Some(id.clone());
                }
            }
            Some(AgentEvent::Working) => transcript.prompt(
                reply.turn.as_deref(),
                hook.payload["transcript_path"].as_str(),
                &self.events,
            ),
            Some(AgentEvent::Stopped(..)) => transcript.stop(reply.turn.as_deref()),
            _ => {}
        }
        Ok(reply)
    }

    fn deliver<'a>(&'a self, text: &'a str) -> BoxFuture<'a, Result<Delivery, String>> {
        Box::pin(async move {
            let thread = self
                .thread
                .lock()
                .unwrap()
                .clone()
                .ok_or("Missing Codex thread")?;
            let cwd = self
                .cwd
                .lock()
                .unwrap()
                .clone()
                .ok_or("Missing Codex folder")?;
            let uuid = crate::runtime::fresh_uuid().map_err(|error| error.to_string())?;
            let params = json!({"threadId":thread,"clientUserMessageId":uuid,
                "input":[{"type":"text","text":text}]});
            let result = self
                .request(&["app-server".into()], &cwd, "thread/queue/add", params)
                .await?;
            result["queuedSubmission"]["id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or("Codex returned no queued submission ID")?;
            Ok(Delivery::Delivered)
        })
    }
}

async fn pause(delay: &mut Duration) {
    tokio::time::sleep(*delay).await;
    *delay = (*delay * 2).min(Duration::from_millis(500));
}

async fn follow(path: &str, turn: &str, offset: &AtomicU64) -> std::io::Result<Option<String>> {
    const MIN: Duration = Duration::from_millis(50);
    let mut delay = MIN;
    loop {
        match tokio::fs::metadata(path).await {
            Ok(meta) if meta.is_file() => break,
            Ok(_) => return Ok(None),
            Err(error) if error.kind() == ErrorKind::NotFound => pause(&mut delay).await,
            Err(error) => return Err(error),
        }
    }
    let mut options = tokio::fs::OpenOptions::new();
    // A FIFO substituted after the metadata check must never block the worker.
    #[cfg(unix)]
    options.custom_flags(libc::O_NONBLOCK);
    let mut file = options.read(true).open(path).await?;
    let meta = file.metadata().await?;
    if !meta.is_file() {
        return Ok(None);
    }
    let mut position = offset.load(Ordering::Relaxed);
    if position > meta.len() {
        position = 0;
        offset.store(0, Ordering::Relaxed);
    } else if position != 0 {
        file.seek(SeekFrom::Start(position)).await?;
    }
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut skipping = false;
    loop {
        let read = (&mut reader)
            .take(1_048_576)
            .read_until(b'\n', &mut line)
            .await?;
        if read == 0 {
            pause(&mut delay).await;
            continue;
        }
        delay = MIN;
        position += read as u64;
        if line.ends_with(b"\n") {
            offset.store(position, Ordering::Relaxed);
        }
        if skipping || line.len() >= 1_048_576 {
            skipping = !line.ends_with(b"\n");
            line.clear();
            continue;
        }
        if !line.ends_with(b"\n") {
            continue;
        }
        if let Ok(record) = serde_json::from_slice::<Value>(&line) {
            let payload = &record["payload"];
            if record["type"] == "event_msg"
                && payload["type"] == "task_complete"
                && payload["turn_id"] == turn
            {
                return Ok(payload["error"]["message"].as_str().map(str::to_owned));
            }
        }
        line.clear();
    }
}
