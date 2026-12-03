// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::ports::{ExecError, ExecOutput};
use std::collections::VecDeque;
use std::sync::Mutex;

#[derive(Default)]
struct Memory(Mutex<HostInventory>);
impl InventoryStore for Memory {
    fn get<'a>(&'a self, _: &'a HostRef) -> BoxFuture<'a, Result<HostInventory, StateError>> {
        Box::pin(async { Ok(self.0.lock().unwrap().clone()) })
    }
    fn put<'a>(
        &'a self,
        _: &'a HostRef,
        inventory: &'a HostInventory,
        _: i64,
    ) -> BoxFuture<'a, Result<(), StateError>> {
        Box::pin(async move {
            *self.0.lock().unwrap() = inventory.clone();
            Ok(())
        })
    }
}
struct Fake {
    responses: Mutex<VecDeque<Result<ExecOutput, ExecError>>>,
    requests: Mutex<Vec<ExecRequest>>,
}
impl HostExec for Fake {
    fn run<'a>(
        &'a self,
        _: &'a HostRef,
        request: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecOutput, ExecError>> {
        self.requests.lock().unwrap().push(request);
        let result = self.responses.lock().unwrap().pop_front().unwrap();
        Box::pin(async move { result })
    }
}
#[expect(
    clippy::unnecessary_wraps,
    reason = "successful fake port response in a queue also containing failures"
)]
fn output(text: &str) -> Result<ExecOutput, ExecError> {
    Ok(ExecOutput {
        code: Some(0),
        stdout: text.as_bytes().to_vec(),
        truncated: false,
    })
}
fn setup(responses: Vec<Result<ExecOutput, ExecError>>) -> (Preflight, Arc<Fake>) {
    let fake = Arc::new(Fake {
        responses: Mutex::new(responses.into()),
        requests: Mutex::new(Vec::new()),
    });
    (
        Preflight::new(fake.clone(), Arc::new(Memory::default())),
        fake,
    )
}
fn round(shell: &str) -> Vec<Result<ExecOutput, ExecError>> {
    vec![
        output("found\tLinux\tx86_64\t6.12\tunknown\tno\n"),
        output(shell),
        output("found\tuser\t1000\t\tunknown\tno\n"),
        output(""),
        output("found\tcodex\t/usr/bin/codex\tcodex 1.0\tyes\tno\n"),
        output("found\topencode\t/usr/bin/opencode\t1.0\tunknown\tno\n"),
        output(""),
        output(""),
    ]
}
#[tokio::test]
async fn linux_macos_windows_fixtures_preserve_paths_versions_login_and_readiness() {
    for (family, fixture, expected) in [
        (
            OsFamily::Posix,
            "found\tzsh\t/bin/zsh\tzsh 5.9\tunknown\tyes\n",
            "/bin/zsh",
        ),
        (
            OsFamily::Posix,
            "found\tfish\t/opt/homebrew/bin/fish\tfish 4.0\tunknown\tyes\n",
            "/opt/homebrew/bin/fish",
        ),
        (
            OsFamily::Windows,
            "found\tcmd.exe\tC:\\Windows\\System32\\cmd.exe\t10.0.26100\tunknown\tyes\n",
            "C:\\Windows\\System32\\cmd.exe",
        ),
    ] {
        let (preflight, fake) = setup(round(fixture));
        let result = preflight
            .preflight_run(&HostRef::Local, family, 123)
            .await
            .unwrap();
        let shells = &result.probe("shells").unwrap().data;
        assert_eq!(shells.len(), 1);
        assert_eq!(shells[0].path, expected);
        assert!(shells[0].login);
        assert!(!shells.iter().any(|s| s.name == "bash" || s.name == "pwsh"));
        assert_eq!(
            result.probe("codex").unwrap().data[0].signed_in,
            SignIn::SignedIn
        );
        assert_eq!(
            result.probe("opencode").unwrap().data[0].signed_in,
            SignIn::Unknown
        );
        assert_eq!(
            result.probe("claude").unwrap().status,
            CheckStatus::NotFound
        );
        let requests = fake.requests.lock().unwrap();
        assert_eq!(requests.len(), 8);
        for (request, group) in requests.iter().zip(scripts::GROUPS) {
            assert_eq!(request.argv, scripts::argv(family, group));
            assert!(request.live_only);
            assert_eq!(request.timeout, EXEC_TIMEOUT);
            assert_eq!(request.max_output, EXEC_OUTPUT);
            for forbidden in [
                "install ",
                "upgrade ",
                "kill-server",
                "hc ",
                "Set-Content",
                "Remove-Item",
                "sudo ",
            ] {
                assert!(
                    !request.argv.last().unwrap().contains(forbidden),
                    "{forbidden}"
                );
            }
        }
    }
}
#[tokio::test]
async fn failure_keeps_last_known_facts_and_default_shell_but_refuses_new_choice() {
    let fixture = "found\tfish\t/bin/fish\tfish 4\tunknown\tyes\n";
    let mut responses = round(fixture);
    let mut failed = round("");
    failed[1] = Err(ExecError::TimedOut);
    responses.extend(failed);
    let (preflight, _) = setup(responses);
    preflight
        .preflight_run(&HostRef::Local, OsFamily::Posix, 1)
        .await
        .unwrap();
    let selected = preflight
        .set_default_shell(&HostRef::Local, "/bin/fish", 2)
        .await
        .unwrap();
    let result = preflight
        .preflight_run(&HostRef::Local, OsFamily::Posix, 3)
        .await
        .unwrap();
    let shell = result.probe("shells").unwrap();
    assert_eq!(shell.status, CheckStatus::Failed);
    assert_eq!(shell.checked_ms, 3);
    assert_eq!(shell.observed_ms, Some(1));
    assert!(
        result.shell("/bin/fish").is_some(),
        "cached choice remains launchable"
    );
    assert!(shell.reason.as_ref().unwrap().contains("time"));
    assert_eq!(shell.data, selected.probe("shells").unwrap().data);
    assert_eq!(result.default_shell.as_deref(), Some("/bin/fish"));
    assert!(
        preflight
            .set_default_shell(&HostRef::Local, "/bin/fish", 4)
            .await
            .is_err()
    );
}
#[tokio::test]
async fn truncation_excess_bytes_and_nonzero_are_failed_never_missing() {
    let mut responses = round("");
    responses[0] = Ok(ExecOutput {
        code: Some(0),
        stdout: vec![],
        truncated: true,
    });
    responses[1] = Ok(ExecOutput {
        code: Some(0),
        stdout: vec![b'x'; EXEC_OUTPUT + 1],
        truncated: false,
    });
    responses[2] = Ok(ExecOutput {
        code: Some(1),
        stdout: vec![],
        truncated: false,
    });
    let (preflight, _) = setup(responses);
    let result = preflight
        .preflight_run(&HostRef::Local, OsFamily::Posix, 0)
        .await
        .unwrap();
    for group in ["os", "shells", "access"] {
        assert_eq!(result.probe(group).unwrap().status, CheckStatus::Failed);
    }
}
#[test]
fn malformed_probe_output_is_failed_and_unsupported_has_a_reason() {
    for bytes in [b"banner".as_slice(), b"found\tx\t\t1\tunknown\tno", &[255]] {
        assert!(parse("shells", bytes).is_err());
    }
    let result = parse("runtimes", b"unsupported\tno read-only session API\n").unwrap();
    assert_eq!(result.0, CheckStatus::Unsupported);
    assert_eq!(result.1.as_deref(), Some("no read-only session API"));
}

struct Hung;
impl HostExec for Hung {
    fn run<'a>(
        &'a self,
        _: &'a HostRef,
        _: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecOutput, ExecError>> {
        Box::pin(std::future::pending())
    }
}
#[tokio::test(start_paused = true)]
async fn a_port_that_never_returns_is_still_bounded_to_fifteen_seconds_per_probe() {
    let preflight = Preflight::new(Arc::new(Hung), Arc::new(Memory::default()));
    let result = preflight
        .preflight_run(&HostRef::Local, OsFamily::Posix, 0)
        .await
        .unwrap();
    assert_eq!(result.probes.len(), 8);
    for probe in result.probes {
        assert_eq!(probe.status, CheckStatus::Failed);
        assert_eq!(probe.reason.as_deref(), Some("probe exceeded 15 s"));
    }
}
#[tokio::test]
async fn remote_windows_is_unsupported_and_runs_no_guessed_login_shell_command() {
    let (preflight, fake) = setup(Vec::new());
    let host = HostRef::Saved(tauminus_domain::HostId::parse("windows").unwrap());
    let inventory = preflight
        .preflight_run(&host, OsFamily::Windows, 42)
        .await
        .unwrap();
    assert!(fake.requests.lock().unwrap().is_empty());
    assert!(
        inventory
            .probes
            .iter()
            .all(|p| p.status == CheckStatus::Unsupported && p.reason.is_some())
    );
}

/// The same check runs on all three CI platforms. Compare discovered executable
/// versions to a direct argv invocation, including paths containing spaces.
#[tokio::test]
async fn real_shell_probe_matches_direct_executable_versions() {
    let family = if cfg!(windows) {
        OsFamily::Windows
    } else {
        OsFamily::Posix
    };
    let argv = scripts::argv(family, "shells");
    let output = tokio::process::Command::new(&argv[0])
        .args(&argv[1..])
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let (status, _, shells) = parse("shells", &output.stdout).unwrap();
    assert_eq!(status, CheckStatus::Found);
    for shell in shells {
        assert!(
            std::path::Path::new(&shell.path).is_file(),
            "{}",
            shell.path
        );
        let Some(version) = shell.version else {
            continue;
        };
        let mut command = tokio::process::Command::new(&shell.path);
        match shell.name.as_str() {
            "cmd.exe" => {
                command.args(["/d", "/c", "ver"]);
            }
            "powershell.exe" => {
                command.args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "$PSVersionTable.PSVersion.ToString()",
                ]);
            }
            _ => {
                command.arg("--version");
            }
        }
        let manual = command.output().await.unwrap();
        assert!(manual.status.success());
        let normalized = String::from_utf8_lossy(&manual.stdout).replace(['\t', '\r', '\n'], " ");
        assert_eq!(version.trim(), normalized.trim(), "{}", shell.path);
    }
}

#[cfg(windows)]
#[tokio::test]
async fn posix_shell_script_executes_with_git_sh_on_windows_when_available() {
    let git_sh = std::path::Path::new("C:/Program Files/Git/bin/sh.exe");
    if !git_sh.is_file() {
        return;
    }
    let argv = scripts::argv(OsFamily::Posix, "shells");
    let output = tokio::process::Command::new(git_sh)
        .args(&argv[1..])
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let (status, _, shells) = parse("shells", &output.stdout).unwrap();
    assert_eq!(status, CheckStatus::Found);
    assert!(
        shells
            .iter()
            .any(|shell| shell.name == "sh" || shell.name == "bash")
    );
}

#[tokio::test]
async fn rebinding_an_inventory_clears_previous_account_shell_preference() {
    let fixture = "found\tfish\t/bin/fish\t4\tunknown\tyes\n";
    let mut responses = round(fixture);
    responses.extend(round(""));
    let (preflight, _) = setup(responses);
    preflight
        .run_bound(
            &HostRef::Local,
            OsFamily::Posix,
            1,
            Some("account-a".into()),
        )
        .await
        .unwrap();
    preflight
        .set_default_shell(&HostRef::Local, "/bin/fish", 2)
        .await
        .unwrap();
    let inventory = preflight
        .run_bound(
            &HostRef::Local,
            OsFamily::Posix,
            3,
            Some("account-b".into()),
        )
        .await
        .unwrap();
    assert!(inventory.default_shell.is_none());
    assert_eq!(inventory.host_binding.as_deref(), Some("account-b"));
}
#[tokio::test]
async fn transport_failure_is_persisted_without_erasing_last_success_or_preference() {
    let (preflight, fake) = setup(round("found\tfish\t/bin/fish\t4\tunknown\tyes\n"));
    let before = preflight
        .preflight_run(&HostRef::Local, OsFamily::Posix, 10)
        .await
        .unwrap();
    preflight
        .set_default_shell(&HostRef::Local, "/bin/fish", 11)
        .await
        .unwrap();
    let failed = preflight
        .failed(&HostRef::Local, "not connected", 20)
        .await
        .unwrap();
    assert_eq!(
        preflight.inventory_get(&HostRef::Local).await.unwrap(),
        failed
    );
    assert_eq!(
        failed.probe("shells").unwrap().data,
        before.probe("shells").unwrap().data
    );
    assert_eq!(failed.probe("shells").unwrap().observed_ms, Some(10));
    assert_eq!(failed.default_shell.as_deref(), Some("/bin/fish"));
    assert_eq!(
        fake.requests.lock().unwrap().len(),
        8,
        "cache reads execute nothing"
    );
}
#[cfg(windows)]
#[tokio::test]
async fn real_posix_version_and_auth_producers_do_not_mask_over_cap_output() {
    let git_sh = std::path::Path::new("C:/Program Files/Git/bin/sh.exe");
    if !git_sh.is_file() {
        return;
    }
    let directory = std::env::temp_dir().join(format!("tauminus-probe-cap-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let program = directory.join("codex");
    for oversized_auth in [false, true] {
        let body = if oversized_auth {
            "#!/bin/sh\nif [ \"$1\" = --version ]; then echo codex; else head -c 1100000 /dev/zero | tr '\\0' x; fi\n"
        } else {
            "#!/bin/sh\nhead -c 1100000 /dev/zero | tr '\\0' x\n"
        };
        std::fs::write(&program, body).unwrap();
        let argv = scripts::argv(OsFamily::Posix, "codex");
        let directory_text = directory.to_string_lossy().replace('\\', "/");
        let output = tokio::process::Command::new(git_sh)
            .args(&argv[1..])
            .env(
                "PATH",
                format!("{directory_text};C:/Program Files/Git/usr/bin"),
            )
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            output.stdout.len() > EXEC_OUTPUT,
            "producer must not silently cut: {}",
            output.stdout.len()
        );
    }
    std::fs::remove_file(program).unwrap();
    std::fs::remove_dir(directory).unwrap();
}
