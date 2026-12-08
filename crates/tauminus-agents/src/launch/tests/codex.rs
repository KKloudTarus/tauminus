// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::{env, fs, process::Command};

use super::*;

#[tokio::test]
async fn rechecking_codex_uses_the_new_executable_version() {
    let inventory = Arc::new(Inventory::default());
    let launcher = Launcher::new(inventory.clone());
    let request = request(AgentCli::Codex, &[]);
    for (version, modern) in [
        (Some("0.148.0"), false),
        (Some("0.149.0"), true),
        (Some("0.153.4"), true),
        (Some("0.172.0"), true),
        (Some("0.173.0"), true),
        (Some("0.174.0"), true),
        (Some("0.175.0"), false),
        (Some("0.173.99"), false),
        (Some("0.173.0-alpha.1"), false),
        (Some("0.173.0+custom"), false),
        (Some("unknown"), false),
        (None, false),
    ] {
        let agent = FoundAgent {
            executable: "/new/codex".into(),
            version: version.map(str::to_owned),
        };
        inventory
            .refreshed
            .lock()
            .unwrap()
            .insert(AgentCli::Codex, Ok(Some(agent)));
        let result = launcher
            .recheck(&host(), "web-1", &request, "/old/codex")
            .await;
        if matches!(version, Some("0.153.4" | "0.173.0")) {
            assert!(matches!(
                result,
                Recheck::Refused {
                    error: LaunchError::UnsupportedCodexApproval(_),
                    ..
                }
            ));
            continue;
        }
        let Recheck::Ready {
            plan, moved: true, ..
        } = result
        else {
            panic!("{version:?}: {result:?}")
        };
        assert_eq!(plan.argv[0], "/new/codex");
        let expected = if modern {
            &[
                "-c",
                "approval_policy=\"on-request\"",
                "-c",
                "sandbox_mode=\"read-only\"",
                "-c",
                "approvals_reviewer=\"user\"",
            ][..]
        } else {
            &[
                "--ask-for-approval",
                "untrusted",
                "--sandbox",
                "workspace-write",
            ][..]
        };
        let direct = version.is_some_and(|v| matches!(v, "0.172.0" | "0.174.0"));
        let args = argv(&plan);
        if direct {
            assert_eq!(args[1], "--no-daemon");
        }
        assert_eq!(args[1 + usize::from(direct)..], *expected, "{version:?}");
    }
}

// TAUMINUS_CODEX_CLI=/path/to/codex cargo test -p tauminus-agents
// --lib codex_0_174_rejects_the_legacy_policy -- --ignored
#[test]
#[ignore = "requires the official Codex CLI 0.174.0 executable"]
#[expect(
    clippy::disallowed_methods,
    reason = "this synchronous test observes the external CLI parser"
)]
fn codex_0_174_rejects_the_legacy_policy() {
    let executable = fs::canonicalize(
        env::var_os("TAUMINUS_CODEX_CLI").expect("set the path to Codex CLI 0.174.0"),
    )
    .unwrap();
    let dir = env::temp_dir().join(format!("tauminus-codex-test-{:x}", rand::random::<u64>()));
    fs::create_dir(&dir).unwrap();
    let cli = || {
        let mut command = Command::new(&executable);
        command
            .env_clear()
            .current_dir(&dir)
            .env("CODEX_HOME", &dir)
            .env("HOME", &dir)
            .env("USERPROFILE", &dir)
            .envs(env::var_os("SystemRoot").map(|root| ("SystemRoot", root)));
        command
    };
    let version = cli().arg("--version").output();
    let control = cli().arg("--help").output();
    let candidate = plan(executable.to_str().unwrap(), &request(AgentCli::Codex, &[])).unwrap();
    let supervised = cli().args(&candidate.argv[1..]).arg("--help").output();
    fs::remove_dir_all(dir).unwrap();
    let version = version.unwrap();
    assert!(version.status.success());
    assert_eq!(
        String::from_utf8_lossy(&version.stdout).trim(),
        "codex-cli 0.174.0"
    );
    let control = control.unwrap();
    assert!(control.status.success());
    assert!(String::from_utf8_lossy(&control.stdout).contains("--ask-for-approval"));
    let supervised = supervised.unwrap();
    assert_eq!(supervised.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&supervised.stderr);
    assert!(
        stderr.contains("invalid value 'untrusted' for '--ask-for-approval"),
        "{stderr}"
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires the official Linux x86-64 musl Codex 0.143.0 binary and Python 3.11+"]
fn codex_0_143_keeps_supervised_approval_over_the_user_file() {
    verify_vendor_policy("0.143.0");
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires the selected official Linux Codex binary and Python 3.11+"]
fn modern_codex_keeps_supervision_over_the_user_file() {
    let version = env::var("TAUMINUS_CODEX_VERSION").expect("set the tested Codex release");
    assert!(matches!(
        version.as_str(),
        "0.149.0" | "0.172.0" | "0.174.0"
    ));
    verify_vendor_policy(&version);
}

#[cfg(target_os = "linux")]
#[expect(
    clippy::disallowed_methods,
    clippy::print_stdout,
    reason = "the offline fixture runs the real CLI and reports its policy and session IDs"
)]
fn verify_vendor_policy(version: &str) {
    let executable = fs::canonicalize(
        env::var_os("TAUMINUS_CODEX_CLI").expect("set the path to the official Codex executable"),
    )
    .unwrap();
    let found = FoundAgent {
        executable: executable.to_str().unwrap().to_owned(),
        version: Some(version.to_owned()),
    };
    let plan = plan_installed(&found, &request(AgentCli::Codex, &[])).unwrap();
    let mut runner = Command::new("python3");
    runner.arg(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/codex_policy.py"
    ));
    if version != "0.143.0" {
        runner.args(["--modern", version]);
    }
    let result = runner
        .args(plan.argv)
        .env_clear()
        .envs(plan.env)
        .env("PATH", env::var_os("PATH").unwrap_or_default())
        .output()
        .expect("run the Codex TUI policy fixture");
    let observed = String::from_utf8(result.stdout).unwrap();
    print!("{observed}");
    assert!(
        result.status.success(),
        "Codex policy fixture: {}\n{}",
        result.status,
        String::from_utf8_lossy(&result.stderr)
    );
    if version != "0.143.0" {
        let id = observed
            .lines()
            .find_map(|line| line.strip_prefix("Saved conversation "))
            .expect("vendor fixture returned a saved conversation");
        assert!(is_conversation_uuid(id));
        let resume = request(AgentCli::Codex, &["resume", id]);
        assert_eq!(
            plan_installed(&found, &resume),
            Err(LaunchError::CodexRequiresNewConversation(
                version.to_owned()
            ))
        );
    }
}

#[test]
fn guarded_codex_refuses_full_access_mode() {
    let agent = FoundAgent {
        executable: "/bin/codex".into(),
        version: Some("0.172.0".into()),
    };
    let mut launch = request(AgentCli::Codex, &[]);
    launch.mode = AgentMode::FullAccess;
    assert_eq!(
        plan_guarded_codex(&agent, &launch, "/bin/guard", "/tmp/socket", "/tmp/spool"),
        Err(LaunchError::NoRevocableMode)
    );
}

#[test]
fn guarded_codex_refuses_unallowlisted_args_at_plan_time() {
    let agent = FoundAgent {
        executable: "/bin/codex".into(),
        version: Some("0.172.0".into()),
    };
    let launch = request(AgentCli::Codex, &["--add-dir", "/srv"]);
    assert_eq!(
        plan_guarded_codex(&agent, &launch, "/bin/guard", "/tmp/socket", "/tmp/spool"),
        Err(LaunchError::Reserved {
            cli: AgentCli::Codex,
            flag: "--add-dir".into(),
        })
    );
    let allowed = request(
        AgentCli::Codex,
        &["--no-alt-screen", "--", "--add-dir", "/srv"],
    );
    assert!(
        plan_guarded_codex(&agent, &allowed, "/bin/guard", "/tmp/socket", "/tmp/spool").is_ok()
    );
}
