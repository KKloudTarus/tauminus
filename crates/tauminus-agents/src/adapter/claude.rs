// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::fmt;
#[cfg(windows)]
use std::io::Write;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::json;
use tauminus_app::ports::{
    AgentAdapter, BoxFuture, Delivery, Hook, HookReply, LaunchCtx, LaunchParts,
};
use tauminus_domain::agent_call::{AgentEvent, Reason};
use tauminus_domain::agent_launch::AgentCli;
#[cfg(unix)]
use tokio::{io::AsyncWriteExt, net::UnixStream};
#[cfg(windows)]
use uds_windows::UnixStream;

use crate::runtime::plain_conversation;

const SOCKET: &str = "CLAUDE_CODE_MESSAGING_SOCKET";
const TOKEN: &str = "CLAUDE_CODE_MESSAGING_TOKEN";
const INBOX_TIMEOUT: Duration = Duration::from_secs(5);

/// One Claude Code launch.
#[derive(Default)]
pub struct Claude {
    inbox: Mutex<Option<(String, String)>>,
}

impl fmt::Debug for Claude {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Claude").finish_non_exhaustive()
    }
}

fn settings(helper: &str) -> Vec<u8> {
    let mut hooks = json!({});
    for event in [
        "SessionStart",
        "UserPromptSubmit",
        "Stop",
        "StopFailure",
        "Interrupt",
    ] {
        hooks[event] = json!([{"hooks":[{
            "type": "command",
            "command": helper,
            "args": ["hook", "claude", event, "--env", SOCKET, "--env", TOKEN]
        }]}]);
    }
    let mut allow = Vec::new();
    for tool in ["Bash"]
        .into_iter()
        .chain(cfg!(windows).then_some("PowerShell"))
    {
        for op in ["ls", "wait", "read", "guide"] {
            allow.push(format!("{tool}(tauminus {op} *)"));
        }
    }
    json!({"permissions": {"allow": allow}, "hooks": hooks})
        .to_string()
        .into_bytes()
}

fn inbox_content(sender: &str, mut text: &str) -> String {
    const TAG: &str = "cross-session-message";
    let mut content = format!("<{TAG} from-name=\"{sender}\">\n");
    while let Some((before, after)) = text.split_once("</") {
        content.push_str(before);
        if let Some((name, rest)) = after.split_at_checked(TAG.len())
            && name.eq_ignore_ascii_case(TAG)
            && rest.trim_start().starts_with('>')
        {
            content.push_str("<\\/");
        } else {
            content.push_str("</");
        }
        text = after;
    }
    content.push_str(text);
    content.push_str("\n</cross-session-message>");
    content
}

impl AgentAdapter for Claude {
    fn launch<'a>(&'a self, ctx: &'a LaunchCtx) -> BoxFuture<'a, Result<LaunchParts, String>> {
        Box::pin(async move {
            let mut args = Vec::new();
            if ctx.headless {
                args.push("-p".into());
            }
            if let Some(id) = &ctx.resume {
                if !crate::is_conversation_uuid(id) {
                    return Err("Invalid Claude Code conversation ID".into());
                }
                args.extend(["--resume".into(), id.clone()]);
            } else if let Some(id) = plain_conversation(AgentCli::ClaudeCode, &ctx.user_args)
                .map_err(|error| error.to_string())?
                .new_id()
            {
                args.extend(["--session-id".into(), id]);
            }
            args.extend(["--settings".into(), "claude.json".into()]);
            if ctx.headless {
                args.push(ctx.task.clone().ok_or("Missing headless task")?);
            }
            Ok(LaunchParts {
                task_in_args: ctx.headless,
                args,
                files: vec![("claude.json".into(), settings(&ctx.helper))],
                ..LaunchParts::default()
            })
        })
    }

    fn hook(&self, hook: &Hook, intro: &str, _: &[String]) -> Result<HookReply, String> {
        let address = hook
            .env
            .get(SOCKET)
            .map(|s| s.strip_prefix("uds:").unwrap_or(s));
        let credentials = address
            .zip(hook.env.get(TOKEN))
            .filter(|(path, token)| !path.is_empty() && !token.is_empty())
            .map(|(path, token)| (path.to_owned(), token.clone()));
        *self.inbox.lock().unwrap() = credentials;
        if hook.event == "StopFailure" {
            let error = hook.payload["error"]
                .as_str()
                .ok_or("Missing Claude Code error")?;
            return Ok(HookReply {
                event: Some(AgentEvent::Stopped(Reason::Error(error.into()), None)),
                turn: super::turn(hook),
                ..HookReply::default()
            });
        }
        super::reply(hook, intro)
    }

    fn deliver<'a>(&'a self, text: &'a str) -> BoxFuture<'a, Result<Delivery, String>> {
        Box::pin(async move {
            let (path, token) = self
                .inbox
                .lock()
                .unwrap()
                .clone()
                .ok_or("Claude Code inbox is unavailable")?;
            let sender = text
                .strip_prefix("[tauminus from ")
                .and_then(|s| s.split_once("]\n"))
                .map(|(name, _)| name)
                .filter(|name| !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric()))
                .ok_or("Missing Tauminus sender")?;
            let content = inbox_content(sender, text);
            let auth = json!({"type":"auth","token":token});
            let message = json!({"type":"user","message":{"role":"user","content":content}});
            let payload = format!("{auth}\n{message}\n");
            send(path, payload).await.map_err(|error| {
                if error.kind() == std::io::ErrorKind::TimedOut {
                    "Claude Code inbox timed out".to_owned()
                } else {
                    format!("Could not send to Claude Code inbox: {error}")
                }
            })?;
            Ok(Delivery::Delivered)
        })
    }
}

#[cfg(unix)]
async fn send(path: String, payload: String) -> std::io::Result<()> {
    tokio::time::timeout(INBOX_TIMEOUT, async {
        let mut socket = UnixStream::connect(path).await?;
        socket.write_all(payload.as_bytes()).await
    })
    .await?
}

#[cfg(windows)]
async fn send(path: String, payload: String) -> std::io::Result<()> {
    use std::time::Instant;

    blocking_send(
        move || UnixStream::connect(path),
        move |mut socket, deadline| {
            let mut bytes = payload.as_bytes();
            while !bytes.is_empty() {
                socket.set_write_timeout(Some(write_budget(deadline, Instant::now())?))?;
                match socket.write(bytes) {
                    Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
                    Ok(n) => bytes = &bytes[n..],
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(error) => return Err(error),
                }
            }
            Ok(())
        },
    )
    .await
}

#[cfg(any(windows, test))]
enum SendState {
    Connecting,
    Writing,
    Abandoned,
}

#[cfg(any(windows, test))]
struct SendClaim(std::sync::atomic::AtomicU8);

#[cfg(any(windows, test))]
impl SendClaim {
    fn new() -> Self {
        Self(std::sync::atomic::AtomicU8::new(
            SendState::Connecting as u8,
        ))
    }

    fn claim(&self, next: SendState) -> bool {
        use std::sync::atomic::Ordering::Relaxed;

        self.0
            .compare_exchange(SendState::Connecting as u8, next as u8, Relaxed, Relaxed)
            .is_ok()
    }
}

#[cfg(any(windows, test))]
async fn blocking_send<S>(
    connect: impl FnOnce() -> std::io::Result<S> + Send + 'static,
    write: impl FnOnce(S, std::time::Instant) -> std::io::Result<()> + Send + 'static,
) -> std::io::Result<()> {
    use std::sync::Arc;

    let deadline = tokio::time::Instant::now() + INBOX_TIMEOUT;
    let claim = Arc::new(SendClaim::new());
    let writer = Arc::clone(&claim);
    let mut task = tokio::task::spawn_blocking(move || {
        let socket = connect()?;
        if !writer.claim(SendState::Writing) {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        write(socket, deadline.into_std())
    });
    // Keep the caller's delivery lock until a claimed write has really finished.
    match tokio::time::timeout_at(deadline, &mut task).await {
        Ok(result) => result?,
        Err(_) if claim.claim(SendState::Abandoned) => Err(std::io::ErrorKind::TimedOut.into()),
        Err(_) => task.await?,
    }
}

#[cfg(any(windows, test))]
fn write_budget(
    deadline: std::time::Instant,
    now: std::time::Instant,
) -> std::io::Result<Duration> {
    deadline
        .checked_duration_since(now)
        .filter(|left| !left.is_zero())
        .ok_or_else(|| std::io::ErrorKind::TimedOut.into())
}

#[cfg(test)]
#[test]
fn inbox_writes_share_the_connect_deadline() {
    use std::time::Instant;

    let start = Instant::now();
    let deadline = start + INBOX_TIMEOUT;
    assert_eq!(
        write_budget(deadline, start + Duration::from_secs(2)).unwrap(),
        Duration::from_secs(3)
    );
    for now in [deadline, deadline + Duration::from_millis(1)] {
        assert_eq!(
            write_budget(deadline, now).unwrap_err().kind(),
            std::io::ErrorKind::TimedOut
        );
    }
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn inbox_timeout_cannot_overtake_a_claimed_write() {
    use std::sync::mpsc;
    use tokio::sync::oneshot;

    let (paused, ready) = oneshot::channel();
    let (release, resume) = mpsc::channel();
    let writer = tokio::spawn(blocking_send(
        || Ok(()),
        move |(), deadline| {
            write_budget(deadline, std::time::Instant::now())?;
            paused.send(()).unwrap();
            resume.recv_timeout(Duration::from_secs(3)).unwrap();
            Err(std::io::ErrorKind::BrokenPipe.into())
        },
    ));
    ready.await.unwrap();
    tokio::time::advance(INBOX_TIMEOUT + Duration::from_secs(1)).await;
    tokio::task::yield_now().await;
    let early = writer.is_finished();
    release.send(()).unwrap();
    assert!(!early, "returned while a write could still happen");
    assert_eq!(
        writer.await.unwrap().unwrap_err().kind(),
        std::io::ErrorKind::BrokenPipe
    );
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn inbox_timeout_abandons_a_connect_before_it_can_write() {
    use std::sync::mpsc;
    use tokio::sync::oneshot;

    let (paused, ready) = oneshot::channel();
    let (release, resume) = mpsc::channel();
    let (wrote, written) = oneshot::channel();
    let writer = tokio::spawn(blocking_send(
        move || {
            paused.send(()).unwrap();
            resume.recv_timeout(Duration::from_secs(3)).unwrap();
            Ok(())
        },
        move |(), _| {
            wrote.send(()).unwrap();
            Ok(())
        },
    ));
    ready.await.unwrap();
    tokio::time::advance(INBOX_TIMEOUT + Duration::from_secs(1)).await;
    let result = writer.await.unwrap();
    release.send(()).unwrap();
    assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
    assert!(written.await.is_err(), "abandoned send still wrote");
}
