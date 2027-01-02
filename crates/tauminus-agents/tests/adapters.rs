// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use serde_json::{Value, json};
use tauminus_agents::adapter::Claude;
use tauminus_app::ports::{AgentAdapter, LaunchCtx};
use tauminus_domain::{HostRef, SessionId};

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
    assert!(parts.env.is_empty());
    assert_eq!(parts.args.len(), 4);
    assert_eq!(parts.args[0], "--session-id");
    assert!(tauminus_agents::is_conversation_uuid(&parts.args[1]));
    assert_eq!(parts.args[2..], ["--settings", "claude.json"]);
    assert_eq!(parts.files.len(), 1);
    assert_eq!(parts.files[0].0, "claude.json");
    let file: Value = serde_json::from_slice(&parts.files[0].1).unwrap();
    let mut allow = Vec::new();
    for shell in if cfg!(windows) {
        &["Bash", "PowerShell"][..]
    } else {
        &["Bash"][..]
    } {
        for op in ["ls", "wait", "read", "guide"] {
            allow.push(format!("{shell}(tauminus {op} *)"));
        }
    }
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

use std::time::Duration;
use tauminus_app::ports::{Delivery, Hook};
use tauminus_domain::agent_call::{AgentEvent, Reason};

const ID: &str = "00000000-0000-4000-8000-000000000003";

fn hook(event: &str, payload: Value) -> Hook {
    Hook {
        event: event.into(),
        payload,
        env: Default::default(),
    }
}

fn socket_path() -> std::path::PathBuf {
    std::env::temp_dir().join(format!("tm-{:032x}", rand::random::<u128>()))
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
    let mut start = hook("SessionStart", json!({"session_id":ID}));
    for (source, token) in [("startup", "one"), ("compact", "two")] {
        let path = socket_path();
        let listener = UnixListener::bind(&path).unwrap();
        start.payload["source"] = json!(source);
        start.env.insert(
            "CLAUDE_CODE_MESSAGING_SOCKET".into(),
            format!("uds:{}", path.display()),
        );
        start
            .env
            .insert("CLAUDE_CODE_MESSAGING_TOKEN".into(), token.into());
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
        assert_eq!(adapter.deliver(&text).await, Ok(Delivery::Delivered));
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
                "<cross-session-message from-name=\"1234abcd\">\n{text}\n</cross-session-message>")}})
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
            assert!(reply.stdout.is_empty());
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
