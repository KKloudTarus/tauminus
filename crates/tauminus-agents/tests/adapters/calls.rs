// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! A fake terminal can report hooks and exit before its open returns.

#[cfg(unix)]
use std::os::unix::net::UnixListener;
use tokio::time::{sleep, timeout};
#[cfg(windows)]
use uds_windows::UnixListener;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::json;
use tauminus_app::agent_calls::{AgentCalls, NewAgent, Read, Sent, StartRequest, Waited};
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
    reported: Arc<tokio::sync::Notify>,
    opencode: Option<(String, std::sync::Mutex<Option<tokio::io::DuplexStream>>)>,
}

struct Slot(SessionId, LaunchToken, mpsc::UnboundedSender<Opening>);

impl WorkerLauncher for Launcher {
    fn worker_clis<'a>(&'a self, _: &'a HostRef) -> BoxFuture<'a, Result<Vec<WorkerCli>, String>> {
        Box::pin(async {
            Ok([AgentCli::ClaudeCode, AgentCli::Codex, AgentCli::OpenCode]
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
            AgentCli::OpenCode => {
                let Some((url, stdin)) = &self.opencode else {
                    return Ok(Arc::new(tauminus_agents::adapter::OpenCode::new(
                        events,
                        |_, _, _| unreachable!(),
                    )));
                };
                let start =
                    super::opencode::pipes(url.clone(), stdin.lock().unwrap().take().unwrap());
                Ok(Arc::new(tauminus_agents::adapter::OpenCode::new(
                    events, start,
                )))
            }
            AgentCli::Codex => {
                let reported = Arc::clone(&self.reported);
                Ok(Arc::new(Codex::new(
                    Arc::new(move |event, turn| {
                        events(event, turn);
                        reported.notify_one();
                    }),
                    |args, cwd| Ok(server(args, cwd, trust(args))),
                )))
            }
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
    fn screen_text(&self, _: SessionId, asking: bool) -> Result<String, String> {
        assert!(asking);
        Ok("Allow? Yes / No".into())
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
    let (calls, rx, _) = setup();
    let id = calls.start(shell(), request(cli, headless)).await.unwrap();
    (calls, id, rx)
}

fn setup() -> (
    AgentCalls,
    mpsc::UnboundedReceiver<Opening>,
    Arc<tokio::sync::Notify>,
) {
    setup_with_server(None)
}

fn setup_with_server(
    opencode: Option<(String, tokio::io::DuplexStream)>,
) -> (
    AgentCalls,
    mpsc::UnboundedReceiver<Opening>,
    Arc<tokio::sync::Notify>,
) {
    let (send, rx) = mpsc::unbounded_channel();
    let reported = Arc::new(tokio::sync::Notify::new());
    let calls = AgentCalls::new(
        Arc::new(Launcher {
            send,
            session: AtomicU64::new(0),
            reported: Arc::clone(&reported),
            opencode: opencode.map(|(url, stdin)| (url, std::sync::Mutex::new(Some(stdin)))),
        }),
        Arc::new(Terminals),
        Arc::new(Empty),
        Arc::new(MemoryStateStore::new()),
    );
    (calls, rx, reported)
}

fn request(cli: &str, headless: bool) -> StartRequest {
    StartRequest {
        cli: cli.into(),
        headless,
        folder: context().folder,
        task: "work".into(),
        args: vec![],
        worktree: None,
    }
}

async fn opening(rx: &mut mpsc::UnboundedReceiver<Opening>) -> Opening {
    timeout(Duration::from_secs(3), rx.recv())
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
    let waited = timeout(Duration::from_secs(3), calls.wait(shell(), Some(&id)))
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

#[tokio::test]
async fn one_result_reaches_the_opener_in_both_orders_of_transcript_and_stop_or_exit() {
    for (headless, error_first) in [(false, true), (false, false), (true, true), (true, false)] {
        let (calls, mut rx, reported) = setup();
        let path = super::socket_path();
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        calls
            .register(NewAgent {
                session: shell(),
                token: LaunchToken::from_bytes([0xac; 16]),
                cli: AgentCli::ClaudeCode,
                host: HostRef::Local,
                folder: Some(context().folder),
            })
            .await
            .unwrap();
        let mut started = hook("SessionStart", json!({"session_id":ID}));
        started.env.insert(
            "CLAUDE_CODE_MESSAGING_SOCKET".into(),
            path.to_str().unwrap().into(),
        );
        started
            .env
            .insert("CLAUDE_CODE_MESSAGING_TOKEN".into(), "fixture".into());
        calls.hook(shell(), "claude", &started).await;
        let id = calls
            .start(shell(), request("codex", headless))
            .await
            .unwrap();
        let first = opening(&mut rx).await;
        let session = first.ctx.session;
        first.opened.send(()).unwrap();
        let transcript = super::socket_path();
        let failure = || {
            let record = json!({"type":"event_msg","payload":{
                "type":"task_complete","turn_id":"turn","error":{"message":"model failed"}
            }});
            std::fs::write(&transcript, format!("{record}\n")).unwrap();
        };
        calls
            .hook(session, "codex", &super::prompt(&transcript, "turn"))
            .await;
        if error_first {
            failure();
            timeout(Duration::from_secs(3), reported.notified())
                .await
                .unwrap();
        }
        if headless {
            calls.session_ended(session, Some(7), None);
        } else {
            let stop = hook(
                "Stop",
                json!({"turn_id":"turn","last_assistant_message":"OK"}),
            );
            calls.hook(session, "codex", &stop).await;
        }
        if !error_first {
            failure();
            if headless {
                timeout(Duration::from_secs(3), reported.notified())
                    .await
                    .unwrap();
            }
        }
        let text = inbox_message(&listener).await;
        assert!(text.contains(&format!("[tauminus from {id}]")));
        let expected = if error_first {
            "error: model failed"
        } else if headless {
            "error: exit code 7"
        } else {
            "finished"
        };
        assert!(text.contains(expected), "{text}");
        sleep(Duration::from_millis(100)).await;
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        drop(listener);
        std::fs::remove_file(path).unwrap();
        std::fs::remove_file(transcript).unwrap();
    }
}

async fn inbox_message(listener: &UnixListener) -> String {
    use std::io::Read as _;
    let mut stream = timeout(Duration::from_secs(3), async {
        loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    sleep(Duration::from_millis(10)).await;
                }
                Err(e) => panic!("{e}"),
            }
        }
    })
    .await
    .unwrap();
    // Leave the runtime free to finish the sender's asynchronous write.
    tokio::task::spawn_blocking(move || {
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut text = String::new();
        stream.read_to_string(&mut text).unwrap();
        text
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn opencode_headless_decodes_at_exit_and_resumes_the_same_worker() {
    let (calls, id, mut rx) = start("opencode", true).await;
    let first = opening(&mut rx).await;
    let token = first.ctx.token.clone();
    assert_eq!(token, LaunchToken::from_bytes([1; 16]));
    assert!(!format!("{:?}", first.ctx).contains(token.as_str()));
    assert_eq!(
        first.parts.args,
        ["run", "--format", "json", "[tauminus from abcd1234]\nwork"]
    );
    assert!(first.parts.task_in_args);
    first.opened.send(()).unwrap();
    let output = [
        json!({"type":"step_start"}),
        json!({"type":"text","sessionID":"ses_one","part":{"text":"BLUE"}}),
        json!({"type":"text","sessionID":"ses_one","part":{"text":"文"}}),
        json!({"type":"step_finish","part":{"reason":"stop"}}),
    ]
    .map(|row| row.to_string())
    .join("\n");
    calls.session_ended(first.ctx.session, Some(0), Some(output.clone()));
    assert_eq!(
        calls.read(shell(), &id).await,
        Ok(Read::Answer("BLUE\n文".into()))
    );
    let follow_up = calls.send(shell(), &id, "again");
    let resume = async {
        let next = opening(&mut rx).await;
        assert_eq!(next.ctx.token, token);
        assert_eq!(
            next.parts.args,
            [
                "run",
                "--session",
                "ses_one",
                "--format",
                "json",
                "[tauminus from abcd1234]\nagain"
            ]
        );
        next.opened.send(()).unwrap();
        next.ctx.session
    };
    let (sent, session) = tokio::join!(follow_up, resume);
    assert_eq!(sent, Ok(Sent::Delivered));
    let wait = calls.wait(shell(), Some(&id));
    tokio::pin!(wait);
    assert!(timeout(Duration::from_millis(20), &mut wait).await.is_err());
    calls.session_ended(session, Some(7), Some(output));
    let Waited::Changed(status) = wait.await.unwrap() else {
        panic!()
    };
    let report = status.report.unwrap();
    assert_eq!(report.reason, "error");
    assert_eq!(report.answer, None);
    assert_eq!(report.detail.as_deref(), Some("exit code 7"));
}

#[tokio::test]
async fn opencode_headless_error_discards_partial_text_even_on_successful_exit() {
    let partial = json!({"type":"text","sessionID":"ses_one","part":{"text":"partial"}});
    let fallback = "OpenCode execution failed".to_owned();
    for (error, expected) in [
        (
            json!({"type":"unknown","message":"model unavailable","data":"private"}),
            "model unavailable".into(),
        ),
        (json!({"message":"文".repeat(2001)}), "文".repeat(2000)),
        (json!({"data":{"message":"private"}}), fallback.clone()),
        (json!({"message":"  "}), fallback),
    ] {
        let (calls, id, mut rx) = start("opencode", true).await;
        let first = opening(&mut rx).await;
        first.opened.send(()).unwrap();
        let event = json!({"type":"error","sessionID":"ses_one","message":"private","error":error});
        calls.session_ended(
            first.ctx.session,
            Some(0),
            Some(format!("{partial}\n{event}")),
        );
        let Waited::Changed(status) = calls.wait(shell(), Some(&id)).await.unwrap() else {
            panic!()
        };
        let report = status.report.unwrap();
        assert_eq!(report.reason, "error");
        assert_eq!(report.answer, None);
        assert_eq!(report.detail, Some(expected));
        assert!(calls.read(shell(), &id).await.is_err());
    }
}

#[tokio::test]
async fn opencode_never_uses_broken_json_as_a_headless_answer() {
    let valid = json!({"type":"text","sessionID":"ses_one","part":{"text":"secret"}}).to_string();
    for output in [
        format!("{valid}\n{{"),
        "not JSON".into(),
        valid.repeat(50_000),
    ] {
        let (calls, id, mut rx) = start("opencode", true).await;
        let first = opening(&mut rx).await;
        first.opened.send(()).unwrap();
        calls.session_ended(first.ctx.session, Some(0), Some(output));
        let Waited::Changed(status) = calls.wait(shell(), Some(&id)).await.unwrap() else {
            panic!()
        };
        let report = status.report.unwrap();
        assert_eq!(report.reason, "error");
        assert_eq!(report.answer, None);
        assert!(!report.detail.unwrap().contains("secret"));
        assert!(calls.read(shell(), &id).await.is_err());
    }
}

#[tokio::test]
async fn opencode_refused_first_task_and_sending_during_permission() {
    use super::opencode::{SESSION, execution, handshake, respond};
    use tauminus_domain::agent_call::{AgentEvent, CallState};
    use tokio::io::AsyncReadExt;
    let wait = Duration::from_secs(3);
    for status in [403, 200] {
        let http = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (input, mut stdin) = tokio::io::duplex(64);
        let url = format!("http://{}", http.local_addr().unwrap());
        let (calls, mut rx, _) = setup_with_server(Some((url, input)));
        let mut job = request("opencode", false);
        job.args = vec!["--model".into(), "文".into(), String::new()];
        let expected = job.args.clone();
        let id = calls.start(shell(), job).await.unwrap();
        let token = LaunchToken::from_bytes([1; 16]);
        let mut stream = handshake(&http, token.as_str(), None, SESSION).await;
        let launch = opening(&mut rx).await;
        let session = launch.ctx.session;
        assert_eq!(launch.ctx.user_args, expected);
        launch.opened.send(()).unwrap();
        let path = format!("POST /api/session/{SESSION}/synthetic");
        let (socket, body) = super::opencode::request(&http, &path).await;
        assert_eq!(body["text"], "[tauminus from abcd1234]\nwork");
        respond(socket, status, "{}").await;
        if status == 403 {
            let Waited::Changed(result) = timeout(wait, calls.wait(shell(), Some(&id)))
                .await
                .unwrap()
                .unwrap()
            else {
                panic!()
            };
            assert_eq!(result.state, CallState::Ended);
            let report = result.report.unwrap();
            assert_eq!(report.reason, "error");
            assert!(report.detail.unwrap().contains("403"));
        } else {
            execution(&mut stream, "started", 1).await;
            timeout(wait, async {
                while calls.ls(shell()).await.unwrap()[0].state != CallState::Working {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            calls.report(session, AgentEvent::Asking);
            let post = async {
                let (socket, body) = super::opencode::request(&http, &path).await;
                assert_eq!(body["text"], "[tauminus from abcd1234]\nfollow-up");
                respond(socket, 200, "{}").await;
            };
            let (result, ()) = tokio::join!(calls.send(shell(), &id, "follow-up"), post);
            assert_eq!(result, Ok(Sent::Delivered));
            assert_eq!(calls.ls(shell()).await.unwrap()[0].state, CallState::Asking);
            assert!(
                matches!(calls.read(shell(),&id).await, Ok(Read::Screen { state: CallState::Asking, screen, .. }) if screen == "Allow? Yes / No")
            );
            assert!(
                timeout(Duration::from_millis(20), stdin.read_u8())
                    .await
                    .is_err()
            );
            calls.session_ended(session, Some(0), None);
        }
        assert_eq!(
            timeout(wait, stdin.read(&mut [0])).await.unwrap().unwrap(),
            0
        );
    }
}

#[tokio::test]
async fn opencode_holds_messages_and_rejects_answers_from_another_session() {
    let (calls, id, mut rx) = start("opencode", true).await;
    let first = opening(&mut rx).await;
    first.opened.send(()).unwrap();
    for message in ["one", "two"] {
        assert_eq!(calls.send(shell(), &id, message).await, Ok(Sent::Held));
    }
    assert!(rx.try_recv().is_err());
    let answer = |session: &str, text: &str| {
        Some(json!({"type":"text","sessionID":session,"part":{"text":text}}).to_string())
    };
    calls.session_ended(first.ctx.session, Some(0), answer("ses_one", "BLUE"));
    let next = opening(&mut rx).await;
    assert_eq!(next.ctx.token, first.ctx.token);
    assert_eq!(next.ctx.resume.as_deref(), Some("ses_one"));
    assert_eq!(
        next.parts.args.last().unwrap(),
        "[tauminus from abcd1234]\none\n[tauminus from abcd1234]\ntwo"
    );
    next.opened.send(()).unwrap();
    calls.session_ended(next.ctx.session, Some(0), answer("ses_one", "GREEN"));
    calls.session_ended(next.ctx.session, Some(0), answer("ses_one", "duplicate"));
    assert_eq!(
        calls.read(shell(), &id).await,
        Ok(Read::Answer("GREEN".into()))
    );
    let follow_up = calls.send(shell(), &id, "again");
    let resume = async {
        let third = opening(&mut rx).await;
        assert_eq!(third.ctx.resume.as_deref(), Some("ses_one"));
        third.opened.send(()).unwrap();
        third.ctx.session
    };
    let (sent, session) = tokio::join!(follow_up, resume);
    assert_eq!(sent, Ok(Sent::Delivered));
    calls.session_ended(session, Some(0), answer("ses_other", "wrong"));
    let Waited::Changed(status) = calls.wait(shell(), Some(&id)).await.unwrap() else {
        panic!()
    };
    let report = status.report.unwrap();
    assert_eq!(report.reason, "error");
    assert_eq!(report.answer, None);
}

#[tokio::test]
async fn opencode_review_tool_only_run_has_a_session_but_no_answer() {
    let (calls, id, mut rx) = start("opencode", true).await;
    let first = opening(&mut rx).await;
    first.opened.send(()).unwrap();
    let output = ["step_start", "tool_use", "step_finish"]
        .map(|kind| json!({"type":kind,"sessionID":"ses_tools"}).to_string())
        .join("\n");
    calls.session_ended(first.ctx.session, Some(0), Some(output));
    let Waited::Changed(status) = calls.wait(shell(), Some(&id)).await.unwrap() else {
        panic!()
    };
    let report = status.report.unwrap();
    assert_eq!(report.reason, "finished");
    assert_eq!(report.answer, None);
    let (result, ()) = tokio::join!(calls.send(shell(), &id, "next"), async {
        let next = opening(&mut rx).await;
        assert_eq!(next.ctx.resume.as_deref(), Some("ses_tools"));
        next.opened.send(()).unwrap();
    });
    assert_eq!(result, Ok(Sent::Delivered));
}

#[tokio::test]
async fn opencode_review_rejects_missing_or_conflicting_session_ids() {
    for output in [
        json!({"type":"tool_use"}).to_string(),
        format!(
            "{}\n{}",
            json!({"type":"tool_use","sessionID":"ses_other"}),
            json!({"type":"text","sessionID":"ses_one","part":{"text":"wrong"}})
        ),
    ] {
        let (calls, id, mut rx) = start("opencode", true).await;
        let first = opening(&mut rx).await;
        first.opened.send(()).unwrap();
        calls.session_ended(first.ctx.session, Some(0), Some(output));
        let Waited::Changed(status) = calls.wait(shell(), Some(&id)).await.unwrap() else {
            panic!()
        };
        let report = status.report.unwrap();
        assert_eq!(report.reason, "error");
        assert_eq!(report.answer, None);
    }
}

#[tokio::test]
async fn opencode_exit_status_wins_over_invalid_output_only_on_failure() {
    for (code, output, expected) in [
        (
            Some(0),
            None,
            "Missing, incomplete or invalid OpenCode JSON output",
        ),
        (Some(1), None, "exit code 1"),
        (
            None,
            Some("{".to_owned()),
            "the process ended without an exit code",
        ),
    ] {
        let (calls, id, mut rx) = start("opencode", true).await;
        let first = opening(&mut rx).await;
        first.opened.send(()).unwrap();
        calls.session_ended(first.ctx.session, code, output);
        let Waited::Changed(status) = calls.wait(shell(), Some(&id)).await.unwrap() else {
            panic!()
        };
        let report = status.report.unwrap();
        assert_eq!(report.reason, "error");
        assert_eq!(report.answer, None);
        assert_eq!(report.detail.as_deref(), Some(expected));
    }
}

#[tokio::test]
async fn opencode_review_keeps_error_detail_on_nonzero_exit() {
    let (calls, id, mut rx) = start("opencode", true).await;
    let first = opening(&mut rx).await;
    first.opened.send(()).unwrap();
    let text = json!({"type":"text","sessionID":"ses_one","part":{"text":"partial"}});
    let error =
        json!({"type":"error","sessionID":"ses_one","error":{"message":"model unavailable"}});
    calls.session_ended(first.ctx.session, Some(7), Some(format!("{text}\n{error}")));
    let Waited::Changed(status) = calls.wait(shell(), Some(&id)).await.unwrap() else {
        panic!()
    };
    let report = status.report.unwrap();
    assert_eq!(report.reason, "error");
    assert_eq!(report.answer, None);
    assert_eq!(report.detail.as_deref(), Some("model unavailable"));
}

#[tokio::test]
async fn opencode_review_resumes_after_a_json_error() {
    let (calls, id, mut rx) = start("opencode", true).await;
    let first = opening(&mut rx).await;
    first.opened.send(()).unwrap();
    let error =
        json!({"type":"error","sessionID":"ses_one","error":{"message":"model unavailable"}});
    calls.session_ended(first.ctx.session, Some(1), Some(error.to_string()));
    let (result, ()) = tokio::join!(calls.send(shell(), &id, "retry"), async {
        let next = opening(&mut rx).await;
        assert_eq!(next.ctx.resume.as_deref(), Some("ses_one"));
        next.opened.send(()).unwrap();
    });
    assert_eq!(result, Ok(Sent::Delivered));
}

#[tokio::test]
async fn opencode_review_stream_loss_after_acceptance_wakes_wait() {
    use super::opencode::{SESSION, handshake, respond};
    use tauminus_domain::agent_call::CallState;
    let http = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (input, _stdin) = tokio::io::duplex(64);
    let (calls, mut rx, _) = setup_with_server(Some((
        format!("http://{}", http.local_addr().unwrap()),
        input,
    )));
    let id = calls
        .start(shell(), request("opencode", false))
        .await
        .unwrap();
    let mut stream = handshake(
        &http,
        LaunchToken::from_bytes([1; 16]).as_str(),
        None,
        SESSION,
    )
    .await;
    let first = opening(&mut rx).await;
    first.opened.send(()).unwrap();
    let (socket, _) =
        super::opencode::request(&http, &format!("POST /api/session/{SESSION}/synthetic")).await;
    respond(socket, 200, "{}").await;
    let wait = Duration::from_secs(3);
    super::opencode::execution(&mut stream, "started", 1).await;
    super::opencode::execution(&mut stream, "interrupted", 2).await;
    timeout(wait, calls.wait(shell(), Some(&id)))
        .await
        .unwrap()
        .unwrap();

    let accept = async {
        let (socket, _) =
            super::opencode::request(&http, &format!("POST /api/session/{SESSION}/synthetic"))
                .await;
        respond(socket, 200, "{}").await;
    };
    let (sent, ()) = tokio::join!(calls.send(shell(), &id, "second"), accept);
    assert_eq!(sent, Ok(Sent::Delivered));
    assert_eq!(
        calls.ls(shell()).await.unwrap()[0].state,
        CallState::Working
    );
    drop(stream);
    let Waited::Changed(status) = timeout(wait, calls.wait(shell(), Some(&id)))
        .await
        .unwrap()
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(status.state, CallState::Idle);
    assert_eq!(
        status.report.unwrap().detail.as_deref(),
        Some("OpenCode server connection lost")
    );
}
