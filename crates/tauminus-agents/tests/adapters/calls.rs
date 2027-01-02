// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! A fake terminal can report hooks and exit before its open returns.
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::json;
use tauminus_app::agent_calls::{AgentCalls, Read, Sent, StartRequest, Waited};
use tauminus_app::ports::{
    AgentAdapter, AgentEvents, BoxFuture, CallTerminals, CallerTerminal, FsError, FsStat,
    HostAction, HostFs, LaunchCtx, LaunchParts, ProjectFs, ProjectReadHandle, ProjectStage,
    RemoteEntry, WorkerCli, WorkerLauncher, WorkerProgram, WorkerSlot,
};
use tauminus_app::state::MemoryStateStore;
use tauminus_domain::agent_launch::{AgentCli, LaunchToken};
use tauminus_domain::{HostRef, OsFamily, SessionId};
use tokio::sync::{mpsc, oneshot};

use super::{Claude, Codex, ID, context, hook, server, trust};

struct Opening {
    ctx: LaunchCtx,
    parts: LaunchParts,
    opened: oneshot::Sender<()>,
}

struct Launcher {
    send: mpsc::UnboundedSender<Opening>,
    session: AtomicU64,
}

struct Slot(SessionId, LaunchToken, mpsc::UnboundedSender<Opening>);

impl WorkerLauncher for Launcher {
    fn worker_clis<'a>(&'a self, _: &'a HostRef) -> BoxFuture<'a, Result<Vec<WorkerCli>, String>> {
        Box::pin(async {
            Ok([AgentCli::ClaudeCode, AgentCli::Codex]
                .map(|cli| WorkerCli {
                    cli,
                    tui: true,
                    headless: true,
                })
                .to_vec())
        })
    }

    fn adapter(&self, cli: AgentCli, events: AgentEvents) -> Result<Arc<dyn AgentAdapter>, String> {
        match cli {
            AgentCli::ClaudeCode => Ok(Arc::new(Claude::default())),
            AgentCli::Codex => Ok(Arc::new(Codex::new(events, |args, cwd| {
                Ok(server(args, cwd, trust(args)))
            }))),
            _ => unreachable!(),
        }
    }

    fn reserve(&self, token: Option<&LaunchToken>) -> Result<Box<dyn WorkerSlot>, String> {
        let session = self.session.fetch_add(1, Ordering::Relaxed) + 1;
        let token = token
            .cloned()
            .unwrap_or_else(|| LaunchToken::from_bytes([u8::try_from(session).unwrap(); 16]));
        Ok(Box::new(Slot(
            SessionId::new(session.into()),
            token,
            self.send.clone(),
        )))
    }
}

impl WorkerSlot for Slot {
    fn session(&self) -> SessionId {
        self.0
    }
    fn token(&self) -> LaunchToken {
        self.1.clone()
    }
    fn program<'a>(
        &'a self,
        _: AgentCli,
        _: &'a HostRef,
        _: &'a str,
    ) -> BoxFuture<'a, Result<WorkerProgram, String>> {
        Box::pin(async {
            Ok(WorkerProgram {
                program: context().program,
                helper: context().helper,
            })
        })
    }
    fn open(
        self: Box<Self>,
        ctx: LaunchCtx,
        parts: LaunchParts,
    ) -> BoxFuture<'static, Result<(), String>> {
        Box::pin(async move {
            let (opened, gate) = oneshot::channel();
            self.2.send(Opening { ctx, parts, opened }).unwrap();
            gate.await.unwrap();
            Ok(())
        })
    }
}

struct Terminals;
impl CallTerminals for Terminals {
    fn terminal(&self, _: SessionId) -> Option<CallerTerminal> {
        Some(CallerTerminal {
            host: HostRef::Local,
            folder: Some(context().folder),
        })
    }
    fn screen_text(&self, _: SessionId, _: bool) -> Result<String, String> {
        unreachable!()
    }
    fn close(&self, _: SessionId) -> bool {
        false
    }
}

fn shell() -> SessionId {
    SessionId::new(0xabcd_1234 << 96)
}

async fn start(
    cli: &str,
    headless: bool,
) -> (AgentCalls, String, mpsc::UnboundedReceiver<Opening>) {
    let (send, rx) = mpsc::unbounded_channel();
    let calls = AgentCalls::new(
        Arc::new(Launcher {
            send,
            session: AtomicU64::new(0),
        }),
        Arc::new(Terminals),
        Arc::new(Empty),
        Arc::new(MemoryStateStore::new()),
    );
    let request = StartRequest {
        cli: cli.into(),
        headless,
        folder: context().folder,
        task: "work".into(),
        args: vec![],
        worktree: None,
    };
    let id = calls.start(shell(), request).await.unwrap();
    (calls, id, rx)
}

async fn opening(rx: &mut mpsc::UnboundedReceiver<Opening>) -> Opening {
    tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn fast_headless_exit_uses_output_and_missing_resume_refuses_send() {
    for cli in ["codex", "claude"] {
        let (calls, id, mut rx) = start(cli, true).await;
        let first = opening(&mut rx).await;
        assert_eq!(
            first.parts.args.last().unwrap(),
            "[tauminus from abcd1234]\nwork"
        );
        calls.session_ended(first.ctx.session, Some(0), Some("answer".into()));
        first.opened.send(()).unwrap();
        assert_eq!(
            calls.read(shell(), &id).await,
            Ok(Read::Answer("answer".into()))
        );
        assert_eq!(
            calls.send(shell(), &id, "again").await.unwrap_err().code(),
            "cannot_receive"
        );
    }
}

// Only the root exists. AgentCalls uses the default limits.
struct Empty;
impl HostFs for Empty {
    fn open<'a>(&'a self, _: &'a HostRef) -> BoxFuture<'a, Result<Arc<dyn ProjectFs>, FsError>> {
        Box::pin(async { Ok(Arc::new(Self) as Arc<dyn ProjectFs>) })
    }
}
impl ProjectFs for Empty {
    fn bind_root(self: Arc<Self>, _: &str) -> BoxFuture<'_, Result<Arc<dyn ProjectFs>, FsError>> {
        Box::pin(async move { Ok(self as Arc<dyn ProjectFs>) })
    }
    fn family(&self) -> OsFamily {
        OsFamily::Posix
    }
    fn canonicalize<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<String, FsError>> {
        Box::pin(async move {
            if path == context().folder {
                Ok(path.into())
            } else {
                Err(FsError::NotFound(path.into()))
            }
        })
    }
    fn open_read<'a>(
        &'a self,
        _: &'a str,
    ) -> BoxFuture<'a, Result<Box<dyn ProjectReadHandle>, FsError>> {
        unreachable!()
    }
    fn stat<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<FsStat, FsError>> {
        unreachable!()
    }
    fn lstat<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<FsStat, FsError>> {
        unreachable!()
    }
    fn list<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<Vec<RemoteEntry>, FsError>> {
        unreachable!()
    }
    fn probe_writable<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<(), FsError>> {
        unreachable!()
    }
    fn staged_write_actions(&self, _: &str, _: u64, _: Option<u32>) -> Vec<HostAction> {
        unreachable!()
    }
    fn write_staged<'a>(
        &'a self,
        _: &'a str,
        _: &'a [u8],
        _: Option<u32>,
    ) -> BoxFuture<'a, Result<Box<dyn ProjectStage>, FsError>> {
        unreachable!()
    }
    fn copy_to_staged<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: Option<u32>,
    ) -> BoxFuture<'a, Result<Box<dyn ProjectStage>, FsError>> {
        unreachable!()
    }
    fn rename_no_replace<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
    ) -> BoxFuture<'a, Result<(), FsError>> {
        unreachable!()
    }
    fn rename_replace<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFuture<'a, Result<(), FsError>> {
        unreachable!()
    }
    fn mkdir<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<(), FsError>> {
        unreachable!()
    }
    fn create_empty_file<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<(), FsError>> {
        unreachable!()
    }
}

#[tokio::test]
async fn early_hooks_duplicate_stops_and_held_text_survive_a_new_session() {
    for cli in ["codex", "claude"] {
        let (calls, id, mut rx) = start(cli, true).await;
        let first = opening(&mut rx).await;
        let session = first.ctx.session;
        let started = hook("SessionStart", json!({"session_id":ID}));
        let reply = calls.hook(session, cli, &started).await;
        assert_ne!(reply.stdout, "");
        first.opened.send(()).unwrap();
        for text in ["one", "two"] {
            assert_eq!(calls.send(shell(), &id, text).await, Ok(Sent::Held));
        }
        for answer in ["first", "duplicate"] {
            let stop = hook(
                "Stop",
                json!({"turn_id":"t1","last_assistant_message":answer}),
            );
            calls.hook(session, cli, &stop).await;
        }
        calls.session_ended(session, Some(0), Some("output".into()));
        let next = opening(&mut rx).await;
        assert_ne!(next.ctx.session, session);
        assert_eq!(next.ctx.resume.as_deref(), Some(ID));
        assert_eq!(
            next.parts.args.last().unwrap(),
            "[tauminus from abcd1234]\none\n[tauminus from abcd1234]\ntwo"
        );
        let late = hook(
            "Stop",
            json!({"turn_id":"t2","last_assistant_message":"late"}),
        );
        assert!(calls.hook(session, cli, &late).await.event.is_none());
        calls.session_ended(next.ctx.session, Some(1), Some("discard".into()));
        next.opened.send(()).unwrap();
        let Waited::Changed(status) = calls.wait(shell(), Some(&id)).await.unwrap() else {
            panic!()
        };
        let report = status.report.unwrap();
        assert_eq!(report.reason, "error");
        assert_eq!(report.answer, None);
    }
}

#[tokio::test]
async fn a_missing_claude_inbox_fails_the_first_task_after_open() {
    let (calls, id, mut rx) = start("claude", false).await;
    let first = opening(&mut rx).await;
    let started = hook("SessionStart", json!({"session_id":ID}));
    calls.hook(first.ctx.session, "claude", &started).await;
    first.opened.send(()).unwrap();
    let waited = tokio::time::timeout(Duration::from_secs(3), calls.wait(shell(), Some(&id)))
        .await
        .unwrap()
        .unwrap();
    let Waited::Changed(status) = waited else {
        panic!()
    };
    let report = status.report.unwrap();
    assert_eq!(report.reason, "error");
    assert!(report.detail.unwrap().contains("inbox"));
}

#[tokio::test]
async fn a_duplicate_stop_cannot_replace_the_headless_answer() {
    let (calls, id, mut rx) = start("codex", true).await;
    let first = opening(&mut rx).await;
    for message in ["current", "stale"] {
        let stop = hook(
            "Stop",
            json!({"turn_id":"t1","last_assistant_message":message}),
        );
        calls.hook(first.ctx.session, "codex", &stop).await;
    }
    calls.session_ended(first.ctx.session, Some(0), Some("fallback".into()));
    first.opened.send(()).unwrap();
    assert_eq!(
        calls.read(shell(), &id).await,
        Ok(Read::Answer("current".into()))
    );
}
