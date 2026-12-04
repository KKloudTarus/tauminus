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

    use super::super::*;

    fn agents() -> AgentSessions {
        AgentSessions::new(
            Arc::new(NoAgentRuntime),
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
            (AgentError::Runtime(unavailable()), ErrorCode::Unsupported),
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

    #[tokio::test]
    async fn until_sessions_attach_by_key_a_start_says_why_it_cannot() {
        let error = agents()
            .start(
                AgentStartView {
                    host_id: Some("web".into()),
                    cli: "codex".into(),
                    args: vec![],
                    project_id: None,
                    folder: None,
                    executable: None,
                }
                .try_into()
                .unwrap(),
            )
            .await
            .unwrap_err();
        let error = CommandError::from(error);
        assert_eq!(error.code, ErrorCode::Unsupported);
        assert!(error.message.contains("attach by key"));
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
