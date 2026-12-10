// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;
use crate::hosts::HostId;
use crate::runtime::{RuntimeId, RuntimeInstance};

fn session_on(host: HostRef, id: &str) -> SessionKey {
    SessionKey::new(
        host,
        RuntimeInstance::tmux(100, 1_700_000_000),
        RuntimeId::parse(id).unwrap(),
    )
}

fn project(id: &str) -> ProjectId {
    ProjectId::parse(id).unwrap()
}

fn saved_host(id: &str) -> HostRef {
    HostRef::Saved(HostId::parse(id).unwrap())
}

fn default_grant(mode: AgentMode) -> OrchestrationGrant {
    let parent = session_on(HostRef::Local, "$1");
    OrchestrationGrant::with_defaults(
        parent,
        project("tauminus"),
        HostRef::Local,
        mode,
        vec!["pnpm install".into(), "cargo check".into()],
    )
    .unwrap()
}

#[test]
fn grant_defaults_and_invariants_are_enforced() {
    let grant = default_grant(AgentMode::Supervised);
    assert_eq!(grant.max_workers, DEFAULT_MAX_WORKERS);
    assert_eq!(grant.max_workers, 4);
    assert!(grant.is_active());
    assert!(grant.authorizes_setup_command("pnpm install"));
    assert!(!grant.authorizes_setup_command("rm -rf /"));

    let home_err = OrchestrationGrant::with_defaults(
        session_on(HostRef::Local, "$1"),
        ProjectId::home(),
        HostRef::Local,
        AgentMode::Supervised,
        Vec::new(),
    )
    .unwrap_err();
    assert_eq!(home_err, OrchestrationError::MissingProject);

    let host_err = OrchestrationGrant::with_defaults(
        session_on(HostRef::Local, "$1"),
        project("tauminus"),
        saved_host("prod"),
        AgentMode::Supervised,
        Vec::new(),
    )
    .unwrap_err();
    assert_eq!(host_err, OrchestrationError::HostMismatch);

    for bad_max in [0, MAX_WORKERS_CAP + 1] {
        let err = OrchestrationGrant::new(
            session_on(HostRef::Local, "$1"),
            project("tauminus"),
            HostRef::Local,
            AgentMode::Supervised,
            bad_max,
            Vec::new(),
        )
        .unwrap_err();
        assert_eq!(err, OrchestrationError::InvalidMaxWorkers);
    }
}

#[test]
fn worker_must_stay_on_parent_host_and_project() {
    let grant = default_grant(AgentMode::FullAccess);

    let cross_host = authorize_worker_spawn(
        &grant,
        &WorkerSpawnRequest {
            parent_session: grant.parent_session.clone(),
            project_id: grant.project_id.clone(),
            host_id: saved_host("remote"),
            requested_mode: None,
        },
        0,
    )
    .unwrap_err();
    assert_eq!(cross_host, OrchestrationError::CrossHostDenied);

    let cross_project = authorize_worker_spawn(
        &grant,
        &WorkerSpawnRequest {
            parent_session: grant.parent_session.clone(),
            project_id: project("other-repo"),
            host_id: grant.host_id.clone(),
            requested_mode: None,
        },
        0,
    )
    .unwrap_err();
    assert_eq!(cross_project, OrchestrationError::CrossProjectDenied);

    let wrong_parent = authorize_worker_spawn(
        &grant,
        &WorkerSpawnRequest {
            parent_session: session_on(HostRef::Local, "$99"),
            project_id: grant.project_id.clone(),
            host_id: grant.host_id.clone(),
            requested_mode: None,
        },
        0,
    )
    .unwrap_err();
    assert_eq!(wrong_parent, OrchestrationError::NotAuthorized);
}

#[test]
fn worker_never_gains_more_rights_than_parent() {
    let supervised_grant = default_grant(AgentMode::Supervised);

    let escalated = authorize_worker_spawn(
        &supervised_grant,
        &WorkerSpawnRequest {
            parent_session: supervised_grant.parent_session.clone(),
            project_id: supervised_grant.project_id.clone(),
            host_id: supervised_grant.host_id.clone(),
            requested_mode: Some(AgentMode::FullAccess),
        },
        0,
    )
    .unwrap_err();
    assert_eq!(escalated, OrchestrationError::ModeExceedsParent);

    let inherited = authorize_worker_spawn(
        &supervised_grant,
        &WorkerSpawnRequest {
            parent_session: supervised_grant.parent_session.clone(),
            project_id: supervised_grant.project_id.clone(),
            host_id: supervised_grant.host_id.clone(),
            requested_mode: None,
        },
        0,
    )
    .unwrap();
    assert_eq!(inherited.mode, AgentMode::Supervised);

    let mut full_grant = default_grant(AgentMode::FullAccess);
    let downgraded_worker = authorize_worker_spawn(
        &full_grant,
        &WorkerSpawnRequest {
            parent_session: full_grant.parent_session.clone(),
            project_id: full_grant.project_id.clone(),
            host_id: full_grant.host_id.clone(),
            requested_mode: Some(AgentMode::Supervised),
        },
        0,
    )
    .unwrap();
    assert_eq!(downgraded_worker.mode, AgentMode::Supervised);

    let full_worker = authorize_worker_spawn(
        &full_grant,
        &WorkerSpawnRequest {
            parent_session: full_grant.parent_session.clone(),
            project_id: full_grant.project_id.clone(),
            host_id: full_grant.host_id.clone(),
            requested_mode: None,
        },
        0,
    )
    .unwrap();
    assert_eq!(full_worker.mode, AgentMode::FullAccess);

    full_grant.downgrade_to_supervised();
    let after_guard = authorize_worker_spawn(
        &full_grant,
        &WorkerSpawnRequest {
            parent_session: full_grant.parent_session.clone(),
            project_id: full_grant.project_id.clone(),
            host_id: full_grant.host_id.clone(),
            requested_mode: Some(AgentMode::FullAccess),
        },
        0,
    )
    .unwrap_err();
    assert_eq!(after_guard, OrchestrationError::ModeExceedsParent);
}

#[test]
fn concurrency_cap_enforces_max_workers_per_project() {
    let grant = default_grant(AgentMode::Supervised);
    let req = WorkerSpawnRequest {
        parent_session: grant.parent_session.clone(),
        project_id: grant.project_id.clone(),
        host_id: grant.host_id.clone(),
        requested_mode: None,
    };

    for active in 0..DEFAULT_MAX_WORKERS {
        assert!(authorize_worker_spawn(&grant, &req, active).is_ok());
    }

    let capped = authorize_worker_spawn(&grant, &req, DEFAULT_MAX_WORKERS).unwrap_err();
    assert_eq!(
        capped,
        OrchestrationError::WorkerLimitReached {
            max: DEFAULT_MAX_WORKERS
        }
    );

    // Once a worker finishes, active drops below max and spawning succeeds again.
    assert!(authorize_worker_spawn(&grant, &req, DEFAULT_MAX_WORKERS - 1).is_ok());
}

#[test]
fn revoked_grant_rejects_workers_and_worktrees_and_setup_commands() {
    let mut grant = default_grant(AgentMode::Supervised);
    let worktree_req = WorktreeCreateRequest {
        parent_session: grant.parent_session.clone(),
        project_id: grant.project_id.clone(),
        host_id: grant.host_id.clone(),
        run_setup_commands: true,
    };

    let ok = authorize_worktree_create(&grant, &worktree_req).unwrap();
    assert_eq!(ok.setup_commands, vec!["pnpm install", "cargo check"]);

    let no_setup = authorize_worktree_create(
        &grant,
        &WorktreeCreateRequest {
            run_setup_commands: false,
            ..worktree_req.clone()
        },
    )
    .unwrap();
    assert_eq!(no_setup.setup_commands, Vec::<String>::new());

    grant.revoke();
    assert!(!grant.is_active());
    assert!(!grant.authorizes_setup_command("pnpm install"));

    assert_eq!(
        authorize_worktree_create(&grant, &worktree_req).unwrap_err(),
        OrchestrationError::Revoked
    );
    assert_eq!(
        authorize_worker_spawn(
            &grant,
            &WorkerSpawnRequest {
                parent_session: grant.parent_session.clone(),
                project_id: grant.project_id.clone(),
                host_id: grant.host_id.clone(),
                requested_mode: None,
            },
            0,
        )
        .unwrap_err(),
        OrchestrationError::Revoked
    );
}
