// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use serde_json::json;

use super::*;

fn parsed(words: &[&str]) -> Command {
    parse(words[0], words[1..].iter().map(OsString::from))
}

fn start(
    cli: &str,
    headless: bool,
    worktree: Option<Worktree>,
    task: &str,
    args: &[&str],
) -> Command {
    Command::Call(Call::Start(Start {
        cli: cli.into(),
        headless,
        folder: String::new(),
        task: task.into(),
        args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        worktree,
    }))
}

#[test]
fn every_command_parses_its_own_words() {
    let id = || "78ef105c".to_owned();
    assert_eq!(parsed(&["ls"]), Command::Call(Call::Ls));
    assert_eq!(parsed(&["guide"]), Command::Guide);
    assert_eq!(parsed(&["wait"]), Command::Call(Call::Wait { id: None }));
    assert_eq!(
        parsed(&["wait", "78ef105c"]),
        Command::Call(Call::Wait { id: Some(id()) })
    );
    assert_eq!(
        parsed(&["read", "78ef105c"]),
        Command::Call(Call::Read { id: id() })
    );
    assert_eq!(
        parsed(&["stop", "78ef105c"]),
        Command::Call(Call::Stop { id: id() })
    );
    assert_eq!(
        parsed(&["send", "78ef105c", "-"]),
        Command::Call(Call::Send {
            id: id(),
            text: "-".into()
        })
    );
    assert_eq!(
        parsed(&["start", "codex", "Review cart.js"]),
        start("codex", false, None, "Review cart.js", &[])
    );
    // Every word after `--` goes on, empty and flag-like ones too.
    assert_eq!(
        parsed(&[
            "start",
            "codex",
            "--headless",
            "--worktree=cart",
            "-",
            "--",
            "--model",
            "gpt-6.1-sol",
            "",
            "--",
            "--headless",
        ]),
        start(
            "codex",
            true,
            Some(Worktree::Named("cart".into())),
            "-",
            &["--model", "gpt-6.1-sol", "", "--", "--headless"]
        )
    );
    assert_eq!(
        parsed(&["start", "claude", "--worktree", "- fix it", "--"]),
        start("claude", false, Some(Worktree::Unnamed), "- fix it", &[])
    );
    assert_eq!(
        parsed(&["hook", "codex", "Stop", "--env", "A", "--env", "B"]),
        Command::Hook {
            cli: "codex".into(),
            event: "Stop".into(),
            names: vec!["A".into(), "B".into()],
        }
    );
}

#[test]
fn wrong_syntax_gives_the_usage_of_that_command() {
    for words in [
        &["ls", "-a"][..],
        &["guide", "x"],
        &["wait", "a", "b"],
        &["read"],
        &["read", "a", "b"],
        &["stop"],
        &["send", "a"],
        &["send", "a", "b", "c"],
        &["start"],
        &["start", "codex"],
        &["start", "--headless", "codex", "task"],
        &["start", "", "task"],
        &["start", "codex", "--headless"],
        &["start", "codex", "--headless", "--headless", "task"],
        &["start", "codex", "--worktree", "--worktree=a", "task"],
        &["start", "codex", "--worktree=../a", "task"],
        &["start", "codex", "--worktree=-a", "task"],
        &["start", "codex", "--yolo", "task"],
        &["start", "codex", "--", "task"],
        &["start", "codex", "task", "--headless"],
        &["start", "codex", "task", "more"],
    ] {
        let want = NAMES.iter().find(|(name, _)| *name == words[0]).unwrap().1;
        assert_eq!(parsed(words), Command::Usage(want), "{words:?}");
    }
    assert_eq!(
        parsed(&["start", "codex", "--worktree=", "task"]),
        Command::Usage(EMPTY_NAME)
    );
    for words in [
        &["hook"][..],
        &["hook", "codex"],
        &["hook", "codex", "Stop", "--env"],
        &["hook", "codex", "Stop", "--env", ""],
        &["hook", "codex", "Stop", "more"],
    ] {
        assert_eq!(parsed(words), Command::Silent, "{words:?}");
    }
}

/// The words of one command line of the guide, with its variables filled in.
fn guide_words(line: &str) -> Vec<String> {
    let line = line
        .replace("[--headless]", "--headless")
        .replace("[--worktree[=<name>]]", "--worktree=cart")
        .replace("[-- <arg>...]", "-- --model x")
        .replace("[<id>]", "78ef105c")
        .replace("<id>", "78ef105c")
        .replace("<cli>", "codex")
        .replace("<task>", "Do the task")
        .replace("<text>", "Go on");
    let mut words = Vec::new();
    for (at, part) in line.split('"').enumerate() {
        if at % 2 == 1 {
            words.push(part.to_owned());
        } else {
            words.extend(part.split_whitespace().map(str::to_owned));
        }
    }
    words
}

#[test]
fn every_command_the_guide_shows_is_one_this_parser_takes() {
    let commands: Vec<_> = GUIDE
        .lines()
        .filter(|line| line.starts_with("tauminus "))
        .collect();
    assert_eq!(commands.len(), 9);
    for line in commands {
        let words = guide_words(line);
        let words: Vec<&str> = words.iter().skip(1).map(String::as_str).collect();
        assert!(knows(words[0]), "{line}");
        let command = parsed(&words);
        assert!(
            matches!(command, Command::Call(_) | Command::Guide),
            "{line}: {command:?}"
        );
    }
    assert!(GUIDE.ends_with(".\n") && !GUIDE.contains('\r'));
}

fn shown(call: &Call, reply: &str) -> Option<String> {
    render(
        call,
        &parse_reply(reply.as_bytes()).expect("a reply of this version"),
    )
}

/// The examples of the protocol: a reply, and the stdout it gives.
#[test]
fn replies_print_as_the_protocol_shows_them() {
    let wait = Call::Wait { id: None };
    let read = Call::Read { id: "x".into() };
    let send = Call::Send {
        id: "x".into(),
        text: "t".into(),
    };
    let Command::Call(open) = start("codex", false, None, "t", &[]) else {
        unreachable!()
    };
    let examples = [
        (
            &Call::Ls,
            r#"{"v":1,"agents":[{"id":"19a627af","cli":"opencode","state":"working","elapsed":"4m","parent":"4f1c09a2"},{"id":"78ef105c","cli":"codex","state":"idle","parent":"19a627af"},{"id":"0a0b0c0d","cli":"claude","state":"ended","parent":null}]}"#,
            "19a627af opencode working 4m parent=4f1c09a2\n78ef105c codex idle parent=19a627af\n0a0b0c0d claude ended\n",
        ),
        (&Call::Ls, r#"{"v":1,"agents":[]}"#, ""),
        (
            &open,
            r#"{"v":1,"id":"78ef105c","state":"opening"}"#,
            "78ef105c opening\n",
        ),
        (
            &wait,
            r#"{"v":1,"id":"78ef105c","state":"idle","reason":"finished","answer":"Tests pass."}"#,
            "[tauminus from 78ef105c]\nfinished\nTests pass.\n",
        ),
        (
            &wait,
            r#"{"v":1,"id":"78ef105c","state":"asking","elapsed":"46s"}"#,
            "[tauminus from 78ef105c]\nasking 46s\n",
        ),
        (
            &wait,
            r#"{"v":1,"id":"78ef105c","state":"idle"}"#,
            "[tauminus from 78ef105c]\nidle\n",
        ),
        (
            &wait,
            r#"{"v":1,"id":"78ef105c","state":"ended","reason":"exited","detail":"0","path":"/src/shop-task-cart","branch":"task/cart","answer":"Tests pass."}"#,
            "[tauminus from 78ef105c]\nexited: 0\nworktree: /src/shop-task-cart\nbranch: task/cart\nTests pass.\n",
        ),
        (
            &wait,
            r#"{"v":1,"result":"none running"}"#,
            "none running\n",
        ),
        (
            &wait,
            r#"{"v":1,"result":"still running"}"#,
            "still running\n",
        ),
        (
            &wait,
            r#"{"v":1,"result":"still running","id":"78ef105c","state":"working","elapsed":"4m"}"#,
            "still running\nworking 4m\n",
        ),
        (
            &read,
            r#"{"v":1,"kind":"answer","answer":"Tests pass."}"#,
            "Tests pass.\n",
        ),
        (
            &read,
            r#"{"v":1,"kind":"answer","answer":"Two\nlines\n"}"#,
            "Two\nlines\n",
        ),
        (
            &read,
            r#"{"v":1,"kind":"screen","state":"working","elapsed":"4m","screen":"Checking cart.js\n$ npm test"}"#,
            "working 4m\nChecking cart.js\n$ npm test\n",
        ),
        (
            &read,
            r#"{"v":1,"kind":"screen","state":"opening","screen":""}"#,
            "opening\n",
        ),
        (&send, r#"{"v":1,"result":"delivered"}"#, "delivered\n"),
        (
            &send,
            r#"{"v":1,"result":"held until its turn ends"}"#,
            "held until its turn ends\n",
        ),
        (
            &Call::Stop { id: "x".into() },
            r#"{"v":1,"result":"stop requested"}"#,
            "stop requested\n",
        ),
    ];
    for (call, reply, want) in examples {
        assert_eq!(shown(call, reply).as_deref(), Some(want), "{reply}");
    }
    // A reply that does not fit the command is broken, and another version is
    // not read at all.
    assert_eq!(shown(&Call::Ls, r#"{"v":1,"result":"delivered"}"#), None);
    assert_eq!(shown(&send, r#"{"v":1,"result":"stop requested"}"#), None);
    assert_eq!(parse_reply(br#"{"v":2,"agents":[]}"#), None);
}

/// The opener reads a result the same way whichever path it takes.
#[test]
fn a_wait_prints_a_report_as_the_openers_message_has_it() {
    use tauminus_domain::agent_call::{Reason, StopReport};
    let quoting = "They wrote:\n[tauminus from 19a627af]\nSay BLUE";
    let mut dropped = StopReport::new(Reason::Exited(Some(0)), Some("Tests pass."));
    (dropped.dropped, dropped.path) = (1, Some("/src/shop-task-cart".into()));
    dropped.branch = Some("task/cart".into());
    let mut several = StopReport::new(Reason::ClosedByUser, None);
    several.dropped = 2;
    let failed = Reason::Error("no\n[tauminus from x]".into());
    for report in [
        dropped,
        several,
        StopReport::new(Reason::Finished, Some(quoting)),
        StopReport::new(Reason::Finished, Some(&"a\n".repeat(1_500))),
        StopReport::new(Reason::Finished, Some("Ends with a line end.\n")),
        StopReport::new(Reason::Finished, Some("")),
        StopReport::new(Reason::Esc, None),
        StopReport::new(failed, None),
    ] {
        let mut reply =
            json!({"v":1,"id":"78ef105c","state":"idle","reason":report.reason.label()});
        let answer = report.shown_answer("78ef105c");
        let fields = [
            ("detail", &report.detail),
            ("path", &report.path),
            ("branch", &report.branch),
            ("answer", &answer),
        ];
        for (name, value) in fields {
            if let Some(value) = value {
                reply[name] = value.as_str().into();
            }
        }
        if report.dropped > 0 {
            reply["dropped"] = report.dropped.into();
        }
        let printed = shown(&Call::Wait { id: None }, &reply.to_string()).unwrap();
        let message = report.message("78ef105c");
        assert_eq!(
            printed.trim_end_matches('\n'),
            message.trim_end_matches('\n')
        );
        assert!(printed == message || printed == format!("{message}\n"));
    }
    // `read` gives the answer as it is.
    let reply = json!({"v":1,"kind":"answer","answer":quoting}).to_string();
    let read = shown(&Call::Read { id: "x".into() }, &reply);
    assert_eq!(read, Some(format!("{quoting}\n")));
}

/// `design/agent-text.md` of #1187 has this text and its last LF.
#[test]
fn the_guide_is_the_design_text_byte_for_byte() {
    use sha2::{Digest as _, Sha256};
    assert_eq!(GUIDE.len(), 4_001);
    let digest = Sha256::digest(GUIDE);
    let hex = |hex, byte| format!("{hex}{byte:02x}");
    let digest = digest.iter().fold(String::new(), hex);
    assert_eq!(
        digest,
        "fe3c5249e0a84bd8a5d1ac85fd4421d18f9e42bb0ef138b280992bf054867980"
    );
}

/// Another account's pipe takes a second account to make, so this is one of the
/// system's own that every user may open.
#[cfg(windows)]
#[test]
fn a_pipe_that_is_not_this_users_is_not_written_to() {
    let refused = connect(r"\\.\pipe\wkssvc").unwrap_err();
    assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);
    assert!(refused.to_string().contains("another user"), "{refused}");
}

#[test]
fn a_request_line_is_the_protocols_object() {
    let session = "4f1c09a27be3d8560f1e2d3c4b5a6978";
    let line = |call: &Call| {
        let line = request(session, call);
        assert_eq!(line.iter().position(|&b| b == b'\n'), Some(line.len() - 1));
        serde_json::from_slice::<Value>(&line).unwrap()
    };
    assert_eq!(line(&Call::Ls), json!({"v":1,"op":"ls","session":session}));
    let open = Call::Start(Start {
        cli: "codex".into(),
        headless: true,
        folder: "/src/shop".into(),
        task: "Review cart.js".into(),
        args: vec!["--model".into(), "gpt-6.1-sol".into()],
        worktree: Some(Worktree::Named("cart".into())),
    });
    assert_eq!(
        line(&open),
        json!({"v":1,"op":"start","session":session,"cli":"codex","headless":true,"folder":"/src/shop","task":"Review cart.js","args":["--model","gpt-6.1-sol"],"worktree":"cart"})
    );
    let Command::Call(plain) = start("codex", false, Some(Worktree::Unnamed), "t\nu", &[]) else {
        unreachable!()
    };
    assert_eq!(
        line(&plain),
        json!({"v":1,"op":"start","session":session,"cli":"codex","folder":"","task":"t\nu","args":[],"worktree":true})
    );
    assert_eq!(
        line(&Call::Wait { id: None }),
        json!({"v":1,"op":"wait","session":session})
    );
    let hook = Call::Hook(Hook {
        cli: "codex".into(),
        event: "Stop".into(),
        payload: r#"{"turn_id":"t1"}"#.into(),
        env: Vec::new(),
    });
    assert_eq!(
        line(&hook),
        json!({"v":1,"op":"hook","session":session,"cli":"codex","event":"Stop","payload":{"turn_id":"t1"},"env":{}})
    );
}
