// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::ports::{ExecError, ExecOutput};
use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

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
/// The login binding every host currently resolves to; tests edit it to repoint a host.
#[derive(Default)]
struct Bind(Mutex<Option<String>>);
impl Bind {
    fn set(&self, binding: &str) {
        *self.0.lock().unwrap() = Some(binding.to_owned());
    }
}
impl HostBindings for Bind {
    fn current<'a>(&'a self, _: &'a HostRef) -> BoxFuture<'a, Result<Option<String>, String>> {
        Box::pin(async { Ok(self.0.lock().unwrap().clone()) })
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
    let (preflight, fake, _) = setup_bound(responses);
    (preflight, fake)
}
fn setup_bound(responses: Vec<Result<ExecOutput, ExecError>>) -> (Preflight, Arc<Fake>, Arc<Bind>) {
    let fake = Arc::new(Fake {
        responses: Mutex::new(responses.into()),
        requests: Mutex::new(Vec::new()),
    });
    let bind = Arc::new(Bind::default());
    (
        Preflight::new(fake.clone(), Arc::new(Memory::default()), bind.clone()),
        fake,
        bind,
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
    let preflight = Preflight::new(
        Arc::new(Hung),
        Arc::new(Memory::default()),
        Arc::new(Bind::default()),
    );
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

/// What the test itself found: installed shell path to version, `None` when the shell
/// has no version command. Nothing here calls the production script or parser.
type Shells = std::collections::BTreeMap<String, Option<String>>;

/// The shells the test knows by name, from shells(5) and the usual packages, written here
/// and not taken from the probe. `busybox` is a multi-call binary and not a shell; the
/// test never expects it (the production list says why).
#[cfg(unix)]
const INDEPENDENT_SHELLS: [&str; 23] = [
    "sh", "bash", "dash", "ksh", "mksh", "pdksh", "oksh", "zsh", "fish", "csh", "tcsh", "rbash",
    "nu", "elvish", "xonsh", "ash", "busybox", "yash", "posh", "es", "rc", "scsh", "pwsh",
];

/// Programs a shells file may list that exit at once or never read a command. Written
/// here and not taken from the production predicate; the probe must not report them.
#[cfg(unix)]
const EXITS_AT_ONCE: [&str; 11] = [
    "false",
    "true",
    "nologin",
    "git-shell",
    "scponly",
    "rssh",
    "sync",
    "halt",
    "poweroff",
    "reboot",
    "shutdown",
];

/// Shells that answer no `--version`, as stubs and as real programs: they reject it.
#[cfg(unix)]
const NO_VERSION: [&str; 2] = ["dash", "ash"];

#[cfg(unix)]
fn known_shell_names() -> impl Iterator<Item = &'static str> {
    INDEPENDENT_SHELLS
        .into_iter()
        .filter(|name| *name != "busybox")
}

/// Why `actual` differs from `expected`: shells omitted, shells invented, versions dropped
/// or different. Empty when they match.
fn shell_differences(expected: &Shells, actual: &Shells) -> Vec<String> {
    let mut found = Vec::new();
    for (path, version) in expected {
        match actual.get(path) {
            None => found.push(format!("omitted installed shell {path}")),
            Some(got) if got != version => {
                found.push(format!(
                    "{path}: expected {version:?}, probe reported {got:?}"
                ));
            }
            Some(_) => {}
        }
    }
    for path in actual.keys().filter(|p| !expected.contains_key(*p)) {
        found.push(format!("reported {path}, which is not an installed shell"));
    }
    found
}

#[test]
fn the_shell_comparison_fails_on_dropped_versions_and_omitted_shells() {
    let expected: Shells = [
        (
            "/bin/bash".to_owned(),
            Some("GNU bash, version 5".to_owned()),
        ),
        ("/bin/dash".to_owned(), None),
    ]
    .into();
    assert_eq!(
        shell_differences(&expected, &expected),
        Vec::<String>::new()
    );
    let mut dropped = expected.clone();
    dropped.insert("/bin/bash".into(), None);
    assert_eq!(shell_differences(&expected, &dropped).len(), 1);
    let mut omitted = expected.clone();
    omitted.remove("/bin/dash");
    assert_eq!(shell_differences(&expected, &omitted).len(), 1);
    let mut invented = expected.clone();
    invented.insert("/bin/ghost".into(), None);
    assert_eq!(shell_differences(&expected, &invented).len(), 1);
}

/// Linux and macOS: the expected shells come from `command -v` and `--version` run here,
/// the candidate list of the probe (login shell, a fixed list, /etc/shells) rewritten
/// independently. Windows keeps the fixture test above; its live check is the one under
/// `cfg(windows)`.
#[cfg(unix)]
#[tokio::test]
async fn live_shell_probe_reports_the_installed_shells_paths_and_versions() {
    live_shell_comparison("/etc/shells").await;
}

/// The same comparison with a shells file that lists programs which exit at once. The
/// probe reads the path given here instead of /etc/shells (the script text is replaced,
/// so production keeps no test seam), and the test's own expectation omits them.
#[cfg(unix)]
#[tokio::test]
async fn live_shell_probe_omits_non_interactive_entries_of_a_shells_file() {
    let file = std::env::temp_dir().join(format!("tauminus-etc-shells-{}", std::process::id()));
    std::fs::write(
        &file,
        "/bin/bash\n/usr/sbin/nologin\n/bin/false\n/usr/bin/git-shell\n/bin/sync\n/bin/true\n",
    )
    .unwrap();
    live_shell_comparison(file.to_str().unwrap()).await;
    std::fs::remove_file(&file).unwrap();
}

#[cfg(unix)]
async fn live_shell_comparison(shells_file: &str) {
    async fn sh(script: &str, arg: &str) -> Option<String> {
        let out = tokio::process::Command::new("sh")
            .args(["-c", script, "sh", arg])
            .output()
            .await
            .unwrap();
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }
    // The account shell, looked up the way the platform keeps it: getent on Linux,
    // dscl on macOS, $SHELL only when neither exists. It may sit outside PATH and
    // /etc/shells, and then it still counts as installed.
    let uid = sh("id -u", "").await.unwrap();
    let user = sh("id -un", "").await.unwrap();
    let account_shell = if let Some(entry) = sh("getent passwd \"$1\"", &uid).await {
        entry.rsplit(':').next().unwrap_or("").to_owned()
    } else if let Some(entry) = sh("dscl . -read \"/Users/$1\" UserShell", &user).await {
        entry.trim_start_matches("UserShell:").trim().to_owned()
    } else {
        std::env::var("SHELL").unwrap_or_default()
    };
    let mut candidates: Vec<String> = vec![account_shell];
    candidates.extend(known_shell_names().map(String::from));
    if let Ok(list) = std::fs::read_to_string(shells_file) {
        candidates.extend(
            list.lines()
                .filter(|l| l.starts_with('/'))
                .map(String::from),
        );
    }
    let mut expected = Shells::new();
    for candidate in candidates.into_iter().filter(|c| !c.is_empty()) {
        let Some(path) = sh("command -v \"$1\"", &candidate).await else {
            continue;
        };
        let meta = std::fs::metadata(&path);
        let executable = meta.is_ok_and(|m| {
            use std::os::unix::fs::PermissionsExt;
            m.is_file() && m.permissions().mode() & 0o111 != 0
        });
        let name = path.rsplit('/').next().unwrap_or("");
        if !path.starts_with('/')
            || !executable
            || expected.contains_key(&path)
            || EXITS_AT_ONCE.contains(&name)
        {
            continue;
        }
        // The test's own rule: every installed shell it knows by name is asked for
        // `--version` with stdin closed, and a version counts when it exits 0 with text.
        // Other programs listed in /etc/shells (tmux, nologin) get none.
        let base = path.rsplit('/').next().unwrap_or("");
        let version = if known_shell_names().any(|name| name == base) {
            let out = tokio::process::Command::new(&path)
                .arg("--version")
                .stdin(std::process::Stdio::null())
                .output()
                .await
                .unwrap();
            let both = [out.stdout.clone(), out.stderr.clone()].concat();
            let text = String::from_utf8_lossy(&both)
                .replace(['\t', '\r', '\n'], " ")
                .trim()
                .to_owned();
            (out.status.success() && !text.is_empty()).then_some(text)
        } else {
            None
        };
        expected.insert(path, version);
    }
    assert!(!expected.is_empty(), "this machine has no shell at all");

    let argv = scripts::argv(OsFamily::Posix, "shells");
    let script = argv[2].replace("/etc/shells", shells_file);
    let output = tokio::process::Command::new(&argv[0])
        .args(["-c", &script])
        .output()
        .await
        .unwrap();
    assert!(output.status.success());
    let (status, _, shells) = parse("shells", &output.stdout).unwrap();
    assert_eq!(status, CheckStatus::Found);
    let actual: Shells = shells
        .into_iter()
        .map(|s| (s.path, s.version.map(|v| v.trim().to_owned())))
        .collect();
    let differences = shell_differences(&expected, &actual);
    assert!(differences.is_empty(), "{differences:#?}");
    for path in actual.keys() {
        let name = path.rsplit('/').next().unwrap_or("");
        assert!(
            !EXITS_AT_ONCE.contains(&name),
            "{path} cannot host a terminal"
        );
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
    let (preflight, _, bind) = setup_bound(responses);
    bind.set("account-a");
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
    bind.set("account-b");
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
        .failed(&HostRef::Local, "not connected", 20, Ok(None))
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

fn saved() -> HostRef {
    HostRef::Saved(tauminus_domain::HostId::parse("prod").unwrap())
}
async fn checked_under(preflight: &Preflight, binding: &str, at: i64) -> HostInventory {
    preflight
        .run_bound(&saved(), OsFamily::Posix, at, Some(binding.into()))
        .await
        .unwrap()
}

#[tokio::test]
async fn a_repointed_host_returns_no_facts_from_its_previous_endpoint() {
    let mut responses = round("found\tfish\t/bin/fish\t4\tunknown\tyes\n");
    responses.extend(round("found\tzsh\t/bin/zsh\t5\tunknown\tyes\n"));
    let (preflight, _, bind) = setup_bound(responses);
    bind.set("endpoint-a");
    checked_under(&preflight, "endpoint-a", 1).await;
    preflight
        .set_default_shell(&saved(), "/bin/fish", 2)
        .await
        .unwrap();
    assert_eq!(
        preflight
            .inventory_get(&saved())
            .await
            .unwrap()
            .default_shell
            .as_deref(),
        Some("/bin/fish")
    );

    bind.set("endpoint-b");
    let cached = preflight.inventory_get(&saved()).await.unwrap();
    assert!(
        cached.probes.is_empty(),
        "endpoint A tools and access facts"
    );
    assert!(cached.default_shell.is_none());
    assert!(
        preflight
            .set_default_shell(&saved(), "/bin/fish", 3)
            .await
            .is_err(),
        "a shell from endpoint A cannot be chosen for endpoint B"
    );

    let after = checked_under(&preflight, "endpoint-b", 4).await;
    assert!(after.shell("/bin/zsh").is_some() && after.shell("/bin/fish").is_none());
}

#[tokio::test]
async fn a_failed_lease_for_a_repointed_host_drops_the_old_endpoint_facts() {
    let (preflight, _, bind) = setup_bound(round("found\tfish\t/bin/fish\t4\tunknown\tyes\n"));
    bind.set("endpoint-a");
    checked_under(&preflight, "endpoint-a", 1).await;
    bind.set("endpoint-b");
    let failed = preflight
        .failed(
            &saved(),
            "connection refused",
            5,
            Ok(Some("endpoint-b".into())),
        )
        .await
        .unwrap();
    assert!(failed.default_shell.is_none());
    for probe in &failed.probes {
        assert_eq!(probe.status, CheckStatus::Failed);
        assert!(
            probe.data.is_empty(),
            "{} kept endpoint A data",
            probe.group
        );
        assert_eq!(probe.observed_ms, None);
    }
    assert_eq!(failed.host_binding.as_deref(), Some("endpoint-b"));
    assert_eq!(preflight.inventory_get(&saved()).await.unwrap(), failed);
}

#[tokio::test]
async fn a_lease_that_finishes_after_the_endpoint_was_edited_writes_nothing() {
    let mut responses = round("found\tzsh\t/bin/zsh\t5\tunknown\tyes\n");
    responses.extend(round("found\tfish\t/bin/fish\t4\tunknown\tyes\n"));
    let (preflight, fake, bind) = setup_bound(responses);
    // Endpoint A's lease is acquired, the host is repointed to B, and the
    // refresh for B saves and gets a default before A's lease reaches the store.
    bind.set("endpoint-b");
    checked_under(&preflight, "endpoint-b", 2).await;
    let chosen = preflight
        .set_default_shell(&saved(), "/bin/zsh", 3)
        .await
        .unwrap();
    let late = preflight
        .run_bound(&saved(), OsFamily::Posix, 4, Some("endpoint-a".into()))
        .await;
    assert!(late.is_err(), "the old lease must be discarded");
    assert_eq!(fake.requests.lock().unwrap().len(), 8, "no probe ran for A");
    let now = preflight.inventory_get(&saved()).await.unwrap();
    assert_eq!(now, chosen);
    assert_eq!(now.default_shell.as_deref(), Some("/bin/zsh"));
}

/// Repoints the host while the first probe is running.
struct Repoints {
    bind: Arc<Bind>,
}
impl HostExec for Repoints {
    fn run<'a>(
        &'a self,
        _: &'a HostRef,
        _: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecOutput, ExecError>> {
        self.bind.set("endpoint-b");
        Box::pin(async { output("found\tfish\t/bin/fish\t4\tunknown\tyes\n") })
    }
}
#[tokio::test]
async fn an_endpoint_edit_during_a_refresh_discards_that_refresh() {
    let bind = Arc::new(Bind::default());
    bind.set("endpoint-a");
    let preflight = Preflight::new(
        Arc::new(Repoints { bind: bind.clone() }),
        Arc::new(Memory::default()),
        bind.clone(),
    );
    let result = preflight
        .run_bound(&saved(), OsFamily::Posix, 1, Some("endpoint-a".into()))
        .await;
    assert!(result.is_err());
    assert!(
        preflight
            .store
            .get(&saved())
            .await
            .unwrap()
            .probes
            .is_empty(),
        "nothing was stored for the superseded binding"
    );
}

#[test]
fn windows_scripts_bound_native_bytes_before_any_line_parsing() {
    for group in scripts::GROUPS {
        let script = scripts::windows(group);
        // A native command piped into a cmdlet is line-buffered by PowerShell first.
        for forbidden in ["2>&1", "| ForEach-Object { [Console]::Write"] {
            assert!(!script.contains(forbidden), "{group}: {forbidden}");
        }
        for required in [
            "Process]::Start",
            "BaseStream",
            "ReadAsync",
            "WaitAny",
            "$limit = 4000",
            "$process.Kill()",
            "'over-cap'",
        ] {
            assert!(script.contains(required), "{group}: {required}");
        }
        // Every native call goes through the bounded reader.
        assert!(!script.contains("& $path"), "{group}");
    }
}

#[test]
fn a_tool_over_the_capture_limit_fails_the_group_instead_of_reporting_a_version() {
    let over = scripts::OVER_CAP;
    let version = format!(
        "found\tcodex\tC:\\codex.exe\t{}\u{1f}{over}\u{1f}\tunknown\tno\n",
        "x".repeat(4000)
    );
    assert_eq!(parse("codex", version.as_bytes()).unwrap_err(), TOOL_CAP);
    let auth = format!(
        "found\tcodex\tC:\\codex.exe\t1\u{1f}0\u{1f}\tunknown\tno\nauth\tcodex\t{}\u{1f}{over}\u{1f}\n",
        "x".repeat(4000)
    );
    assert_eq!(parse("codex", auth.as_bytes()).unwrap_err(), TOOL_CAP);
}

#[tokio::test]
async fn an_over_cap_report_from_a_windows_host_is_failed_with_its_reason() {
    let report = format!(
        "found\tcodex\tC:\\codex.exe\t{}\u{1f}over-cap\u{1f}\tunknown\tno\n",
        "x".repeat(4000)
    );
    let mut responses = round("");
    responses[4] = output(&report);
    let (preflight, _) = setup(responses);
    let result = preflight
        .preflight_run(&HostRef::Local, OsFamily::Windows, 1)
        .await
        .unwrap();
    let probe = result.probe("codex").unwrap();
    assert_eq!(probe.status, CheckStatus::Failed);
    assert_eq!(probe.reason.as_deref(), Some(TOOL_CAP));
}

/// Runs the real helper when a PowerShell is installed; on a machine without one the
/// regression above is structural only. The producer is PowerShell itself, which
/// writes megabytes and no newline.
#[tokio::test]
async fn the_windows_helper_stops_a_newline_free_producer_at_its_limit() {
    let mut found = None;
    for name in ["pwsh", "powershell"] {
        let probe = tokio::process::Command::new(name)
            .args(["-NoLogo", "-NoProfile", "-Command", "exit 0"])
            .output()
            .await;
        if probe.is_ok_and(|out| out.status.success()) {
            found = Some(name);
            break;
        }
    }
    let Some(shell) = found else {
        return;
    };
    let script = format!(
        "{}\n$r = Native ((Get-Command '{shell}' -CommandType Application | Select-Object -First 1).Source) @('-NoLogo','-NoProfile','-Command','[Console]::Out.Write([string]::new([char]120,3000000)); Start-Sleep 30')\n[Console]::Write($r)\n",
        scripts::windows_prelude()
    );
    let started = std::time::Instant::now();
    let out = tokio::process::Command::new(shell)
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &script,
        ])
        .output()
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "waited for the producer"
    );
    assert!(text.len() < 4200, "{} bytes reached the caller", text.len());
    assert!(
        text.ends_with(&format!("\u{1f}{}\u{1f}", scripts::OVER_CAP)),
        "{text}"
    );
}

#[tokio::test]
async fn a_failure_for_a_superseded_endpoint_leaves_the_new_inventory_intact() {
    let mut responses = round("found\tfish\t/bin/fish\t4\tunknown\tyes\n");
    responses.extend(round("found\tzsh\t/bin/zsh\t5\tunknown\tyes\n"));
    let (preflight, _, bind) = setup_bound(responses);
    bind.set("endpoint-a");
    // The check for A starts: its binding is captured, then the host is repointed to B
    // and B gets a successful inventory and a chosen default.
    let attempted = Ok(Some("endpoint-a".to_owned()));
    bind.set("endpoint-b");
    checked_under(&preflight, "endpoint-b", 2).await;
    let chosen = preflight
        .set_default_shell(&saved(), "/bin/fish", 3)
        .await
        .unwrap();
    // A's connection then fails.
    let late = preflight
        .failed(&saved(), "connection refused", 9, attempted)
        .await;
    assert!(late.is_err(), "A's error must not be recorded under B");
    let now = preflight.inventory_get(&saved()).await.unwrap();
    assert_eq!(now, chosen);
    assert!(now.probes.iter().all(|p| p.status != CheckStatus::Failed));
    assert_eq!(now.probe("shells").unwrap().observed_ms, Some(2));
    // A new default is still allowed without a recheck.
    preflight
        .set_default_shell(&saved(), "/bin/fish", 10)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_failure_for_b_after_an_a_to_b_to_a_edit_leaves_a_intact() {
    let (preflight, _, bind) = setup_bound(round("found\tfish\t/bin/fish\t4\tunknown\tyes\n"));
    bind.set("endpoint-a");
    checked_under(&preflight, "endpoint-a", 1).await;
    let chosen = preflight
        .set_default_shell(&saved(), "/bin/fish", 2)
        .await
        .unwrap();
    // The acquisition resolved endpoint B and failed; the host is back at A when the
    // failure is saved. A second lookup would say "endpoint-a" and accept it.
    let late = preflight
        .failed(
            &saved(),
            "connection refused",
            9,
            Ok(Some("endpoint-b".into())),
        )
        .await;
    assert!(late.is_err(), "B's error must not be recorded against A");
    let now = preflight.inventory_get(&saved()).await.unwrap();
    assert_eq!(now, chosen);
    assert!(now.probes.iter().all(|p| p.status != CheckStatus::Failed));
    preflight
        .set_default_shell(&saved(), "/bin/fish", 10)
        .await
        .unwrap();
}

/// The machine the fixture test describes, as the raw inputs a person would collect:
/// installed shell, and what its version command printed (`None` when it has none).
/// The expected set below is derived from these and from nothing the probe printed.
const RAW_MACHINE: [(&str, Option<&str>); 13] = [
    ("/bin/sh", None),
    ("/bin/bash", Some("GNU bash, version 5.2.21(1)-release\n")),
    ("/bin/dash", None),
    ("/usr/bin/zsh", Some("zsh 5.9 (x86_64-ubuntu-linux-gnu)\n")),
    ("/usr/bin/fish", Some("fish, version 4.0.2\n")),
    (
        "/usr/bin/ksh",
        Some("  version         sh (AT&T Research) 93u+m/1.0.8\n"),
    ),
    (
        "/bin/csh",
        Some("tcsh 6.24.10 (Astron) 2023-03-14 (x86_64-unknown-linux)\n"),
    ),
    (
        "/bin/tcsh",
        Some("tcsh 6.24.10 (Astron) 2023-03-14 (x86_64-unknown-linux)\n"),
    ),
    ("/bin/rbash", Some("GNU bash, version 5.2.21(1)-release\n")),
    ("/usr/bin/nu", Some("0.99.1\n")),
    ("/usr/bin/elvish", Some("0.21.0\n")),
    ("/usr/bin/xonsh", Some("xonsh/0.18.4\n")),
    ("/usr/bin/pwsh", Some("PowerShell 7.4.5\n")),
];

fn expected_from_raw() -> Shells {
    RAW_MACHINE
        .iter()
        .map(|(path, raw)| {
            let version = raw.map(|text| text.replace(['\t', '\r', '\n'], " ").trim().to_owned());
            ((*path).to_owned(), version)
        })
        .collect()
}

/// What the probe printed for that machine, one record per shell.
fn probe_text(machine: &[(&str, Option<&str>)]) -> String {
    use std::fmt::Write as _;
    let mut text = String::new();
    for (path, raw) in machine {
        let name = path.rsplit('/').next().unwrap();
        let version = raw.map_or(String::new(), |out| {
            format!("{}\u{1f}0\u{1f}", out.replace('\n', " "))
        });
        writeln!(text, "found\t{name}\t{path}\t{version}\tunknown\tno").unwrap();
    }
    text
}

fn reported(text: &str) -> Shells {
    let (status, _, shells) = parse("shells", text.as_bytes()).unwrap();
    assert_eq!(status, CheckStatus::Found);
    shells
        .into_iter()
        .map(|s| (s.path, s.version.map(|v| v.trim().to_owned())))
        .collect()
}

#[test]
fn fixture_shells_match_the_raw_inputs_and_fail_when_the_probe_drops_data() {
    let expected = expected_from_raw();
    assert_eq!(
        shell_differences(&expected, &reported(&probe_text(&RAW_MACHINE))),
        Vec::<String>::new()
    );
    // A probe that drops the version of any one shell, or of every shell.
    for dropped in RAW_MACHINE.iter().filter(|(_, raw)| raw.is_some()) {
        let machine: Vec<_> = RAW_MACHINE
            .iter()
            .map(|(p, raw)| (*p, if p == &dropped.0 { None } else { *raw }))
            .collect();
        assert_eq!(
            shell_differences(&expected, &reported(&probe_text(&machine))).len(),
            1,
            "{}",
            dropped.0
        );
    }
    let versionless: Vec<_> = RAW_MACHINE.iter().map(|(p, _)| (*p, None)).collect();
    assert_eq!(
        shell_differences(&expected, &reported(&probe_text(&versionless))).len(),
        RAW_MACHINE.iter().filter(|(_, raw)| raw.is_some()).count()
    );
    // A probe that omits an installed shell.
    let missing = &RAW_MACHINE[1..];
    assert_eq!(
        shell_differences(&expected, &reported(&probe_text(missing))).len(),
        1
    );
}

/// Windows: the expected shells come from `where.exe` and each shell's own version
/// command run here, with the exclusions of the probe (the `WindowsApps` stubs and the
/// WSL launcher) written out again. Paths compare without case. Not run on this
/// machine's CI lane unless it is a Windows one.
#[cfg(windows)]
#[tokio::test]
async fn live_windows_shell_probe_reports_the_installed_shells_paths_and_versions() {
    let mut expected = Shells::new();
    for name in [
        "cmd.exe",
        "powershell.exe",
        "pwsh.exe",
        "bash.exe",
        "zsh.exe",
        "fish.exe",
    ] {
        let listed = tokio::process::Command::new("where.exe")
            .arg(name)
            .output()
            .await
            .unwrap();
        let listing = String::from_utf8_lossy(&listed.stdout).into_owned();
        let Some(path) = listing.lines().map(str::trim).find(|path| {
            let lower = path.to_ascii_lowercase();
            let store_stub = lower.contains("\\appdata\\local\\microsoft\\windowsapps\\");
            let wsl_launcher = name == "bash.exe" && lower.ends_with("\\system32\\bash.exe");
            !path.is_empty() && !store_stub && !wsl_launcher
        }) else {
            continue;
        };
        let mut command = tokio::process::Command::new(path);
        match name {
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
        let out = command.output().await.unwrap();
        let both = [out.stdout, out.stderr].concat();
        let version = String::from_utf8_lossy(&both)
            .replace(['\t', '\r', '\n'], " ")
            .trim()
            .to_owned();
        expected.insert(
            path.to_ascii_lowercase(),
            (!version.is_empty()).then_some(version),
        );
    }
    assert!(!expected.is_empty(), "this machine has no shell at all");
    let argv = scripts::argv(OsFamily::Windows, "shells");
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
    let actual: Shells = shells
        .into_iter()
        .map(|s| {
            (
                s.path.to_ascii_lowercase(),
                s.version.map(|v| v.trim().to_owned()),
            )
        })
        .collect();
    let differences = shell_differences(&expected, &actual);
    assert!(differences.is_empty(), "{differences:#?}");
}

/// A PATH-only layout: one stub for every shell name the test knows, none of them the
/// login shell or listed in /etc/shells. The real probe must report every stub, with the
/// version it answers.
#[cfg(unix)]
fn stub_shells(dir: &std::path::Path, extra: &[(&str, &str)]) {
    use std::os::unix::fs::PermissionsExt;
    fn write_exec(dir: &std::path::Path, name: &str, body: &str) {
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).unwrap();
    for name in known_shell_names() {
        let body = if NO_VERSION.contains(&name) {
            "#!/bin/sh\nexit 2\n".to_owned()
        } else {
            format!(
                "#!/bin/sh\nif [ \"$1\" = --version ]; then echo '{name} 9.9'; else exit 2; fi\n"
            )
        };
        write_exec(dir, name, &body);
    }
    for (name, body) in extra {
        write_exec(dir, name, body);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn the_probe_reports_every_path_only_shell_with_the_version_it_answers() {
    let dir = std::env::temp_dir().join(format!("tauminus-shell-stubs-{}", std::process::id()));
    stub_shells(&dir, &[]);
    let argv = scripts::argv(OsFamily::Posix, "shells");
    let output = tokio::process::Command::new("/bin/sh")
        .args(&argv[1..])
        .env("PATH", format!("{}:/usr/bin:/bin", dir.display()))
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let (_, _, shells) = parse("shells", &output.stdout).unwrap();
    let prefix = dir.to_string_lossy().into_owned();
    for name in known_shell_names() {
        let found = shells
            .iter()
            .find(|s| s.path.starts_with(&prefix) && s.name == name)
            .unwrap_or_else(|| panic!("{name} was not discovered"));
        let expected = (!NO_VERSION.contains(&name)).then(|| format!("{name} 9.9"));
        assert_eq!(found.version, expected, "{name}");
        let login_flag = if ["elvish", "scsh"].contains(&name) {
            Vec::new()
        } else {
            vec!["-l".to_owned()]
        };
        assert_eq!(found.args, login_flag, "{name}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
#[cfg(unix)]
fn every_independently_known_shell_is_in_the_probe_list_or_justified() {
    for name in known_shell_names() {
        assert!(
            scripts::POSIX_SHELLS.contains(&name),
            "{name} is not discovered"
        );
    }
    // The one exclusion, justified at the constant: not a shell.
    assert!(!scripts::POSIX_SHELLS.contains(&"busybox"));
}

/// Runs the real script like `HostExec` does: its stdout is cut at the cap and flagged.
#[cfg(unix)]
struct ScriptExec {
    path: Mutex<String>,
}
#[cfg(unix)]
impl HostExec for ScriptExec {
    fn run<'a>(
        &'a self,
        _: &'a HostRef,
        request: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecOutput, ExecError>> {
        let path = self.path.lock().unwrap().clone();
        Box::pin(async move {
            let out = tokio::process::Command::new("/bin/sh")
                .args(&request.argv[1..])
                .env("PATH", path)
                .output()
                .await
                .map_err(|e| ExecError::Spawn(e.to_string()))?;
            let truncated = out.stdout.len() > request.max_output;
            let mut stdout = out.stdout;
            stdout.truncate(request.max_output);
            Ok(ExecOutput {
                code: out.status.code(),
                stdout,
                truncated,
            })
        })
    }
}

/// For every command of the POSIX probe whose output is read or judged, a producer that
/// writes over the cap and then exits 0, and then nonzero. The group must fail with the
/// cap reason, never report Found.
#[cfg(unix)]
#[tokio::test]
async fn an_oversized_producer_fails_its_group_whatever_its_exit_status() {
    let flood = "head -c 1100000 /dev/zero | tr '\\0' x";
    for (stub, group) in [
        ("tcsh", "shells"),
        ("bash", "shells"),
        ("codex", "codex"),
        ("tmux", "runtimes"),
    ] {
        for exit in [0, 3] {
            let dir = std::env::temp_dir().join(format!(
                "tauminus-flood-{}-{stub}-{exit}",
                std::process::id()
            ));
            stub_shells(
                &dir,
                &[(stub, &format!("#!/bin/sh\n{flood}\nexit {exit}\n"))],
            );
            let exec = Arc::new(ScriptExec {
                path: Mutex::new(format!("{}:/usr/bin:/bin", dir.display())),
            });
            let preflight =
                Preflight::new(exec, Arc::new(Memory::default()), Arc::new(Bind::default()));
            let result = preflight
                .preflight_run(&HostRef::Local, OsFamily::Posix, 1)
                .await
                .unwrap();
            let probe = result.probe(group).unwrap();
            assert_eq!(probe.status, CheckStatus::Failed, "{stub} exit {exit}");
            assert_eq!(
                probe.reason.as_deref(),
                Some("probe output exceeded 1 MiB"),
                "{stub} exit {exit}"
            );
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }
}

/// An account entry over the cap fails the shells group like any other over-cap output.
/// The last successful facts and their time stay, and the login shell is not replaced by
/// a fallback.
#[cfg(unix)]
#[tokio::test]
async fn an_oversized_account_entry_fails_the_group_whatever_the_exit_and_keeps_the_last_facts() {
    let clean = std::env::temp_dir().join(format!("tauminus-getent-ok-{}", std::process::id()));
    stub_shells(&clean, &[]);
    for exit in [0, 3] {
        let flood =
            std::env::temp_dir().join(format!("tauminus-getent-{}-{exit}", std::process::id()));
        stub_shells(
            &flood,
            &[(
                "getent",
                &format!("#!/bin/sh\nhead -c 1100000 /dev/zero | tr '\\0' x\nexit {exit}\n"),
            )],
        );
        let exec = Arc::new(ScriptExec {
            path: Mutex::new(format!("{}:/usr/bin:/bin", clean.display())),
        });
        let preflight = Preflight::new(
            exec.clone(),
            Arc::new(Memory::default()),
            Arc::new(Bind::default()),
        );
        let before = preflight
            .preflight_run(&HostRef::Local, OsFamily::Posix, 10)
            .await
            .unwrap();
        assert_eq!(before.probe("shells").unwrap().status, CheckStatus::Found);
        *exec.path.lock().unwrap() = format!("{}:/usr/bin:/bin", flood.display());
        let after = preflight
            .preflight_run(&HostRef::Local, OsFamily::Posix, 20)
            .await
            .unwrap();
        let shells = after.probe("shells").unwrap();
        assert_eq!(shells.status, CheckStatus::Failed, "exit {exit}");
        assert_eq!(
            shells.reason.as_deref(),
            Some("probe output exceeded 1 MiB"),
            "exit {exit}"
        );
        assert_eq!(
            shells.data,
            before.probe("shells").unwrap().data,
            "exit {exit}"
        );
        assert_eq!(shells.observed_ms, Some(10), "exit {exit}");
        assert_eq!(shells.checked_ms, 20, "exit {exit}");
        std::fs::remove_dir_all(&flood).unwrap();
    }
    // A getent that fails without a flood only means there is no entry: not a failure.
    let quiet = std::env::temp_dir().join(format!("tauminus-getent-quiet-{}", std::process::id()));
    stub_shells(&quiet, &[("getent", "#!/bin/sh\nexit 2\n")]);
    let exec = Arc::new(ScriptExec {
        path: Mutex::new(format!("{}:/usr/bin:/bin", quiet.display())),
    });
    let preflight = Preflight::new(exec, Arc::new(Memory::default()), Arc::new(Bind::default()));
    let result = preflight
        .preflight_run(&HostRef::Local, OsFamily::Posix, 1)
        .await
        .unwrap();
    assert_eq!(result.probe("shells").unwrap().status, CheckStatus::Found);
    std::fs::remove_dir_all(&quiet).unwrap();
    std::fs::remove_dir_all(&clean).unwrap();
}

const NON_INTERACTIVE_REPORT: &str = "found\tbash\t/bin/bash\tbash 5\tunknown\tyes\nfound\tfalse\t/bin/false\t\tunknown\tno\nfound\tnologin\t/usr/sbin/nologin\t\tunknown\tno\nfound\tgit-shell\t/usr/bin/git-shell\t\tunknown\tno\n";

#[test]
fn the_probe_output_drops_programs_that_cannot_host_a_terminal() {
    let (status, _, shells) = parse("shells", NON_INTERACTIVE_REPORT.as_bytes()).unwrap();
    assert_eq!(status, CheckStatus::Found);
    assert_eq!(
        shells.iter().map(|s| s.path.as_str()).collect::<Vec<_>>(),
        ["/bin/bash"]
    );
    // Only listed shells are judged: the same names are fine in another group.
    assert!(parse("codex", b"found\tcodex\t/opt/true\t1\tunknown\tno\n").is_ok());
}

#[tokio::test]
async fn a_non_interactive_entry_cannot_be_saved_as_the_default_shell() {
    let (preflight, _) = setup(round(NON_INTERACTIVE_REPORT));
    preflight
        .preflight_run(&HostRef::Local, OsFamily::Posix, 1)
        .await
        .unwrap();
    // An inventory an older build stored: the entry is in the facts.
    let mut stored = preflight.store.get(&HostRef::Local).await.unwrap();
    let shells = stored
        .probes
        .iter_mut()
        .find(|p| p.group == "shells")
        .unwrap();
    shells.data.push(Discovery {
        name: "false".into(),
        path: "/bin/false".into(),
        version: None,
        signed_in: SignIn::Unknown,
        login: false,
        args: vec!["-l".into()],
    });
    preflight
        .store
        .put(&HostRef::Local, &stored, 2)
        .await
        .unwrap();
    for path in ["/bin/false", "/usr/sbin/nologin"] {
        let error = preflight
            .set_default_shell(&HostRef::Local, path, 3)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("cannot host a terminal"),
            "{error}"
        );
    }
    assert!(
        preflight
            .inventory_get(&HostRef::Local)
            .await
            .unwrap()
            .default_shell
            .is_none()
    );
    assert!(
        preflight
            .set_default_shell(&HostRef::Local, "/bin/bash", 4)
            .await
            .is_ok()
    );
}

#[test]
fn every_windows_tool_launch_goes_through_one_launcher_that_knows_command_shims() {
    for group in scripts::GROUPS {
        let script = scripts::windows(group);
        // One launcher: the only place a process is started, and the only quoting.
        assert_eq!(script.matches("Process]::Start").count(), 1, "{group}");
        assert_eq!(script.matches("& $path").count(), 0, "{group}");
        // Each extension has its branch, and the shim branch goes through cmd.exe /d /s /c.
        for branch in [
            "$extension -eq '.exe'",
            "$extension -eq '.com'",
            "$extension -eq '.cmd'",
            "$extension -eq '.bat'",
            "$extension -eq '.ps1'",
            "'/d /s /c '",
            "$env:ComSpec",
            "-NoLogo -NoProfile -NonInteractive -File ",
        ] {
            assert!(script.contains(branch), "{group}: {branch}");
        }
        // Any other file type is reported as not runnable, and a path cmd.exe would expand
        // is refused instead of quoted.
        assert!(script.contains("'not-runnable'"), "{group}");
        assert!(script.contains("-match '[%\\r\\n]'"), "{group}");
        // The cap and the deadline apply to every branch: they sit in the shared read loop.
        for bound in [
            "$limit = 4000",
            "WaitAny($tasks, $left)",
            "$deadline",
            "'timed-out'",
            "'over-cap'",
            "$process.Kill()",
        ] {
            assert!(script.contains(bound), "{group}: {bound}");
        }
        // The argument vector is fixed: only literal arrays reach the launcher, and the
        // one environment value used is the interpreter's own path.
        assert_eq!(
            script.matches("$env:").count(),
            script.matches("$env:ComSpec").count()
                + script.matches("$env:PROCESSOR_ARCHITECTURE").count()
                + script.matches("$env:COMSPEC").count(),
            "{group}"
        );
    }
    let gemini = scripts::windows("gemini");
    assert!(gemini.contains("Discover gemini --version"));
    assert!(gemini.contains("-CommandType Application,ExternalScript"));
}

#[test]
fn a_launcher_refusal_deadline_or_spawn_failure_fails_the_group() {
    let record =
        |status: &str| format!("found\tgemini\tC:\\g.cmd\t\u{1f}{status}\u{1f}\tunknown\tno\n");
    for (status, reason) in [
        (
            "not-runnable",
            "tool cannot be run: unsupported file type or path",
        ),
        ("timed-out", "tool did not answer within the 10 s deadline"),
        ("spawn-failed", "tool could not be started"),
        ("over-cap", TOOL_CAP),
    ] {
        assert_eq!(
            parse("gemini", record(status).as_bytes()).unwrap_err(),
            reason
        );
    }
    let auth = "found\tcodex\tC:\\c.cmd\t1\u{1f}0\u{1f}\tunknown\tno\nauth\tcodex\t\u{1f}timed-out\u{1f}\n";
    assert_eq!(
        parse("codex", auth.as_bytes()).unwrap_err(),
        "tool did not answer within the 10 s deadline"
    );
    // A signed-out CLI exits nonzero and is not a launch failure.
    let out = "found\tcodex\tC:\\c.cmd\t1\u{1f}0\u{1f}\tunknown\tno\nauth\tcodex\tNot logged in \u{1f}1\u{1f}\n";
    assert!(parse("codex", out.as_bytes()).is_ok());
}

/// With a PowerShell on PATH, runs the real launcher on paths it must refuse. No Windows
/// host runs it; the cmd.exe branch is checked structurally above.
#[tokio::test]
async fn the_windows_launcher_refuses_unknown_types_and_unsafe_shim_paths() {
    let mut found = None;
    for name in ["pwsh", "powershell"] {
        let probe = tokio::process::Command::new(name)
            .args(["-NoLogo", "-NoProfile", "-Command", "exit 0"])
            .output()
            .await;
        if probe.is_ok_and(|out| out.status.success()) {
            found = Some(name);
            break;
        }
    }
    let Some(shell) = found else {
        return;
    };
    let script = format!(
        "{}\n[Console]::Write((Native 'x.txt' @('--version')))\n[Console]::Write((Native 'C:\\tmp\\%PATH%.cmd' @('--version')))\n",
        scripts::windows_prelude()
    );
    let out = tokio::process::Command::new(shell)
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &script,
        ])
        .output()
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        text.matches("\u{1f}not-runnable\u{1f}").count(),
        2,
        "{text}"
    );
}

#[test]
fn a_tool_with_several_installed_forms_is_chosen_by_a_fixed_preference() {
    let script = scripts::windows("gemini");
    assert!(script.contains("Get-Command $name -All -CommandType Application,ExternalScript"));
    let order = ["'.exe'", "'.com'", "'.cmd'", "'.bat'", "'.ps1'"];
    let list = script
        .lines()
        .find(|line| line.contains("foreach ($wanted in @("))
        .expect("the preference loop");
    let positions: Vec<_> = order
        .iter()
        .map(|ext| list.find(ext).expect("extension"))
        .collect();
    assert!(positions.windows(2).all(|pair| pair[0] < pair[1]), "{list}");
    // A script is never run with a bypassed policy; a refusing policy is reported.
    assert!(!script.contains(" -ExecutionPolicy "));
    assert!(script.contains("'blocked-by-policy'"));
    // PowerShell on another system runs a native program by its extensionless path.
    assert!(script.contains("$PSVersionTable.PSEdition -eq 'Core' -and -not $IsWindows"));
}

#[test]
fn a_policy_that_refuses_scripts_fails_the_group_with_its_reason() {
    let record = "found\tgemini\tC:\\g.ps1\t\u{1f}blocked-by-policy\u{1f}\tunknown\tno\n";
    assert!(
        parse("gemini", record.as_bytes())
            .unwrap_err()
            .contains("execution policy")
    );
}

/// Windows only: an npm install gives gemini.ps1 and gemini.cmd side by side. The probe
/// must pick the .cmd shim and report its version, whatever the execution policy says of
/// scripts. No other platform runs it, and no Windows host has run it for this change.
#[cfg(windows)]
#[tokio::test]
async fn a_windows_install_with_ps1_and_cmd_shims_reports_the_cmd_version() {
    let dir = std::env::temp_dir().join(format!("tauminus-shims-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("gemini.cmd"), "@echo off\r\necho gemini 9.9\r\n").unwrap();
    std::fs::write(dir.join("gemini.ps1"), "Write-Output 'ps1 shim ran'\r\n").unwrap();
    let argv = scripts::argv(OsFamily::Windows, "gemini");
    let path = format!(
        "{};{}",
        dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let output = tokio::process::Command::new(&argv[0])
        .args(&argv[1..])
        .env("PATH", path)
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let (status, _, found) = parse("gemini", &output.stdout).unwrap();
    assert_eq!(status, CheckStatus::Found);
    assert_eq!(found[0].version.as_deref(), Some("gemini 9.9"));
    assert!(found[0].path.to_ascii_lowercase().ends_with("gemini.cmd"));
    std::fs::remove_dir_all(&dir).unwrap();
}
