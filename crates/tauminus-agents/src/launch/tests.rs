// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::HashMap;
use std::sync::Mutex;

use tauminus_app::ports::BoxFuture;
use tauminus_app::settings::MemorySettingsStore;
use tauminus_domain::HostId;
use tauminus_domain::agent_status::{
    Activity, AgentState, Evidence, HostTime, ProcessReport, Stamp,
};
use tauminus_domain::settings::{Registry, Scope};

use super::*;
use crate::capability::{Support, matrix};

const AGENT: &str = "0123456789abcdef0123456789abcdef";
const SESSION: &str = "fedcba9876543210fedcba9876543210";

async fn settings() -> SettingsBook {
    SettingsBook::open_without_device(
        Registry::builtin(),
        Arc::new(MemorySettingsStore::new()),
        "test".into(),
    )
    .await
    .unwrap()
}

async fn worker_args(
    cli: AgentCli,
    saved: &[&str],
    caller: &[&str],
) -> Result<WorkerArgs, LaunchError> {
    let book = settings().await;
    if !saved.is_empty() {
        let key = format!("agents.{}Args", cli.command().unwrap());
        book.write(
            &Scope::App,
            &key,
            Value::Text(serde_json::to_string(saved).unwrap()),
        )
        .await
        .unwrap();
    }
    WorkerArgs::from_settings(&book, HostRef::Local, cli, request(cli, caller).args)
}

#[tokio::test]
async fn worker_arguments_check_the_caller_even_after_a_saved_separator() {
    let cli = AgentCli::Codex;
    let result = worker_args(cli, &["--"], &["--yolo"]).await;
    assert_eq!(
        result.err(),
        Some(LaunchError::Reserved {
            cli,
            flag: "--yolo".into(),
        })
    );
}

async fn assert_worker_flag_refused(cli: AgentCli, words: &[&str], flag: &str) {
    for (saved, caller) in [(words, &[][..]), (&[][..], words)] {
        assert_eq!(
            worker_args(cli, saved, caller).await.err(),
            Some(LaunchError::Reserved {
                cli,
                flag: flag.into()
            }),
            "{cli} {flag}"
        );
    }
}

#[tokio::test]
async fn worker_arguments_refuse_owned_flags_from_either_source_by_name() {
    use AgentCli::{ClaudeCode, Codex};
    for (cli, words, flag) in [
        (ClaudeCode, &["--settings=private"][..], "--settings"),
        (
            ClaudeCode,
            &["--permission-mode=bypassPermissions"],
            "--permission-mode",
        ),
        (
            ClaudeCode,
            &["--dangerously-skip-permissions"],
            "--dangerously-skip-permissions",
        ),
        (Codex, &["-a", "never"], "-a"),
        (Codex, &["-s", "danger-full-access"], "-s"),
        (Codex, &["--yolo"], "--yolo"),
        (Codex, &["--approve-for-me"], "--approve-for-me"),
        (Codex, &["--not-so-yolo"], "--not-so-yolo"),
        (
            Codex,
            &["--approvals-reviewer", "auto-review"],
            "--approvals-reviewer",
        ),
        (
            Codex,
            &["--approvals-reviewer=auto_review"],
            "--approvals-reviewer",
        ),
        (Codex, &["-c", "approvals_reviewer=auto_review"], "-c"),
        (
            Codex,
            &["-cdefault_permissions=':danger-full-access'"],
            "-c",
        ),
        (Codex, &["--config", "permissions.foo=private"], "--config"),
        (Codex, &["--last"], "--last"),
        (Codex, &["--ephemeral"], "--ephemeral"),
        (Codex, &["--cd=private"], "--cd"),
        (Codex, &["-Cprivate"], "-C"),
        (Codex, &["--worktree"], "--worktree"),
        (Codex, &["--add-dir=private"], "--add-dir"),
        (Codex, &["--trust"], "--trust"),
        (Codex, &["--ignore-rules"], "--ignore-rules"),
        (Codex, &["--ignore-user-config"], "--ignore-user-config"),
        (Codex, &["-c", "hooks.state=private"], "-c"),
        (Codex, &["--config=approval_policy=never"], "--config"),
        (ClaudeCode, &["--resume=private"], "--resume"),
        (ClaudeCode, &["-r", "private"], "-r"),
        (ClaudeCode, &["--continue"], "--continue"),
        (ClaudeCode, &["-c"], "-c"),
        (ClaudeCode, &["--print"], "--print"),
        (ClaudeCode, &["-p"], "-p"),
        (ClaudeCode, &["--fork-session"], "--fork-session"),
        (
            ClaudeCode,
            &["--no-session-persistence"],
            "--no-session-persistence",
        ),
        (ClaudeCode, &["--worktree=private"], "--worktree"),
        (ClaudeCode, &["-w"], "-w"),
        (ClaudeCode, &["--from-pr=1"], "--from-pr"),
        (ClaudeCode, &["--add-dir=private"], "--add-dir"),
        (
            ClaudeCode,
            &["--permission-prompt-tool=private"],
            "--permission-prompt-tool",
        ),
        (
            ClaudeCode,
            &["--permission-prompts=none"],
            "--permission-prompts",
        ),
    ] {
        assert_worker_flag_refused(cli, words, flag).await;
    }
    assert!(worker_args(Codex, &["-c"], &["model=o3"]).await.is_ok());
    assert_eq!(
        worker_args(Codex, &["-c"], &["hooks.Stop=private"])
            .await
            .err(),
        Some(LaunchError::Reserved {
            cli: Codex,
            flag: "-c".into()
        })
    );
}

#[tokio::test]
async fn worker_codex_keeps_subcommands_out_of_the_prompt() {
    let cli = AgentCli::Codex;
    for command in [
        "agents",
        "exec",
        "e",
        "review",
        "login",
        "logout",
        "mcp",
        "plugin",
        "app-server",
        "remote-control",
        "completion",
        "update",
        "doctor",
        "sandbox",
        "debug",
        "resume",
        "queue",
        "archive",
        "delete",
        "migrate-rollouts",
        "migrate-nfs-db",
        "unarchive",
        "fork",
        "exec-server",
        "features",
        "help",
        "app",
        "cloud",
        "cloud-tasks",
        "apply",
        "a",
        "tcp-tunnel",
        "git-credential",
        "execpolicy",
        "responses-api-proxy",
        "mcp-server",
        "stdio-to-uds",
    ] {
        assert_worker_flag_refused(cli, &["task", command, "private"], command).await;
        assert_eq!(
            tauminus_domain::agent_launch::first_disallowed_codex_arg(["task", command]),
            (command != "resume").then_some(command),
            "{command}"
        );
        let mut req = request(cli, &["task", command]);
        req.mode = AgentMode::Yolo;
        assert_eq!(
            direct_plan("codex", &req),
            Err(LaunchError::UnsupportedYoloArguments),
            "{command}"
        );
    }
    assert!(plan("codex", &request(cli, &["resume", "--last"])).is_ok());
    for args in [
        &["-m", "resume"][..],
        &["--model=resume"],
        &["--model", "fork"],
        &["-i", "review"],
        &["--output-schema", "help"],
        &["--", "resume", "private"],
    ] {
        assert!(worker_args(cli, &[], args).await.is_ok(), "{args:?}");
    }
    assert_worker_flag_refused(cli, &["-m", "resume", "fork"], "fork").await;
    assert_worker_flag_refused(cli, &["--model=x", "review"], "review").await;
}

#[tokio::test]
async fn worker_arguments_keep_gemini_and_opencode_on_the_selected_session() {
    use AgentCli::{GeminiCli, OpenCode};
    for (cli, flags) in [
        (
            GeminiCli,
            [
                "--resume",
                "-r",
                "--worktree",
                "-w",
                "--include-directories",
            ],
        ),
        (OpenCode, ["--session", "-s", "--continue", "-c", "--fork"]),
    ] {
        for flag in flags {
            assert_worker_flag_refused(cli, &[flag], flag).await;
            assert!(plan("agent", &request(cli, &[flag])).is_ok());
            if cli == OpenCode {
                assert_worker_flag_refused(cli, &["--", flag], "positional argument").await;
            } else {
                assert!(worker_args(cli, &[], &["--", flag]).await.is_ok());
            }
        }
        assert!(worker_args(cli, &[], &["-mworker-session"]).await.is_ok());
    }
    assert_worker_flag_refused(GeminiCli, &["--resume=private"], "--resume").await;
    assert_worker_flag_refused(OpenCode, &["-sprivate"], "-s").await;
}

#[tokio::test]
async fn opencode_refuses_approval_bypasses_for_every_launch() {
    let cli = AgentCli::OpenCode;
    for flag in ["--auto", "--yolo", "--dangerously-skip-permissions"] {
        let err = plan("opencode", &request(cli, &[flag])).unwrap_err();
        assert_eq!(
            err,
            LaunchError::Reserved {
                cli,
                flag: flag.into()
            }
        );
        assert!(err.to_string().contains(flag));
        assert_worker_flag_refused(cli, &[flag], flag).await;
        assert_worker_flag_refused(cli, &[&format!("{flag}=true")], flag).await;
    }
}

#[tokio::test]
async fn worker_opencode_refuses_operands_but_keeps_option_values() {
    let cli = AgentCli::OpenCode;
    for words in [
        &["/other/private project"][..],
        &["serve"],
        &["run"],
        &[""],
        &["-"],
        &["--model", "provider/model", "other"],
        &["--agent=agent", "other"],
        &["-mworker", "other"],
        &["--print-logs", "other"],
        &["--", "other"],
        &["--", "--model", "value"],
    ] {
        assert_worker_flag_refused(cli, words, "positional argument").await;
        assert!(plan("opencode", &request(cli, words)).is_ok());
    }
    assert_worker_flag_refused(cli, &["--server=private"], "--server").await;
    assert_worker_flag_refused(cli, &["--model", "--server", "private"], "--server").await;
    assert!(plan("opencode", &request(cli, &["--server", "private"])).is_ok());
    assert!(
        worker_args(cli, &["--"], &["--model", "value"])
            .await
            .is_err()
    );
    for flag in [
        "--log-level",
        "--port",
        "--hostname",
        "--mdns-domain",
        "--cors",
        "--model",
        "-m",
        "--prompt",
        "--agent",
        "--replay-limit",
        "--command",
        "--format",
        "--file",
        "-f",
        "--title",
        "--attach",
        "--password",
        "-p",
        "--username",
        "-u",
        "--dir",
        "--variant",
    ] {
        let args = [flag, "value"];
        for (saved, caller) in [(&args[..], &[][..]), (&[][..], &args[..])] {
            let worker = worker_args(cli, saved, caller)
                .await
                .unwrap()
                .into_request("/work".into());
            assert_eq!(worker.args, args);
        }
    }
    assert!(
        worker_args(cli, &["--model=x"], &["-mvalue", "--"])
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn worker_arguments_cannot_redirect_or_detach_the_session() {
    use AgentCli::{ClaudeCode, Codex};
    for (cli, flag) in [
        (Codex, "--cloud"),
        (Codex, "--env"),
        (Codex, "--remote"),
        (Codex, "--remote-auth-token-env"),
        (ClaudeCode, "--bg"),
        (ClaudeCode, "--background"),
        (ClaudeCode, "--cloud"),
        (ClaudeCode, "--environment"),
        (ClaudeCode, "--teleport"),
        (ClaudeCode, "--desktop"),
        (ClaudeCode, "--tmux"),
    ] {
        assert_worker_flag_refused(cli, &[flag], flag).await;
        assert!(plan("agent", &request(cli, &[flag])).is_ok());
    }
}

#[tokio::test]
async fn worker_arguments_keep_local_remote_control_and_code_loading_options() {
    let claude = [
        "--remote-control",
        "--mcp-config",
        "{}",
        "--plugin-dir",
        "plugins",
        "--plugin-url",
        "https://example.invalid/plugin.zip",
        "--agents",
        "{}",
    ];
    let codex = [
        "-c",
        "notify=[]",
        "-c",
        "mcp_servers.test.command='example'",
    ];
    for (cli, words) in [
        (AgentCli::ClaudeCode, &claude[..]),
        (AgentCli::Codex, &codex[..]),
    ] {
        let checked = worker_args(cli, words, &[]).await.unwrap();
        assert_eq!(checked.into_request("/work".into()).args, words);
    }
}

#[tokio::test]
async fn worker_arguments_use_the_saved_host_snapshot_and_preserve_literal_words() {
    let book = settings().await;
    let id = HostId::parse("test").unwrap();
    book.write(
        &Scope::Host(id.clone()),
        "agents.claudeArgs",
        Value::Text(r#"["--model","a b",""]"#.into()),
    )
    .await
    .unwrap();
    let host = HostRef::Saved(id);
    let checked = WorkerArgs::from_settings(
        &book,
        host.clone(),
        AgentCli::ClaudeCode,
        vec![String::new(), "literal $HOME".into()],
    )
    .unwrap();
    book.reset("agents.claudeArgs").await.unwrap();
    let worker = checked.into_request("/work".into());
    assert_eq!(worker.host, host);
    assert_eq!(worker.cli, AgentCli::ClaudeCode);
    assert_eq!(worker.args, ["--model", "a b", "", "", "literal $HOME"]);
}

#[tokio::test]
async fn worker_arguments_share_limits_and_reject_nul() {
    let cli = AgentCli::Codex;
    assert_eq!(
        worker_args(cli, &["x"], &[""; MAX_ARGS]).await.err(),
        Some(LaunchError::TooManyArgs)
    );
    assert_eq!(
        worker_args(cli, &["x"], &[&"x".repeat(MAX_ARG_BYTES)])
            .await
            .err(),
        Some(LaunchError::ArgsTooLong)
    );
    assert_eq!(
        worker_args(cli, &[], &["a\0b"]).await.err(),
        Some(LaunchError::Nul)
    );
}

#[test]
fn launch_debug_hides_the_command_conversation_and_environment() {
    let mut req = request(AgentCli::ClaudeCode, &["private-argument"]);
    req.conversation = Some("11111111-1111-4111-8111-111111111111".into());
    req.executable = Some("/private-program".into());
    let mut plan = plan("/private-program", &req).unwrap();
    plan.argv.push("private-task".into());
    plan.env.push(("AUTH", "private-credential".into()));
    for text in [
        format!("{req:?}"),
        format!("{req:#?}"),
        format!("{plan:?}"),
        format!("{plan:#?}"),
    ] {
        assert!(text.contains("ClaudeCode"));
        for word in [
            "private-",
            AGENT,
            SESSION,
            req.conversation.as_deref().unwrap(),
        ] {
            assert!(!text.contains(word));
        }
    }
}

fn request(cli: AgentCli, args: &[&str]) -> LaunchRequest {
    LaunchRequest {
        cli,
        mode: AgentMode::Normal,
        args: args.iter().map(|&a| a.to_owned()).collect(),
        agent: LaunchToken::parse(AGENT).unwrap(),
        session: Some(LaunchToken::parse(SESSION).unwrap()),
        family: OsFamily::Posix,
        executable: None,
        conversation: None,
    }
}

fn argv(plan: &LaunchPlan) -> Vec<&str> {
    plan.argv.iter().map(String::as_str).collect()
}

#[test]
fn yolo_args_and_plan_use_full_access_flags_for_every_cli() {
    let empty: &[&str] = &[];
    assert_eq!(
        yolo_args(AgentCli::ClaudeCode),
        &["--permission-mode", "bypassPermissions"]
    );
    assert_eq!(
        yolo_args(AgentCli::Codex),
        &["--dangerously-bypass-approvals-and-sandbox"]
    );
    assert_eq!(yolo_args(AgentCli::GeminiCli), &["--yolo"]);
    assert_eq!(yolo_args(AgentCli::OpenCode), empty);
    assert_eq!(yolo_args(AgentCli::Custom), empty);

    let golden: [(AgentCli, &str, &[&str]); 5] = [
        (
            AgentCli::ClaudeCode,
            "/bin/claude",
            &["--permission-mode", "bypassPermissions"],
        ),
        (
            AgentCli::Codex,
            "/bin/codex",
            &["--dangerously-bypass-approvals-and-sandbox"],
        ),
        (AgentCli::GeminiCli, "/bin/gemini", &["--yolo"]),
        (AgentCli::OpenCode, "/bin/opencode", &[]),
        (AgentCli::Custom, "/opt/agent/run", &[]),
    ];

    for (cli, executable, full_access) in golden {
        let mut req = request(cli, &["--model", "opus"]);
        if cli == AgentCli::Custom {
            req.executable = Some(executable.to_owned());
        }

        let normal = direct_plan(executable, &req).unwrap();
        assert_eq!(normal.cli, cli);
        assert_eq!(normal.mode, Some(AgentMode::Normal), "{cli}");
        assert_eq!(argv(&normal), [executable, "--model", "opus"], "{cli}");

        req.mode = AgentMode::Yolo;
        assert_eq!(
            plan(executable, &req),
            Err(LaunchError::UnverifiedElevation)
        );
        if full_access.is_empty() {
            assert!(direct_plan(executable, &req).is_err());
            continue;
        }
        let full = direct_plan(executable, &req).unwrap();
        assert_eq!(full.mode, Some(AgentMode::Yolo), "{cli}");
        let expected = [&[executable], full_access, &["--model", "opus"]].concat();
        assert_eq!(argv(&full), expected, "{cli} full-access");
    }
}

#[test]
fn reserved_approval_flags_stay_refused_in_full_access_mode() {
    // Reserved approval/bypass flags remain rejected from user args even in
    // YOLO mode: only Tauminus's LaunchRequest::mode sets them.
    for (cli, args, expected_flag) in [
        (
            AgentCli::ClaudeCode,
            &["--permission-mode", "bypassPermissions"][..],
            "--permission-mode",
        ),
        (
            AgentCli::Codex,
            &["--dangerously-bypass-approvals-and-sandbox"][..],
            "--dangerously-bypass-approvals-and-sandbox",
        ),
        (AgentCli::GeminiCli, &["--yolo"][..], "--yolo"),
    ] {
        let mut req = request(cli, args);
        req.mode = AgentMode::Yolo;
        assert_eq!(
            direct_plan("agent", &req),
            Err(LaunchError::Reserved {
                cli,
                flag: expected_flag.to_owned(),
            }),
            "{cli} full-access reserved user args"
        );
    }
}

#[test]
fn claude_code_launches_with_its_own_status_reports_and_no_settings() {
    for (family, program) in [
        (OsFamily::Posix, "/bin/claude"),
        (OsFamily::Windows, r"C:\bin\claude.exe"),
    ] {
        let mut request = request(AgentCli::ClaudeCode, &[]);
        request.family = family;
        let plan = plan(program, &request).unwrap();
        assert!(!plan.argv.iter().any(|a| a == "--settings"));
        assert_eq!(plan.status, Source::Osc7501);
    }
}

#[test]
fn a_custom_command_reports_its_process_only_and_shows_unknown() {
    let mut custom = request(AgentCli::Custom, &["--fast"]);
    custom.executable = Some("/opt/agent/run".into());
    let plan = plan("/opt/agent/run", &custom).unwrap();
    assert_eq!(argv(&plan), ["/opt/agent/run", "--fast"]);
    assert_eq!(plan.status, Source::Process);
    // With the process as its only source, a running agent is Unknown.
    let state = AgentState::launched(HostTime(1)).apply(Evidence::Process(
        Stamp {
            seq: 1,
            at: HostTime(2),
        },
        ProcessReport::Running,
    ));
    assert_eq!(state.activity(), Activity::Unknown);
    assert_eq!(
        plan_or_error(&request(AgentCli::Custom, &[])),
        Err(LaunchError::BadExecutable)
    );
}

fn plan_or_error(request: &LaunchRequest) -> Result<LaunchPlan, LaunchError> {
    plan(request.executable.as_deref().unwrap_or_default(), request)
}

#[test]
fn user_arguments_cannot_set_the_hook_or_approval_flags_again() {
    let refused: [(AgentCli, &[&str], &str); 23] = [
        (
            AgentCli::ClaudeCode,
            &["--permission-mode", "bypassPermissions"],
            "--permission-mode",
        ),
        (
            AgentCli::ClaudeCode,
            &["--permission-mode=plan"],
            "--permission-mode",
        ),
        (AgentCli::ClaudeCode, &["--settings", "{}"], "--settings"),
        (
            AgentCli::ClaudeCode,
            &["--dangerously-skip-permissions"],
            "--dangerously-skip-permissions",
        ),
        (
            AgentCli::Codex,
            &["--ask-for-approval", "never"],
            "--ask-for-approval",
        ),
        (AgentCli::Codex, &["-a", "never"], "-a"),
        (AgentCli::Codex, &["-anever"], "-a"),
        (
            AgentCli::Codex,
            &["--sandbox=danger-full-access"],
            "--sandbox",
        ),
        (AgentCli::Codex, &["--full-auto"], "--full-auto"),
        (
            AgentCli::Codex,
            &["--dangerously-bypass-approvals-and-sandbox"],
            "--dangerously-bypass-approvals-and-sandbox",
        ),
        (AgentCli::Codex, &["-c", "approval_policy=never"], "-c"),
        // Only the flag is named, never the value it carries.
        (AgentCli::Codex, &["-capproval_policy=never"], "-c"),
        (
            AgentCli::Codex,
            &["--config", "hooks.PreToolUse=[]"],
            "--config",
        ),
        (
            AgentCli::Codex,
            &["--config=sandbox_mode=danger-full-access"],
            "--config",
        ),
        (AgentCli::GeminiCli, &["--yolo"], "--yolo"),
        (
            AgentCli::GeminiCli,
            &["--approvalMode", "yolo"],
            "--approvalMode",
        ),
        (AgentCli::GeminiCli, &["-dy"], "-y"),
        // Aliases and tools approved ahead of time turn approvals off too.
        (AgentCli::Codex, &["--yolo"], "--yolo"),
        (
            AgentCli::ClaudeCode,
            &["--allowedTools", "Bash(*)"],
            "--allowedTools",
        ),
        (
            AgentCli::ClaudeCode,
            &["--allowed-tools=Bash"],
            "--allowed-tools",
        ),
        (
            AgentCli::GeminiCli,
            &["--allowed-tools", "run_shell_command"],
            "--allowed-tools",
        ),
        // TOML lets the key be quoted or spaced.
        (AgentCli::Codex, &["-c", "\"approval_policy\"=never"], "-c"),
        (AgentCli::Codex, &["-c", " sandbox_mode = \"x\""], "-c"),
    ];
    for (cli, args, flag) in refused {
        let found = direct_plan("agent", &request(cli, args)).unwrap_err();
        assert_eq!(
            found,
            LaunchError::Reserved {
                cli,
                flag: flag.to_owned()
            },
            "{cli} {args:?}"
        );
    }
}

#[test]
fn other_flags_values_and_operands_after_a_double_dash_pass() {
    let allowed: [(AgentCli, &[&str]); 7] = [
        (
            AgentCli::ClaudeCode,
            &["--model", "opus", "--", "--settings"],
        ),
        (AgentCli::ClaudeCode, &["-p", "explain"]),
        (AgentCli::Codex, &["-c", "model=o3"]),
        // The rest of a cluster after a flag that takes a value is its value.
        (AgentCli::Codex, &["-mgpt-5-codex"]),
        (AgentCli::Codex, &["resume", "--last"]),
        (AgentCli::GeminiCli, &["-m", "gemini-2.5-pro", "--", "-y"]),
        (AgentCli::OpenCode, &["-a", "--", "--yolo"]),
    ];
    for (cli, args) in allowed {
        assert!(
            direct_plan("agent", &request(cli, args)).is_ok(),
            "{cli} {args:?}"
        );
    }
}

#[test]
fn arguments_stay_within_their_limits() {
    let many: Vec<&str> = vec!["x"; MAX_ARGS + 1];
    assert_eq!(
        plan("agent", &request(AgentCli::OpenCode, &many)),
        Err(LaunchError::TooManyArgs)
    );
    let at_limit: Vec<&str> = vec!["x"; MAX_ARGS];
    assert!(plan("agent", &request(AgentCli::OpenCode, &at_limit)).is_ok());
    let long = "x".repeat(MAX_ARG_BYTES + 1);
    assert_eq!(
        plan("agent", &request(AgentCli::OpenCode, &[&long])),
        Err(LaunchError::ArgsTooLong)
    );
    assert_eq!(
        plan("agent", &request(AgentCli::OpenCode, &["a\0b"])),
        Err(LaunchError::Nul)
    );
}

#[test]
fn the_environment_names_the_launch_and_session_and_holds_nothing_else() {
    for cli in AgentCli::ALL {
        let plan = direct_plan("agent", &request(cli, &[])).unwrap();
        assert_eq!(
            plan.env,
            [
                ("TAUMINUS_AGENT", AGENT.to_owned()),
                ("TAUMINUS_SESSION", SESSION.to_owned())
            ],
            "{cli}"
        );
    }
    let mut plain = request(AgentCli::Codex, &[]);
    plain.session = None;
    assert_eq!(
        direct_plan("codex", &plain).unwrap().env,
        [("TAUMINUS_AGENT", AGENT.to_owned())]
    );
}

#[test]
fn the_matrix_marks_what_each_agent_lacks_with_a_reason() {
    for caps in [None, Some(OsFamily::Posix), Some(OsFamily::Windows)]
        .into_iter()
        .flat_map(matrix)
    {
        assert_eq!(caps.launch, Support::Available, "{}", caps.cli);
        for support in [caps.structured, caps.resume, caps.pre_tool_hook] {
            if let Support::Unavailable(reason)
            | Support::NeedsConsent(reason)
            | Support::Limited(reason) = support
            {
                assert!(!reason.is_empty(), "{}", caps.cli);
            }
        }
        // Every status source says what limits it.
        assert!(caps.status_note.is_some(), "{}", caps.cli);
    }
    assert_eq!(capabilities(AgentCli::Custom, None).status, Source::Process);
    assert!(matches!(
        capabilities(AgentCli::Codex, None).pre_tool_hook,
        Support::NeedsConsent(_)
    ));
}

#[test]
fn the_matrix_follows_the_host_os_for_claude_code_hooks() {
    let posix = capabilities(AgentCli::ClaudeCode, Some(OsFamily::Posix));
    assert_eq!(posix.status, Source::Osc7501);
    assert_eq!(posix.pre_tool_hook, Support::Available);
    let windows = capabilities(AgentCli::ClaudeCode, Some(OsFamily::Windows));
    assert_eq!(windows.status, Source::Osc7501);
    assert!(matches!(windows.pre_tool_hook, Support::Unavailable(_)));
    let mut request = request(AgentCli::ClaudeCode, &[]);
    request.family = OsFamily::Windows;
    assert_eq!(plan("claude.exe", &request).unwrap().status, windows.status);
    // Before the host's OS is known, the hook is limited to POSIX hosts.
    let unknown = capabilities(AgentCli::ClaudeCode, None);
    assert!(matches!(unknown.pre_tool_hook, Support::Limited(_)));
    // The other agents do not depend on the host's OS.
    for cli in AgentCli::ALL
        .into_iter()
        .filter(|&c| c != AgentCli::ClaudeCode)
    {
        let any = capabilities(cli, None);
        assert_eq!(capabilities(cli, Some(OsFamily::Posix)), any, "{cli}");
        assert_eq!(capabilities(cli, Some(OsFamily::Windows)), any, "{cli}");
    }
}

/// An inventory that answers from a table and counts its calls.
#[derive(Default)]
struct Inventory {
    granted: Option<FoundAgent>,
    found: Mutex<HashMap<AgentCli, Option<FoundAgent>>>,
    refreshed: Mutex<HashMap<AgentCli, Result<Option<FoundAgent>, InventoryError>>>,
    finds: Mutex<usize>,
    refreshes: Mutex<Vec<AgentCli>>,
}

impl AgentInventory for Inventory {
    fn yolo_allowed<'a>(&'a self, _cli: AgentCli, found: &'a FoundAgent) -> BoxFuture<'a, bool> {
        Box::pin(async move { self.granted.as_ref() == Some(found) })
    }
    fn find<'a>(
        &'a self,
        _host: &'a HostRef,
        cli: AgentCli,
    ) -> BoxFuture<'a, Result<Option<FoundAgent>, InventoryError>> {
        *self.finds.lock().unwrap() += 1;
        let found = self.found.lock().unwrap().get(&cli).cloned().flatten();
        Box::pin(async move { Ok(found) })
    }

    fn refresh<'a>(
        &'a self,
        _host: &'a HostRef,
        cli: AgentCli,
    ) -> BoxFuture<'a, Result<Option<FoundAgent>, InventoryError>> {
        self.refreshes.lock().unwrap().push(cli);
        let result = self
            .refreshed
            .lock()
            .unwrap()
            .get(&cli)
            .cloned()
            .unwrap_or(Ok(None));
        Box::pin(async move { result })
    }
}

fn found(executable: &str) -> FoundAgent {
    FoundAgent {
        executable: executable.into(),
        version: Some("1.0.0".into()),
    }
}

fn host() -> HostRef {
    HostRef::Saved(HostId::parse("web-1").unwrap())
}

#[tokio::test]
async fn an_agent_absent_from_the_inventory_has_no_plan() {
    let inventory = Arc::new(Inventory::default());
    inventory.found.lock().unwrap().insert(
        AgentCli::Codex,
        Some(FoundAgent {
            executable: "/usr/bin/codex".into(),
            version: Some("0.143.0".into()),
        }),
    );
    let launcher = Launcher::new(inventory.clone());
    let error = launcher
        .plan(&host(), "web-1", &request(AgentCli::ClaudeCode, &[]))
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "Not installed on web-1");
    let plan = launcher
        .plan(&host(), "web-1", &request(AgentCli::Codex, &[]))
        .await
        .unwrap();
    assert_eq!(plan.argv[0], "/usr/bin/codex");
    // A custom command never asks the inventory.
    let mut custom = request(AgentCli::Custom, &[]);
    custom.executable = Some("/opt/run".into());
    launcher.plan(&host(), "web-1", &custom).await.unwrap();
    custom.family = OsFamily::Windows;
    assert_eq!(
        launcher.plan(&host(), "web-1", &custom).await,
        Err(LaunchError::BadCustomExecutable)
    );
    custom.executable = Some(r"C:\Apps\agent.exe".into());
    launcher.plan(&host(), "web-1", &custom).await.unwrap();
    assert_eq!(*inventory.finds.lock().unwrap(), 2);
}

#[tokio::test]
async fn a_launch_not_found_checks_that_agent_once_and_plans_again_with_what_it_found() {
    let inventory = Arc::new(Inventory::default());
    let launcher = Launcher::new(inventory.clone());
    let retried = request(AgentCli::ClaudeCode, &["--model", "opus"]);
    let planned = |executable: &str| plan(executable, &retried).unwrap();
    let cases = [
        (
            Ok(Some(found("/usr/local/bin/claude"))),
            Recheck::Ready {
                agent: found("/usr/local/bin/claude"),
                plan: planned("/usr/local/bin/claude"),
                moved: true,
            },
        ),
        (
            Ok(Some(found("/usr/bin/claude"))),
            Recheck::Ready {
                agent: found("/usr/bin/claude"),
                plan: planned("/usr/bin/claude"),
                moved: false,
            },
        ),
        // A malformed path from the refresh is refused like any other.
        (
            Ok(Some(found(""))),
            Recheck::Refused {
                agent: found(""),
                error: LaunchError::BadExecutable,
            },
        ),
        (
            Ok(Some(found("/usr/bin/cla\nude"))),
            Recheck::Refused {
                agent: found("/usr/bin/cla\nude"),
                error: LaunchError::BadExecutable,
            },
        ),
        (
            Ok(None),
            Recheck::NotInstalled(LaunchError::NotInstalled {
                cli: AgentCli::ClaudeCode,
                host: "web-1".into(),
            }),
        ),
        (
            Err(InventoryError("timed out".into())),
            Recheck::Failed(InventoryError("timed out".into())),
        ),
    ];
    for (answer, expected) in cases {
        inventory.refreshes.lock().unwrap().clear();
        inventory
            .refreshed
            .lock()
            .unwrap()
            .insert(AgentCli::ClaudeCode, answer);
        let recheck = launcher
            .recheck(&host(), "web-1", &retried, "/usr/bin/claude")
            .await;
        assert_eq!(recheck, expected);
        assert_eq!(*inventory.refreshes.lock().unwrap(), [AgentCli::ClaudeCode]);
    }
    // The arguments are planned again too.
    inventory
        .refreshed
        .lock()
        .unwrap()
        .insert(AgentCli::ClaudeCode, Ok(Some(found("/usr/bin/claude"))));
    let mut unavailable = request(AgentCli::ClaudeCode, &[]);
    unavailable.mode = AgentMode::Yolo;
    assert!(matches!(
        launcher
            .recheck(&host(), "web-1", &unavailable, "/usr/bin/claude")
            .await,
        Recheck::Refused {
            error: LaunchError::NoRevocableMode,
            ..
        }
    ));
    let refused = request(AgentCli::ClaudeCode, &["--settings", "{}"]);
    assert!(matches!(
        launcher
            .recheck(&host(), "web-1", &refused, "/usr/bin/claude")
            .await,
        Recheck::Refused {
            error: LaunchError::Reserved { .. },
            ..
        }
    ));
    inventory.refreshes.lock().unwrap().clear();
    let mut custom = request(AgentCli::Custom, &[]);
    custom.executable = Some("/opt/run".into());
    assert_eq!(
        launcher
            .recheck(&host(), "web-1", &custom, "/opt/run")
            .await,
        Recheck::NotChecked
    );
    assert!(inventory.refreshes.lock().unwrap().is_empty());
}

#[test]
fn a_claude_code_launch_names_its_conversation_with_a_validated_uuid_only() {
    let id = "4f2c1a90-7b3e-4d6a-9c10-2e8b5d7f3a61";
    let mut launch = request(AgentCli::ClaudeCode, &["--model", "x"]);
    launch.conversation = Some(id.to_owned());
    let plan = plan("/usr/bin/claude", &launch).unwrap();
    // Before the user's words.
    assert_eq!(
        plan.argv,
        ["/usr/bin/claude", "--session-id", id, "--model", "x"]
    );
    // Anything that is not a lower-case hex UUID is refused, whole.
    for bad in [
        "",
        "abc",
        "4F2C1A90-7B3E-4D6A-9C10-2E8B5D7F3A61",
        "4f2c1a90-7b3e-4d6a-9c10-2e8b5d7f3a6",
        "4f2c1a90-7b3e-4d6a-9c10-2e8b5d7f3a611",
        "4f2c1a907b3e4d6a9c102e8b5d7f3a61----",
        "--dangerously-skip-permissions-aaaaaaaaaaaaaa",
        "4f2c1a90-7b3e-4d6a-9c10-2e8b5d7f3a6g",
    ] {
        launch.conversation = Some(bad.to_owned());
        assert_eq!(
            plan_of(&launch),
            Err(LaunchError::BadConversation),
            "{bad:?}"
        );
    }
    // No other agent takes an id at launch.
    for cli in [AgentCli::Codex, AgentCli::GeminiCli, AgentCli::OpenCode] {
        let mut other = request(cli, &[]);
        other.conversation = Some(id.to_owned());
        assert_eq!(plan_of(&other), Err(LaunchError::BadConversation), "{cli}");
    }
    // The user cannot pass the flag: it would undo the launch's own.
    let user = request(AgentCli::ClaudeCode, &["--session-id", id]);
    assert!(matches!(
        plan_of(&user),
        Err(LaunchError::Reserved { flag, .. }) if flag == "--session-id"
    ));
}

fn plan_of(request: &LaunchRequest) -> Result<(), LaunchError> {
    direct_plan("/usr/bin/agent", request).map(drop)
}

#[test]
fn interactive_normal_uses_the_cli_policy_and_yolo_requires_a_verified_release() {
    for (cli, version) in [
        (AgentCli::Codex, "0.175.0"),
        (AgentCli::ClaudeCode, "2.1.55"),
        (AgentCli::GeminiCli, "0.20.0"),
    ] {
        let mut req = request(cli, &["--model", "test"]);
        req.mode = AgentMode::Normal;
        let normal = plan("cli", &req).unwrap();
        assert_eq!(normal.argv, ["cli", "--model", "test"]);
        assert_eq!(normal.mode, Some(AgentMode::Normal));
        let mut tool = found("/bin/agent");
        tool.version = Some(version.into());
        assert!(supports_yolo(cli, &tool));
        tool.version = None;
        assert!(!supports_yolo(cli, &tool));
        tool.version = Some("99.0.0".into());
        assert!(!supports_yolo(cli, &tool));
    }
}

/// YOLO for Codex follows its verified list: a release that no fixture checked
/// is not offered (#1040). Each blocker says why.
#[test]
fn yolo_says_why_a_found_tool_is_not_offered() {
    let with = |version: Option<&str>| FoundAgent {
        version: version.map(Into::into),
        ..found("/bin/agent")
    };
    for (cli, version, blocker) in [
        (AgentCli::Codex, Some("0.179.0"), None),
        (AgentCli::Codex, Some("0.175.0"), None),
        (
            AgentCli::Codex,
            Some("0.176.0"),
            Some(YoloBlocker::UnverifiedVersion),
        ),
        (AgentCli::Codex, Some("0.180.0"), None),
        (
            AgentCli::Codex,
            Some("0.181.0"),
            Some(YoloBlocker::UnverifiedVersion),
        ),
        (
            AgentCli::Codex,
            Some("0.179.0-alpha.2"),
            Some(YoloBlocker::UnverifiedVersion),
        ),
        (
            AgentCli::Codex,
            Some("0.179.0+build"),
            Some(YoloBlocker::UnverifiedVersion),
        ),
        (
            AgentCli::Codex,
            Some("latest"),
            Some(YoloBlocker::UnknownVersion),
        ),
        (AgentCli::Codex, None, Some(YoloBlocker::UnknownVersion)),
        (AgentCli::ClaudeCode, Some("2.1.355"), None),
        (
            AgentCli::ClaudeCode,
            Some("3.0.0"),
            Some(YoloBlocker::UnverifiedVersion),
        ),
        (
            AgentCli::GeminiCli,
            Some("0.19.0"),
            Some(YoloBlocker::UnverifiedVersion),
        ),
        (
            AgentCli::OpenCode,
            Some("2.6.3"),
            Some(YoloBlocker::NoApprovalMode),
        ),
        (
            AgentCli::Custom,
            Some("1.0.0"),
            Some(YoloBlocker::NoApprovalMode),
        ),
    ] {
        let tool = with(version);
        assert_eq!(yolo_blocker(cli, &tool), blocker, "{cli:?} {version:?}");
        assert_eq!(supports_yolo(cli, &tool), blocker.is_none());
    }
}

#[tokio::test]
async fn a_local_grant_only_elevates_verified_interactive_arguments() {
    for (cli, version, refused) in [
        (
            AgentCli::ClaudeCode,
            "2.1.55",
            &[
                &["--print", "hello"][..],
                &["-p", "hello"],
                &["--from-pr", "1"],
            ][..],
        ),
        (
            AgentCli::GeminiCli,
            "0.20.0",
            &[&["--prompt=hello"], &["-p", "hello"], &["hello"]],
        ),
        (
            AgentCli::Codex,
            "0.175.0",
            &[&["exec", "hello"], &["e", "hello"], &["resume", "--last"]],
        ),
    ] {
        let tool = FoundAgent {
            executable: format!("/bin/{}", cli.command().unwrap()),
            version: Some(version.into()),
        };
        let inventory = Arc::new(Inventory {
            granted: Some(tool.clone()),
            ..Inventory::default()
        });
        inventory.found.lock().unwrap().insert(cli, Some(tool));
        let launcher = Launcher::new(inventory);
        for args in refused {
            let mut req = request(cli, args);
            req.mode = AgentMode::Normal;
            assert!(launcher.plan(&HostRef::Local, "local", &req).await.is_ok());
            req.mode = AgentMode::Yolo;
            assert_eq!(
                launcher.plan(&HostRef::Local, "local", &req).await,
                Err(LaunchError::UnsupportedYoloArguments),
                "{cli} {args:?}"
            );
        }
        let mut req = request(cli, &["--model", "test"]);
        req.mode = AgentMode::Yolo;
        let plan = launcher.plan(&HostRef::Local, "local", &req).await.unwrap();
        assert_eq!(plan.mode, Some(AgentMode::Yolo));
        assert_eq!(&argv(&plan)[1..=yolo_args(cli).len()], yolo_args(cli));
    }
}

#[tokio::test]
async fn valid_version_without_native_authority_cannot_elevate() {
    let inventory = Arc::new(Inventory::default());
    let mut tool = found("/bin/codex");
    tool.version = Some("0.175.0".into());
    inventory
        .found
        .lock()
        .unwrap()
        .insert(AgentCli::Codex, Some(tool));
    let launcher = Launcher::new(inventory);
    let mut req = request(AgentCli::Codex, &[]);
    req.mode = AgentMode::Yolo;
    assert_eq!(
        launcher.plan(&HostRef::Local, "local", &req).await,
        Err(LaunchError::UnverifiedElevation)
    );
}

#[tokio::test]
async fn even_a_verified_local_grant_cannot_enable_yolo_on_a_saved_host() {
    let agent = FoundAgent {
        executable: "/vendor/codex".into(),
        version: Some("0.174.0".into()),
    };
    let mut req = request(AgentCli::Codex, &[]);
    req.mode = AgentMode::Yolo;
    let inventory = Arc::new(Inventory {
        granted: Some(agent.clone()),
        ..Inventory::default()
    });
    inventory
        .found
        .lock()
        .unwrap()
        .insert(AgentCli::Codex, Some(agent));
    let launcher = Launcher::new(inventory);
    assert_eq!(
        launcher.plan(&host(), "web-1", &req).await,
        Err(LaunchError::NoRevocableMode)
    );
    assert_eq!(
        argv(&launcher.plan(&HostRef::Local, "local", &req).await.unwrap()),
        [
            "/vendor/codex",
            "--dangerously-bypass-approvals-and-sandbox"
        ]
    );
}

#[tokio::test]
async fn worker_codex_grant_keeps_model_overrides_and_checks_policy() {
    check_worker_model_override(&["-c", "model=o3"]).await;
    check_worker_model_override(&["--config", "model=o3"]).await;
}

#[tokio::test]
async fn worker_codex_grant_keeps_attached_short_config() {
    check_worker_model_override(&["-cmodel=o3"]).await;
}

#[tokio::test]
async fn worker_codex_grant_keeps_attached_long_config() {
    check_worker_model_override(&["--config=model=o3"]).await;
}

async fn check_worker_model_override(words: &[&str]) {
    let cli = AgentCli::Codex;
    let mut tool = found("/bin/codex");
    tool.version = Some("0.180.0".into());
    let inventory = Arc::new(Inventory {
        granted: Some(tool.clone()),
        ..Inventory::default()
    });
    inventory.found.lock().unwrap().insert(cli, Some(tool));
    let launcher = Launcher::new(inventory);
    let mut req = request(cli, words);
    req.mode = AgentMode::Yolo;
    assert_eq!(
        launcher.plan(&HostRef::Local, "local", &req).await,
        Err(LaunchError::UnsupportedYoloArguments)
    );
    let plan = launcher
        .plan_worker(&HostRef::Local, "local", &req)
        .await
        .unwrap();
    assert_eq!(plan.mode, Some(AgentMode::Yolo));
    assert!(plan.argv.ends_with(&req.args));
    req.args = vec!["-c".into(), "approval_policy=never".into()];
    assert!(matches!(
        launcher.plan_worker(&HostRef::Local, "local", &req).await,
        Err(LaunchError::Reserved { .. })
    ));
}
