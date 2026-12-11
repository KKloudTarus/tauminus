// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

mod branch_actions;
#[cfg(all(test, unix))]
mod issue_membership_tests;
mod linear;
mod setup;

use std::sync::Arc;
use std::time::Duration;

mod review_feedback;

use tauminus_domain::git_status::{DiffScope, FileDiff, GitStatus};
use tauminus_domain::{HostPath, HostRef, ProjectId};
use thiserror::Error;

use super::{Projects, ProjectsError};
use crate::ProjectScope;
use crate::forge_credentials::{ForgeService, ForgeToken};
use crate::git_changes::{GitChanges, GitError, ProjectAtDispatch};
use crate::ports::{
    BoundHostExec, CheckoutRelease, DirIdentity, EmptiedCheckout, ExecError, ExecOutput, PathPin,
    PinnedFile, ProjectFs, sha256_hex,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskWorktree {
    pub branch: String,
    pub path: HostPath,
    pub identity: Option<String>,
}

/// A Git view scoped to one verified, registered checkout on the selected host.
pub struct TaskCheckout {
    /// Keeps the project selected while it is held: a local checkout holds it, a saved host's
    /// does not and takes it again when a write is queued.
    project_guard: Option<crate::ports::StoreLock>,
    store: Arc<dyn crate::ports::ProjectStore>,
    project_root: HostPath,
    bound: Arc<dyn BoundHostExec>,
    identity: String,
    git: GitChanges,
    project: ProjectId,
    scope: ProjectScope,
    pins: Vec<PathPin>,
}

/// `GitChanges` performs several discovery and content reads. Each must reach the
/// same executor that verified the registered row, even if SSH reconnects.
struct SelectedExec {
    host: HostRef,
    bound: Arc<dyn BoundHostExec>,
}

impl crate::ports::HostExec for SelectedExec {
    fn run<'a>(
        &'a self,
        host: &'a HostRef,
        request: crate::ports::ExecRequest,
    ) -> crate::ports::BoxFuture<'a, Result<ExecOutput, ExecError>> {
        Box::pin(async move { self.bind(host, true).await?.run(request).await })
    }

    fn bind<'a>(
        &'a self,
        host: &'a HostRef,
        _: bool,
    ) -> crate::ports::BoxFuture<'a, Result<Arc<dyn BoundHostExec>, ExecError>> {
        Box::pin(async move {
            if host != &self.host {
                return Err(ExecError::ScopeChanged(
                    "The selected task host changed.".into(),
                ));
            }
            Ok(Arc::clone(&self.bound))
        })
    }
}

impl std::fmt::Debug for TaskCheckout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskCheckout")
            .field("project", &self.project)
            .finish_non_exhaustive()
    }
}

impl TaskCheckout {
    /// The host whose checkout this is.
    #[must_use]
    pub fn host(&self) -> &HostRef {
        &self.scope.host
    }

    /// Whether this checkout keeps the project selected, as a local checkout does.
    fn holds_project(&self) -> bool {
        self.project_guard.is_some()
    }

    /// Take the selected project when a single write is queued on a saved host. The
    /// SSH reads before it run without the project list lock, which other windows
    /// wait for only briefly.
    fn project_dispatch(&self) -> crate::ports::LocalSetupDispatch {
        let store = Arc::clone(&self.store);
        let id = self.project.clone();
        let host = self.scope.host.clone();
        let root = self.project_root.clone();
        Box::new(move || {
            Box::pin(async move {
                let (guard, saved) = store.hold_project(&id).await.map_err(|_| {
                    ExecError::ScopeChanged("Could not verify the selected project.".into())
                })?;
                if !saved.is_some_and(|p| p.host == host && p.path == root) {
                    return Err(ExecError::ScopeChanged(
                        TaskWorktreeError::ProjectChanged.to_string(),
                    ));
                }
                Ok(guard)
            })
        })
    }

    /// Preview the saved contents of a conflicted file or apply the exact approved resolution.
    ///
    /// # Errors
    /// Returns an error if the file, index or checkout changed or Git declined the update.
    pub async fn review_conflict(
        &self,
        path: &str,
        approved: Option<&str>,
        filesystem: Arc<dyn ProjectFs>,
    ) -> Result<String, GitError> {
        let at_dispatch = || self.project_dispatch();
        let guarded = approved.is_some() && !self.holds_project();
        if guarded {
            // A saved host's checkout is resolved without the project list lock. Confirm the
            // checkout again before the writes, and let each write take the project as it is
            // queued, as a merge and a push do: a project removed or moved meanwhile writes
            // nothing.
            self.confirm_identity().await?;
        }
        self.git
            .task_conflict(
                &self.project,
                filesystem,
                &self.scope,
                &self.pins,
                path,
                approved,
                guarded.then_some(&at_dispatch as ProjectAtDispatch<'_>),
            )
            .await
    }

    pub async fn status(&self) -> Result<GitStatus, GitError> {
        let status = self
            .git
            .task_status(&self.project, &self.scope, &self.pins)
            .await?;
        self.confirm_identity().await?;
        Ok(status)
    }

    pub async fn diff(&self, path: &str, comparison: DiffScope) -> Result<FileDiff, GitError> {
        let diff = self
            .git
            .task_diff(&self.project, &self.scope, &self.pins, path, comparison)
            .await?;
        self.confirm_identity().await?;
        Ok(diff)
    }

    pub async fn pull_request_text(&self, base: &str) -> Result<String, GitError> {
        let text = self
            .git
            .pinned_pull_request_text(&self.project, &self.scope, base, &self.pins)
            .await?;
        self.confirm_identity().await?;
        Ok(text)
    }

    pub async fn committed_diff(&self, base: &str) -> Result<crate::CommittedComparison, GitError> {
        let patch = self
            .git
            .task_committed_diff(&self.project, &self.scope, base, &self.pins)
            .await?;
        self.confirm_identity().await?;
        Ok(patch)
    }

    /// Read one committed file against `base`, for a preview or to verify a line note.
    pub async fn committed_file(
        &self,
        base: &str,
        path: &str,
    ) -> Result<crate::CommittedFile, GitError> {
        let file = self
            .git
            .task_committed_file(&self.project, &self.scope, base, path, &self.pins)
            .await?;
        self.confirm_identity().await?;
        Ok(file)
    }

    /// Verify the selected checkout still exists after an asynchronous task inspection.
    ///
    /// # Errors
    /// Returns a scope change if the checkout directory or its Git link was replaced.
    pub async fn confirm_identity(&self) -> Result<(), GitError> {
        let current = match checked_identity(self.bound.as_ref(), &self.scope.root).await {
            Ok(identity) => Some(match self.bound.ssh_connection_generation() {
                Some(generation) => format!("{generation}:{identity}"),
                None => identity,
            }),
            Err(TaskWorktreeError::HostBusy) => {
                return Err(ExecError::Unreachable(crate::ports::EXEC_CHANNELS_BUSY.into()).into());
            }
            Err(_) => None,
        };
        if current.as_deref() != Some(self.identity.as_str()) {
            return Err(GitError::ScopeChanged(
                TaskWorktreeError::Selection.to_string(),
            ));
        }
        let projects =
            self.store.read_committed().await.map_err(|_| {
                GitError::Unavailable("Could not verify the selected project.".into())
            })?;
        if !projects
            .get(&self.project)
            .is_some_and(|p| p.host == self.scope.host && p.path == self.project_root)
        {
            return Err(GitError::ScopeChanged(
                TaskWorktreeError::ProjectChanged.to_string(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Error)]
pub enum TaskWorktreeError {
    #[error(
        "Choose an HTTPS origin without embedded credentials, or a Git service on the loopback interface."
    )]
    PushDestination,
    #[error(
        "Choose an HTTPS origin without embedded credentials. A Git service on the host's loopback interface is open to its other users."
    )]
    RemotePushDestination,
    #[error("Choose an existing integration branch with an exact Git branch name.")]
    ActionInput,
    #[error("The source or destination changed. Review the action again.")]
    ActionChanged,
    #[error("The destination is already at the task commit.")]
    ActionUpToDate,
    #[error("The destination has diverged. A fast-forward is unavailable.")]
    ActionDiverged,
    #[error("The destination branch is checked out. Select an inactive integration branch.")]
    ActionCheckedOut,
    #[error("Git could not confirm the operation. Refresh both branches before retrying.")]
    ActionFailed,
    #[error(
        "Git started this update, but its final result is unknown. Refresh the destination before retrying."
    )]
    ActionUnconfirmed,
    #[error(transparent)]
    Project(#[from] ProjectsError),
    #[error("Choose a local project whose folder is the root of a Git working tree.")]
    Repository,
    #[error("The project folder changed. Reopen Task worktrees to review the new location.")]
    ProjectChanged,
    #[error(
        "Use a task name of 1 to 64 letters, digits, hyphens or underscores, starting with a letter or digit."
    )]
    Name,
    #[error(
        "Worktree setup must contain up to eight JSON argument arrays, each beginning with an absolute executable path."
    )]
    SetupConfig,
    #[error(
        "The project's setup commands changed. Review them again before creating the worktree."
    )]
    SetupChanged,
    #[error(
        "Git could not create the worktree. Check that the branch and folder are available and that the project has a commit."
    )]
    Create,
    #[error("The worktree folder already exists. Move it or use a different task name.")]
    Occupied,
    #[error("The task branch already exists. Inspect it in Git or choose a different task name.")]
    BranchExists,
    #[error("This project needs a GitHub origin to list issues.")]
    GithubOrigin,
    #[error(
        "Git created branch {branch} at {path}, but could not confirm its GitHub repository. Inspect the checkout before retrying."
    )]
    CreatedGithubSource { branch: String, path: HostPath },
    #[error(
        "The new task branch did not resolve to the selected issue's GitHub repository. Git removed the branch and folder this attempt created."
    )]
    GithubSourceDiscarded,
    #[error(
        "Git created branch {branch}, but it did not resolve to the selected issue's GitHub repository. Its folder was removed. Inspect the branch before retrying."
    )]
    CreatedGithubBranch { branch: String },
    #[error(
        "Set tauminus.linearProject to the Linear project UUID in this repository?s local Git config."
    )]
    LinearProject,
    #[error(
        "Linear issues could not be read. Check the Linear CLI installation, sign-in and project access."
    )]
    LinearIssues,
    #[error(
        "GitHub issues could not be read. Check the GitHub CLI installation, sign-in and repository access."
    )]
    IssueList,
    /// The vault record chosen for the issue reader cannot be used now.
    #[error(transparent)]
    ForgeCredential(#[from] crate::forge_credentials::ForgeCredentialError),
    #[error("Enter a GitHub pull request number or URL.")]
    ReviewInput,
    #[error("The selected checkout needs a GitHub origin to read review feedback.")]
    ReviewOrigin,
    #[error(
        "The pull request does not match this checkout and commit. Refresh the task and check the PR."
    )]
    ReviewChanged,
    #[error("Could not read GitHub review feedback. Check the PR and GitHub CLI access.")]
    ReviewRead,
    #[error("Git could not list the project's worktrees.")]
    List,
    #[error("The selected task worktree changed. Reopen Task worktrees and select it again.")]
    Selection,
    #[error("Git could not verify a clean checkout. Check the worktree with Git before retrying.")]
    Check,
    #[error(
        "The worktree has changes. Commit tracked changes or move untracked and ignored files out of the folder before retrying."
    )]
    Dirty,
    #[error(
        "Git index flags can hide changes. Inspect the worktree and clear assume-unchanged or skip-worktree flags before retrying."
    )]
    HiddenChanges,
    #[error(
        "Git could not safely verify the checkout. Inspect its clean filters and attributes before retrying."
    )]
    Policy(#[source] GitError),
    #[error(
        "Could not create a private recovery folder beside the checkout. Check folder permissions before retrying."
    )]
    RecoveryFolder,
    #[error(
        "Git could not finish removing the checkout. Check its lock and inspect {original} and the recovery folder {recovery} before retrying."
    )]
    RecoveryInterrupted {
        original: HostPath,
        recovery: HostPath,
    },
    #[error("Git did not finish the request. Refresh the worktree list before trying again.")]
    Execution(#[source] ExecError),
    #[error("The host is running too many commands. Nothing was changed. Try again.")]
    HostBusy,
    #[error("The host is not connected. Connect to it, then review the action again.")]
    HostOffline,
    #[error(
        "Git did not confirm the checkout. Inspect branch {branch} and folder {path} before retrying."
    )]
    Interrupted {
        branch: String,
        path: String,
        #[source]
        source: ExecError,
    },
}

#[derive(serde::Deserialize)]
struct GithubIssueRow {
    number: u64,
    title: String,
    pr: bool,
}

fn task_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn location(root: &HostPath, name: &str) -> Option<HostPath> {
    let repo = root.file_name()?;
    root.parent()?.join(&format!("{repo}-task-{name}")).ok()
}

impl Projects {
    /// Other directories that identify the Git worktree containing the selected local folder.
    pub async fn local_worktree_directories(
        &self,
        folder: &HostPath,
    ) -> Result<Vec<HostPath>, TaskWorktreeError> {
        let bound = self
            .exec
            .bind(&HostRef::Local, false)
            .await
            .map_err(TaskWorktreeError::Execution)?;
        let bound = bound.as_ref();
        let mut directories = Vec::new();
        for parent in folder.ancestors().iter().rev() {
            if bound
                .path_absent(git_path(parent, ".git")?.as_str())
                .await
                .map_err(TaskWorktreeError::Execution)?
            {
                continue;
            }
            let mut pins = vec![directory_pin(bound, folder).await?];
            if parent != folder {
                pins.push(directory_pin(bound, parent).await?);
                directories.push(parent.clone());
            }
            let repo = worktree_repository(bound, parent, &pins, None).await?;
            if repo.common_dir != repo.git_dir {
                directories.push(repo.git_dir);
            }
            directories.push(repo.common_dir);
            break;
        }
        Ok(directories)
    }

    async fn local_task_root(
        &self,
        id: &ProjectId,
        expected_path: Option<&str>,
    ) -> Result<HostPath, TaskWorktreeError> {
        let project = self.find(id)?;
        if expected_path.is_some_and(|path| path != project.path.as_str()) {
            return Err(TaskWorktreeError::ProjectChanged);
        }
        if project.host != HostRef::Local || id.is_home() {
            return Err(TaskWorktreeError::Repository);
        }
        let root = self
            .git(&project.host, &project.path)
            .await
            .filter(|git| git.confirmed && git.root == project.path)
            .ok_or(TaskWorktreeError::Repository)?;
        Ok(root.root)
    }

    /// List issues together with the checkout and canonical repository that supplied them.
    pub async fn github_issues(
        &self,
        id: &ProjectId,
        expected_path: &str,
        page: u32,
    ) -> Result<(String, Vec<(String, String)>, bool), TaskWorktreeError> {
        if page == 0 {
            return Err(TaskWorktreeError::IssueList);
        }
        // Before any process starts: a locked vault runs nothing.
        let token = self.forge_token(ForgeService::Github, id).await?;
        let root = self.local_task_root(id, Some(expected_path)).await?;
        let bound = self
            .exec
            .bind(&HostRef::Local, false)
            .await
            .map_err(TaskWorktreeError::Execution)?;
        let source = async || {
            let _guard = self.hold_task_project(id, &root).await?;
            let (identity, mut pins) = setup::source_pins(bound.as_ref(), &root).await?;
            github_issue_source(bound.as_ref(), &root, &identity, &mut pins).await
        };
        let (repo, selected) = source().await?;
        // Release the project lock while the forge performs network I/O.
        let (entries, more) = self.github_issue_page(&repo, page, token.as_ref()).await?;
        if source().await?.1 != selected {
            return Err(TaskWorktreeError::ProjectChanged);
        }
        Ok((selected, entries, more))
    }

    /// One page of open issues through the local `gh`. A chosen vault record
    /// reaches `gh` only as `GH_TOKEN` in its own environment.
    pub(super) async fn github_issue_page(
        &self,
        repo: &str,
        page: u32,
        token: Option<&ForgeToken>,
    ) -> Result<(Vec<(String, String)>, bool), TaskWorktreeError> {
        let endpoint = format!("repos/{repo}/issues?state=open&per_page=50&page={page}");
        let mut request = crate::ports::ExecRequest::new(vec![
            "gh".into(),
            "api".into(),
            "--hostname".into(),
            "github.com".into(),
            "--jq".into(),
            "[.[] | {number,title,pr:has(\"pull_request\")}]".into(),
            endpoint,
        ])
        .limited(256 * 1024, Duration::from_secs(25));
        request.env.push(("GH_PROMPT_DISABLED".into(), "1".into()));
        if let Some(token) = token {
            request.env.push((
                ForgeService::Github.variable().into(),
                token.expose().to_owned(),
            ));
        }
        let out = self
            .exec
            .run(&HostRef::Local, request)
            .await
            .map_err(|_| TaskWorktreeError::IssueList)?;
        if out.code != Some(0) || out.truncated || out.stopped_at_cap {
            return Err(TaskWorktreeError::IssueList);
        }
        let rows: Vec<GithubIssueRow> =
            serde_json::from_slice(&out.stdout).map_err(|_| TaskWorktreeError::IssueList)?;
        if rows.len() > 50
            || rows
                .iter()
                .any(|r| r.number == 0 || r.title.is_empty() || r.title.len() > 4096)
        {
            return Err(TaskWorktreeError::IssueList);
        }
        let more = rows.len() == 50;
        let entries = rows
            .into_iter()
            .filter(|r| !r.pr)
            .map(|r| {
                (
                    format!("https://github.com/{repo}/issues/{}", r.number),
                    r.title,
                )
            })
            .collect();
        Ok((entries, more))
    }

    /// Creates a new branch and sibling checkout without reusing an existing branch.
    pub async fn create_task_worktree(
        &self,
        id: &ProjectId,
        expected_path: &str,
        name: &str,
    ) -> Result<TaskWorktree, TaskWorktreeError> {
        self.create_task_worktree_for_issue(id, expected_path, name, None)
            .await
    }

    /// Create a checkout after rechecking the optional Linear association used to choose its issue.
    pub async fn create_task_worktree_for_issue(
        &self,
        id: &ProjectId,
        expected_path: &str,
        name: &str,
        linear_project: Option<&str>,
    ) -> Result<TaskWorktree, TaskWorktreeError> {
        self.create_task_worktree_checked(id, expected_path, name, linear_project, &[], None)
            .await
    }

    async fn create_task_worktree_checked(
        &self,
        id: &ProjectId,
        expected_path: &str,
        name: &str,
        linear_project: Option<&str>,
        origin: &[PathPin],
        github: Option<&str>,
    ) -> Result<TaskWorktree, TaskWorktreeError> {
        if !task_name(name) {
            return Err(TaskWorktreeError::Name);
        }
        let root = self.local_task_root(id, Some(expected_path)).await?;
        let bound = self
            .exec
            .bind(&HostRef::Local, false)
            .await
            .map_err(TaskWorktreeError::Execution)?;
        self.add_task_checkout(
            id,
            &HostRef::Local,
            &root,
            name,
            linear_project,
            origin,
            github,
            bound.as_ref(),
        )
        .await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the project, host and selected issue must stay bound to this Git operation"
    )]
    async fn add_task_checkout(
        &self,
        id: &ProjectId,
        host: &HostRef,
        root: &HostPath,
        name: &str,
        linear_project: Option<&str>,
        origin: &[PathPin],
        github: Option<&str>,
        bound: &dyn BoundHostExec,
    ) -> Result<TaskWorktree, TaskWorktreeError> {
        let path = location(root, name).ok_or(TaskWorktreeError::Repository)?;
        let branch = format!("task/{name}");
        if !bound
            .path_absent(path.as_str())
            .await
            .map_err(TaskWorktreeError::Execution)?
        {
            return Err(TaskWorktreeError::Occupied);
        }
        // Configuration can depend on the new branch or checkout, so an issue checkout is only
        // confirmed after Git creates it. Record the start commit to undo exactly that creation.
        let start = match github {
            Some(_) => Some(start_commit(bound, root, origin).await?),
            None => None,
        };
        // Absolute administrative links, whatever `worktree.useRelativePaths` says: the undo
        // reads them as host paths. Git before 2.48 ignores the unknown setting.
        let mut request = crate::project_git::request(
            root,
            &[
                "-c",
                "worktree.useRelativePaths=false",
                "worktree",
                "add",
                "-b",
                &branch,
                "--",
                path.as_str(),
                start.as_deref().unwrap_or("HEAD"),
            ],
            16_384,
            Duration::from_secs(120),
        );
        // Other windows have their own published snapshot. Keep their project-file
        // writers excluded from the authoritative read through Git's mutation.
        let (_writers, saved) = self
            .store
            .hold_project(id)
            .await
            .map_err(ProjectsError::from)?;
        if !saved.is_some_and(|project| project.host == *host && project.path == *root) {
            return Err(TaskWorktreeError::ProjectChanged);
        }
        if let Some(selected) = linear_project
            && self.linear_project(root).await? != selected
        {
            return Err(TaskWorktreeError::ProjectChanged);
        }
        request.pins.extend_from_slice(origin);
        request.github_origin = github.map(|repo| (root.clone(), repo.to_owned()));
        request.dispatch_pins.push(PathPin::Absent {
            path: path.as_str().to_owned(),
        });
        let output = bound
            .run(request)
            .await
            .map_err(|source| TaskWorktreeError::Interrupted {
                branch: branch.clone(),
                path: path.as_str().to_owned(),
                source,
            })?;
        // Record the folder Git just made, so the undo can recognise it later.
        let created = match (start, output.code) {
            (Some(start), Some(0)) => Some(CreatedCheckout::record(bound, &path, start).await),
            _ => None,
        };
        if let Some(source) = output.post_pin_error {
            if let Some(created) = created {
                return Err(discard_issue_checkout(bound, root, &path, &branch, created).await);
            }
            return Err(TaskWorktreeError::Interrupted {
                branch,
                path: path.to_string(),
                source,
            });
        }
        if output.code != Some(0) {
            return Err(failed_checkout(bound, root, &branch).await);
        }
        let identity = if let (Some(expected_repo), Some(created)) = (github, created) {
            let Some(identity) =
                created_issue_checkout(bound, root, &path, &branch, origin, expected_repo).await
            else {
                return Err(discard_issue_checkout(bound, root, &path, &branch, created).await);
            };
            Some(identity)
        } else {
            task_agent_identity(bound, &path).await
        };
        Ok(TaskWorktree {
            branch,
            path,
            identity,
        })
    }

    /// Pin the selected saved project to its live SSH connection and repository directories.
    async fn remote_task_source(
        &self,
        id: &ProjectId,
        expected_path: &str,
        host: &HostRef,
    ) -> Result<(Arc<dyn BoundHostExec>, HostPath, String, Vec<PathPin>), TaskWorktreeError> {
        let project = self.find(id)?;
        let HostRef::Saved(host_id) = host else {
            return Err(TaskWorktreeError::ProjectChanged);
        };
        if id.is_home() || project.host != *host || project.path.as_str() != expected_path {
            return Err(TaskWorktreeError::ProjectChanged);
        }
        let bound = self
            .exec
            .bind(host, true)
            .await
            .map_err(TaskWorktreeError::Execution)?;
        let generation = bound
            .ssh_connection_generation()
            .ok_or(TaskWorktreeError::ProjectChanged)?;
        let (source, pins) = setup::source_pins(bound.as_ref(), &project.path).await?;
        let identity = format!("{host_id}:{generation}:{source}");
        Ok((bound, project.path, identity, pins))
    }

    /// Review the saved host and the checkout on its current authenticated connection.
    pub async fn remote_worktree_source(
        &self,
        id: &ProjectId,
        expected_path: &str,
        host: &HostRef,
    ) -> Result<String, TaskWorktreeError> {
        Ok(self.remote_worktree_setup(id, expected_path, host).await?.0)
    }

    /// Create the reviewed SSH checkout without executing setup commands.
    pub async fn create_remote_task_worktree(
        &self,
        id: &ProjectId,
        expected_path: &str,
        host: &HostRef,
        name: &str,
        reviewed: &str,
    ) -> Result<TaskWorktree, TaskWorktreeError> {
        self.create_remote_with_setup(id, expected_path, host, name, reviewed, None)
            .await
            .map(|(tree, _)| tree)
    }

    /// Git's registered worktrees are the source of truth, including after restart.
    pub async fn task_worktrees(
        &self,
        id: &ProjectId,
    ) -> Result<Vec<TaskWorktree>, TaskWorktreeError> {
        let project = self.find(id)?;
        if matches!(project.host, HostRef::Saved(_)) {
            let (bound, root, _, pins) = self
                .remote_task_source(id, project.path.as_str(), &project.host)
                .await?;
            let output = pinned_read(
                bound.as_ref(),
                &root,
                &["worktree", "list", "--porcelain", "-z"],
                1024 * 1024,
                &pins,
            )
            .await?;
            let mut entries = registered_tasks(&root, &output.stdout);
            for entry in &mut entries {
                entry.identity = task_agent_identity(bound.as_ref(), &entry.path).await;
            }
            return Ok(entries);
        }
        let root = self.local_task_root(id, None).await?;
        let mut entries = self.task_worktrees_at(&root).await?;
        if !entries.is_empty() {
            let bound = self
                .exec
                .bind(&HostRef::Local, false)
                .await
                .map_err(TaskWorktreeError::Execution)?;
            for entry in &mut entries {
                entry.identity = checkout_identity(bound.as_ref(), &entry.path).await;
            }
        }
        Ok(entries)
    }

    async fn task_worktrees_at(
        &self,
        root: &HostPath,
    ) -> Result<Vec<TaskWorktree>, TaskWorktreeError> {
        let request = crate::project_git::request(
            root,
            &["worktree", "list", "--porcelain", "-z"],
            1024 * 1024,
            Duration::from_secs(15),
        );
        let output = self
            .exec
            .run(&HostRef::Local, request)
            .await
            .map_err(TaskWorktreeError::Execution)?;
        if output.code != Some(0) || output.truncated {
            return Err(TaskWorktreeError::List);
        }
        Ok(registered_tasks(root, &output.stdout))
    }

    async fn hold_task_project(
        &self,
        id: &ProjectId,
        root: &HostPath,
    ) -> Result<crate::ports::StoreLock, TaskWorktreeError> {
        let (guard, saved) = self
            .store
            .hold_project(id)
            .await
            .map_err(ProjectsError::from)?;
        if !saved.is_some_and(|project| project.host == HostRef::Local && project.path == *root) {
            return Err(TaskWorktreeError::ProjectChanged);
        }
        Ok(guard)
    }

    async fn verify_registered_checkout(
        bound: &dyn BoundHostExec,
        root: &HostPath,
        checkout: &HostPath,
        branch: &str,
        pins: &[PathPin],
    ) -> Result<WorktreeRepository, TaskWorktreeError> {
        let list = pinned_read(
            bound,
            root,
            &["worktree", "list", "--porcelain", "-z"],
            1024 * 1024,
            pins,
        )
        .await?;
        if !registered_tasks(root, &list.stdout)
            .iter()
            .any(|entry| entry.path == *checkout && entry.branch == branch)
        {
            return Err(TaskWorktreeError::Selection);
        }
        let root_repo = worktree_repository(bound, root, pins, None).await?;
        let head = format!("refs/heads/{branch}");
        let repository = worktree_repository(bound, checkout, pins, Some(&head)).await?;
        if root_repo.common_dir != repository.common_dir || root_repo.git_dir == repository.git_dir
        {
            return Err(TaskWorktreeError::Selection);
        }
        Ok(repository)
    }

    /// Keep the durable project selected until the native launcher has admitted the child.
    #[expect(
        clippy::too_many_lines,
        reason = "one admission: each check of the project, checkout and agent precedes the launch it guards"
    )]
    pub async fn task_agent_target(
        &self,
        id: &ProjectId,
        host: &HostRef,
        expected_root: &str,
        branch: &str,
        path: &str,
        identity: &str,
    ) -> Result<(crate::ports::StoreLock, crate::ports::TaskAgentPin), TaskWorktreeError> {
        let project = self.find(id)?;
        if project.host != *host || project.path.as_str() != expected_root || id.is_home() {
            return Err(TaskWorktreeError::ProjectChanged);
        }
        let root = project.path;
        let checked = selected_path(&root, branch, path)?;
        let bound = self
            .exec
            .bind(host, true)
            .await
            .map_err(TaskWorktreeError::Execution)?;
        let connection = bound.ssh_connection_generation();
        let posix_git = if root.family() == tauminus_domain::OsFamily::Posix {
            let argv = vec![
                "/usr/bin/env".into(),
                "-i".into(),
                "PATH=/usr/bin:/bin".into(),
                crate::ports::FORWARD_PATH_WORD.into(),
                "/bin/sh".into(),
                "-c".into(),
                include_str!("worktrees/task_git.sh").into(),
                "tauminus-git".into(),
                root.as_str().into(),
                checked.as_str().into(),
                "/usr/bin/git".into(),
                "/bin/git".into(),
                "/usr/local/bin/git".into(),
                "/opt/homebrew/bin/git".into(),
            ];
            let mut probe = crate::ports::ExecRequest::new(argv)
                .limited(8192, Duration::from_secs(10))
                .with_stderr(1024);
            probe.trusted_launch = true;
            probe.forward_path = true;
            let result = bound
                .run(probe)
                .await
                .map_err(TaskWorktreeError::Execution)?;
            let path = std::str::from_utf8(&result.stdout)
                .ok()
                .and_then(|s| s.strip_suffix('\n'))
                .filter(|p| {
                    complete_read(&result) && crate::ports::TaskAgentPin::valid_posix_git(p)
                })
                .ok_or(TaskWorktreeError::Check)?;
            Some(path.to_owned())
        } else {
            None
        };
        let local_identity = match (host, connection) {
            (HostRef::Local, None) => identity,
            (HostRef::Saved(_), Some(generation)) => {
                let (prefix, value) = identity
                    .split_once(':')
                    .ok_or(TaskWorktreeError::Selection)?;
                if prefix.parse::<u64>().ok() != Some(generation) {
                    return Err(TaskWorktreeError::Selection);
                }
                value
            }
            _ => return Err(TaskWorktreeError::Selection),
        };
        let (guard, saved) = self
            .store
            .hold_project(id)
            .await
            .map_err(ProjectsError::from)?;
        if !saved.is_some_and(|p| p.host == *host && p.path == root) {
            return Err(TaskWorktreeError::ProjectChanged);
        }
        let (mut pins, directory, git_link) =
            checkout_pins(bound.as_ref(), &root, &checked, Some(local_identity)).await?;
        let repository =
            Self::verify_registered_checkout(bound.as_ref(), &root, &checked, branch, &pins)
                .await?;
        let git_dir = directory_identity(bound.as_ref(), &repository.git_dir).await?;
        let common_dir = directory_identity(bound.as_ref(), &repository.common_dir).await?;
        // Ask Git again with all of those identities pinned before passing them to the launcher.
        pins.push(PathPin::Dir {
            path: repository.git_dir.to_string(),
            id: git_dir,
        });
        pins.push(PathPin::Dir {
            path: repository.common_dir.to_string(),
            id: common_dir,
        });
        for name in ["gitdir", "commondir"] {
            let path = git_path(&repository.git_dir, name)?;
            pins.push(file_pin(
                &path,
                &inspect_git_file(bound.as_ref(), &path).await?,
            ));
        }
        pin_selected_head(
            bound.as_ref(),
            &checked,
            &repository.git_dir,
            branch,
            &mut pins,
        )
        .await?;
        let symbolic_head = format!("refs/heads/{branch}");
        if Self::verify_registered_checkout(bound.as_ref(), &root, &checked, branch, &pins).await?
            != repository
        {
            return Err(TaskWorktreeError::Selection);
        }
        Ok((
            guard,
            crate::ports::TaskAgentPin {
                posix_git,
                symbolic_head,
                directory,
                git_link,
                git_dir,
                common_dir,
                connection,
                registration: pins,
            },
        ))
    }

    /// Resolve a row for a reviewed write, on this computer or on the project's SSH host.
    /// A local project stays selected until the returned checkout is dropped. A saved
    /// host's write takes the project when it is queued, and the host must still be on
    /// the connection that listed the row.
    pub async fn task_checkout(
        &self,
        id: &ProjectId,
        expected_path: &str,
        branch: &str,
        path: &str,
        identity: &str,
    ) -> Result<TaskCheckout, TaskWorktreeError> {
        self.open_task_checkout(id, expected_path, branch, path, identity, true)
            .await
    }

    /// Resolve a row for inspection on the same live connection that listed it.
    pub async fn task_read_checkout(
        &self,
        id: &ProjectId,
        expected_path: &str,
        branch: &str,
        path: &str,
        identity: &str,
    ) -> Result<TaskCheckout, TaskWorktreeError> {
        self.open_task_checkout(id, expected_path, branch, path, identity, false)
            .await
    }

    async fn open_task_checkout(
        &self,
        id: &ProjectId,
        expected_path: &str,
        branch: &str,
        path: &str,
        identity: &str,
        hold: bool,
    ) -> Result<TaskCheckout, TaskWorktreeError> {
        let (guard, project) = if hold {
            let (guard, project) = self
                .store
                .hold_project(id)
                .await
                .map_err(ProjectsError::from)?;
            (Some(guard), project)
        } else {
            let list = self
                .store
                .read_committed()
                .await
                .map_err(ProjectsError::from)?;
            (None, list.get(id).cloned())
        };
        let saved = project
            .filter(|p| !id.is_home() && p.path.as_str() == expected_path)
            .ok_or(TaskWorktreeError::ProjectChanged)?;
        let root = saved.path;
        let host = saved.host;
        // SSH reads take many round trips. Release the project list for them; the
        // write takes the project again when its channel is queued.
        let guard = guard.filter(|_| host == HostRef::Local);
        let checkout = selected_path(&root, branch, path)?;
        let bound = self
            .exec
            .bind(&host, host != HostRef::Local)
            .await
            .map_err(|error| match (&host, error) {
                (_, error) if error.is_busy() => TaskWorktreeError::HostBusy,
                (HostRef::Saved(_), ExecError::Unreachable(_)) => TaskWorktreeError::HostOffline,
                (_, error) => TaskWorktreeError::Execution(error),
            })?;
        let native_identity = match (&host, bound.ssh_connection_generation()) {
            (HostRef::Local, None) => identity,
            (HostRef::Saved(_), Some(generation)) => identity
                .strip_prefix(&format!("{generation}:"))
                .ok_or(TaskWorktreeError::Selection)?,
            _ => return Err(TaskWorktreeError::Selection),
        };
        let (mut pins, _, _) =
            checkout_pins(bound.as_ref(), &root, &checkout, Some(native_identity)).await?;
        let repository = worktree_repository(bound.as_ref(), &checkout, &pins, None).await?;
        pins.push(directory_pin(bound.as_ref(), &repository.common_dir).await?);
        pins.push(directory_pin(bound.as_ref(), &repository.git_dir).await?);
        for name in ["gitdir", "commondir"] {
            let path = git_path(&repository.git_dir, name)?;
            pins.push(file_pin(
                &path,
                &inspect_git_file(bound.as_ref(), &path).await?,
            ));
        }
        pin_selected_head(
            bound.as_ref(),
            &checkout,
            &repository.git_dir,
            branch,
            &mut pins,
        )
        .await?;
        if Self::verify_registered_checkout(bound.as_ref(), &root, &checkout, branch, &pins).await?
            != repository
        {
            return Err(TaskWorktreeError::Selection);
        }
        Ok(TaskCheckout {
            project_guard: guard,
            store: Arc::clone(&self.store),
            project_root: root,
            bound: Arc::clone(&bound),
            identity: identity.to_owned(),
            git: GitChanges::new(Arc::new(SelectedExec {
                host: host.clone(),
                bound,
            })),
            project: id.clone(),
            scope: ProjectScope {
                host,
                root: checkout,
            },
            pins,
        })
    }

    /// Moves a clean task checkout to a detached recovery worktree.
    pub async fn remove_task_worktree(
        &self,
        id: &ProjectId,
        expected_path: &str,
        branch: &str,
        path: &str,
        filesystem: Arc<dyn ProjectFs>,
        recovery_nonce: u128,
    ) -> Result<HostPath, TaskWorktreeError> {
        let root = self.local_task_root(id, Some(expected_path)).await?;
        let checkout = selected_path(&root, branch, path)?;
        let _writers = self.hold_task_project(id, &root).await?;
        let bound = self
            .exec
            .bind(&HostRef::Local, false)
            .await
            .map_err(TaskWorktreeError::Execution)?;
        let (mut pins, checkout_id, _) =
            checkout_pins(bound.as_ref(), &root, &checkout, None).await?;
        let repository =
            Self::verify_registered_checkout(bound.as_ref(), &root, &checkout, branch, &pins)
                .await?;
        let head = format!("refs/heads/{branch}");
        let repository_pins = [
            directory_pin(bound.as_ref(), &repository.common_dir).await?,
            directory_pin(bound.as_ref(), &repository.git_dir).await?,
        ];
        pins.extend(repository_pins.clone());
        verify_index_flags(bound.as_ref(), &checkout, &pins).await?;
        let scope = ProjectScope {
            host: HostRef::Local,
            root: checkout.clone(),
        };
        let git = GitChanges::new(Arc::clone(&self.exec));
        if !git
            .task_checkout_is_clean(id, &scope, &pins)
            .await
            .map_err(TaskWorktreeError::Policy)?
        {
            return Err(TaskWorktreeError::Dirty);
        }
        pins.push(selected_head_pin(bound.as_ref(), &repository.git_dir, &head).await?);
        let recovery =
            WorktreeRecovery::prepare(filesystem, &checkout, bound.as_ref(), recovery_nonce)
                .await?;
        recovery
            .relocate(bound.as_ref(), &root, &checkout, &repository.git_dir, pins)
            .await?;
        recovery
            .detach(
                bound.as_ref(),
                checkout_id,
                &repository,
                &head,
                repository_pins,
            )
            .await
            .map_err(|_| recovery.interrupted(&checkout))?;
        Ok(recovery.saved)
    }
}

struct WorktreeRecovery {
    folder_pin: PathPin,
    saved: HostPath,
}

impl WorktreeRecovery {
    async fn prepare(
        filesystem: Arc<dyn ProjectFs>,
        checkout: &HostPath,
        bound: &dyn BoundHostExec,
        nonce: u128,
    ) -> Result<Self, TaskWorktreeError> {
        let parent = checkout.parent().ok_or(TaskWorktreeError::RecoveryFolder)?;
        let folder = parent
            .join(&format!(".tauminus-recovery-{nonce:032x}"))
            .map_err(|_| TaskWorktreeError::RecoveryFolder)?;
        let saved = folder
            .join("checkout")
            .map_err(|_| TaskWorktreeError::RecoveryFolder)?;
        let parent_fs = filesystem
            .bind_root(parent.as_str())
            .await
            .map_err(|_| TaskWorktreeError::RecoveryFolder)?;
        parent_fs
            .mkdir_with_mode(folder.as_str(), 0o700)
            .await
            .map_err(|_| TaskWorktreeError::RecoveryFolder)?;
        let folder_pin = directory_pin(bound, &folder)
            .await
            .map_err(|_| TaskWorktreeError::RecoveryFolder)?;
        Ok(Self { folder_pin, saved })
    }

    fn interrupted(&self, checkout: &HostPath) -> TaskWorktreeError {
        TaskWorktreeError::RecoveryInterrupted {
            original: checkout.clone(),
            recovery: self.saved.clone(),
        }
    }

    async fn relocate(
        &self,
        bound: &dyn BoundHostExec,
        root: &HostPath,
        checkout: &HostPath,
        git_dir: &HostPath,
        mut pins: Vec<PathPin>,
    ) -> Result<(), TaskWorktreeError> {
        let mut relocate = crate::project_git::request(
            root,
            &[
                "worktree",
                "move",
                "--",
                checkout.as_str(),
                self.saved.as_str(),
            ],
            16_384,
            Duration::from_secs(120),
        );
        pins.extend([
            self.folder_pin.clone(),
            PathPin::Absent {
                path: self.saved.as_str().to_owned(),
            },
        ]);
        relocate.dispatch_pins = pins;
        let moved = bound
            .run_worktree_move(relocate, git_dir.as_str().to_owned())
            .await
            .map_err(|error| match error {
                ExecError::ScopeChanged(_) => TaskWorktreeError::Selection,
                _ => self.interrupted(checkout),
            })?;
        if moved.code != Some(0) {
            return Err(self.interrupted(checkout));
        }
        Ok(())
    }

    async fn detach(
        &self,
        bound: &dyn BoundHostExec,
        checkout_id: DirIdentity,
        repository: &WorktreeRepository,
        head: &str,
        repository_pins: [PathPin; 2],
    ) -> Result<(), TaskWorktreeError> {
        let link = git_path(&self.saved, ".git")?;
        let mut pins = Vec::from(repository_pins);
        pins.extend([
            self.folder_pin.clone(),
            PathPin::Dir {
                path: self.saved.as_str().to_owned(),
                id: checkout_id,
            },
            file_pin(&link, &inspect_git_file(bound, &link).await?),
        ]);
        if worktree_repository(bound, &self.saved, &pins, Some(head)).await? != *repository {
            return Err(TaskWorktreeError::Selection);
        }
        pins.push(selected_head_pin(bound, &repository.git_dir, head).await?);
        let tip = pinned_read(
            bound,
            &self.saved,
            &["rev-parse", "--verify", "HEAD^{commit}"],
            256,
            &pins,
        )
        .await?;
        let oid = std::str::from_utf8(&tip.stdout)
            .map_err(|_| TaskWorktreeError::Selection)?
            .trim_end_matches(['\r', '\n']);
        if !matches!(oid.len(), 40 | 64) || !oid.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(TaskWorktreeError::Selection);
        }

        // Detach only this checkout's HEAD. Keeping its registration preserves
        // the index, including stage-only writes, and reserves its Git directory.
        let mut detach = crate::project_git::request(
            &self.saved,
            &[
                "--git-dir",
                repository.git_dir.as_str(),
                "--work-tree",
                self.saved.as_str(),
                "update-ref",
                "--no-deref",
                "HEAD",
                oid,
                oid,
            ],
            16_384,
            Duration::from_secs(15),
        );
        detach.dispatch_pins = pins;
        let result = bound
            .run(detach)
            .await
            .map_err(TaskWorktreeError::Execution)?;
        if !complete_read(&result) {
            return Err(TaskWorktreeError::Check);
        }
        Ok(())
    }
}

/// A busy SSH connection refused the command before the host ran it. Report that
/// separately so the caller knows nothing changed and can try again.
fn exec_failure(error: ExecError) -> TaskWorktreeError {
    if error.is_busy() {
        TaskWorktreeError::HostBusy
    } else {
        TaskWorktreeError::Execution(error)
    }
}

/// Keep a busy refusal distinct from a changed selection.
fn or_busy<T>(
    result: Result<Option<T>, ExecError>,
    otherwise: TaskWorktreeError,
) -> Result<T, TaskWorktreeError> {
    match result {
        Ok(Some(value)) => Ok(value),
        Err(error) if error.is_busy() => Err(TaskWorktreeError::HostBusy),
        _ => Err(otherwise),
    }
}

fn selected_path(root: &HostPath, branch: &str, path: &str) -> Result<HostPath, TaskWorktreeError> {
    branch
        .strip_prefix("task/")
        .filter(|name| task_name(name))
        .and_then(|name| location(root, name))
        .filter(|checkout| super::parse_root(root.family(), path).as_ref() == Some(checkout))
        .ok_or(TaskWorktreeError::Selection)
}

async fn task_agent_identity(bound: &dyn BoundHostExec, checkout: &HostPath) -> Option<String> {
    let identity = checkout_identity(bound, checkout).await?;
    Some(match bound.ssh_connection_generation() {
        Some(generation) => format!("{generation}:{identity}"),
        None => identity,
    })
}

async fn checkout_identity(bound: &dyn BoundHostExec, checkout: &HostPath) -> Option<String> {
    checked_identity(bound, checkout).await.ok()
}

/// The checkout's identity, or why it could not be read, keeping a busy host distinct.
async fn checked_identity(
    bound: &dyn BoundHostExec,
    checkout: &HostPath,
) -> Result<String, TaskWorktreeError> {
    let directory = directory_identity(bound, checkout).await?;
    let link = git_path(checkout, ".git")?;
    let file = inspect_git_file(bound, &link).await?;
    Ok(selection_identity(directory, &file))
}

fn selection_identity(directory: DirIdentity, link: &PinnedFile) -> String {
    let generation = link
        .generation
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_nanos());
    format!(
        "{:x}-{:x}-{:x}-{:x}-{generation:x}-{}",
        directory.device,
        directory.inode,
        link.id.device,
        link.id.inode,
        sha256_hex(&link.bytes)
    )
}

fn head_line(file: &PinnedFile) -> Option<&[u8]> {
    file.bytes
        .strip_suffix(b"\n")
        .map(|s| s.strip_suffix(b"\r").unwrap_or(s))
}

async fn selected_head_pin(
    bound: &dyn BoundHostExec,
    git_dir: &HostPath,
    head: &str,
) -> Result<PathPin, TaskWorktreeError> {
    let path = git_path(git_dir, "HEAD")?;
    let file = inspect_git_file(bound, &path).await?;
    if head_line(&file) != Some(format!("ref: {head}").as_bytes()) {
        return Err(TaskWorktreeError::Selection);
    }
    Ok(file_pin(&path, &file))
}

async fn pin_selected_head(
    bound: &dyn BoundHostExec,
    checkout: &HostPath,
    git_dir: &HostPath,
    branch: &str,
    pins: &mut Vec<PathPin>,
) -> Result<(), TaskWorktreeError> {
    let head_path = git_path(git_dir, "HEAD")?;
    let head_file = inspect_git_file(bound, &head_path).await?;
    let line = head_line(&head_file);
    pins.push(file_pin(&head_path, &head_file));
    if line == Some(format!("ref: refs/heads/{branch}").as_bytes()) {
        return Ok(());
    }
    if line != Some(b"ref: refs/heads/.invalid") {
        return Err(TaskWorktreeError::Selection);
    }
    let format = pinned_read(
        bound,
        checkout,
        &["rev-parse", "--show-ref-format"],
        64,
        pins,
    )
    .await?;
    if format
        .stdout
        .strip_suffix(b"\n")
        .map(|s| s.strip_suffix(b"\r").unwrap_or(s))
        != Some(b"reftable")
    {
        return Err(TaskWorktreeError::Selection);
    }
    // Git publishes immutable ref tables by replacing this worktree's stack list.
    // The caller reads the actual branch again with the list pinned.
    let stack = git_path(git_dir, "reftable")?;
    pins.push(directory_pin(bound, &stack).await?);
    let list = git_path(&stack, "tables.list")?;
    pins.push(file_pin(&list, &inspect_git_file(bound, &list).await?));
    Ok(())
}

async fn checkout_pins(
    bound: &dyn BoundHostExec,
    root: &HostPath,
    checkout: &HostPath,
    expected_identity: Option<&str>,
) -> Result<(Vec<PathPin>, DirIdentity, DirIdentity), TaskWorktreeError> {
    let checkout_id = directory_identity(bound, checkout).await?;
    let link = git_path(checkout, ".git")?;
    let file = inspect_git_file(bound, &link).await?;
    if expected_identity.is_some_and(|id| id != selection_identity(checkout_id, &file)) {
        return Err(TaskWorktreeError::Selection);
    }
    let pins = vec![
        directory_pin(bound, root).await?,
        PathPin::Dir {
            path: checkout.as_str().to_owned(),
            id: checkout_id,
        },
        file_pin(&link, &file),
    ];
    Ok((pins, checkout_id, file.id))
}

fn git_path(dir: &HostPath, name: &str) -> Result<HostPath, TaskWorktreeError> {
    dir.join(name).map_err(|_| TaskWorktreeError::Selection)
}

async fn inspect_git_file(
    bound: &dyn BoundHostExec,
    path: &HostPath,
) -> Result<PinnedFile, TaskWorktreeError> {
    or_busy(
        bound.inspect_file(path.as_str()).await,
        TaskWorktreeError::Selection,
    )
}

fn file_pin(path: &HostPath, file: &PinnedFile) -> PathPin {
    PathPin::FileSnapshot {
        path: path.as_str().to_owned(),
        id: file.id,
        sha256: sha256_hex(&file.bytes),
    }
}

async fn directory_pin(
    bound: &dyn BoundHostExec,
    path: &HostPath,
) -> Result<PathPin, TaskWorktreeError> {
    Ok(PathPin::Dir {
        path: path.as_str().to_owned(),
        id: directory_identity(bound, path).await?,
    })
}

/// Keep the files supplying the effective GitHub URL pinned through checkout creation.
async fn github_issue_source(
    bound: &dyn BoundHostExec,
    root: &HostPath,
    identity: &str,
    pins: &mut Vec<PathPin>,
) -> Result<(String, String), TaskWorktreeError> {
    let metadata = worktree_repository(bound, root, pins, None).await?;
    let structural_pins = pins.len();
    let paths = github_config_paths(bound, root, &metadata.git_dir, pins).await?;
    let mut sources = paths.clone();
    sources.insert(git_path(&metadata.common_dir, "config")?.to_string());
    sources.insert(git_path(&metadata.git_dir, "config.worktree")?.to_string());
    for path in sources {
        pins.push(
            bound
                .git_config_pin(&path)
                .await
                .map_err(TaskWorktreeError::Execution)?,
        );
    }
    // Recheck both emitting files and resolved include targets. The effective-URL read
    // then checks the captured file contents on both sides of its native Git process.
    if github_config_paths(bound, root, &metadata.git_dir, &pins[..structural_pins]).await? != paths
    {
        return Err(TaskWorktreeError::ProjectChanged);
    }
    let repo = pinned_github_origin(bound, root, pins)
        .await
        .ok_or(TaskWorktreeError::GithubOrigin)?;
    let source = format!("github:{repo}:{identity}");
    Ok((repo, source))
}

/// Ask Git which files can supply or rewrite the URL, including empty or absent include targets.
#[expect(
    clippy::too_many_lines,
    reason = "one pinned Git read per kind of configuration source, collected in order"
)]
async fn github_config_paths(
    bound: &dyn BoundHostExec,
    root: &HostPath,
    git_dir: &HostPath,
    pins: &[PathPin],
) -> Result<std::collections::BTreeSet<String>, TaskWorktreeError> {
    let mut paths = std::collections::BTreeSet::new();

    let args = [
        "config",
        "--includes",
        "--null",
        "--show-origin",
        "--name-only",
        "--get-regexp",
        // A hasconfig include may depend on the URL of a remote other than origin.
        r"^(remote\..*\.url|url\..*\.insteadof|include\.path|includeif\..*\.path)$",
    ];
    let config = pinned_read(bound, root, &args, 256 * 1024, pins)
        .await
        .map_err(|_| TaskWorktreeError::GithubOrigin)?;
    let nul_terminated = config
        .stdout
        .strip_suffix(&[0])
        .ok_or(TaskWorktreeError::GithubOrigin)?;
    let mut fields = nul_terminated.split(|&b| b == 0);
    while let Some(origin) = fields.next() {
        let key = fields.next().ok_or(TaskWorktreeError::GithubOrigin)?;
        if origin == b"command line:" {
            continue;
        }
        if key.is_empty() {
            return Err(TaskWorktreeError::GithubOrigin);
        }
        let path = origin
            .strip_prefix(b"file:")
            .and_then(|raw| std::str::from_utf8(raw).ok())
            .ok_or(TaskWorktreeError::GithubOrigin)?;
        let path = std::path::Path::new(path);
        let absolute = if path.is_absolute() {
            path.to_owned()
        } else {
            std::path::Path::new(root.as_str()).join(path)
        };
        paths.insert(
            absolute
                .to_str()
                .ok_or(TaskWorktreeError::GithubOrigin)?
                .to_owned(),
        );
    }
    // Git reports conditional declarations even when inactive. Guard each declared target:
    // writing its first rewrite rule could otherwise change the effective URL.
    let mut includes = crate::project_git::request(
        root,
        &[
            "config",
            "--includes",
            "--null",
            "--show-origin",
            "--type=path",
            "--get-regexp",
            r"^include(if\..*)?\.path$",
        ],
        256 * 1024,
        Duration::from_secs(15),
    )
    .with_stderr(4096);
    includes.pins = pins.to_vec();
    let listed = bound
        .run(includes)
        .await
        .map_err(TaskWorktreeError::Execution)?;
    if listed.post_pin_error.is_some()
        || listed.truncated
        || listed.stopped_at_cap
        || !listed.stderr.is_empty()
        || !(listed.code == Some(0) || (listed.code == Some(1) && listed.stdout.is_empty()))
    {
        return Err(TaskWorktreeError::GithubOrigin);
    }
    if !listed.stdout.is_empty() {
        let mut fields = listed
            .stdout
            .strip_suffix(&[0])
            .ok_or(TaskWorktreeError::GithubOrigin)?
            .split(|&b| b == 0);
        while let Some(origin) = fields.next() {
            let entry = fields.next().ok_or(TaskWorktreeError::GithubOrigin)?;
            let (key, target) = std::str::from_utf8(entry)
                .ok()
                .and_then(|s| s.split_once('\n'))
                .ok_or(TaskWorktreeError::GithubOrigin)?;
            if key.starts_with("includeif.onbranch:") {
                paths.insert(git_path(git_dir, "HEAD")?.to_string());
            }
            let origin = origin
                .strip_prefix(b"file:")
                .and_then(|path| std::str::from_utf8(path).ok())
                .ok_or(TaskWorktreeError::GithubOrigin)?;
            let origin = std::path::Path::new(root.as_str()).join(origin);
            let target = origin
                .parent()
                .ok_or(TaskWorktreeError::GithubOrigin)?
                .join(target);
            paths.insert(
                target
                    .to_str()
                    .ok_or(TaskWorktreeError::GithubOrigin)?
                    .to_owned(),
            );
        }
    }
    Ok(paths)
}

async fn pinned_github_origin(
    bound: &dyn BoundHostExec,
    root: &HostPath,
    pins: &[PathPin],
) -> Option<String> {
    let mut request = crate::project_git::origin_request(root);
    request.pins.extend_from_slice(pins);
    crate::project_git::github_origin(&bound.run(request).await.ok()?)
}

/// Read branch-dependent configuration from the new checkout before returning its identity.
async fn created_issue_checkout(
    bound: &dyn BoundHostExec,
    root: &HostPath,
    checkout: &HostPath,
    branch: &str,
    source_pins: &[PathPin],
    expected_repo: &str,
) -> Option<String> {
    let directory = directory_identity(bound, checkout).await.ok()?;
    let link = git_path(checkout, ".git").ok()?;
    let file = inspect_git_file(bound, &link).await.ok()?;
    let mut pins = source_pins.to_vec();
    pins.extend([
        PathPin::Dir {
            path: checkout.to_string(),
            id: directory,
        },
        file_pin(&link, &file),
    ]);
    let head = format!("refs/heads/{branch}");
    let repo = worktree_repository(bound, checkout, &pins, Some(&head))
        .await
        .ok()?;
    pin_selected_head(bound, checkout, &repo.git_dir, branch, &mut pins)
        .await
        .ok()?;
    if pinned_github_origin(bound, checkout, &pins)
        .await
        .as_deref()
        != Some(expected_repo)
    {
        return None;
    }
    // The selected branch and origin must belong to the reviewed project's linked checkout.
    (Projects::verify_registered_checkout(bound, root, checkout, branch, &pins)
        .await
        .ok()?
        == repo)
        .then(|| selection_identity(directory, &file))
}

/// Why `git worktree add` failed: the branch name was taken, or something else.
async fn failed_checkout(
    bound: &dyn BoundHostExec,
    root: &HostPath,
    branch: &str,
) -> TaskWorktreeError {
    let reference = format!("refs/heads/{branch}");
    let check = crate::project_git::request(
        root,
        &["show-ref", "--verify", "--quiet", &reference],
        1024,
        Duration::from_secs(10),
    );
    match bound.run(check).await {
        Ok(checked) if checked.code == Some(0) => TaskWorktreeError::BranchExists,
        Ok(_) => TaskWorktreeError::Create,
        Err(error) => TaskWorktreeError::Execution(error),
    }
}

/// What one `git worktree add` created, read right after it returned.
struct CreatedCheckout {
    start: String,
    directory: Option<DirIdentity>,
    /// The checkout's `.git` file, which names the administrative folder Git made.
    link: Option<(HostPath, PinnedFile)>,
    /// The administrative folder the `.git` file names: its identity, and its `gitdir` file,
    /// which names the checkout's `.git` back.
    admin: Option<AdminFolder>,
}

struct AdminFolder {
    path: HostPath,
    id: DirIdentity,
    back_link: (HostPath, PinnedFile),
}

/// The one line of a file Git wrote, without its line ending.
fn git_line(bytes: &[u8]) -> Option<&str> {
    std::str::from_utf8(bytes)
        .ok()
        .and_then(|text| text.strip_suffix('\n'))
        .map(|text| text.strip_suffix('\r').unwrap_or(text))
}

impl CreatedCheckout {
    async fn record(bound: &dyn BoundHostExec, path: &HostPath, start: String) -> Self {
        let directory = directory_identity(bound, path).await.ok();
        let link = match git_path(path, ".git") {
            Ok(link) => inspect_git_file(bound, &link)
                .await
                .ok()
                .map(|file| (link, file)),
            Err(_) => None,
        };
        let admin = match link.as_ref().and_then(|(_, file)| {
            git_line(&file.bytes)
                .and_then(|text| text.strip_prefix("gitdir: "))
                .and_then(|admin| HostPath::parse(path.family(), admin).ok())
        }) {
            Some(admin) => Self::admin(bound, admin).await,
            None => None,
        };
        Self {
            start,
            directory,
            link,
            admin,
        }
    }

    async fn admin(bound: &dyn BoundHostExec, path: HostPath) -> Option<AdminFolder> {
        let id = directory_identity(bound, &path).await.ok()?;
        let gitdir = git_path(&path, "gitdir").ok()?;
        let file = inspect_git_file(bound, &gitdir).await.ok()?;
        Some(AdminFolder {
            path,
            id,
            back_link: (gitdir, file),
        })
    }

    /// The pins that keep the administrative folder and its back-link as recorded.
    fn admin_pins(&self) -> Vec<PathPin> {
        self.admin.as_ref().map_or_else(Vec::new, |admin| {
            vec![
                PathPin::Dir {
                    path: admin.path.to_string(),
                    id: admin.id,
                },
                file_pin(&admin.back_link.0, &admin.back_link.1),
            ]
        })
    }

    /// A fresh checkout's `.git` file names `worktrees/<folder name>`, with a number appended
    /// when that name was taken, and that folder's `gitdir` file names this checkout's `.git`
    /// back. A link to another checkout names a different folder, or a folder whose back-link
    /// names that other checkout.
    fn names_own_admin_folder(&self, path: &HostPath) -> bool {
        let Some((link, file)) = &self.link else {
            return false;
        };
        let Some(admin) = &self.admin else {
            return false;
        };
        let back = git_line(&admin.back_link.1.bytes)
            .and_then(|back| HostPath::parse(path.family(), back).ok());
        if back.as_ref() != Some(link) {
            return false;
        }
        let folder = path.as_str().rsplit(['/', '\\']).next().unwrap_or_default();
        let Some(admin) = git_line(&file.bytes)
            .and_then(|text| text.strip_prefix("gitdir: "))
            .and_then(|gitdir| gitdir.rsplit_once(['/', '\\']))
            .and_then(|(parent, name)| {
                parent
                    .rsplit(['/', '\\'])
                    .next()
                    .is_some_and(|dir| dir == "worktrees")
                    .then_some(name)
            })
        else {
            return false;
        };
        !folder.is_empty()
            && admin
                .strip_prefix(folder)
                .is_some_and(|suffix| suffix.bytes().all(|b| b.is_ascii_digit()))
    }
}

/// The commit an issue checkout starts from, read with the reviewed configuration pinned.
async fn start_commit(
    bound: &dyn BoundHostExec,
    root: &HostPath,
    pins: &[PathPin],
) -> Result<String, TaskWorktreeError> {
    let output = pinned_read(
        bound,
        root,
        &["rev-parse", "--verify", "--end-of-options", "HEAD^{commit}"],
        1024,
        pins,
    )
    .await
    .map_err(|_| TaskWorktreeError::Create)?;
    let oid = std::str::from_utf8(&output.stdout)
        .ok()
        .and_then(|text| text.strip_suffix('\n'))
        .filter(|oid| matches!(oid.len(), 40 | 64) && oid.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or(TaskWorktreeError::Create)?;
    Ok(oid.to_owned())
}

/// Git's empty tree, in each object format: the tree a checkout is emptied to.
fn empty_tree(start: &str) -> &'static str {
    if start.len() == 64 {
        "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321"
    } else {
        "4b825dc642cb6eb9a060e54bf8d69288fbee4904"
    }
}

/// Undo a refused issue checkout, removing only what this attempt created and never a file
/// another writer made, at any moment.
///
/// 1. The checkout must be the folder recorded after creation, whose `.git` file names this
///    attempt's administrative folder. A status read refuses early when it holds anything
///    beyond what Git checked out.
/// 2. `git read-tree -m -u <start> <empty tree>` removes the files Git checked out, and the
///    folders they leave empty. It checks every one of them first and refuses, removing
///    nothing, when one differs from what was checked out. It never touches an untracked or
///    ignored file. A tracked file rewritten in the instant between Git's check and its
///    removal is not seen: Git removes it by name.
/// 3. The host removes the `.git` link and the folder with `rmdir`, which fails while the
///    folder holds anything: a file written after the status read keeps it. A kept folder
///    gets back the link and the files Git checked out, never over a file that is there.
/// 4. The branch is deleted while Git reserves it in a worktree of its own, so no other
///    worktree can check it out, and only while it still names the start commit.
async fn discard_issue_checkout(
    bound: &dyn BoundHostExec,
    root: &HostPath,
    path: &HostPath,
    branch: &str,
    created: CreatedCheckout,
) -> TaskWorktreeError {
    let kept = || TaskWorktreeError::CreatedGithubSource {
        branch: branch.to_owned(),
        path: path.clone(),
    };
    // A folder swapped for a link to another checkout before the record names that
    // checkout's administrative folder instead.
    let (Some(directory), true, Some((link, file)), Some(admin)) = (
        created.directory,
        created.names_own_admin_folder(path),
        &created.link,
        &created.admin,
    ) else {
        return kept();
    };
    let checkout_pins = vec![
        PathPin::Dir {
            path: path.to_string(),
            id: directory,
        },
        file_pin(link, file),
    ];
    let admin_pins = created.admin_pins();
    let pins: Vec<PathPin> = checkout_pins.iter().chain(&admin_pins).cloned().collect();
    match empty_checkout(bound, path, &created.start, &pins).await {
        Emptied::Yes => {}
        Emptied::Refused => return kept(),
        // Git may have stopped part way: put back what it removed.
        Emptied::Unknown => {
            restore_checkout(bound, path, &created, &pins).await;
            return kept();
        }
    }
    let release = bound
        .release_emptied_checkout(EmptiedCheckout {
            checkout: path.to_string(),
            checkout_pins,
            admin: admin.path.to_string(),
            admin_pins,
        })
        .await;
    match release {
        Ok(CheckoutRelease::Released) => {}
        Ok(CheckoutRelease::RegistrationKept) => {
            return TaskWorktreeError::CreatedGithubBranch {
                branch: branch.to_owned(),
            };
        }
        Ok(CheckoutRelease::FolderKept) | Err(_) => {
            restore_checkout(bound, path, &created, &pins).await;
            return kept();
        }
    }
    if delete_reserved_branch(bound, root, admin, branch, &created.start).await {
        TaskWorktreeError::GithubSourceDiscarded
    } else {
        TaskWorktreeError::CreatedGithubBranch {
            branch: branch.to_owned(),
        }
    }
}

/// What [`empty_checkout`] did.
enum Emptied {
    Yes,
    /// Nothing was removed: a check refused, or Git refused before removing a file.
    Refused,
    /// Git was stopped, failed to start or report, or a pin changed while it ran: some
    /// files may be gone.
    Unknown,
}

/// Remove the files Git checked out at `start` from `path`, and the folders they leave empty,
/// when the checkout holds nothing else and none of them changed.
async fn empty_checkout(
    bound: &dyn BoundHostExec,
    path: &HostPath,
    start: &str,
    pins: &[PathPin],
) -> Emptied {
    let extra = pinned_read(
        bound,
        path,
        &[
            "status",
            "--porcelain",
            "-z",
            "--ignored=matching",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
        1024,
        pins,
    )
    .await;
    // Git trusts an entry marked assume-unchanged or skip-worktree without reading the file.
    if !extra.is_ok_and(|output| output.stdout.is_empty())
        || verify_index_flags(bound, path, pins).await.is_err()
    {
        return Emptied::Refused;
    }
    let mut empty = crate::project_git::request(
        path,
        &[
            "read-tree",
            "-m",
            "-u",
            "--no-recurse-submodules",
            start,
            empty_tree(start),
        ],
        16_384,
        Duration::from_secs(60),
    )
    .with_stderr(4096);
    empty.pins = pins.to_vec();
    match bound.run(empty).await {
        Ok(output) if output.post_pin_error.is_some() => Emptied::Unknown,
        Ok(output) if output.code == Some(0) => Emptied::Yes,
        // Git checks every file before it removes one: an exit with an error removed nothing.
        Ok(output) if output.code.is_some() => Emptied::Refused,
        // Pins that failed before dispatch ran nothing.
        Err(ExecError::ScopeChanged(_)) => Emptied::Refused,
        Ok(_) | Err(_) => Emptied::Unknown,
    }
}

/// Put back the files Git checked out in a kept checkout: the index from the start commit,
/// then each file that is missing. `checkout-index` without `--force` never writes over a
/// file that is there, ignored or not. Best effort: the caller keeps the checkout either way.
///
/// The host may have put the `.git` link back as a new file with the recorded bytes: the
/// link is pinned as it is now, and only while it holds those bytes.
async fn restore_checkout(
    bound: &dyn BoundHostExec,
    path: &HostPath,
    created: &CreatedCheckout,
    pins: &[PathPin],
) {
    let Some((link, recorded)) = &created.link else {
        return;
    };
    let Ok(now) = inspect_git_file(bound, link).await else {
        return;
    };
    if now.bytes != recorded.bytes {
        return;
    }
    let pins: Vec<PathPin> = pins
        .iter()
        .map(|pin| match pin {
            PathPin::FileSnapshot { path, .. } if path == link.as_str() => file_pin(link, &now),
            other => other.clone(),
        })
        .collect();
    let mut index = crate::project_git::request(
        path,
        &["read-tree", &created.start],
        16_384,
        Duration::from_secs(60),
    );
    index.pins.clone_from(&pins);
    if !bound
        .run(index)
        .await
        .is_ok_and(|output| output.code == Some(0) && output.post_pin_error.is_none())
    {
        return;
    }
    let mut files = crate::project_git::request(
        path,
        &["checkout-index", "--all", "--quiet", "-u"],
        16_384,
        Duration::from_secs(60),
    );
    files.pins = pins;
    let _ = bound.run(files).await;
}

/// Delete `refs/heads/<branch>` only while it names `start`, with Git holding the branch in a
/// worktree of its own for the whole update: Git refuses that reservation while any other
/// worktree has the branch checked out, and refuses to check it out anywhere while the
/// reservation holds it.
async fn delete_reserved_branch(
    bound: &dyn BoundHostExec,
    root: &HostPath,
    admin: &AdminFolder,
    branch: &str,
    start: &str,
) -> bool {
    // The administrative folder is `<common dir>/worktrees/<name>`.
    let Some(common) = admin.path.parent().and_then(|worktrees| worktrees.parent()) else {
        return false;
    };
    let reference = format!("refs/heads/{branch}");
    let delete = crate::project_git::request(
        root,
        &["update-ref", "-d", &reference, start],
        1024,
        Duration::from_secs(10),
    );
    bound
        .run_git_branch_merge(delete, common.to_string(), branch.to_owned())
        .await
        .is_ok_and(|output| output.code == Some(0) && output.post_pin_error.is_none())
}

async fn directory_identity(
    bound: &dyn BoundHostExec,
    path: &HostPath,
) -> Result<DirIdentity, TaskWorktreeError> {
    or_busy(
        bound.dir_identity(path.as_str()).await,
        TaskWorktreeError::Selection,
    )
}

#[derive(PartialEq, Eq)]
struct WorktreeRepository {
    common_dir: HostPath,
    git_dir: HostPath,
}

async fn worktree_repository(
    bound: &dyn BoundHostExec,
    checkout: &HostPath,
    pins: &[PathPin],
    expected_head: Option<&str>,
) -> Result<WorktreeRepository, TaskWorktreeError> {
    let mut args = vec![
        "rev-parse",
        "--path-format=absolute",
        "--show-toplevel",
        "--git-common-dir",
        "--absolute-git-dir",
    ];
    if expected_head.is_some() {
        args.extend(["--symbolic-full-name", "HEAD"]);
    }
    let output = pinned_read(bound, checkout, &args, 16_384, pins)
        .await
        .map_err(|error| match error {
            TaskWorktreeError::HostBusy => error,
            _ => TaskWorktreeError::Selection,
        })?;
    let mut lines = std::str::from_utf8(&output.stdout)
        .map_err(|_| TaskWorktreeError::Selection)?
        .lines();
    let parse = |line| super::parse_root(checkout.family(), line);
    let root = lines.next().and_then(parse);
    let common = lines.next().and_then(parse);
    let git_dir = lines.next().and_then(parse);
    if root.as_ref() != Some(checkout) || lines.next() != expected_head || lines.next().is_some() {
        return Err(TaskWorktreeError::Selection);
    }
    Ok(WorktreeRepository {
        common_dir: common.ok_or(TaskWorktreeError::Selection)?,
        git_dir: git_dir.ok_or(TaskWorktreeError::Selection)?,
    })
}

async fn verify_index_flags(
    bound: &dyn BoundHostExec,
    checkout: &HostPath,
    pins: &[PathPin],
) -> Result<(), TaskWorktreeError> {
    // Status and unforced removal can both miss changes to paths marked with
    // these index flags. Refuse to remove when Git may be hiding a change.
    let index = pinned_read(
        bound,
        checkout,
        &["ls-files", "-v", "-z"],
        8 * 1024 * 1024,
        pins,
    )
    .await?;
    if !index.stdout.is_empty() {
        let records = index
            .stdout
            .strip_suffix(&[0])
            .ok_or(TaskWorktreeError::Check)?;
        for record in records.split(|&b| b == 0) {
            let [tag, b' ', _, ..] = record else {
                return Err(TaskWorktreeError::Check);
            };
            if *tag == b'S' || tag.is_ascii_lowercase() {
                return Err(TaskWorktreeError::HiddenChanges);
            }
        }
    }
    Ok(())
}

async fn pinned_read(
    bound: &dyn BoundHostExec,
    path: &HostPath,
    args: &[&str],
    cap: usize,
    pins: &[PathPin],
) -> Result<ExecOutput, TaskWorktreeError> {
    let mut request =
        crate::project_git::request(path, args, cap, Duration::from_secs(15)).with_stderr(4096);
    request.pins = pins.to_vec();
    let output = bound.run(request).await.map_err(|error| {
        if error.is_busy() {
            TaskWorktreeError::HostBusy
        } else {
            TaskWorktreeError::Check
        }
    })?;
    if !complete_read(&output) {
        return Err(TaskWorktreeError::Check);
    }
    Ok(output)
}

fn complete_read(output: &ExecOutput) -> bool {
    output.code == Some(0)
        && !output.truncated
        && !output.stopped_at_cap
        && output.post_pin_error.is_none()
        && output.stderr.is_empty()
}

fn registered_tasks(root: &HostPath, output: &[u8]) -> Vec<TaskWorktree> {
    let mut path = None;
    let mut trees = Vec::new();
    for raw in output.split(|byte| *byte == 0) {
        if raw.is_empty() {
            path = None;
        } else if let Some(folder) = raw.strip_prefix(b"worktree ") {
            path = std::str::from_utf8(folder)
                .ok()
                .and_then(|p| super::parse_root(root.family(), p));
        } else if let Some(branch) = raw.strip_prefix(b"branch refs/heads/task/") {
            let Some(name) = std::str::from_utf8(branch)
                .ok()
                .filter(|name| task_name(name))
            else {
                continue;
            };
            if let Some(path) = path
                .take()
                .filter(|p| location(root, name).as_ref() == Some(p))
            {
                trees.push(TaskWorktree {
                    branch: format!("task/{name}"),
                    path,
                    identity: None,
                });
            }
        }
    }
    trees
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_created_checkout_is_recognised_only_by_its_own_admin_folder() {
        let path = HostPath::parse(OsFamily::Posix, "/p/notes-task-x").unwrap();
        let file = |text: &str| PinnedFile {
            id: DirIdentity {
                device: 1,
                inode: 2,
            },
            generation: None,
            bytes: text.as_bytes().to_vec(),
        };
        // `link` is the checkout's `.git` file; `back` the admin folder's `gitdir` file.
        let created = |link: Option<&str>, back: Option<&str>| CreatedCheckout {
            start: "a".repeat(40),
            directory: None,
            link: link.map(|text| (git_path(&path, ".git").unwrap(), file(text))),
            admin: link
                .and_then(|text| git_line(text.as_bytes()))
                .and_then(|text| text.strip_prefix("gitdir: "))
                .zip(back)
                .map(|(admin, back)| {
                    let admin = HostPath::parse(OsFamily::Posix, admin).unwrap();
                    AdminFolder {
                        back_link: (git_path(&admin, "gitdir").unwrap(), file(back)),
                        path: admin,
                        id: DirIdentity {
                            device: 1,
                            inode: 3,
                        },
                    }
                }),
        };
        let own = "/p/notes-task-x/.git\n";
        for link in [
            "gitdir: /p/notes/.git/worktrees/notes-task-x\n",
            // Git appends a number when the folder name was taken.
            "gitdir: /p/notes/.git/worktrees/notes-task-x1\n",
            "gitdir: /p/notes/.git/worktrees/notes-task-x\r\n",
        ] {
            assert!(
                created(Some(link), Some(own)).names_own_admin_folder(&path),
                "{link}"
            );
            assert!(
                created(Some(link), Some("/p/notes-task-x/.git\r\n")).names_own_admin_folder(&path),
                "{link}"
            );
            // Without the back-link, or with one to another checkout, it is not this one's.
            assert!(
                !created(Some(link), None).names_own_admin_folder(&path),
                "{link}"
            );
            assert!(
                !created(Some(link), Some("/p/notes-task-x1/.git\n")).names_own_admin_folder(&path),
                "{link}"
            );
        }
        // The `.git` file of checkout `x1`, swapped in for `x`: its admin folder names `x1`.
        assert!(
            !created(
                Some("gitdir: /p/notes/.git/worktrees/notes-task-x1\n"),
                Some("/p/notes-task-x1/.git\n")
            )
            .names_own_admin_folder(&path)
        );
        for other in [
            // A link swapped in for an earlier task checkout names that checkout's folder.
            "gitdir: /p/notes/.git/worktrees/notes-task-other\n",
            "gitdir: /p/notes/.git/worktrees/notes-task-x-old\n",
            "gitdir: /p/notes/.git/elsewhere/notes-task-x\n",
            "gitdir: /p/notes/.git/worktrees/notes-task-x",
            "/p/notes/.git/worktrees/notes-task-x\n",
        ] {
            assert!(
                !created(Some(other), Some(own)).names_own_admin_folder(&path),
                "{other}"
            );
        }
        assert!(!created(None, Some(own)).names_own_admin_folder(&path));
        // The admin folder and its back-link are pinned for the removal.
        let pins = created(
            Some("gitdir: /p/notes/.git/worktrees/notes-task-x\n"),
            Some(own),
        )
        .admin_pins();
        assert!(matches!(
            pins.as_slice(),
            [PathPin::Dir { path: dir, .. }, PathPin::FileSnapshot { path: back, .. }]
                if dir == "/p/notes/.git/worktrees/notes-task-x"
                    && back == "/p/notes/.git/worktrees/notes-task-x/gitdir"
        ));
    }
    use tauminus_domain::OsFamily;

    #[cfg(unix)]
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "a synchronous test, with no async runtime to block"
    )]
    fn task_git_uses_the_physical_installation_from_absolute_host_path_entries() {
        use std::os::unix::fs::PermissionsExt as _;
        use std::os::unix::fs::symlink;
        use std::process::Command;

        let scratch = tempfile::tempdir().unwrap();
        let relative = scratch.path().join("relative");
        let installation = scratch.path().join("private tools");
        std::fs::create_dir(&relative).unwrap();
        std::fs::create_dir(&installation).unwrap();
        symlink("/bin/sh", relative.join("git")).unwrap();
        let git = std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join("git"))
            .find(|path| path.is_file())
            .unwrap()
            .canonicalize()
            .unwrap();
        symlink(&git, installation.join("git")).unwrap();
        let select = |path: &str, defaults: &[&std::path::Path]| {
            Command::new("/bin/sh")
                .args(["-c", include_str!("worktrees/task_git.sh"), "tauminus-git"])
                .arg(scratch.path())
                .arg(&relative)
                .args(defaults)
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("TAUMINUS_OLDPATH", path)
                .current_dir(scratch.path())
                .output()
                .unwrap()
        };
        let fallback = relative.join("git");
        let selected = select(
            &format!(":relative:{}", installation.display()),
            &[&fallback],
        );
        assert!(selected.status.success(), "{selected:?}");
        assert_eq!(selected.stdout, format!("{}\n", git.display()).as_bytes());
        let refused = select("relative::.", &[]);
        assert_eq!(refused.status.code(), Some(1));
        assert_eq!(refused.stdout, b"");

        let fallback_only = select("relative::.", &[&fallback]);
        assert!(fallback_only.status.success());
        assert_eq!(
            fallback_only.stdout,
            format!("{}\n", std::fs::canonicalize("/bin/sh").unwrap().display()).as_bytes()
        );

        // A default location can also be an alias into a checkout. Check the target.
        std::fs::create_dir(scratch.path().join(".git")).unwrap();
        let tool = scratch.path().join("fixture-git");
        std::fs::write(&tool, b"#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let alias = scratch.path().join("default-git");
        symlink(&tool, &alias).unwrap();
        let refused = select("", &[&alias]);
        assert_eq!(refused.status.code(), Some(1));
        assert_eq!(refused.stdout, b"");
    }

    #[cfg(unix)]
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "a synchronous test, with no async runtime to block"
    )]
    fn task_git_distinguishes_the_homebrew_keg_from_the_selected_checkout() {
        let scratch = tempfile::tempdir().unwrap();
        let result = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                include_str!("worktrees/task_git_homebrew_test.sh"),
                "fixture",
            ])
            .arg(scratch.path())
            .arg(include_str!("worktrees/task_git.sh"))
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
    }

    #[test]
    fn discovers_task_worktrees_from_git_for_windows_porcelain() {
        let root = HostPath::parse(OsFamily::Windows, "C:/Work/notes").unwrap();
        let data = b"worktree /c/Work/notes\0branch refs/heads/main\0\0worktree /c/Work/notes-task-review\0branch refs/heads/task/review\0\0worktree /d/elsewhere\0branch refs/heads/task/other\0\0";
        assert_eq!(
            registered_tasks(&root, data),
            [TaskWorktree {
                identity: None,
                branch: "task/review".into(),
                path: HostPath::parse(OsFamily::Windows, "C:/Work/notes-task-review").unwrap(),
            }]
        );
    }
}
