// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;

#[test]
fn the_matrix_serialises_to_the_ipc_type_the_launcher_and_settings_read() {
    let json = serde_json::to_value(agent_capabilities(Some(HostFamilyView::Posix))).unwrap();
    let rows = json.as_array().unwrap();
    let ids: Vec<&str> = rows.iter().map(|row| row["id"].as_str().unwrap()).collect();
    assert_eq!(
        ids,
        ["claude-code", "codex", "opencode", "gemini-cli", "custom"]
    );

    let claude = &rows[0];
    assert_eq!(claude["name"], "Claude Code");
    assert_eq!(
        claude["launch"],
        serde_json::json!({ "state": "available" })
    );
    assert_eq!(claude["status"], "hook");
    assert!(claude["statusNote"].as_str().is_some());
    assert_eq!(claude["preToolHook"]["state"], "available");

    let codex = &rows[1];
    assert_eq!(codex["status"], "osc7501");
    assert_eq!(codex["preToolHook"]["state"], "needsConsent");
    assert_ne!(codex["preToolHook"]["reason"].as_str().unwrap(), "");

    let custom = &rows[4];
    assert_eq!(custom["status"], "process");
    assert!(custom["statusNote"].as_str().is_some());
    for key in ["structured", "resume", "preToolHook"] {
        assert_eq!(custom[key]["state"], "unavailable", "{key}");
        assert_ne!(custom[key]["reason"].as_str().unwrap(), "", "{key}");
    }
}

#[test]
fn the_matrix_follows_the_host_family_it_is_asked_for() {
    let windows = serde_json::to_value(agent_capabilities(Some(HostFamilyView::Windows))).unwrap();
    let claude = &windows[0];
    assert_eq!(claude["status"], "osc7501");
    assert_eq!(claude["preToolHook"]["state"], "unavailable");
    assert_ne!(claude["preToolHook"]["reason"].as_str().unwrap(), "");

    // Before the host's OS is known, the hook is limited to POSIX hosts.
    let unknown = serde_json::to_value(agent_capabilities(None)).unwrap();
    let claude = &unknown[0];
    assert_eq!(claude["preToolHook"]["state"], "limited");
    assert!(
        claude["preToolHook"]["reason"]
            .as_str()
            .unwrap()
            .contains("POSIX")
    );

    let family: HostFamilyView = serde_json::from_str("\"windows\"").unwrap();
    assert_eq!(family, HostFamilyView::Windows);
}

mod sessions {
    use std::sync::Arc;

    use tauminus_app::agents::{AgentSessions, MAX_ATTACHED, Tracking};
    use tauminus_app::{SessionConfig, SessionManager};
    use tauminus_domain::agent_launch::LaunchToken;
    use tauminus_domain::agent_status::{Evidence, HookReport, HostTime, InputKind, Stamp};

    use tauminus_app::ports::{AgentRuntime, AgentStart, AgentStarted, BoxFuture, Prompter};

    use super::super::*;

    /// A runtime the list tests never start anything with.
    struct Refusing;

    impl AgentRuntime for Refusing {
        fn start<'a>(
            &'a self,
            _start: &'a AgentStart,
            _prompter: Arc<dyn Prompter>,
        ) -> BoxFuture<'a, Result<AgentStarted, AgentRuntimeError>> {
            Box::pin(async { Err(AgentRuntimeError::Unavailable("a list test".into())) })
        }

        fn cancel<'a>(
            &'a self,
            _key: &'a SessionKey,
        ) -> BoxFuture<'a, Result<(), AgentRuntimeError>> {
            Box::pin(async { Err(AgentRuntimeError::Unavailable("a list test".into())) })
        }
    }

    fn agents() -> AgentSessions {
        AgentSessions::new(
            Arc::new(Refusing),
            Arc::new(SessionManager::new(SessionConfig::default())),
            || HostTime(1_700_000_000_000),
        )
    }

    fn key(host: Option<&str>, id: &str) -> AgentKeyView {
        AgentKeyView {
            host_id: host.map(str::to_owned),
            instance: "tmux:4242:1700000000".into(),
            runtime_id: id.into(),
        }
    }

    #[test]
    fn a_key_goes_over_ipc_and_back_whole_and_a_bad_one_is_refused() {
        for view in [key(Some("web"), "$1"), key(None, "$2")] {
            let session = SessionKey::try_from(view.clone()).unwrap();
            assert_eq!(AgentKeyView::from(&session), view);
        }
        for bad in [
            AgentKeyView {
                instance: "screen:1".into(),
                ..key(None, "$1")
            },
            key(None, "has space"),
            key(Some(""), "$1"),
        ] {
            assert_eq!(
                SessionKey::try_from(bad).unwrap_err().code,
                ErrorCode::InvalidArgument
            );
        }
    }

    #[test]
    fn a_row_serialises_with_its_status_its_staleness_and_what_is_tracked() {
        let agents = agents();
        let session = SessionKey::try_from(key(Some("web"), "$1")).unwrap();
        let web = session.host.clone();
        agents.set_tracking(
            &web,
            Tracking {
                hooks: true,
                screens: false,
            },
        );
        agents
            .discovered(
                session.clone(),
                Some(LaunchToken::from_bytes([1; 16])),
                Some(AgentCli::ClaudeCode),
                None,
            )
            .unwrap();
        agents
            .evidence(
                &session,
                Evidence::Hook(
                    Stamp {
                        seq: 1,
                        at: HostTime(1_700_000_000_500),
                    },
                    HookReport::NeedsInput(Some(InputKind::Permission)),
                ),
            )
            .unwrap();
        agents.link_lost(&web);

        let json =
            serde_json::to_value(AgentListEventView::from(ListEvent::Rows(agents.rows()))).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "kind": "rows",
                "rows": [{
                    "key": { "hostId": "web", "instance": "tmux:4242:1700000000", "runtimeId": "$1" },
                    "cli": "claude-code",
                    "projectId": null,
                    "activity": "needsInput",
                    "inputKind": "permission",
                    "result": null,
                    "source": "hook",
                    "stale": true,
                    "changedMs": 1_700_000_000_500.0,
                    "attached": false,
                    "unseen": false,
                    "conversation": null,
                    "tracked": "Hook events report status on this host",
                }]
            })
        );
    }

    #[test]
    fn each_failure_has_its_own_code() {
        let cases = [
            (AgentError::Cap, ErrorCode::LimitReached),
            (AgentError::NotFound, ErrorCode::NotFound),
            (AgentError::NoConversation, ErrorCode::NotAllowed),
            (
                AgentError::Runtime(AgentRuntimeError::Unavailable("no tmux".into())),
                ErrorCode::Unsupported,
            ),
            (
                AgentError::Runtime(AgentRuntimeError::Failed("no tmux".into())),
                ErrorCode::LaunchFailed,
            ),
        ];
        for (error, code) in cases {
            assert_eq!(CommandError::from(error).code, code);
        }
        assert!(
            CommandError::from(AgentError::Cap)
                .message
                .contains(&MAX_ATTACHED.to_string())
        );
    }

    #[test]
    fn a_start_of_an_unknown_cli_is_refused() {
        let unknown = AgentStartView {
            host_id: None,
            cli: "aider".into(),
            args: vec![],
            project_id: None,
            folder: None,
            executable: None,
        };
        assert_eq!(
            StartRequest::try_from(unknown).unwrap_err().code,
            ErrorCode::InvalidArgument
        );
    }
}

mod start {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex as StdMutex};

    use serde_json::json;
    use tauminus_app::agents::ListEvent;
    use tauminus_app::ports::{
        AgentStart, BoxFuture, ConnectError, ControlChannel, Credentials, ForwardHandle, HostStore,
        Prompter, ScriptOutcome, SftpPort, SshConnection, SshConnector, TerminalEvent,
        TerminalStream, Terminator, TunnelError,
    };
    use tauminus_domain::agent_launch::{AgentCli, LaunchToken};
    use tauminus_domain::preflight::{CheckStatus, Discovery, HostInventory, ProbeResult, SignIn};
    use tauminus_domain::{
        AgentRef, Forward, Host, HostId, HostName, HostRef, Inventory, Label, SessionKey,
        SessionOptions, SshTarget, TerminalSize,
    };
    use tauri::Manager as _;

    use super::super::runtime::session_command;
    use super::super::*;
    use crate::ipc_tests::{app_with_builder, call};

    /// A host whose tmux runs no server until a session is made.
    #[derive(Default)]
    struct TmuxHost {
        /// The `new-session` command line, as the host got it.
        created: Arc<StdMutex<Option<String>>>,
        /// Whether any login asked for agent forwarding.
        forwarded: AtomicBool,
    }

    impl SshConnector for TmuxHost {
        fn connection<'a>(
            &'a self,
            _: &'a SshTarget,
            _: Arc<dyn Prompter>,
            _: Arc<Credentials>,
            forward_agent: bool,
        ) -> BoxFuture<'a, Result<Arc<dyn SshConnection>, ConnectError>> {
            if forward_agent {
                self.forwarded.store(true, Ordering::SeqCst);
            }
            let created = Arc::clone(&self.created);
            Box::pin(async move { Ok(Arc::new(Link(created)) as Arc<dyn SshConnection>) })
        }

        fn run_script<'a>(
            &'a self,
            _: &'a SshTarget,
            _: Arc<dyn Prompter>,
            _: Arc<Credentials>,
            _: &'a str,
        ) -> BoxFuture<'a, Result<ScriptOutcome, ConnectError>> {
            panic!("unexpected script")
        }
    }

    struct Link(Arc<StdMutex<Option<String>>>);

    impl SshConnection for Link {
        fn open_session(&self) -> BoxFuture<'_, Result<Box<dyn ControlChannel>, ConnectError>> {
            let created = Arc::clone(&self.0);
            Box::pin(async move {
                Ok(Box::new(Exec(created, StdMutex::default())) as Box<dyn ControlChannel>)
            })
        }
        fn open_shell<'a>(
            &'a self,
            _: TerminalSize,
            _: &'a SessionOptions,
        ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
            panic!("an agent start opens no shell")
        }
        fn open_control<'a>(
            &'a self,
            _: &'a str,
        ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
            panic!("an agent start attaches nothing")
        }
        fn start_forward<'a>(
            &'a self,
            _: &'a Forward,
        ) -> BoxFuture<'a, Result<ForwardHandle, TunnelError>> {
            panic!("unexpected forward")
        }
        fn open_sftp(&self) -> BoxFuture<'_, Result<Arc<dyn SftpPort>, ConnectError>> {
            panic!("unexpected transfer")
        }
        fn is_open(&self) -> bool {
            true
        }
        fn closed(&self) -> BoxFuture<'_, ()> {
            Box::pin(std::future::pending())
        }
    }

    struct Exec(Arc<StdMutex<Option<String>>>, StdMutex<Option<String>>);

    impl ControlChannel for Exec {
        fn exec(&self, command: String) -> BoxFuture<'_, Result<(), ConnectError>> {
            *self.1.lock().unwrap() = Some(command);
            Box::pin(async { Ok(()) })
        }

        fn stream(self: Box<Self>) -> TerminalStream {
            let command = self.1.lock().unwrap().take().unwrap();
            let mut created = self.0.lock().unwrap();
            let (code, text) = if command.contains("new-session") {
                *created = Some(command);
                (0, "P 4242 1700000000 $3 1700000001\n")
            } else if command.contains("list-sessions") {
                assert!(created.is_none(), "a start looks up its token once, first");
                (1, "no server running on /tmp/tmux-1000/default\n")
            } else if command.contains("-V") {
                (0, "tmux 3.4\n")
            } else {
                panic!("unexpected command {command}")
            };
            let (to_app, events) = tokio::sync::mpsc::channel(2);
            to_app
                .try_send(TerminalEvent::Output(text.as_bytes().to_vec()))
                .unwrap();
            to_app
                .try_send(TerminalEvent::Exited { code: Some(code) })
                .unwrap();
            let (input, _) = tokio::sync::mpsc::channel(1);
            TerminalStream {
                input,
                events,
                terminator: Box::new(Ended),
            }
        }

        fn close(self: Box<Self>) -> BoxFuture<'static, ()> {
            Box::pin(async {})
        }
    }

    struct Ended;

    impl Terminator for Ended {
        fn terminate(&self) {}
    }

    #[test]
    fn a_desktop_start_runs_the_agent_in_a_new_session_and_lists_it() {
        let host = Arc::new(TmuxHost::default());
        let (app, _scratch) = app_with_builder(
            "agent-start",
            |config| {
                let mut hosts = Inventory::default();
                hosts
                    .put_host(Host::new(
                        HostId::parse("saved").unwrap(),
                        Label::parse("Saved").unwrap(),
                        HostName::parse("test.invalid").unwrap(),
                    ))
                    .unwrap();
                let store = tauminus_store::JsonHostStore::new(config.join("hosts.json"));
                tauri::async_runtime::block_on(async {
                    let (_, version) = store.load().await.unwrap();
                    store.save(&hosts, version).await.unwrap();
                });
            },
            tauri::test::mock_builder().manage(host.clone() as Arc<dyn SshConnector>),
        );

        // This computer has no runtime sessions: nothing is made.
        let local = call(
            &app,
            "agent_start",
            json!({
                "request": { "hostId": null, "cli": "custom", "args": [], "executable": "/opt/agent" },
                "onPrompt": "__CHANNEL__:1"
            }),
        )
        .unwrap_err();
        assert_eq!(local["code"], "unsupported");

        let key = call(
            &app,
            "agent_start",
            json!({
                "request": {
                    "hostId": "saved", "cli": "custom", "args": ["--model", "a;"],
                    "folder": "/srv/shop", "executable": "/opt/agent"
                },
                "onPrompt": "__CHANNEL__:1"
            }),
        )
        .unwrap();
        assert_eq!(
            key,
            json!({ "hostId": "saved", "instance": "tmux:4242:1700000000", "runtimeId": "$3" })
        );

        // The session runs the agent and no shell, with no agent socket.
        let created = host.created.lock().unwrap().clone().unwrap();
        for part in [
            "new-session",
            "TAUMINUS_SESSION=",
            "TAUMINUS_AGENT=",
            "SSH_AUTH_SOCK=",
            "exec \"$0\" \"$@\"",
            "/opt/agent",
            "/srv/shop",
            // `a;` reaches tmux as `a\;`, quoted for the host's shell.
            r"'a'\\';'",
        ] {
            assert!(created.contains(part), "{part} in {created}");
        }
        assert!(!host.forwarded.load(Ordering::SeqCst));

        // The Agents list holds the session under the key the host gave it.
        let mut list = app.state::<AgentsState>().sessions.subscribe();
        let Some(ListEvent::Rows(rows)) = tauri::async_runtime::block_on(list.next()) else {
            panic!("the list starts with its rows");
        };
        let key: AgentKeyView = serde_json::from_value(key).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].key, SessionKey::try_from(key).unwrap());
        assert_eq!(rows[0].cli, Some(AgentCli::Custom));
    }

    fn start(cli: AgentCli, resume: Option<&str>) -> AgentStart {
        AgentStart {
            host: HostRef::Saved(HostId::parse("saved").unwrap()),
            cli,
            args: vec!["--verbose".into()],
            folder: None,
            executable: None,
            resume: resume.map(|id| AgentRef::parse(id).unwrap()),
        }
    }

    #[test]
    fn a_claude_code_resume_names_the_conversation_and_the_others_say_they_cannot() {
        let agent = LaunchToken::from_bytes([7; 16]);
        let command = session_command(
            &start(AgentCli::ClaudeCode, Some("4f2c")),
            "/usr/bin/claude",
            agent.clone(),
        )
        .unwrap();
        let program = command.argv();
        assert_eq!(program[0], "/usr/bin/claude");
        let at = program.iter().position(|w| w == "--resume").unwrap();
        assert_eq!(program[at + 1], "4f2c");
        assert!(program.ends_with(&["--verbose".to_owned()]));

        let codex = session_command(
            &start(AgentCli::Codex, Some("4f2c")),
            "codex",
            agent.clone(),
        );
        assert!(matches!(codex, Err(AgentRuntimeError::Unavailable(_))));
        let dash = session_command(&start(AgentCli::ClaudeCode, Some("-x")), "claude", agent);
        assert!(matches!(dash, Err(AgentRuntimeError::Failed(_))));
    }

    #[test]
    fn a_launch_keeps_its_approval_flags_and_refuses_ones_that_turn_them_off() {
        let agent = LaunchToken::from_bytes([7; 16]);
        let command =
            session_command(&start(AgentCli::Codex, None), "/bin/codex", agent.clone()).unwrap();
        assert!(command.argv().contains(&"--ask-for-approval".to_owned()));
        // `TAUMINUS_SESSION` is the create's own token, set by the create.
        assert_eq!(
            command.env(),
            [("TAUMINUS_AGENT".to_owned(), agent.to_string())]
        );
        let mut yolo = start(AgentCli::Codex, None);
        yolo.args = vec!["--yolo".into()];
        assert!(matches!(
            session_command(&yolo, "/bin/codex", agent),
            Err(AgentRuntimeError::Failed(_))
        ));
    }

    #[test]
    fn an_agent_is_found_only_in_a_check_of_the_login_in_use() {
        let found = |status| ProbeResult {
            group: "claude".into(),
            status,
            reason: None,
            checked_ms: 0,
            observed_ms: None,
            data: vec![Discovery {
                name: "claude".into(),
                path: "/home/u/.local/bin/claude".into(),
                version: None,
                signed_in: SignIn::Unknown,
                login: false,
                args: vec![],
                observed_ms: None,
            }],
        };
        let inventory = |status| HostInventory {
            probes: vec![found(status)],
            default_shell: None,
            host_binding: Some("bound".into()),
        };
        let path = Some("/home/u/.local/bin/claude".to_owned());
        let lookup = crate::preflight::found_agent;
        assert_eq!(
            lookup(
                &inventory(CheckStatus::Found),
                "bound",
                AgentCli::ClaudeCode
            ),
            path
        );
        assert_eq!(
            lookup(
                &inventory(CheckStatus::Failed),
                "bound",
                AgentCli::ClaudeCode
            ),
            path
        );
        assert_eq!(
            lookup(
                &inventory(CheckStatus::Found),
                "other",
                AgentCli::ClaudeCode
            ),
            None
        );
        assert_eq!(
            lookup(
                &inventory(CheckStatus::NotFound),
                "bound",
                AgentCli::ClaudeCode
            ),
            None
        );
        assert_eq!(
            lookup(&inventory(CheckStatus::Found), "bound", AgentCli::Codex),
            None
        );
        assert_eq!(
            lookup(&inventory(CheckStatus::Found), "bound", AgentCli::Custom),
            None
        );
    }
}
