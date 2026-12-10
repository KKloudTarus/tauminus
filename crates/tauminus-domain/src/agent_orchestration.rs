// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Orchestration grant and worker spawn policy (spec 26-R4, 26-R5).
//!
//! Starting an agent run with orchestration enabled authorizes that parent
//! session to create task worktrees and spawn workers for one `(project, host)`
//! pair, including the project's configured setup commands. A worker stays on
//! its parent's host and project, never gains more rights than its parent, and
//! respects the project's concurrency cap (`DEFAULT_MAX_WORKERS = 4`).

use thiserror::Error;

use crate::agent_launch::AgentMode;
use crate::project::{HostRef, ProjectId};
use crate::runtime::SessionKey;

/// Default concurrent active workers allowed per project (spec 26-R4).
pub const DEFAULT_MAX_WORKERS: usize = 4;

/// Hard upper bound on `max_workers` for a single orchestration grant.
pub const MAX_WORKERS_CAP: usize = 64;

/// Why an orchestration grant or request was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum OrchestrationError {
    #[error("orchestration is not authorized for this parent session")]
    NotAuthorized,
    #[error("orchestration grant has ended or been revoked")]
    Revoked,
    #[error("worker must stay on the parent session's host")]
    CrossHostDenied,
    #[error("worker must stay on the parent session's project")]
    CrossProjectDenied,
    #[error("worker cannot be granted more rights than its parent session")]
    ModeExceedsParent,
    #[error("project already has the maximum number of active workers ({max})")]
    WorkerLimitReached { max: usize },
    #[error("max_workers must be between 1 and {MAX_WORKERS_CAP}")]
    InvalidMaxWorkers,
    #[error("parent session host does not match orchestration host")]
    HostMismatch,
    #[error("orchestration requires a non-home project")]
    MissingProject,
}

/// Pure authorization record for an agent run started with orchestration enabled (spec 26-R5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrchestrationGrant {
    pub parent_session: SessionKey,
    pub project_id: ProjectId,
    pub host_id: HostRef,
    pub parent_mode: AgentMode,
    pub max_workers: usize,
    pub setup_commands: Vec<String>,
    active: bool,
}

impl OrchestrationGrant {
    /// Creates an active orchestration grant after validating invariants.
    pub fn new(
        parent_session: SessionKey,
        project_id: ProjectId,
        host_id: HostRef,
        parent_mode: AgentMode,
        max_workers: usize,
        setup_commands: Vec<String>,
    ) -> Result<Self, OrchestrationError> {
        if project_id.is_home() {
            return Err(OrchestrationError::MissingProject);
        }
        if parent_session.host != host_id {
            return Err(OrchestrationError::HostMismatch);
        }
        validate_max_workers(max_workers)?;
        Ok(Self {
            parent_session,
            project_id,
            host_id,
            parent_mode,
            max_workers,
            setup_commands,
            active: true,
        })
    }

    /// Creates an active orchestration grant using [`DEFAULT_MAX_WORKERS`].
    pub fn with_defaults(
        parent_session: SessionKey,
        project_id: ProjectId,
        host_id: HostRef,
        parent_mode: AgentMode,
        setup_commands: Vec<String>,
    ) -> Result<Self, OrchestrationError> {
        Self::new(
            parent_session,
            project_id,
            host_id,
            parent_mode,
            DEFAULT_MAX_WORKERS,
            setup_commands,
        )
    }

    /// Whether the grant is still active (not ended or revoked).
    pub const fn is_active(&self) -> bool {
        self.active
    }

    /// Marks the grant ended/revoked so subsequent requests fail closed.
    pub const fn revoke(&mut self) {
        self.active = false;
    }

    /// Restricts the grant's parent mode to [`AgentMode::Supervised`] (for
    /// example when the host becomes guarded while the parent is running).
    pub const fn downgrade_to_supervised(&mut self) {
        self.parent_mode = AgentMode::Supervised;
    }

    /// Whether `command` is one of the project's configured setup commands
    /// authorized by this grant.
    pub fn authorizes_setup_command(&self, command: &str) -> bool {
        self.active && self.setup_commands.iter().any(|allowed| allowed == command)
    }
}

/// Checks `max_workers` is within `1..=MAX_WORKERS_CAP`.
pub const fn validate_max_workers(max_workers: usize) -> Result<(), OrchestrationError> {
    if max_workers == 0 || max_workers > MAX_WORKERS_CAP {
        Err(OrchestrationError::InvalidMaxWorkers)
    } else {
        Ok(())
    }
}

/// Request from an orchestrated parent session to spawn a worker agent (spec 26-R4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerSpawnRequest {
    pub parent_session: SessionKey,
    pub project_id: ProjectId,
    pub host_id: HostRef,
    /// Explicit approval mode requested for the worker, or `None` to inherit `parent_mode`.
    pub requested_mode: Option<AgentMode>,
}

/// Approved worker spawn parameters resolved against the parent's grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizedWorker {
    pub parent_session: SessionKey,
    pub project_id: ProjectId,
    pub host_id: HostRef,
    pub mode: AgentMode,
}

/// Request from an orchestrated parent session to create a task worktree (spec 26-R4, 26-R5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeCreateRequest {
    pub parent_session: SessionKey,
    pub project_id: ProjectId,
    pub host_id: HostRef,
    pub run_setup_commands: bool,
}

/// Approved worktree creation parameters resolved against the parent's grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizedWorktree {
    pub parent_session: SessionKey,
    pub project_id: ProjectId,
    pub host_id: HostRef,
    pub setup_commands: Vec<String>,
}

/// Resolves the worker's effective [`AgentMode`], ensuring it never exceeds `parent_mode`.
pub const fn resolve_worker_mode(
    parent_mode: AgentMode,
    requested_mode: Option<AgentMode>,
) -> Result<AgentMode, OrchestrationError> {
    match (parent_mode, requested_mode) {
        (AgentMode::Supervised, Some(AgentMode::FullAccess)) => {
            Err(OrchestrationError::ModeExceedsParent)
        }
        (AgentMode::Supervised, Some(AgentMode::Supervised) | None) => Ok(AgentMode::Supervised),
        (AgentMode::FullAccess, Some(mode)) => Ok(mode),
        (AgentMode::FullAccess, None) => Ok(AgentMode::FullAccess),
    }
}

/// Authorizes a worker spawn against `grant` and `active_project_workers`.
///
/// Enforces:
/// 1. Grant is active and belongs to `request.parent_session`.
/// 2. Worker stays on the parent's `host_id` and `project_id`.
/// 3. Worker never receives more rights than its parent.
/// 4. At most `grant.max_workers` active workers run concurrently on the project.
pub fn authorize_worker_spawn(
    grant: &OrchestrationGrant,
    request: &WorkerSpawnRequest,
    active_project_workers: usize,
) -> Result<AuthorizedWorker, OrchestrationError> {
    verify_grant_scope(
        grant,
        &request.parent_session,
        &request.host_id,
        &request.project_id,
    )?;
    let mode = resolve_worker_mode(grant.parent_mode, request.requested_mode)?;
    if active_project_workers >= grant.max_workers {
        return Err(OrchestrationError::WorkerLimitReached {
            max: grant.max_workers,
        });
    }
    Ok(AuthorizedWorker {
        parent_session: grant.parent_session.clone(),
        project_id: grant.project_id.clone(),
        host_id: grant.host_id.clone(),
        mode,
    })
}

/// Authorizes a task worktree creation against `grant`.
pub fn authorize_worktree_create(
    grant: &OrchestrationGrant,
    request: &WorktreeCreateRequest,
) -> Result<AuthorizedWorktree, OrchestrationError> {
    verify_grant_scope(
        grant,
        &request.parent_session,
        &request.host_id,
        &request.project_id,
    )?;
    let setup_commands = if request.run_setup_commands {
        grant.setup_commands.clone()
    } else {
        Vec::new()
    };
    Ok(AuthorizedWorktree {
        parent_session: grant.parent_session.clone(),
        project_id: grant.project_id.clone(),
        host_id: grant.host_id.clone(),
        setup_commands,
    })
}

fn verify_grant_scope(
    grant: &OrchestrationGrant,
    parent_session: &SessionKey,
    host_id: &HostRef,
    project_id: &ProjectId,
) -> Result<(), OrchestrationError> {
    if !grant.is_active() {
        return Err(OrchestrationError::Revoked);
    }
    if parent_session != &grant.parent_session {
        return Err(OrchestrationError::NotAuthorized);
    }
    if host_id != &grant.host_id {
        return Err(OrchestrationError::CrossHostDenied);
    }
    if project_id != &grant.project_id {
        return Err(OrchestrationError::CrossProjectDenied);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
