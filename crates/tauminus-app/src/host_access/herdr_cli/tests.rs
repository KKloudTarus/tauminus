// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The fixtures follow herdr-core v0.1.22's `OpenRPC` schema (`StatusResult`,
//! `Terminal`) and `hc get` printing the whole `terminal.get` result, not a
//! recorded run (ADR 0044, unverified item 3).

use super::*;

const STATUS: &str = r#"{"core":{"id":"core-1","name":"gpu"},"version":"0.1.22","pid":4242,"uptime_ms":90000,"holders":[],"live":2,"finished":0}"#;
const GET: &str = r#"{"address":"t1","name":"train","labels":{"herdr.space":"s1"},"argv":["bash"],"cwd":"/srv/train","state":"live","created_ms":1700000000123,"screen":"$ ","cols":80,"rows":24}"#;

fn t1() -> HerdrAction {
    HerdrAction::Rescan(RuntimeId::parse("t1").unwrap())
}

fn framed(client: &str, blocks: &[(u8, &str)]) -> String {
    use std::fmt::Write as _;
    let mut out = format!("#client {client}\n");
    for (status, body) in blocks {
        let _ = writeln!(out, "#out {status} {}\n{body}", body.len());
    }
    out
}

fn output(stdout: &str) -> ExecOutput {
    ExecOutput {
        code: Some(0),
        post_pin_error: None,
        stdout: stdout.as_bytes().to_vec(),
        stderr: Vec::new(),
        truncated: false,
        stopped_at_cap: false,
    }
}

#[test]
fn a_rescan_reads_the_core_and_the_whole_record_of_its_terminal() {
    let reply = parse(
        &t1(),
        &output(&framed("herdr-core", &[(0, STATUS), (0, GET)])),
    )
    .unwrap();
    let HerdrReply::Rescan(rescan) = reply else {
        panic!("expected a rescan");
    };
    assert_eq!(
        rescan.status.instance,
        RuntimeInstance::herdr("core-1").unwrap()
    );
    assert_eq!(rescan.status.uptime_ms, 90_000);
    assert_eq!(rescan.status.pid, 4242);
    assert_eq!(rescan.status.version, "0.1.22");
    assert_eq!(
        rescan.terminal,
        Some(HerdrTerminal {
            id: RuntimeId::parse("t1").unwrap(),
            live: true,
            created_ms: 1_700_000_000_123,
            name: "train".into(),
            space: Some("s1".into()),
        })
    );
    let finished = GET.replace(r#""state":"live""#, r#""state":"finished""#);
    let reply = parse(
        &t1(),
        &output(&framed("hc", &[(0, STATUS), (0, &finished)])),
    )
    .unwrap();
    assert!(matches!(reply, HerdrReply::Rescan(r) if r.terminal.as_ref().is_some_and(|t| !t.live)));
}

#[test]
fn a_terminal_with_no_name_or_space_is_named_by_its_address() {
    let bare = r#"{"address":"t1b","state":"live","created_ms":5}"#;
    let t1b = HerdrAction::Rescan(RuntimeId::parse("t1b").unwrap());
    let reply = parse(&t1b, &output(&framed("hc", &[(0, STATUS), (0, bare)]))).unwrap();
    let HerdrReply::Rescan(rescan) = reply else {
        panic!("expected a rescan");
    };
    let terminal = rescan.terminal.unwrap();
    assert_eq!(terminal.name, "t1b");
    assert_eq!(terminal.space, None);
    // What the host names a terminal or a space is shown safely.
    let noisy = r#"{"address":"t1","state":"live","created_ms":5,"name":"a\u001b[31mb\nc","labels":{"herdr.space":"  "}}"#;
    let reply = parse(&t1(), &output(&framed("hc", &[(0, STATUS), (0, noisy)]))).unwrap();
    let HerdrReply::Rescan(rescan) = reply else {
        panic!("expected a rescan");
    };
    let terminal = rescan.terminal.unwrap();
    assert!(
        !terminal.name.chars().any(char::is_control),
        "{:?}",
        terminal.name
    );
    assert_eq!(terminal.space, None);
}

#[test]
fn a_terminal_the_core_does_not_have_is_read_with_the_core() {
    // The status is kept, so the check judges the core's id first.
    let missing = r#"{"error":{"kind":"not_found","message":"no terminal t1","hint":""}}"#;
    let reply = parse(
        &t1(),
        &output(&framed("herdr-core", &[(0, STATUS), (1, missing)])),
    )
    .unwrap();
    assert!(
        matches!(&reply, HerdrReply::Rescan(r) if r.terminal.is_none() && r.status.pid == 4242),
        "{reply:?}"
    );
    // Any other failure of `get` is what Herdr said.
    let other = r#"{"error":{"kind":"io","message":"the core went away"}}"#;
    let error = parse(
        &t1(),
        &output(&framed("herdr-core", &[(0, STATUS), (1, other)])),
    )
    .unwrap_err();
    assert!(
        matches!(&error, HerdrError::Refused(m) if m == "the core went away"),
        "{error}"
    );
}

#[test]
fn a_rescan_needs_a_terminal_address() {
    assert!(herdr_command(&t1()).is_ok());
    let t1b = HerdrAction::Rescan(RuntimeId::parse("t1b").unwrap());
    assert!(herdr_command(&t1b).is_ok());
    for bad in ["$3", "t0", "t1;x", "t1a"] {
        let action = HerdrAction::Rescan(RuntimeId::parse(bad).unwrap());
        assert!(herdr_command(&action).is_err(), "{bad}");
    }
}

#[test]
fn status_and_start_read_one_answer_from_either_binary() {
    for action in [HerdrAction::Status, HerdrAction::Start] {
        for client in ["herdr-core", "hc"] {
            let reply = parse(&action, &output(&framed(client, &[(0, STATUS)]))).unwrap();
            assert!(matches!(reply, HerdrReply::Status(s) if s.uptime_ms == 90_000));
        }
    }
}

#[test]
fn no_binary_is_not_installed_never_an_error() {
    assert!(matches!(
        parse(&t1(), &output("#absent\n")),
        Err(HerdrError::NotInstalled)
    ));
}

#[test]
fn a_core_outside_the_range_needs_an_update_and_names_its_version() {
    let old = STATUS.replace("0.1.22", "0.1.20");
    let error = parse(&HerdrAction::Status, &output(&framed("hc", &[(0, &old)]))).unwrap_err();
    assert!(
        matches!(&error, HerdrError::NeedsUpdate(v) if v == "0.1.20"),
        "{error}"
    );
}

#[test]
fn a_failed_command_gives_what_it_said() {
    let json = r#"{"error":{"kind":"io","message":"cannot reach the core","hint":"x"}}"#;
    let error = parse(&HerdrAction::Status, &output(&framed("hc", &[(1, json)]))).unwrap_err();
    assert!(
        matches!(&error, HerdrError::Refused(m) if m == "cannot reach the core"),
        "{error}"
    );
    let text = "error: no terminal t7\nhint: pass an address like t7 or a name";
    let error = parse(&HerdrAction::Status, &output(&framed("hc", &[(1, text)]))).unwrap_err();
    assert!(
        matches!(&error, HerdrError::Refused(m) if m == "no terminal t7"),
        "{error}"
    );
}

#[test]
fn output_that_is_not_exactly_framed_describes_nothing() {
    let good = framed("herdr-core", &[(0, STATUS), (0, GET)]);
    let status_only = framed("herdr-core", &[(0, STATUS)]);
    let cases = [
        String::new(),
        "#absent\nmore\n".to_owned(),
        "#client other\n".to_owned(),
        status_only.clone(),
        format!("{good}#out 0 2\n{{}}\n"),
        good.replace(
            &format!("#out 0 {}", GET.len()),
            &format!("#out 0 {}", GET.len() + 3),
        ),
        good.replace("#out 0 ", "#out 00 "),
        // A length past the end, up to the largest number, reads nothing.
        format!("{status_only}#out 0 {}\n{{}}\n", usize::MAX),
        format!("{status_only}#out 0 {}\n", usize::MAX - 1),
        format!("{status_only}#out 0 18446744073709551616\n{{}}\n"),
        // Another address than the one asked for.
        framed(
            "herdr-core",
            &[(0, STATUS), (0, &GET.replace("\"t1\"", "\"t2\""))],
        ),
        // A short `ls` row has no creation time.
        framed(
            "herdr-core",
            &[
                (0, STATUS),
                (0, r#"{"address":"t1","state":"live","cwd":"/"}"#),
            ],
        ),
        framed(
            "herdr-core",
            &[(0, &STATUS.replace("core-1", "core 1")), (0, GET)],
        ),
        framed("herdr-core", &[(0, "{}"), (0, GET)]),
    ];
    for text in cases {
        let error = parse(&t1(), &output(&text)).unwrap_err();
        assert!(
            matches!(error, HerdrError::CheckFailed(_)),
            "{text}: {error}"
        );
    }
    let mut cut = output(&good);
    cut.truncated = true;
    assert!(parse(&t1(), &cut).is_err());
    let mut failed = output(&good);
    failed.code = Some(2);
    assert!(parse(&t1(), &failed).is_err());
}

#[test]
fn the_attach_command_takes_only_a_terminal_address() {
    let command = herdr_attach_command(&RuntimeId::parse("t12").unwrap()).unwrap();
    assert!(command.contains("attach"), "{command}");
    assert!(command.contains("t12"), "{command}");
    assert!(command.contains("'-u' 'HC_SOCKET'"), "{command}");
    for bad in ["$3", "t0", "t", "t1a"] {
        let id = RuntimeId::parse(bad).unwrap();
        assert!(herdr_attach_command(&id).is_err(), "{bad}");
    }
}

#[test]
fn the_gate_is_read_once_whole_after_what_a_login_printed() {
    let frame = format!("#gate 0 {}\n{STATUS}\n", STATUS.len());
    let held = format!("Last login: today\r\n{frame}\x1b[?10");
    let Some(Ok((status, end))) = read_gate(held.as_bytes()) else {
        panic!("a whole gate");
    };
    assert_eq!(status.instance.as_str(), "herdr:core-1");
    assert_eq!(status.pid, 4242);
    assert_eq!(&held.as_bytes()[end..], b"\x1b[?10");
    // Not whole yet: nothing is judged.
    for cut in [3, 10, frame.len() - 1] {
        assert!(read_gate(&frame.as_bytes()[..cut]).is_none(), "{cut}");
    }
    assert!(read_gate(b"motd only\r\n").is_none());
    // A terminal that kept newline translation.
    let crlf = format!("#gate 0 {}\r\n{STATUS}\r\nafter", STATUS.len());
    let Some(Ok((_, end))) = read_gate(crlf.as_bytes()) else {
        panic!("a whole gate");
    };
    assert_eq!(&crlf.as_bytes()[end..], b"after");
    // What Herdr said, and frames that are not exactly so.
    let refused = r#"{"error":{"message":"socket refused"}}"#;
    let failed = format!("#gate 4 {}\n{refused}\n", refused.len());
    assert!(matches!(
        read_gate(failed.as_bytes()),
        Some(Err(HerdrError::Refused(m))) if m == "socket refused"
    ));
    for bad in [
        "#gate 0\n".to_owned(),
        "#gate x 2\n{}\n".to_owned(),
        "#gate 0 02\n{}\n".to_owned(),
        format!("#gate 0 {}\n{STATUS}x", STATUS.len()),
        "#gate 0 2\n{}\n".to_owned(),
    ] {
        assert!(matches!(read_gate(bad.as_bytes()), Some(Err(_))), "{bad:?}");
    }
}

/// Runs the real script with fake binaries on `PATH`, as a host would.
#[cfg(unix)]
mod wire {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn fake(dir: &std::path::Path, name: &str, body: &str) {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    async fn run(dir: &std::path::Path, action: &HerdrAction) -> ExecOutput {
        // The login shell's own wrapper is not here: the script runs as the
        // inner `sh -c` would.
        let out = tokio::process::Command::new("sh")
            .args(["-c", SCRIPT, "sh"])
            .args(action.words())
            .env("PATH", format!("{}:/usr/bin:/bin", dir.display()))
            .env("LC_ALL", "C")
            .output()
            .await
            .unwrap();
        ExecOutput {
            code: out.status.code(),
            post_pin_error: None,
            stdout: out.stdout,
            stderr: out.stderr,
            truncated: false,
            stopped_at_cap: false,
        }
    }

    fn folder(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("tauminus-herdr-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn core(log: &std::path::Path) -> String {
        format!(
            r#"echo "$@" >> {log}
case "$*" in
  "--json server status"|"--json server start") printf '%s\n' '{STATUS}' ;;
  "--json get t1") printf '%s\n' '{GET}' ;;
  "--json get t2") echo '{{"error":{{"kind":"not_found","message":"no terminal t2"}}}}' >&2; exit 1 ;;
  "--version") echo "hc 0.1.22" ;;
  *) echo "error: unknown" >&2; exit 3 ;;
esac"#,
            log = log.display()
        )
    }

    #[tokio::test]
    async fn herdr_core_is_used_first_and_a_rescan_is_one_call() {
        let dir = folder("first");
        let log = dir.join("log");
        fake(&dir, "herdr-core", &core(&log));
        fake(&dir, "hc", "echo hc ran >> /dev/null; exit 9");
        let reply = parse(&t1(), &run(&dir, &t1()).await).unwrap();
        assert!(matches!(
            reply,
            HerdrReply::Rescan(r) if r.terminal.as_ref().is_some_and(|t| t.created_ms == 1_700_000_000_123)
        ));
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "--json server status\n--json get t1\n"
        );
        // A terminal the core does not have: its JSON error on stderr says so.
        let t2 = HerdrAction::Rescan(RuntimeId::parse("t2").unwrap());
        assert!(matches!(
            parse(&t2, &run(&dir, &t2).await),
            Ok(HerdrReply::Rescan(r)) if r.terminal.is_none()
        ));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn hc_is_used_only_when_it_names_itself() {
        let dir = folder("hc");
        let log = dir.join("log");
        fake(&dir, "hc", &core(&log));
        let reply = parse(&HerdrAction::Start, &run(&dir, &HerdrAction::Start).await).unwrap();
        assert!(matches!(reply, HerdrReply::Status(_)));
        // Another program named hc is never run past its version.
        fake(
            &dir,
            "hc",
            &format!("echo \"$@\" >> {}; echo 'hc: a hash tool'", log.display()),
        );
        std::fs::write(&log, "").unwrap();
        assert!(matches!(
            parse(&HerdrAction::Start, &run(&dir, &HerdrAction::Start).await),
            Err(HerdrError::NotInstalled)
        ));
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "--version\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The host's folders for an attach, all under `dir`.
    fn homes(dir: &std::path::Path) -> [(&'static str, String); 4] {
        let at = |p: &str| dir.join(p).display().to_string();
        [
            ("HOME", at("home")),
            ("XDG_RUNTIME_DIR", at("run")),
            ("XDG_CONFIG_HOME", at("config")),
            ("XDG_STATE_HOME", at("state")),
        ]
    }

    /// A core's socket at `path`, listening while the result lives.
    fn listen(path: &std::path::Path) -> std::os::unix::net::UnixListener {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::os::unix::net::UnixListener::bind(path).unwrap()
    }

    fn write_config(dir: &std::path::Path, text: &str) {
        let folder = dir.join("config/herdr-core");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("config.toml"), text).unwrap();
    }

    /// A fake `herdr-core` that logs each call with the socket it was
    /// pinned to, and runs `on_status` as it answers `server status`.
    fn gate_core(dir: &std::path::Path, log: &std::path::Path, on_status: &str) {
        fake(
            dir,
            "herdr-core",
            &format!(
                r#"echo "$* $HC_SOCKET" >> {log}
case "$*" in
  "--json server status") {on_status} printf '%s\n' '{STATUS}' ;;
  "attach t1") echo attached ;;
  *) exit 3 ;;
esac"#,
                log = log.display()
            ),
        );
    }

    /// Runs the attach's PTY command with `line` as its input, without a
    /// terminal, as the inner `sh -c` would.
    async fn run_attach(dir: &std::path::Path, line: &[u8]) -> Vec<u8> {
        use tokio::io::AsyncWriteExt as _;
        let mut child = tokio::process::Command::new("sh")
            .args(["-c", ATTACH_SCRIPT, "sh", "t1"])
            .env("PATH", format!("{}:/usr/bin:/bin", dir.display()))
            .envs(homes(dir))
            .env_remove("HC_SOCKET")
            .env_remove("HC_SESSION")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(line).await.unwrap();
        drop(stdin);
        child.wait_with_output().await.unwrap().stdout
    }

    fn logged(log: &std::path::Path) -> String {
        std::fs::read_to_string(log).unwrap_or_default()
    }

    #[tokio::test]
    async fn the_attach_runs_the_client_only_once_the_gate_is_let_through() {
        let dir = folder("gate");
        let log = dir.join("log");
        gate_core(&dir, &log, "");
        let socket = dir.join("run/herdr-core/default.sock");
        let _core = listen(&socket);
        let out = run_attach(&dir, GATE_GO).await;
        let Some(Ok((status, end))) = read_gate(&out) else {
            panic!("a gate in {:?}", String::from_utf8_lossy(&out));
        };
        assert_eq!(status.pid, 4242);
        assert_eq!(&out[end..], b"attached\n");
        // Both on the socket herdr-core would pick.
        let socket = socket.display();
        assert_eq!(
            logged(&log),
            format!("--json server status {socket}\nattach t1 {socket}\n")
        );
        // The frame starts on a line of its own, after a banner the login
        // printed without a newline.
        let shown = [b"Welcome to db".as_slice(), &out].concat();
        assert!(matches!(read_gate(&shown), Some(Ok((s, _))) if s.pid == 4242));
        // Any other line, or none, runs no client.
        for line in [b"no\n".as_slice(), b""] {
            std::fs::write(&log, "").unwrap();
            let out = run_attach(&dir, line).await;
            assert!(matches!(read_gate(&out), Some(Ok((_, end))) if end == out.len()));
            assert_eq!(logged(&log), format!("--json server status {socket}\n"));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn the_client_keeps_the_socket_the_gate_read_when_the_config_changes_between() {
        let dir = folder("pin");
        let log = dir.join("log");
        let (a, b) = (dir.join("a.sock"), dir.join("b.sock"));
        let (_a, _b) = (listen(&a), listen(&b));
        let config = dir.join("config/herdr-core/config.toml");
        // The config moves to core B right after the gate read core A.
        gate_core(
            &dir,
            &log,
            &format!(
                r#"printf 'socket = "%s"\n' '{}' > '{}';"#,
                b.display(),
                config.display()
            ),
        );
        write_config(&dir, &format!("socket = \"{}\"\n", a.display()));
        let out = run_attach(&dir, GATE_GO).await;
        assert!(
            out.ends_with(b"attached\n"),
            "{}",
            String::from_utf8_lossy(&out)
        );
        let a = a.display();
        assert_eq!(
            logged(&log),
            format!("--json server status {a}\nattach t1 {a}\n"),
            "the client went where the gate looked"
        );
        // The next attach reads the config as it is now, for both.
        std::fs::write(&log, "").unwrap();
        run_attach(&dir, GATE_GO).await;
        let b = b.display();
        assert_eq!(
            logged(&log),
            format!("--json server status {b}\nattach t1 {b}\n")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_socket_in_the_config_is_read_as_herdr_core_reads_it() {
        let dir = folder("config");
        let log = dir.join("log");
        gate_core(&dir, &log, "");
        let mine = dir.join("mine.sock");
        let default = dir.join("run/herdr-core/default.sock");
        let (_mine, _default) = (listen(&mine), listen(&default));
        let cases = [
            (format!("socket = '{}' # mine\n", mine.display()), &mine),
            (format!("  socket=\"{}\"\r\n", mine.display()), &mine),
            // A key of a table is not the top-level socket.
            (
                format!("[machine]\nsocket = \"{}\"\n", mine.display()),
                &default,
            ),
            ("timeout = 30\n".to_owned(), &default),
        ];
        for (text, socket) in cases {
            write_config(&dir, &text);
            std::fs::write(&log, "").unwrap();
            let out = run_attach(&dir, GATE_GO).await;
            assert!(out.ends_with(b"attached\n"), "{text:?}");
            let socket = socket.display();
            assert_eq!(
                logged(&log),
                format!("--json server status {socket}\nattach t1 {socket}\n"),
                "{text:?}"
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_socket_the_gate_cannot_read_or_find_refuses_and_runs_no_herdr_command() {
        let dir = folder("refuse");
        let log = dir.join("log");
        gate_core(&dir, &log, "");
        let unplain = "the socket in the Herdr config is not a plain string";
        let absent = "no Herdr core listens at its socket";
        let cases = [
            (r#"socket = "a\"b""#.to_owned(), unplain),
            (r#"socket = """/x.sock""""#.to_owned(), unplain),
            ("\"socket\" = \"/x.sock\"".to_owned(), unplain),
            (
                format!("socket = \"{}\"", dir.join("none.sock").display()),
                absent,
            ),
            // No config, and no core at the default socket.
            (String::new(), absent),
        ];
        for (text, message) in cases {
            write_config(&dir, &text);
            let out = run_attach(&dir, GATE_GO).await;
            assert!(
                matches!(read_gate(&out), Some(Err(HerdrError::Refused(m))) if m == message),
                "{text:?}: {:?}",
                String::from_utf8_lossy(&out)
            );
            assert_eq!(logged(&log), "", "{text:?}: no Herdr command ran");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_failing_status_skips_the_terminal_and_says_why() {
        let dir = folder("fail");
        let log = dir.join("log");
        fake(
            &dir,
            "herdr-core",
            &format!(
                "echo \"$@\" >> {}; echo '{{\"error\":{{\"message\":\"socket refused\"}}}}' >&2; exit 4",
                log.display()
            ),
        );
        let error = parse(&t1(), &run(&dir, &t1()).await).unwrap_err();
        assert!(
            matches!(&error, HerdrError::Refused(m) if m == "socket refused"),
            "{error}"
        );
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "--json server status\n"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
