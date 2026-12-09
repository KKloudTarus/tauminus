// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::time::Duration;

use tauminus_domain::{HostPath, HostRef, ProjectId};
use thiserror::Error;

use super::{Projects, ProjectsError};
use crate::ports::{BoundHostExec, ExecError, ExecOutput, PathPin, sha256_hex};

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
    #[error("Git could not remove the checkout. Check its status and locks before retrying.")]
    Remove,
    #[error("Git did not finish the request. Refresh the worktree list before trying again.")]
    Execution(#[source] ExecError),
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
        // Other windows have their own published snapshot. Keep their project-file
        // writers excluded from the authoritative read through Git's mutation.
        let (_writers, saved) = self
            .store
            .hold_project(id)
            .await
            .map_err(ProjectsError::from)?;
        if !saved.is_some_and(|project| project.host == HostRef::Local && project.path == root) {
            return Err(TaskWorktreeError::ProjectChanged);
        }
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
        self.task_worktrees_at(&root).await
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

    /// Removes a clean registered checkout while preserving its branch.
    pub async fn remove_task_worktree(
        &self,
        id: &ProjectId,
        expected_path: &str,
        branch: &str,
        path: &str,
    ) -> Result<(), TaskWorktreeError> {
        let root = self.local_task_root(id, Some(expected_path)).await?;
        let checkout = branch
            .strip_prefix("task/")
            .filter(|name| task_name(name))
            .and_then(|name| location(&root, name))
            .filter(|checkout| super::parse_root(root.family(), path).as_ref() == Some(checkout))
            .ok_or(TaskWorktreeError::Selection)?;

        let (_writers, saved) = self
            .store
            .hold_project(id)
            .await
            .map_err(ProjectsError::from)?;
        if !saved.is_some_and(|project| project.host == HostRef::Local && project.path == root) {
            return Err(TaskWorktreeError::ProjectChanged);
        }

        let bound = self
            .exec
            .bind(&HostRef::Local, false)
            .await
            .map_err(TaskWorktreeError::Execution)?;
        let pins = removal_pins(bound.as_ref(), &root, &checkout).await?;
        if !self
            .task_worktrees_at(&root)
            .await?
            .iter()
            .any(|entry| entry.path == checkout && entry.branch == branch)
        {
            return Err(TaskWorktreeError::Selection);
        }

        // Git can list a stale registration after an external move. Verify the
        // checkout itself still belongs to this repository and branch.
        let root_common = worktree_common_dir(bound.as_ref(), &root, &pins, None).await?;
        let head = format!("refs/heads/{branch}");
        let checkout_common =
            worktree_common_dir(bound.as_ref(), &checkout, &pins, Some(&head)).await?;
        if root_common != checkout_common {
            return Err(TaskWorktreeError::Selection);
        }
        verify_clean_checkout(bound.as_ref(), &checkout, &pins).await?;

        let mut remove = crate::project_git::request(
            &root,
            &["worktree", "remove", "--", checkout.as_str()],
            16_384,
            Duration::from_secs(120),
        );
        // The checkout and Git link are expected to disappear after dispatch.
        remove.dispatch_pins = pins;
        let output = bound
            .run(remove)
            .await
            .map_err(TaskWorktreeError::Execution)?;
        if output.code != Some(0) {
            return Err(TaskWorktreeError::Remove);
        }
        Ok(())
    }
}

async fn removal_pins(
    bound: &dyn BoundHostExec,
    root: &HostPath,
    checkout: &HostPath,
) -> Result<Vec<PathPin>, TaskWorktreeError> {
    let mut pins = Vec::new();
    for path in [root.as_str(), checkout.as_str()] {
        let id = bound
            .dir_identity(path)
            .await
            .ok()
            .flatten()
            .ok_or(TaskWorktreeError::Selection)?;
        pins.push(PathPin::Dir {
            path: path.to_owned(),
            id,
        });
    }
    let link = checkout
        .join(".git")
        .map_err(|_| TaskWorktreeError::Selection)?;
    let file = bound
        .inspect_file(link.as_str())
        .await
        .ok()
        .flatten()
        .ok_or(TaskWorktreeError::Selection)?;
    pins.push(PathPin::FileSnapshot {
        path: link.as_str().to_owned(),
        id: file.id,
        sha256: sha256_hex(&file.bytes),
    });
    Ok(pins)
}

async fn worktree_common_dir(
    bound: &dyn BoundHostExec,
    checkout: &HostPath,
    pins: &[PathPin],
    expected_head: Option<&str>,
) -> Result<HostPath, TaskWorktreeError> {
    let mut args = vec![
        "rev-parse",
        "--path-format=absolute",
        "--show-toplevel",
        "--git-common-dir",
    ];
    if expected_head.is_some() {
        args.extend(["--symbolic-full-name", "HEAD"]);
    }
    let output = pinned_read(bound, checkout, &args, 16_384, pins)
        .await
        .map_err(|_| TaskWorktreeError::Selection)?;
    let mut lines = std::str::from_utf8(&output.stdout)
        .map_err(|_| TaskWorktreeError::Selection)?
        .lines();
    let parse = |line| super::parse_root(checkout.family(), line);
    let root = lines.next().and_then(parse);
    let common = lines.next().and_then(parse);
    if root.as_ref() != Some(checkout) || lines.next() != expected_head || lines.next().is_some() {
        return Err(TaskWorktreeError::Selection);
    }
    common.ok_or(TaskWorktreeError::Selection)
}

async fn verify_clean_checkout(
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
    let status = pinned_read(
        bound,
        checkout,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignored",
            "--ignore-submodules=none",
        ],
        64 * 1024,
        pins,
    )
    .await?;
    if !status.stdout.is_empty() {
        return Err(TaskWorktreeError::Dirty);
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
    let output = bound
        .run(request)
        .await
        .map_err(|_| TaskWorktreeError::Check)?;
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
                });
            }
        }
    }
    trees
}

#[cfg(test)]
mod tests {
    use super::*;
    use tauminus_domain::OsFamily;

    #[test]
    fn discovers_task_worktrees_from_git_for_windows_porcelain() {
        let root = HostPath::parse(OsFamily::Windows, "C:/Work/notes").unwrap();
        let data = b"worktree /c/Work/notes\0branch refs/heads/main\0\0worktree /c/Work/notes-task-review\0branch refs/heads/task/review\0\0worktree /d/elsewhere\0branch refs/heads/task/other\0\0";
        assert_eq!(
            registered_tasks(&root, data),
            [TaskWorktree {
                branch: "task/review".into(),
                path: HostPath::parse(OsFamily::Windows, "C:/Work/notes-task-review").unwrap(),
            }]
        );
    }
}
