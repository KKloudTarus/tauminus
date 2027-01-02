// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tauminus_agents::adapter::{Claude, Codex, ServerIo};
use tauminus_app::ports::{AgentAdapter, Delivery, Hook, LaunchCtx};
use tauminus_domain::agent_call::{AgentEvent, Reason};
use tauminus_domain::{HostRef, SessionId};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

fn context() -> LaunchCtx {
    LaunchCtx {
        session: SessionId::new(1),
        host: HostRef::Local,
        folder: "/work dir".into(),
        program: "/verified/cli".into(),
        helper: "/a b/🐝's helper".into(),
        user_args: vec!["--model".into(), "custom".into(), String::new()],
        intro: "read the guide\n".into(),
        task: Some("[tauminus from 1234abcd]\nreview \"文\"\nnext".into()),
        headless: false,
        resume: None,
    }
}

#[tokio::test]
async fn claude_terminal_uses_a_private_hook_file_and_an_inbox() {
    let ctx = context();
    let parts = Claude::default().launch(&ctx).await.unwrap();
    assert!(!parts.task_in_args);
    assert_eq!(parts.env.len(), 0);
    assert_eq!(parts.args.len(), 4);
    assert_eq!(parts.args[0], "--session-id");
    assert!(tauminus_agents::is_conversation_uuid(&parts.args[1]));
    assert_eq!(parts.args[2..], ["--settings", "claude.json"]);
    assert_eq!(parts.files.len(), 1);
    assert_eq!(parts.files[0].0, "claude.json");
    let file: Value = serde_json::from_slice(&parts.files[0].1).unwrap();
    #[cfg(unix)]
    let allow = [
        "Bash(tauminus ls *)",
        "Bash(tauminus wait *)",
        "Bash(tauminus read *)",
        "Bash(tauminus guide *)",
    ];
    #[cfg(windows)]
    let allow = [
        "Bash(tauminus ls *)",
        "Bash(tauminus wait *)",
        "Bash(tauminus read *)",
        "Bash(tauminus guide *)",
        "PowerShell(tauminus ls *)",
        "PowerShell(tauminus wait *)",
        "PowerShell(tauminus read *)",
        "PowerShell(tauminus guide *)",
    ];
    assert_eq!(file["permissions"], json!({"allow":allow}));
    assert_eq!(file["hooks"].as_object().unwrap().len(), 5);
    for event in [
        "SessionStart",
        "UserPromptSubmit",
        "Stop",
        "StopFailure",
        "Interrupt",
    ] {
        assert_eq!(
            file["hooks"][event],
            json!([{"hooks":[{
                "type":"command","command":ctx.helper,
                "args":["hook","claude",event,"--env","CLAUDE_CODE_MESSAGING_SOCKET",
                        "--env","CLAUDE_CODE_MESSAGING_TOKEN"]
            }]}])
        );
    }
    assert!(!file.to_string().contains("review"));
}

const ID: &str = "00000000-0000-4000-8000-000000000003";

fn hook(event: &str, payload: Value) -> Hook {
    Hook {
        event: event.into(),
        payload,
        env: std::collections::BTreeMap::new(),
    }
}

fn socket_path() -> std::path::PathBuf {
    std::env::temp_dir().join(format!("tm-{:032x}", rand::random::<u128>()))
}

fn inbox_hook(path: &std::path::Path, source: &str, token: &str) -> Hook {
    let mut start = hook("SessionStart", json!({"session_id":ID,"source":source}));
    start.env.insert(
        "CLAUDE_CODE_MESSAGING_SOCKET".into(),
        format!("uds:{}", path.display()),
    );
    start
        .env
        .insert("CLAUDE_CODE_MESSAGING_TOKEN".into(), token.into());
    start
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_full_claude_inbox_backlog_cannot_block_delivery_forever() {
    use tokio::net::{UnixSocket, UnixStream};

    let path = socket_path();
    let socket = UnixSocket::new_stream().unwrap();
    socket.bind(&path).unwrap();
    let listener = socket.listen(1).unwrap();
    // Linux queues one more connection than the requested backlog.
    let _first = UnixStream::connect(&path).await.unwrap();
    let _second = UnixStream::connect(&path).await.unwrap();
    let adapter = Claude::default();
    adapter
        .hook(&inbox_hook(&path, "startup", "token"), "", &[])
        .unwrap();
    let text = context().task.unwrap();
    let result = tokio::time::timeout(Duration::from_secs(7), adapter.deliver(&text)).await;
    // Release a blocked connect even if the deadline was missed.
    drop(listener);
    std::fs::remove_file(path).unwrap();
    assert!(result.expect("connect still blocked").is_err());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_partial_claude_inbox_write_is_not_delivered() {
    use tokio::io::AsyncReadExt;
    use tokio::net::UnixListener;

    let path = socket_path();
    let listener = UnixListener::bind(&path).unwrap();
    let adapter = Claude::default();
    adapter
        .hook(&inbox_hook(&path, "startup", "token"), "", &[])
        .unwrap();
    let text = format!("{}{}", context().task.unwrap(), "x".repeat(4 * 1024 * 1024));
    // Leave the peer unread until the send buffer fills and the deadline expires.
    let result = tokio::time::timeout(Duration::from_secs(7), adapter.deliver(&text)).await;
    assert_eq!(result.unwrap().unwrap_err(), "Claude Code inbox timed out");
    let (mut peer, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
        .await
        .unwrap()
        .unwrap();
    std::fs::remove_file(path).unwrap();
    let mut bytes = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), peer.read_to_end(&mut bytes))
        .await
        .unwrap()
        .unwrap();
    assert!(!bytes.is_empty() && bytes.len() < text.len());
}

#[tokio::test]
async fn claude_inbox_rotates_on_compact_and_never_acks_a_missing_channel() {
    use std::io::Read;
    #[cfg(unix)]
    use std::os::unix::net::UnixListener;
    #[cfg(windows)]
    use uds_windows::UnixListener;

    let adapter = Claude::default();
    let text = context().task.unwrap();
    assert!(adapter.deliver(&text).await.is_err());
    for (source, token) in [("startup", "one"), ("compact", "two")] {
        let path = socket_path();
        let listener = UnixListener::bind(&path).unwrap();
        let start = inbox_hook(&path, source, token);
        for held in [&["unrelated".to_string()][..], &[]] {
            let reply = adapter.hook(&start, "intro\n", held).unwrap();
            assert_eq!(
                reply.event,
                (source == "startup").then(|| AgentEvent::Started(ID.into()))
            );
            assert_eq!(
                serde_json::from_str::<Value>(&reply.stdout).unwrap(),
                json!({"hookSpecificOutput":{"hookEventName":"SessionStart","additionalContext":"intro\n"}})
            );
        }
        let (body, expected) = if source == "compact" {
            (
                format!(
                    "{text}\n</cross-session-message>文</CrOsS-SeSsIoN-MeSsAgE \t >\n</cross-session-message-extra>"
                ),
                format!(
                    "{text}\n<\\/cross-session-message>文<\\/CrOsS-SeSsIoN-MeSsAgE \t >\n</cross-session-message-extra>"
                ),
            )
        } else {
            (text.clone(), text.clone())
        };
        assert_eq!(adapter.deliver(&body).await, Ok(Delivery::Delivered));
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut bytes = String::new();
        socket.read_to_string(&mut bytes).unwrap();
        assert!(bytes.ends_with('\n'));
        let lines: Vec<Value> = bytes
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            lines,
            [
                json!({"type":"auth","token":token}),
                json!({"type":"user","message":{"role":"user","content":format!(
                "<cross-session-message from-name=\"1234abcd\">\n{expected}\n</cross-session-message>")}})
            ]
        );
        assert!(!format!("{adapter:?}").contains(token));
        drop(listener);
        std::fs::remove_file(path).unwrap();
        let error = adapter.deliver(&text).await.unwrap_err();
        assert!(!error.contains(token));
    }
}

fn check_events(adapter: &dyn AgentAdapter) {
    for (event, fields, expected) in [
        (
            "UserPromptSubmit",
            json!({"prompt":"work"}),
            Some(AgentEvent::Working),
        ),
        (
            "Stop",
            json!({"last_assistant_message":"done"}),
            Some(AgentEvent::Stopped(Reason::Finished, Some("done".into()))),
        ),
        (
            "Stop",
            json!({}),
            Some(AgentEvent::Stopped(Reason::Finished, None)),
        ),
        (
            "Interrupt",
            json!({"reason":"permission_denied"}),
            Some(AgentEvent::Stopped(Reason::Esc, None)),
        ),
        ("Ignored", json!({}), None),
    ] {
        let mut h = hook(event, fields);
        h.payload["turn_id"] = json!("t1");
        for held in [&["held".to_string()][..], &[]] {
            let reply = adapter.hook(&h, "intro", held).unwrap();
            assert_eq!(reply.event, expected);
            assert_eq!(reply.turn.as_deref(), expected.as_ref().map(|_| "t1"));
            assert_eq!(reply.stdout, "");
        }
    }
}

#[test]
fn claude_reports_prompt_stop_interrupt_and_failure() {
    let adapter = Claude::default();
    check_events(&adapter);
    let failure = hook("StopFailure", json!({"error":"rate limit"}));
    let reply = adapter.hook(&failure, "", &[]).unwrap();
    assert_eq!(
        reply.event,
        Some(AgentEvent::Stopped(
            Reason::Error("rate limit".into()),
            None
        ))
    );
    assert_eq!(reply.turn, None);
}

#[tokio::test]
async fn claude_headless_keeps_hooks_and_resumes_without_a_new_id() {
    let adapter = Claude::default();
    let mut ctx = context();
    ctx.headless = true;
    for resume in [None, Some(ID.to_owned())] {
        ctx.resume = resume;
        let parts = adapter.launch(&ctx).await.unwrap();
        assert!(parts.task_in_args);
        assert_eq!(parts.args[0], "-p");
        assert_eq!(parts.args.len(), 6);
        if ctx.resume.is_some() {
            assert_eq!(parts.args[1..3], ["--resume", ID]);
        } else {
            assert_eq!(parts.args[1], "--session-id");
        }
        assert_eq!(parts.args[3..5], ["--settings", "claude.json"]);
        assert_eq!(parts.args.last(), ctx.task.as_ref());
        assert_eq!(parts.files.len(), 1);
    }
    ctx.resume = Some("--unsafe".into());
    assert!(adapter.launch(&ctx).await.is_err());
}

async fn receive(lines: &mut tokio::io::Lines<BufReader<DuplexStream>>) -> Value {
    let line = lines.next_line().await.unwrap().unwrap();
    serde_json::from_str(&line).unwrap()
}

fn server(args: &[String], cwd: &str, result: Value) -> ServerIo {
    assert_eq!(cwd, "/work dir");
    server_in(args, cwd, result)
}

fn server_in(args: &[String], cwd: &str, result: Value) -> ServerIo {
    static IDS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    assert_eq!(args[0], "app-server");
    let folder = cwd.to_owned();
    let (writer, reader) = tokio::io::duplex(4096);
    let (mut reply, output) = tokio::io::duplex(4096);
    tokio::spawn(async move {
        let mut lines = BufReader::new(reader).lines();
        let init = receive(&mut lines).await;
        assert_eq!(init["method"], "initialize");
        assert_eq!(init["params"]["capabilities"]["experimentalApi"], true);
        assert_eq!(lines.get_ref().buffer(), b"");
        reply
            .write_all(b"{\"id\":1,\"result\":{}}\n")
            .await
            .unwrap();
        assert_eq!(receive(&mut lines).await, json!({"method":"initialized"}));
        let request = receive(&mut lines).await;
        if request["method"] == "hooks/list" {
            assert_eq!(
                request,
                json!({"id":2,"method":"hooks/list","params":{"cwds":[folder]}})
            );
        } else {
            assert_eq!(request["method"], "thread/queue/add");
            assert_eq!(request["params"]["threadId"], ID);
            assert_eq!(
                request["params"]["input"],
                json!([{"type":"text","text":context().task.unwrap()}])
            );
            let uuid = request["params"]["clientUserMessageId"].as_str().unwrap();
            assert!(tauminus_agents::is_conversation_uuid(uuid));
            let mut ids = IDS.lock().unwrap();
            assert!(!ids.iter().any(|id| id == uuid));
            ids.push(uuid.to_owned());
        }
        let line = format!("{}\n", json!({"id":2,"result":result}));
        reply.write_all(line.as_bytes()).await.unwrap();
    });
    (Box::new(writer), Box::new(output))
}

const HOOKS: [&str; 4] = ["SessionStart", "UserPromptSubmit", "Stop", "Interrupt"];

fn commands(args: &[String]) -> Vec<String> {
    assert_eq!(args.len(), 8);
    args.as_chunks::<2>()
        .0
        .iter()
        .zip(HOOKS)
        .map(|(pair, name)| {
            assert_eq!(pair[0], "-c");
            let table: toml::Table = pair[1].parse().unwrap();
            let hook = &table["hooks"][name][0]["hooks"][0];
            assert_eq!(
                hook["timeout"].as_integer(),
                Some(if name == "Interrupt" { 3 } else { 5 })
            );
            let command = hook["command"].as_str().unwrap();
            #[cfg(unix)]
            assert_eq!(command, format!("'/a b/🐝'\\''s helper' hook codex {name}"));
            #[cfg(windows)]
            assert_eq!(command, format!("& '/a b/🐝''s helper' hook codex {name}"));
            command.to_owned()
        })
        .collect()
}

fn trust(args: &[String]) -> Value {
    let events = ["sessionStart", "userPromptSubmit", "stop", "interrupt"];
    let mut hooks: Vec<_> = commands(&args[1..])
        .into_iter()
        .enumerate()
        .map(|(i, cmd)| {
            json!({
                "source":"sessionFlags", "key":format!("k.{i}"), "currentHash":format!("hash{i}"),
                "command":cmd, "eventName":events[i], "handlerType":"command"
            })
        })
        .collect();
    hooks.push(
        json!({"source":"sessionFlags","key":"foreign","currentHash":"bad","command":"other"}),
    );
    hooks.push(
        json!({"source":"user","key":"user","currentHash":"bad","command":hooks[0]["command"]}),
    );
    json!({"data":[{"cwd":"/wrong","hooks":hooks},{"cwd":"/work dir","hooks":hooks}]})
}

#[tokio::test]
async fn codex_trusts_only_added_hooks_for_this_folder() {
    let codex = Codex::new(Arc::new(|_, _| {}), |args, cwd| {
        Ok(server(args, cwd, trust(args)))
    });
    let ctx = context();
    let parts = codex.launch(&ctx).await.unwrap();
    assert!(parts.task_in_args);
    assert!(parts.files.is_empty() && parts.env.is_empty());
    assert_eq!(parts.args.len(), 11);
    commands(&parts.args[..8]);
    assert_eq!(parts.args[8], "-c");
    let table: toml::Table = parts.args[9].parse().unwrap();
    let states = table["hooks"]["state"].as_table().unwrap();
    assert_eq!(states.len(), 4);
    for i in 0..4 {
        assert_eq!(
            states[&format!("k.{i}")]["trusted_hash"].as_str().unwrap(),
            format!("hash{i}")
        );
    }
    assert_eq!(parts.args.last(), ctx.task.as_ref());
    let missing = Codex::new(Arc::new(|_, _| {}), |args, cwd| {
        let mut result = trust(args);
        result["data"][1]["hooks"][0]["currentHash"] = Value::Null;
        Ok(server(args, cwd, result))
    });
    assert!(missing.launch(&ctx).await.unwrap_err().contains("hash"));
    for (field, value) in [("eventName", "stop"), ("handlerType", "prompt")] {
        let wrong = Codex::new(Arc::new(|_, _| {}), move |args, cwd| {
            let mut result = trust(args);
            result["data"][1]["hooks"][0][field] = json!(value);
            Ok(server(args, cwd, result))
        });
        assert!(wrong.launch(&ctx).await.is_err());
    }
}

#[tokio::test]
async fn codex_waits_for_the_prompt_and_checks_every_queue_receipt() {
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let codex = Codex::new(Arc::new(|_, _| {}), move |args, cwd| {
        let result = match calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed) {
            0 => trust(args),
            1 | 2 => json!({"queuedSubmission":{"id":"queued"}}),
            3 => json!({"queuedSubmission":{}}),
            4 => Value::Null,
            _ => return Err("server down".into()),
        };
        Ok(server(args, cwd, result))
    });
    let mut ctx = context();
    let task = ctx.task.take().unwrap();
    codex.launch(&ctx).await.unwrap();
    assert!(codex.deliver(&task).await.is_err());
    let start = hook("SessionStart", json!({"session_id":ID}));
    let r = codex.hook(&start, &ctx.intro, &[]).unwrap();
    assert_eq!(r.event, Some(AgentEvent::Started(ID.into())));
    assert_eq!(
        serde_json::from_str::<Value>(&r.stdout).unwrap()["hookSpecificOutput"]["additionalContext"],
        ctx.intro
    );
    assert_eq!(codex.deliver(&task).await, Ok(Delivery::Delivered));
    let compact = hook(
        "SessionStart",
        json!({"source":"compact","session_id":"ignored"}),
    );
    let again = codex.hook(&compact, &ctx.intro, &[]).unwrap();
    assert_eq!(again.event, None);
    assert_eq!(again.stdout, r.stdout);
    assert_eq!(codex.deliver(&task).await, Ok(Delivery::Delivered));
    for _ in 0..3 {
        assert!(codex.deliver(&task).await.is_err());
    }
    check_events(&codex);
}

#[tokio::test]
async fn codex_headless_keeps_the_prompt_last_and_output_readable() {
    let outside = std::env::temp_dir().join(format!("tauminus-{}", rand::random::<u64>()));
    std::fs::create_dir(&outside).unwrap();
    assert!(!outside.ancestors().any(|path| path.join(".git").exists()));
    for resume in [None, Some(ID.to_owned())] {
        let expected = outside.clone();
        let adapter = Codex::new(Arc::new(|_, _| {}), move |args, cwd| {
            assert_eq!(std::path::Path::new(cwd), expected);
            let mut hooks = trust(args);
            hooks["data"][1]["cwd"] = json!(cwd);
            Ok(server_in(args, cwd, hooks))
        });
        let mut ctx = context();
        ctx.folder = outside.to_str().unwrap().into();
        ctx.headless = true;
        ctx.resume = resume;
        let parts = adapter.launch(&ctx).await.unwrap();
        let args = parts.args;
        assert!(parts.task_in_args);
        assert_eq!(args[0], "exec");
        let at = if ctx.resume.is_some() {
            assert_eq!(args[1..3], ["resume", ID]);
            3
        } else {
            1
        };
        assert_eq!(args[at], "--skip-git-repo-check");
        let at = at + 1;
        commands(&args[at..at + 8]);
        assert!(args[at + 9].starts_with("hooks.state="));
        assert!(!args.iter().any(|s| s == "--json"));
        assert_eq!(args.last(), ctx.task.as_ref());
        assert_eq!(args.len(), at + 11);
        let mut command_line = vec!["node".to_owned(), "codex.js".to_owned()];
        command_line.extend(args);
        command_line.extend(["--color".into(), "never".into()]);
        command_line.extend(ctx.user_args);
        assert_eq!(
            &command_line[2 + at + 10..],
            [
                ctx.task.as_deref().unwrap(),
                "--color",
                "never",
                "--model",
                "custom",
                ""
            ]
        );
    }
    std::fs::remove_dir(outside).unwrap();
}

fn prompt(path: &std::path::Path, id: &str) -> Hook {
    hook(
        "UserPromptSubmit",
        json!({"session_id":ID,"turn_id":id,"transcript_path":path}),
    )
}

#[tokio::test]
async fn codex_follows_only_the_open_turn_once_even_if_the_hook_repeats() {
    use std::io::Write;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let adapter = Codex::new(
        Arc::new(move |event, turn| tx.send((event, turn.map(str::to_owned))).unwrap()),
        |_, _| unreachable!(),
    );
    let path = socket_path();
    let mut file = std::fs::File::create_new(&path).unwrap();
    let line = |id: &str| json!({"type":"event_msg","payload":{"type":"task_complete","turn_id":id,"error":{"message":id}}});
    writeln!(file, "{}", line("past")).unwrap();
    writeln!(
        file,
        "{}",
        json!({"type":"event_msg","payload":{"type":"task_complete","error":{"message":"no id"}}})
    )
    .unwrap();
    writeln!(file, "{}", line("fast")).unwrap();
    let first = prompt(&path, "fast");
    for _ in 0..2 {
        let r = adapter.hook(&first, "", &[]).unwrap();
        assert_eq!(r.turn.as_deref(), Some("fast"));
        assert_eq!(r.event, Some(AgentEvent::Working));
    }
    let failure = |id: &str| {
        Some((
            AgentEvent::Stopped(Reason::Error(id.into()), None),
            Some(id.to_owned()),
        ))
    };
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .unwrap(),
        failure("fast")
    );
    adapter.hook(&first, "", &[]).unwrap();
    adapter.hook(&prompt(&path, "closed"), "", &[]).unwrap();
    adapter
        .hook(&hook("Stop", json!({"turn_id":"closed"})), "", &[])
        .unwrap();
    writeln!(file, "{}", line("closed")).unwrap();
    adapter.hook(&prompt(&path, "next"), "", &[]).unwrap();
    adapter.hook(&prompt(&path, "closed"), "", &[]).unwrap();
    adapter
        .hook(&hook("Stop", json!({"turn_id":"closed"})), "", &[])
        .unwrap();
    write!(file, "{}", line("next")).unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(150), rx.recv())
            .await
            .is_err()
    );
    writeln!(file).unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .unwrap(),
        failure("next")
    );
    let missing = hook("UserPromptSubmit", json!({"transcript_path":path}));
    assert!(adapter.hook(&missing, "", &[]).unwrap().turn.is_none());
    adapter.hook(&prompt(&path, "dropped"), "", &[]).unwrap();
    drop(adapter);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap(),
        None
    );
    drop(file);
    std::fs::remove_file(path).unwrap();
}

#[path = "adapters/calls.rs"]
mod calls;

#[tokio::test]
async fn codex_resumes_at_a_complete_line_and_resets_on_truncation_or_path_change() {
    use std::io::Write;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let adapter = Codex::new(
        Arc::new(move |event, _| tx.send(event).unwrap()),
        |_, _| unreachable!(),
    );
    let path = socket_path();
    let other = socket_path();
    let failure = |id: &str, msg: &str| {
        format!(
            "{}\n",
            json!({"type":"event_msg","payload":{"type":"task_complete","turn_id":id,"error":{"message":msg}}})
        )
    };
    let mut file = std::fs::File::create_new(&path).unwrap();
    write!(file, "{}{}", failure("b", "stale"), failure("a", "first")).unwrap();
    for (id, expected) in [
        ("a", "first"),
        ("b", "second"),
        ("c", "short"),
        ("d", "moved"),
    ] {
        let mut current = &path;
        match id {
            "b" => write!(file, "{}", failure(id, expected)).unwrap(),
            "c" => std::fs::write(&path, failure(id, expected)).unwrap(),
            "d" => {
                current = &other;
                std::fs::write(
                    &other,
                    format!("{}{}\n", failure(id, expected), " ".repeat(256)),
                )
                .unwrap();
            }
            _ => {}
        }
        adapter.hook(&prompt(current, id), "", &[]).unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), rx.recv())
                .await
                .unwrap(),
            Some(AgentEvent::Stopped(Reason::Error(expected.into()), None))
        );
    }
    drop(file);
    std::fs::remove_file(path).unwrap();
    std::fs::remove_file(other).unwrap();
}

#[tokio::test]
async fn incomplete_claude_credentials_clear_a_previous_inbox() {
    let adapter = Claude::default();
    for missing in [
        "CLAUDE_CODE_MESSAGING_SOCKET",
        "CLAUDE_CODE_MESSAGING_TOKEN",
    ] {
        let mut start = hook("SessionStart", json!({"session_id":ID}));
        start
            .env
            .insert("CLAUDE_CODE_MESSAGING_SOCKET".into(), "uds:old".into());
        start
            .env
            .insert("CLAUDE_CODE_MESSAGING_TOKEN".into(), "old-token".into());
        adapter.hook(&start, "", &[]).unwrap();
        start.event = "UserPromptSubmit".into();
        start.env.remove(missing);
        adapter.hook(&start, "", &[]).unwrap();
        assert_eq!(
            adapter.deliver(&context().task.unwrap()).await.unwrap_err(),
            "Claude Code inbox is unavailable"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_transcript_fifo_never_holds_a_blocking_worker() {
    use std::os::unix::fs::OpenOptionsExt;
    let path = socket_path();
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    let adapter = Codex::new(Arc::new(|_, _| panic!()), |_, _| unreachable!());
    adapter.hook(&prompt(&path, "fifo"), "", &[]).unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    // A writer unblocks an erroneous blocking open before the test exits.
    let writer = std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&path);
    std::fs::remove_file(&path).unwrap();
    assert!(writer.is_err());
}

#[tokio::test(start_paused = true)]
async fn codex_idle_polling_backs_off_and_resets_on_partial_data() {
    use std::io::Write;
    use tokio::time::{Instant, sleep, timeout};
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let adapter = Codex::new(
        Arc::new(move |event, _| tx.send(event).unwrap()),
        |_, _| unreachable!(),
    );
    for partial in [false, true] {
        let path = socket_path();
        let mut file = std::fs::File::create_new(&path).unwrap();
        let id = if partial { "partial" } else { "complete" };
        let begin = Instant::now();
        adapter.hook(&prompt(&path, id), "", &[]).unwrap();
        sleep(Duration::from_millis(1000)).await;
        let line = json!({"type":"event_msg","payload":{
            "type":"task_complete","turn_id":id,"error":{"message":"ready"}
        }});
        write!(file, "{line}").unwrap();
        // Reads at 50, 150, 350, 750, then 1250 ms. Partial data resets the delay.
        if partial {
            sleep(Duration::from_millis(270)).await;
        }
        writeln!(file).unwrap();
        let event = timeout(Duration::from_millis(400), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            event,
            AgentEvent::Stopped(Reason::Error("ready".into()), None)
        );
        assert!((1200..1420).contains(&begin.elapsed().as_millis()));
        drop(file);
        std::fs::remove_file(path).unwrap();
    }
}
