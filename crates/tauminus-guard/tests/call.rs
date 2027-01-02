// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The `tauminus` command of the real helper against the real endpoint, with
//! an app that answers as the protocol's examples do (#1187).

use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tauminus_app::ports::BoxFuture;
use tauminus_domain::SessionId;
use tauminus_domain::agent_call_wire::{
    Call, CallError, ENDPOINT_VARIABLE, ErrorCode, Listed, MAX_LINE, Reply, SESSION_VARIABLE,
    Status, WireReason, WireState, Worktree,
};
use tauminus_pty::endpoint::{CallHandler, Endpoint};
use tokio::io::AsyncWriteExt as _;
use tokio::process::Command;
use tokio::sync::Semaphore;

const HELPER: &str = env!("CARGO_BIN_EXE_tauminus-guard");
const SESSION: &str = "4f1c09a27be3d8560f1e2d3c4b5a6978";

/// Records what it is asked and answers by the id.
struct App {
    calls: Mutex<Vec<(SessionId, Call)>>,
    /// Lets the waits without an id go.
    release: Semaphore,
}

impl App {
    fn last(&self) -> Call {
        self.calls.lock().unwrap().last().unwrap().1.clone()
    }

    fn count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }
}

fn status(state: WireState) -> Status {
    Status {
        id: "78ef105c".into(),
        state,
        elapsed: None,
        reason: None,
        answer: None,
        detail: None,
        path: None,
        branch: None,
        dropped: 0,
    }
}

fn listed(id: &str, cli: &str, state: WireState, parent: &str, elapsed: Option<&str>) -> Listed {
    Listed {
        id: id.into(),
        cli: cli.into(),
        state,
        elapsed: elapsed.map(str::to_owned),
        parent: Some(parent.into()),
    }
}

impl CallHandler for App {
    fn call(&self, caller: SessionId, call: Call) -> BoxFuture<'_, Result<Reply, CallError>> {
        self.calls.lock().unwrap().push((caller, call.clone()));
        Box::pin(async move {
            Ok(match call {
                Call::Ls => Reply::Agents(vec![
                    listed(
                        "19a627af",
                        "opencode",
                        WireState::Working,
                        "4f1c09a2",
                        Some("4m"),
                    ),
                    listed("78ef105c", "codex", WireState::Idle, "19a627af", None),
                ]),
                Call::Start(_) => Reply::Opening {
                    id: "78ef105c".into(),
                },
                Call::Wait { id: None } => {
                    self.release.acquire().await.unwrap().forget();
                    Reply::NoneRunning
                }
                Call::Wait { id: Some(id) } if id == "asking" => Reply::Status(Status {
                    elapsed: Some("46s".into()),
                    ..status(WireState::Asking)
                }),
                Call::Wait { .. } => Reply::Status(Status {
                    reason: Some(WireReason::Finished),
                    answer: Some("Tests pass.".into()),
                    ..status(WireState::Idle)
                }),
                Call::Read { id } if id == "screen" => Reply::Screen {
                    state: WireState::Working,
                    elapsed: Some("4m".into()),
                    screen: "Checking cart.js\n$ npm test".into(),
                },
                Call::Read { id } if id == "huge" => Reply::Answer("x".repeat(MAX_LINE)),
                Call::Read { id } if id == "none" => {
                    return Err(CallError::new(ErrorCode::NoAnswer, "There is no answer."));
                }
                Call::Read { .. } => Reply::Answer("Tests pass.".into()),
                Call::Send { id, .. } if id == "busy" => Reply::Held,
                Call::Send { .. } => Reply::Delivered,
                Call::Stop { id } if id == "deep" => {
                    return Err(CallError::new(
                        ErrorCode::Depth,
                        "This agent is 2 levels deep. The limit is 2.",
                    ));
                }
                Call::Stop { .. } => Reply::StopRequested,
                Call::Hook(hook) if hook.event == "Fail" => {
                    return Err(CallError::new(ErrorCode::Failed, "no"));
                }
                Call::Hook(hook) => Reply::Hook {
                    stdout: if hook.event == "SessionStart" {
                        r#"{"hookSpecificOutput":{}}"#.into()
                    } else {
                        String::new()
                    },
                },
            })
        })
    }
}

/// A short folder of this test's own: a socket's path has room for about 100
/// bytes.
struct Folder(PathBuf);

impl Folder {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "tm{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The app's side, on a runtime of its own so that it can go away.
struct Listening {
    address: String,
    app: Arc<App>,
    runtime: Option<tokio::runtime::Runtime>,
    folder: Folder,
}

impl Listening {
    fn new() -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let folder = Folder::new();
        let app = Arc::new(App {
            calls: Mutex::default(),
            release: Semaphore::new(0),
        });
        let inside = runtime.enter();
        let endpoint = Endpoint::bind(&folder.0, &folder.0).unwrap();
        let address = endpoint.address().to_owned();
        runtime.spawn(endpoint.serve(Arc::clone(&app) as Arc<dyn CallHandler>));
        drop(inside);
        Self {
            address,
            app,
            runtime: Some(runtime),
            folder,
        }
    }

    /// The helper as a terminal of the session runs it.
    fn command(&self, words: &[&str]) -> Command {
        command(words, Some(&self.address), &self.folder.0)
    }

    async fn run(&self, words: &[&str]) -> Ran {
        run(self.command(words), None).await
    }
}

impl Drop for Listening {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

fn command(words: &[&str], endpoint: Option<&str>, folder: &Path) -> Command {
    let mut command = Command::new(HELPER);
    command
        .args(words)
        .current_dir(folder)
        .env_remove(ENDPOINT_VARIABLE)
        .env_remove(SESSION_VARIABLE);
    if let Some(endpoint) = endpoint {
        command
            .env(ENDPOINT_VARIABLE, endpoint)
            .env(SESSION_VARIABLE, SESSION);
    }
    command
}

#[derive(Debug, PartialEq, Eq)]
struct Ran {
    code: i32,
    out: String,
    err: String,
}

fn ran(output: Output) -> Ran {
    Ran {
        code: output.status.code().unwrap(),
        out: String::from_utf8(output.stdout).unwrap(),
        err: String::from_utf8(output.stderr).unwrap(),
    }
}

async fn run(mut command: Command, input: Option<&[u8]>) -> Ran {
    command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn().unwrap();
    if let Some(input) = input {
        let mut stdin = child.stdin.take().unwrap();
        let input = input.to_vec();
        // A helper that refuses the input need not read all of it.
        tokio::spawn(async move {
            let _ = stdin.write_all(&input).await;
        });
    }
    let output = tokio::time::timeout(Duration::from_secs(60), child.wait_with_output());
    ran(output.await.expect("the helper ends").unwrap())
}

fn printed(out: &str) -> Ran {
    Ran {
        code: 0,
        out: out.into(),
        err: String::new(),
    }
}

fn failed(code: i32, err: &str) -> Ran {
    Ran {
        code,
        out: String::new(),
        err: err.into(),
    }
}

#[tokio::test]
async fn each_command_prints_what_the_protocol_shows() {
    let app = Listening::new();
    let examples: [(&[&str], &str); 10] = [
        (
            &["ls"],
            "19a627af opencode working 4m parent=4f1c09a2\n78ef105c codex idle parent=19a627af\n",
        ),
        (&["start", "codex", "Review cart.js"], "78ef105c opening\n"),
        (
            &["wait", "78ef105c"],
            "[tauminus from 78ef105c]\nfinished\nTests pass.\n",
        ),
        (
            &["wait", "asking"],
            "[tauminus from 78ef105c]\nasking 46s\n",
        ),
        (&["read", "78ef105c"], "Tests pass.\n"),
        (
            &["read", "screen"],
            "working 4m\nChecking cart.js\n$ npm test\n",
        ),
        (
            &["send", "78ef105c", "Also check the tests."],
            "delivered\n",
        ),
        (&["send", "busy", "x"], "held until its turn ends\n"),
        (&["stop", "78ef105c"], "stop requested\n"),
        (&["read", "78ef105c"], "Tests pass.\n"),
    ];
    for (words, out) in examples {
        assert_eq!(app.run(words).await, printed(out), "{words:?}");
    }
    assert_eq!(app.app.count(), examples.len());
    let session = SessionId::parse(SESSION).unwrap();
    let calls = app.app.calls.lock().unwrap();
    assert!(calls.iter().all(|(caller, _)| *caller == session));
}

#[tokio::test]
async fn start_sends_its_folder_flags_task_and_every_argument() {
    let app = Listening::new();
    let folder = app.folder.0.join("shop folder");
    std::fs::create_dir(&folder).unwrap();
    let mut command = app.command(&[
        "start",
        "codex",
        "--headless",
        "--worktree=cart",
        "-",
        "--",
        "--model",
        "gpt-6.1-sol",
        "",
        "a \"quoted\" word",
        "-",
    ]);
    command.current_dir(&folder);
    let task = "Review cart.js.\nSay what is wrong: é\n";
    let got = run(command, Some(task.as_bytes())).await;
    assert_eq!(got, printed("78ef105c opening\n"));
    let Call::Start(start) = app.app.last() else {
        panic!("{:?}", app.app.last())
    };
    assert_eq!((&*start.cli, start.headless), ("codex", true));
    assert_eq!(start.task, task);
    assert_eq!(start.worktree, Some(Worktree::Named("cart".into())));
    assert_eq!(
        start.args,
        ["--model", "gpt-6.1-sol", "", "a \"quoted\" word", "-"]
    );
    assert_eq!(
        std::fs::canonicalize(start.folder).unwrap(),
        std::fs::canonicalize(folder).unwrap()
    );
}

#[tokio::test]
async fn errors_and_wrong_syntax_have_their_exit_codes() {
    let app = Listening::new();
    assert_eq!(
        app.run(&["stop", "deep"]).await,
        failed(1, "This agent is 2 levels deep. The limit is 2.\n(depth)\n")
    );
    assert_eq!(
        app.run(&["read", "none"]).await,
        failed(1, "There is no answer.\n(no_answer)\n")
    );
    // A reply over 1 MiB.
    assert_eq!(
        app.run(&["read", "huge"]).await,
        failed(1, "The reply is over 1 MiB.\n(too_large)\n")
    );
    let asked = app.app.count();
    assert_eq!(
        app.run(&["read"]).await,
        failed(64, "usage: tauminus read <id>\n")
    );
    assert_eq!(
        app.run(&["start", "codex", "--worktree=", "t"]).await,
        failed(
            64,
            "Write the name after =, for example --worktree=login, or use --worktree alone.\n"
        )
    );
    assert_eq!(
        app.run(&["start", "codex", "--worktree=a b", "t"]).await,
        failed(
            64,
            "usage: tauminus start <cli> [--headless] [--worktree[=<name>]] <task> [-- <arg>...]\n"
        )
    );
    assert_eq!(app.app.count(), asked);
}

#[tokio::test]
async fn outside_a_terminal_or_without_the_app_it_says_so_with_69() {
    let folder = Folder::new();
    for words in [&["ls"][..], &["wait"], &["send", "a", "b"]] {
        let got = run(command(words, None, &folder.0), None).await;
        assert_eq!(got, failed(69, "not in a Tauminus terminal\n"), "{words:?}");
    }
    // Only one of the two variables.
    let mut half = command(&["ls"], None, &folder.0);
    half.env(SESSION_VARIABLE, SESSION);
    assert_eq!(
        run(half, None).await,
        failed(69, "not in a Tauminus terminal\n")
    );
    let nobody = if cfg!(windows) {
        r"\\.\pipe\tauminus-agent-00000000000000000000000000000000".to_owned()
    } else {
        folder.0.join("gone.sock").to_str().unwrap().to_owned()
    };
    let got = run(command(&["ls"], Some(&nobody), &folder.0), None).await;
    assert_eq!(got, failed(69, "Tauminus is not running.\n"));
    // A name that would send the request to another computer, or into the
    // caller's own folder, is not connected to.
    let elsewhere = if cfg!(windows) {
        r"\\127.0.0.1\pipe\tauminus-agent-0"
    } else {
        "gone.sock"
    };
    let got = run(command(&["ls"], Some(elsewhere), &folder.0), None).await;
    assert_eq!((got.code, &*got.out), (1, ""), "{got:?}");
    assert!(
        got.err.starts_with("Cannot connect to Tauminus: "),
        "{got:?}"
    );
    // The guide needs neither.
    let guide = include_str!("../src/guide.txt");
    let got = run(command(&["guide"], None, &folder.0), None).await;
    assert_eq!(got, printed(guide));
    assert!(guide.starts_with("# tauminus\n\nEach agent has its own conversation."));
    let got = run(command(&["guide"], Some(&nobody), &folder.0), None).await;
    assert_eq!(got, printed(guide));
}

#[tokio::test]
async fn an_app_that_goes_away_during_a_wait_is_not_running() {
    let mut app = Listening::new();
    let waiting = tokio::spawn(run(app.command(&["wait"]), None));
    until(|| app.app.count() == 1).await;
    app.runtime.take().unwrap().shutdown_background();
    assert_eq!(
        waiting.await.unwrap(),
        failed(69, "Tauminus is not running.\n")
    );
}

async fn until(done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn waits_run_side_by_side_with_other_commands() {
    let app = Listening::new();
    let waits: Vec<_> = (0..6)
        .map(|_| tokio::spawn(run(app.command(&["wait"]), None)))
        .collect();
    until(|| app.app.count() == 6).await;
    assert_eq!(app.run(&["stop", "a"]).await, printed("stop requested\n"));
    assert!(waits.iter().all(|wait| !wait.is_finished()));
    app.app.release.add_permits(6);
    for wait in waits {
        assert_eq!(wait.await.unwrap(), printed("none running\n"));
    }
}

/// The bytes of a `send` request around its text.
fn send_overhead() -> usize {
    let line = serde_json::json!({
        "v": 1, "op": "send", "session": SESSION, "id": "a", "text": ""
    });
    line.to_string().len() + 1
}

#[tokio::test]
async fn a_request_holds_1_mib_and_one_byte_more_is_refused_before_it_is_sent() {
    let app = Listening::new();
    let text = vec![b'x'; MAX_LINE - send_overhead() + 1];
    let fits = &text[..text.len() - 1];
    let got = run(app.command(&["send", "a", "-"]), Some(fits)).await;
    assert_eq!(got, printed("delivered\n"));
    let Call::Send { text: sent, .. } = app.app.last() else {
        panic!("{:?}", app.app.last())
    };
    assert_eq!(sent.len(), fits.len());
    let got = run(app.command(&["send", "a", "-"]), Some(&text)).await;
    assert_eq!(got, failed(1, "The request is over 1 MiB.\n(too_large)\n"));
    // Bytes that escaping doubles count as they are sent.
    let quotes = vec![b'"'; MAX_LINE / 2];
    let got = run(app.command(&["send", "a", "-"]), Some(&quotes)).await;
    assert_eq!(got, failed(1, "The request is over 1 MiB.\n(too_large)\n"));
    assert_eq!(app.app.count(), 1);
    // The helper says so itself, without the app.
    let gone = app.folder.0.join("gone.sock");
    let gone = if cfg!(windows) {
        r"\\.\pipe\tauminus-agent-gone"
    } else {
        gone.to_str().unwrap()
    };
    let alone = command(&["send", "a", "-"], Some(gone), &app.folder.0);
    assert_eq!(run(alone, Some(&text)).await, got);
}

#[tokio::test]
async fn a_hook_forwards_its_payload_and_named_variables_and_never_fails() {
    let app = Listening::new();
    let payload = br#"{"session_id":"00000000-0000-4000-8000-000000000001","turn_id":"t1"}"#;
    let mut with_env = app.command(&[
        "hook",
        "codex",
        "Stop",
        "--env",
        "TM_SET",
        "--env",
        "TM_EMPTY",
        "--env",
        "TM_ABSENT",
    ]);
    with_env
        .env("TM_SET", "value")
        .env("TM_EMPTY", "")
        .env("TM_OTHER", "not asked for")
        .env_remove("TM_ABSENT");
    assert_eq!(run(with_env, Some(payload)).await, printed(""));
    let Call::Hook(hook) = app.app.last() else {
        panic!("{:?}", app.app.last())
    };
    assert_eq!((&*hook.cli, &*hook.event), ("codex", "Stop"));
    assert_eq!(hook.env, [("TM_SET".to_owned(), "value".to_owned())]);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&hook.payload).unwrap(),
        serde_json::from_slice::<serde_json::Value>(payload).unwrap()
    );
    // The reply's bytes and nothing more, not even a line end.
    let start = app.command(&["hook", "claude", "SessionStart"]);
    assert_eq!(
        run(start, Some(b"{}")).await,
        printed(r#"{"hookSpecificOutput":{}}"#)
    );
    // Whatever goes wrong, it says nothing and ends well.
    let folder = &app.folder.0;
    let gone = folder.join("gone.sock");
    let large = format!("{{\"a\":\"{}\"}}", "x".repeat(MAX_LINE));
    let quiet = [
        (app.command(&["hook", "codex", "Fail"]), "{}"),
        (app.command(&["hook", "codex", "Stop"]), "not json"),
        (app.command(&["hook", "codex", "Stop"]), large.as_str()),
        (app.command(&["hook", "codex"]), "{}"),
        (app.command(&["hook"]), "{}"),
        (command_without_app(folder), "{}"),
        (
            command(&["hook", "codex", "Stop"], gone.to_str(), folder),
            "{}",
        ),
    ];
    let asked = app.app.count();
    for (n, (command, input)) in quiet.into_iter().enumerate() {
        assert_eq!(
            run(command, Some(input.as_bytes())).await,
            printed(""),
            "{n}"
        );
    }
    // Only the one the app refused reached it.
    assert_eq!(app.app.count(), asked + 1);
}

fn command_without_app(folder: &Path) -> Command {
    command(&["hook", "codex", "Stop"], None, folder)
}

#[tokio::test]
async fn a_process_started_from_the_terminals_shell_is_the_same_caller() {
    let app = Listening::new();
    let mut shell = if cfg!(windows) {
        let mut shell = Command::new("cmd.exe");
        shell.args(["/d", "/c", "cmd.exe", "/d", "/c", HELPER, "ls"]);
        shell
    } else {
        let mut shell = Command::new("/bin/sh");
        shell.args(["-c", "/bin/sh -c '\"$0\" ls' \"$0\"", HELPER]);
        shell
    };
    shell
        .current_dir(&app.folder.0)
        .env(ENDPOINT_VARIABLE, &app.address)
        .env(SESSION_VARIABLE, SESSION);
    let got = run(shell, None).await;
    assert_eq!(got.code, 0, "{got:?}");
    assert!(got.out.starts_with("19a627af opencode"), "{got:?}");
    assert_eq!(
        app.app.calls.lock().unwrap()[0].0,
        SessionId::parse(SESSION).unwrap()
    );
}

#[tokio::test]
async fn opencode_headless_launch_preserves_the_helper_request() {
    use tauminus_agents::adapter::OpenCode;
    use tauminus_app::ports::{AgentAdapter, LaunchCtx};
    use tauminus_domain::HostRef;
    use tauminus_domain::agent_call::marked;
    use tauminus_domain::agent_launch::LaunchToken;

    let app = Listening::new();
    let task = "Review \"文\".\nThen stop.";
    let words = [
        "start",
        "opencode",
        "--headless",
        task,
        "--",
        "--model",
        "a b",
        "",
    ];
    assert_eq!(app.run(&words).await, printed("78ef105c opening\n"));
    let Call::Start(start) = app.app.last() else {
        panic!()
    };
    assert_eq!(start.cli, "opencode");
    let ctx = LaunchCtx {
        session: SessionId::new(1),
        token: LaunchToken::from_bytes([1; 16]),
        host: HostRef::Local,
        folder: start.folder,
        program: start.cli,
        helper: HELPER.into(),
        user_args: start.args,
        intro: String::new(),
        task: Some(marked(&SESSION[..8], &start.task)),
        headless: start.headless,
        resume: None,
    };
    let adapter = OpenCode::new(Arc::new(|_, _| panic!()), |_, _, _| panic!());
    let parts = adapter.launch(&ctx).await.unwrap();
    assert!(parts.task_in_args && parts.env.is_empty() && parts.files.is_empty());
    let args = parts
        .args
        .into_iter()
        .chain(ctx.user_args)
        .collect::<Vec<_>>();
    assert_eq!(
        args,
        [
            "run",
            "--format",
            "json",
            &format!("[tauminus from 4f1c09a2]\n{task}"),
            "--model",
            "a b",
            ""
        ]
    );
}
