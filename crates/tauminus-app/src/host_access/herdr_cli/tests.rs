// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The fixtures follow herdr-core v0.1.22's `OpenRPC` schema (`StatusResult`,
//! `ListResult`, `Terminal`), not a recorded run (ADR 0044, unverified item 3).

use super::*;

const STATUS: &str = r#"{"core":{"id":"core-1","name":"gpu"},"version":"0.1.22","pid":4242,"uptime_ms":90000,"holders":[],"live":2,"finished":0}"#;
const LIST: &str = r#"{"terminals":[{"address":"t1","state":"live","created_ms":1700000000123,"cwd":"/srv/train","labels":{"herdr.space":"s1"}},{"address":"t2","state":"finished","created_ms":1700000000456,"cwd":"/srv","labels":{}},{"address":"lab/t9","state":"live","created_ms":1,"cwd":"/","labels":{}}],"hidden_finished":0}"#;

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
fn a_rescan_reads_the_core_and_its_own_terminals() {
    let reply = parse(
        HerdrAction::Rescan,
        &output(&framed("herdr-core", &[(0, STATUS), (0, LIST)])),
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
    assert_eq!(rescan.status.version, "0.1.22");
    // The relayed terminal of another machine is not this core's.
    assert_eq!(
        rescan.terminals,
        vec![
            HerdrTerminal {
                id: RuntimeId::parse("t1").unwrap(),
                live: true,
                created_ms: Some(1_700_000_000_123),
            },
            HerdrTerminal {
                id: RuntimeId::parse("t2").unwrap(),
                live: false,
                created_ms: Some(1_700_000_000_456),
            },
        ]
    );
}

#[test]
fn status_and_start_read_one_answer_from_either_binary() {
    for action in [HerdrAction::Status, HerdrAction::Start] {
        for client in ["herdr-core", "hc"] {
            let reply = parse(action, &output(&framed(client, &[(0, STATUS)]))).unwrap();
            assert!(matches!(reply, HerdrReply::Status(s) if s.uptime_ms == 90_000));
        }
    }
}

#[test]
fn no_binary_is_not_installed_never_an_error() {
    assert!(matches!(
        parse(HerdrAction::Rescan, &output("#absent\n")),
        Err(HerdrError::NotInstalled)
    ));
}

#[test]
fn a_core_outside_the_range_needs_an_update_and_names_its_version() {
    let old = STATUS.replace("0.1.22", "0.1.20");
    let error = parse(HerdrAction::Status, &output(&framed("hc", &[(0, &old)]))).unwrap_err();
    assert!(
        matches!(&error, HerdrError::NeedsUpdate(v) if v == "0.1.20"),
        "{error}"
    );
}

#[test]
fn a_failed_command_gives_what_it_said() {
    let json = r#"{"error":{"kind":"io","message":"cannot reach the core","hint":"x"}}"#;
    let error = parse(HerdrAction::Status, &output(&framed("hc", &[(1, json)]))).unwrap_err();
    assert!(
        matches!(&error, HerdrError::Refused(m) if m == "cannot reach the core"),
        "{error}"
    );
    let text = "error: no terminal t7\nhint: pass an address like t7 or a name";
    let error = parse(HerdrAction::Status, &output(&framed("hc", &[(1, text)]))).unwrap_err();
    assert!(
        matches!(&error, HerdrError::Refused(m) if m == "no terminal t7"),
        "{error}"
    );
}

#[test]
fn output_that_is_not_exactly_framed_describes_nothing() {
    let good = framed("herdr-core", &[(0, STATUS), (0, LIST)]);
    let cases = [
        String::new(),
        "#absent\nmore\n".to_owned(),
        "#client other\n".to_owned(),
        framed("herdr-core", &[(0, STATUS)]),
        format!("{good}#out 0 2\n{{}}\n"),
        good.replace(
            &format!("#out 0 {}", LIST.len()),
            &format!("#out 0 {}", LIST.len() + 3),
        ),
        good.replace("#out 0 ", "#out 00 "),
        framed(
            "herdr-core",
            &[(0, STATUS), (0, &LIST.replace("\"t1\"", "\"t01\""))],
        ),
        framed(
            "herdr-core",
            &[(0, STATUS), (0, &LIST.replace("\"t2\"", "\"t1\""))],
        ),
        framed(
            "herdr-core",
            &[(0, &STATUS.replace("core-1", "core 1")), (0, LIST)],
        ),
        framed("herdr-core", &[(0, "{}"), (0, LIST)]),
    ];
    for text in cases {
        let error = parse(HerdrAction::Rescan, &output(&text)).unwrap_err();
        assert!(
            matches!(error, HerdrError::CheckFailed(_)),
            "{text}: {error}"
        );
    }
    let mut cut = output(&good);
    cut.truncated = true;
    assert!(parse(HerdrAction::Rescan, &cut).is_err());
    let mut failed = output(&good);
    failed.code = Some(2);
    assert!(parse(HerdrAction::Rescan, &failed).is_err());
}

#[test]
fn the_attach_command_takes_only_a_terminal_address() {
    let command = herdr_attach_command(&RuntimeId::parse("t12").unwrap()).unwrap();
    assert!(command.contains("attach"), "{command}");
    assert!(command.contains("t12"), "{command}");
    assert!(command.contains("'-u' 'HC_SOCKET'"), "{command}");
    for bad in ["$3", "t0", "t", "t1x"] {
        let id = RuntimeId::parse(bad).unwrap();
        assert!(herdr_attach_command(&id).is_err(), "{bad}");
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

    async fn run(dir: &std::path::Path, action: HerdrAction) -> ExecOutput {
        // The login shell's own wrapper is not here: the script runs as the
        // inner `sh -c` would.
        let out = tokio::process::Command::new("sh")
            .args(["-c", SCRIPT, "sh", action.word()])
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
  "--json ls") printf '%s\n' '{LIST}' ;;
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
        let reply = parse(HerdrAction::Rescan, &run(&dir, HerdrAction::Rescan).await).unwrap();
        assert!(matches!(reply, HerdrReply::Rescan(r) if r.terminals.len() == 2));
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "--json server status\n--json ls\n"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn hc_is_used_only_when_it_names_itself() {
        let dir = folder("hc");
        let log = dir.join("log");
        fake(&dir, "hc", &core(&log));
        let reply = parse(HerdrAction::Start, &run(&dir, HerdrAction::Start).await).unwrap();
        assert!(matches!(reply, HerdrReply::Status(_)));
        // Another program named hc is never run past its version.
        fake(
            &dir,
            "hc",
            &format!("echo \"$@\" >> {}; echo 'hc: a hash tool'", log.display()),
        );
        std::fs::write(&log, "").unwrap();
        assert!(matches!(
            parse(HerdrAction::Start, &run(&dir, HerdrAction::Start).await),
            Err(HerdrError::NotInstalled)
        ));
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "--version\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_failing_status_skips_the_listing_and_says_why() {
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
        let error = parse(HerdrAction::Rescan, &run(&dir, HerdrAction::Rescan).await).unwrap_err();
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
