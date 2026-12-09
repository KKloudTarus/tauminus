// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::time::Duration;

use tauminus_domain::{HostPath, HostRef, ProjectId};
use thiserror::Error;

use super::{Projects, ProjectsError};
use crate::ports::{ExecError, PathPin};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskWorktree {
    pub branch: String,
    pub path: HostPath,
}

#[derive(Debug, Error)]
pub enum TaskWorktreeError {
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
        "Git could not create the worktree. Check that the branch and folder are available and that the project has a commit."
    )]
    Create,
    #[error("The worktree folder already exists. Move it or use a different task name.")]
    Occupied,
    #[error("The task branch already exists. Inspect it in Git or choose a different task name.")]
    BranchExists,
    #[error("Git could not list the project's worktrees.")]
    List,
    #[error("Git did not finish the request. Refresh the worktree list before trying again.")]
    Execution(#[source] ExecError),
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

    /// Creates a new branch and sibling checkout without reusing an existing branch.
    pub async fn create_task_worktree(
        &self,
        id: &ProjectId,
        expected_path: &str,
        name: &str,
    ) -> Result<TaskWorktree, TaskWorktreeError> {
        if !task_name(name) {
            return Err(TaskWorktreeError::Name);
        }
        let root = self.local_task_root(id, Some(expected_path)).await?;
        let path = location(&root, name).ok_or(TaskWorktreeError::Repository)?;
        let branch = format!("task/{name}");
        let bound = self
            .exec
            .bind(&HostRef::Local, false)
            .await
            .map_err(TaskWorktreeError::Execution)?;
        if !bound
            .path_absent(path.as_str())
            .await
            .map_err(TaskWorktreeError::Execution)?
        {
            return Err(TaskWorktreeError::Occupied);
        }
        let mut request = crate::project_git::request(
            &root,
            &[
                "worktree",
                "add",
                "-b",
                &branch,
                "--",
                path.as_str(),
                "HEAD",
            ],
            16_384,
            Duration::from_secs(120),
        );
        if self.find(id)?.path != root {
            return Err(TaskWorktreeError::ProjectChanged);
        }
        request.dispatch_pins.push(PathPin::Absent {
            path: path.as_str().to_owned(),
        });
        let output = bound
            .run(request)
            .await
            .map_err(TaskWorktreeError::Execution)?;
        if output.code != Some(0) {
            let reference = format!("refs/heads/{branch}");
            let check = crate::project_git::request(
                &root,
                &["show-ref", "--verify", "--quiet", &reference],
                1024,
                Duration::from_secs(10),
            );
            let checked = bound
                .run(check)
                .await
                .map_err(TaskWorktreeError::Execution)?;
            return Err(if checked.code == Some(0) {
                TaskWorktreeError::BranchExists
            } else {
                TaskWorktreeError::Create
            });
        }
        Ok(TaskWorktree { branch, path })
    }

    /// Git's registered worktrees are the source of truth, including after restart.
    pub async fn task_worktrees(
        &self,
        id: &ProjectId,
    ) -> Result<Vec<TaskWorktree>, TaskWorktreeError> {
        let root = self.local_task_root(id, None).await?;
        let request = crate::project_git::request(
            &root,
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
        let mut path = None;
        let mut trees = Vec::new();
        for raw in output.stdout.split(|byte| *byte == 0) {
            if raw.is_empty() {
                path = None;
            } else if let Some(folder) = raw.strip_prefix(b"worktree ") {
                path = std::str::from_utf8(folder)
                    .ok()
                    .and_then(|p| HostPath::parse(root.family(), p).ok());
            } else if let Some(branch) = raw.strip_prefix(b"branch refs/heads/task/") {
                let Some(name) = std::str::from_utf8(branch)
                    .ok()
                    .filter(|name| task_name(name))
                else {
                    continue;
                };
                if let Some(path) = path
                    .take()
                    .filter(|p| location(&root, name).as_ref() == Some(p))
                {
                    trees.push(TaskWorktree {
                        branch: format!("task/{name}"),
                        path,
                    });
                }
            }
        }
        Ok(trees)
    }
}
