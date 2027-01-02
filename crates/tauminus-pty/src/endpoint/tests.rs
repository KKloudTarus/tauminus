// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The server with a handler of its own, spoken to byte for byte.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use serde_json::{Value, json};
use tauminus_domain::agent_call_wire::WireState;
use tokio::io::{AsyncBufReadExt as _, BufReader};

use super::*;

const SESSION: &str = "4f1c09a27be3d8560f1e2d3c4b5a6978";

/// `ls` lists nothing, `wait` never ends, and `read <n>` answers `n` bytes.
#[derive(Default)]
struct Fake {
    calls: Mutex<Vec<(SessionId, Call)>>,
    waiting: AtomicUsize,
    given_up: AtomicUsize,
}

struct Waiting<'a>(&'a Fake);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.given_up.fetch_add(1, Ordering::SeqCst);
    }
}

impl CallHandler for Fake {
    fn call(&self, caller: SessionId, call: Call) -> BoxFuture<'_, Result<Reply, CallError>> {
        self.calls.lock().unwrap().push((caller, call.clone()));
        Box::pin(async move {
            match call {
                Call::Wait { .. } => {
                    let _waiting = Waiting(self);
                    self.waiting.fetch_add(1, Ordering::SeqCst);
                    std::future::pending().await
                }
                Call::Read { id } => Ok(Reply::Answer("x".repeat(id.parse().unwrap()))),
                Call::Stop { .. } => Err(CallError::new(ErrorCode::NotRunning, "It has ended.")),
                _ => Ok(Reply::Agents(Vec::new())),
            }
        })
    }
}

struct Server {
    address: String,
    fake: Arc<Fake>,
    serving: tokio::task::JoinHandle<()>,
    _home: tempfile::TempDir,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.serving.abort();
    }
}

fn server(limits: Limits) -> Server {
    let home = tempfile::Builder::new().prefix("tm").tempdir().unwrap();
    let endpoint = Endpoint::bind(home.path(), home.path()).unwrap();
    let address = endpoint.address().to_owned();
    let fake = Arc::new(Fake::default());
    let handler = Arc::clone(&fake) as Arc<dyn CallHandler>;
    Server {
        address,
        fake,
        serving: tokio::spawn(endpoint.serve_within(handler, limits)),
        _home: home,
    }
}

#[cfg(unix)]
type Client = tokio::net::UnixStream;
#[cfg(windows)]
type Client = tokio::net::windows::named_pipe::NamedPipeClient;

async fn connect(server: &Server) -> Client {
    #[cfg(unix)]
    {
        Client::connect(&server.address).await.unwrap()
    }
    #[cfg(windows)]
    loop {
        let options = tokio::net::windows::named_pipe::ClientOptions::new();
        match options.open(&server.address) {
            // Every instance has a caller.
            Err(error) if error.raw_os_error() == Some(231) => {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            opened => return opened.unwrap(),
        }
    }
}

/// Everything until the server closes.
async fn rest(client: &mut Client) -> Vec<u8> {
    let mut out = Vec::new();
    let mut chunk = vec![0; 65536];
    loop {
        let read = timeout(Duration::from_secs(20), client.read(&mut chunk));
        match read.await.expect("the server closes") {
            Ok(0) => return out,
            // A socket with something unread closes with a reset, and a pipe
            // says that nobody is at its other end.
            #[cfg(unix)]
            Err(error) if error.kind() == io::ErrorKind::ConnectionReset => return out,
            #[cfg(windows)]
            Err(error) if matches!(error.raw_os_error(), Some(109 | 233)) => return out,
            Err(error) => panic!("the server did not close: {error}"),
            Ok(n) => out.extend_from_slice(&chunk[..n]),
        }
    }
}

/// Sends `request` as it is and reads one line.
async fn ask(server: &Server, request: &[u8]) -> Vec<u8> {
    let mut client = connect(server).await;
    client.write_all(request).await.unwrap();
    let mut reply = Vec::new();
    let mut reader = BufReader::new(&mut client);
    let read = reader.read_until(b'\n', &mut reply);
    timeout(Duration::from_secs(20), read)
        .await
        .expect("a reply")
        .unwrap();
    reply
}

fn line(request: &Value) -> Vec<u8> {
    format!("{request}\n").into_bytes()
}

fn request(op: &str) -> Value {
    json!({"v":1,"op":op,"session":SESSION})
}

fn with(op: &str, name: &str, value: Value) -> Value {
    let mut request = request(op);
    request[name] = value;
    request
}

fn parsed(reply: &[u8]) -> Value {
    assert_eq!(reply.last(), Some(&b'\n'), "{reply:?}");
    assert!(reply.len() <= MAX_LINE);
    serde_json::from_slice(reply).unwrap()
}

fn code(reply: &[u8]) -> String {
    let reply = parsed(reply);
    assert_eq!(reply["v"], 1);
    reply["error"]["code"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

#[tokio::test]
async fn a_connection_carries_one_request_and_its_reply() {
    let server = server(LIMITS);
    let mut client = connect(&server).await;
    let two = [line(&request("ls")), line(&request("ls"))].concat();
    client.write_all(&two).await.unwrap();
    let mut replies = Vec::new();
    let mut reader = BufReader::new(&mut client);
    reader.read_until(b'\n', &mut replies).await.unwrap();
    assert_eq!(parsed(&replies), json!({"v":1,"agents":[]}));
    let mut more = Vec::new();
    let second = reader.read_until(b'\n', &mut more);
    let second = timeout(Duration::from_millis(300), second).await;
    assert!(!matches!(second, Ok(Ok(1..))), "a second reply: {more:?}");
    assert_eq!(
        *server.fake.calls.lock().unwrap(),
        [(SessionId::parse(SESSION).unwrap(), Call::Ls)]
    );
    // An error of the handler goes back with its code.
    let reply = ask(&server, &line(&with("stop", "id", "78ef105c".into()))).await;
    assert_eq!(
        parsed(&reply),
        json!({"v":1,"error":{"code":"not_running","message":"It has ended."}})
    );
}

#[tokio::test]
async fn a_request_that_cannot_be_read_names_why_and_reaches_no_handler() {
    let server = server(LIMITS);
    let start = |name: &str, value: Value| {
        let mut start = json!({"v":1,"op":"start","session":SESSION,"cli":"codex",
            "folder":std::env::temp_dir(),"task":"t","args":[]});
        start[name] = value;
        line(&start)
    };
    let cases = [
        (b"not json\n".to_vec(), "invalid"),
        (b"[1]\n".to_vec(), "invalid"),
        (line(&json!({"v":2,"op":"ls","session":SESSION})), "version"),
        (line(&json!({"op":"ls","session":SESSION})), "version"),
        (line(&request("kill")), "unknown_op"),
        (line(&json!({"v":1,"session":SESSION})), "invalid"),
        (line(&json!({"v":1,"op":"ls"})), "invalid"),
        (line(&json!({"v":1,"op":"ls","session":"4F1C"})), "invalid"),
        (line(&request("read")), "invalid"),
        (line(&with("read", "id", "".into())), "invalid"),
        (line(&with("wait", "id", 7.into())), "invalid"),
        (line(&with("send", "id", "a".into())), "invalid"),
        (start("folder", "shop".into()), "invalid"),
        (start("args", "x".into()), "invalid"),
        (start("args", json!([1])), "invalid"),
        (start("worktree", "../up".into()), "invalid"),
        (start("worktree", false.into()), "invalid"),
        (start("headless", "yes".into()), "invalid"),
        (start("cli", "".into()), "invalid"),
        (line(&with("hook", "cli", "codex".into())), "invalid"),
    ];
    for (request, want) in cases {
        let reply = ask(&server, &request).await;
        assert_eq!(code(&reply), want, "{}", String::from_utf8_lossy(&request));
    }
    assert!(server.fake.calls.lock().unwrap().is_empty());
    // The same start without the fault reaches it, with all it says.
    let reply = ask(&server, &start("worktree", true.into())).await;
    assert_eq!(parsed(&reply)["agents"], json!([]));
    let calls = server.fake.calls.lock().unwrap();
    let Call::Start(start) = &calls[0].1 else {
        panic!("{calls:?}")
    };
    assert_eq!((&*start.cli, &*start.task), ("codex", "t"));
    assert_eq!(
        start.worktree,
        Some(tauminus_domain::agent_call_wire::Worktree::Unnamed)
    );
}

/// A `send` request of exactly `length` bytes, the LF included.
fn sized(length: usize) -> Vec<u8> {
    let mut send = with("send", "id", "a".into());
    send["text"] = "".into();
    let empty = line(&send).len();
    send["text"] = "x".repeat(length - empty).into();
    let line = line(&send);
    assert_eq!(line.len(), length);
    line
}

#[tokio::test]
async fn a_request_line_holds_1_mib_and_no_more() {
    let server = server(LIMITS);
    let reply = ask(&server, &sized(MAX_LINE)).await;
    assert_eq!(parsed(&reply)["agents"], json!([]));
    assert_eq!(server.fake.calls.lock().unwrap().len(), 1);
    assert_eq!(code(&ask(&server, &sized(MAX_LINE + 1)).await), "too_large");
    // Without a line end it is refused as soon as it cannot fit.
    let mut client = connect(&server).await;
    let endless = vec![b'x'; 2 * MAX_LINE];
    client.write_all(&endless[..MAX_LINE]).await.unwrap();
    let mut reply = Vec::new();
    let mut reader = BufReader::new(&mut client);
    reader.read_until(b'\n', &mut reply).await.unwrap();
    assert_eq!(code(&reply), "too_large");
    assert_eq!(server.fake.calls.lock().unwrap().len(), 1);
}

/// What `read <n>` answers around its `n` bytes.
fn answer_overhead() -> usize {
    wire::encode(&Ok(Reply::Answer(String::new()))).len()
}

#[tokio::test]
async fn a_reply_holds_1_mib_and_no_more() {
    let server = server(LIMITS);
    let fits = MAX_LINE - answer_overhead();
    let read = |n: usize| line(&with("read", "id", n.to_string().into()));
    let reply = ask(&server, &read(fits)).await;
    assert_eq!(reply.len(), MAX_LINE);
    assert_eq!(parsed(&reply)["answer"].as_str().unwrap().len(), fits);
    assert_eq!(code(&ask(&server, &read(fits + 1)).await), "too_large");
}

fn short() -> Limits {
    Limits {
        request: Duration::from_millis(600),
        reply: Duration::from_millis(600),
        connections: 8,
    }
}

#[tokio::test]
async fn silent_and_slow_callers_hold_up_nobody_and_are_dropped() {
    let server = server(short());
    let started = Instant::now();
    let mut silent = connect(&server).await;
    let mut half = connect(&server).await;
    half.write_all(br#"{"v":1,"op":"ls""#).await.unwrap();
    let reply = ask(&server, &line(&request("ls"))).await;
    assert_eq!(parsed(&reply)["agents"], json!([]));
    assert!(started.elapsed() < Duration::from_millis(500));
    assert_eq!(rest(&mut silent).await, b"");
    assert_eq!(rest(&mut half).await, b"");
    let took = started.elapsed();
    assert!(took >= Duration::from_millis(500));
    // Well before the 5 s a request has in the app.
    assert!(took < Duration::from_secs(4), "{took:?}");
    assert_eq!(server.fake.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_restarted_app_is_found_where_the_one_before_was() {
    let folder = tempfile::tempdir().unwrap();
    let (home, data) = (folder.path().join("home"), folder.path().join("data"));
    std::fs::create_dir(&home).unwrap();
    std::fs::create_dir(&data).unwrap();
    let first = Endpoint::bind(&home, &data).unwrap();
    let address = first.address().to_owned();
    // The app that an update restarts is still exiting.
    let exits = std::thread::spawn(move || {
        #[expect(clippy::disallowed_methods, reason = "a thread of its own")]
        std::thread::sleep(Duration::from_millis(300));
        drop(first);
    });
    let second = Endpoint::bind(&home, &data).unwrap();
    assert_eq!(second.address(), address);
    exits.join().unwrap();
    // One that stays keeps its place.
    let refused = Endpoint::bind(&home, &data).unwrap_err();
    assert_eq!(refused.kind(), io::ErrorKind::AddrInUse);
}

#[tokio::test]
async fn a_reply_nobody_reads_is_given_up() {
    let server = server(short());
    let fits = MAX_LINE - answer_overhead();
    let mut client = connect(&server).await;
    let read = line(&with("read", "id", fits.to_string().into()));
    client.write_all(&read).await.unwrap();
    // The others go on meanwhile.
    let reply = ask(&server, &line(&request("ls"))).await;
    assert_eq!(parsed(&reply)["agents"], json!([]));
    // Past the 600 ms a reply has, and well before the 10 s it has in the app.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    // How much of the reply came before the close depends on the system's
    // socket buffers, so that is not counted.
    let closed = timeout(Duration::from_secs(3), rest(&mut client));
    closed.await.expect("the server closes at its deadline");
}

#[tokio::test]
async fn connections_over_the_limit_wait_for_one_to_end() {
    let server = server(Limits {
        connections: 2,
        ..short()
    });
    let _one = connect(&server).await;
    let _two = connect(&server).await;
    // Let the server take both up.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let started = Instant::now();
    let reply = ask(&server, &line(&request("ls"))).await;
    assert_eq!(parsed(&reply)["agents"], json!([]));
    let took = started.elapsed();
    assert!(took >= Duration::from_millis(300), "{took:?}");
    assert!(took < Duration::from_secs(4), "{took:?}");
}

#[tokio::test]
async fn more_waits_than_64_leave_room_for_other_commands() {
    let server = server(LIMITS);
    let answered = timeout(Duration::from_secs(20), async {
        let mut waits = Vec::new();
        for _ in 0..70 {
            let mut client = connect(&server).await;
            client.write_all(&line(&request("wait"))).await.unwrap();
            waits.push(client);
        }
        until(&server.fake.waiting, waits.len()).await;
        ask(&server, &line(&request("ls"))).await
    });
    let reply = answered.await.expect("the waits hold every connection");
    assert_eq!(parsed(&reply)["agents"], json!([]));
}

#[tokio::test]
async fn waits_run_side_by_side_and_end_with_their_caller() {
    let server = server(short());
    let fake = Arc::clone(&server.fake);
    let mut waits = Vec::new();
    for _ in 0..3 {
        let mut client = connect(&server).await;
        client.write_all(&line(&request("wait"))).await.unwrap();
        waits.push(client);
    }
    until(&fake.waiting, 3).await;
    let reply = ask(&server, &line(&request("ls"))).await;
    assert_eq!(parsed(&reply)["agents"], json!([]));
    // Past the time a request line has, the waits are still there.
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert_eq!(fake.given_up.load(Ordering::SeqCst), 0);
    drop(waits);
    until(&fake.given_up, 3).await;
}

async fn until(counter: &AtomicUsize, count: usize) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while counter.load(Ordering::SeqCst) < count {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[test]
fn replies_are_written_as_the_protocol_has_them() {
    use tauminus_domain::agent_call_wire::{Listed, Status, WireReason};
    let status = Status {
        id: "78ef105c".into(),
        state: WireState::Idle,
        elapsed: None,
        reason: Some(WireReason::Finished),
        answer: Some("Tests pass.".into()),
        detail: None,
        path: None,
        branch: None,
        dropped: 0,
    };
    let ended = Status {
        state: WireState::Ended,
        reason: Some(WireReason::ClosedByUser),
        answer: None,
        detail: Some("d".into()),
        path: Some("/p".into()),
        branch: Some("task/x".into()),
        dropped: 2,
        ..status.clone()
    };
    let working = Status {
        state: WireState::Working,
        elapsed: Some("4m".into()),
        reason: None,
        answer: None,
        ..status.clone()
    };
    let listed = |parent: Option<&str>, elapsed: Option<&str>| Listed {
        id: "19a627af".into(),
        cli: "opencode".into(),
        state: WireState::Working,
        elapsed: elapsed.map(str::to_owned),
        parent: parent.map(str::to_owned),
    };
    let cases = [
        (
            Reply::Agents(vec![
                listed(Some("4f1c09a2"), Some("4m")),
                listed(None, None),
            ]),
            json!({"v":1,"agents":[{"id":"19a627af","cli":"opencode","state":"working","elapsed":"4m","parent":"4f1c09a2"},{"id":"19a627af","cli":"opencode","state":"working","parent":null}]}),
        ),
        (
            Reply::Opening {
                id: "78ef105c".into(),
            },
            json!({"v":1,"id":"78ef105c","state":"opening"}),
        ),
        (
            Reply::Status(status),
            json!({"v":1,"id":"78ef105c","state":"idle","reason":"finished","answer":"Tests pass."}),
        ),
        (
            Reply::Status(ended),
            json!({"v":1,"id":"78ef105c","state":"ended","reason":"closed by the user","detail":"d","path":"/p","branch":"task/x","dropped":2}),
        ),
        (Reply::NoneRunning, json!({"v":1,"result":"none running"})),
        (
            Reply::StillRunning(None),
            json!({"v":1,"result":"still running"}),
        ),
        (
            Reply::StillRunning(Some(working)),
            json!({"v":1,"result":"still running","id":"78ef105c","state":"working","elapsed":"4m"}),
        ),
        (
            Reply::Answer("Tests pass.".into()),
            json!({"v":1,"kind":"answer","answer":"Tests pass."}),
        ),
        (
            Reply::Screen {
                state: WireState::Working,
                elapsed: Some("4m".into()),
                screen: "$ npm test".into(),
            },
            json!({"v":1,"kind":"screen","state":"working","elapsed":"4m","screen":"$ npm test"}),
        ),
        (Reply::Delivered, json!({"v":1,"result":"delivered"})),
        (
            Reply::Held,
            json!({"v":1,"result":"held until its turn ends"}),
        ),
        (
            Reply::StopRequested,
            json!({"v":1,"result":"stop requested"}),
        ),
        (
            Reply::Hook {
                stdout: String::new(),
            },
            json!({"v":1,"stdout":""}),
        ),
    ];
    for (reply, want) in cases {
        assert_eq!(parsed(&wire::encode(&Ok(reply))), want);
    }
}
