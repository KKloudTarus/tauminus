// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::{TaskWorktree, TaskWorktreeError};
use crate::ports::{BoundHostExec, ExecError, ExecOutput, ExecRequest, PathPin};
use std::time::Duration;
use tauminus_domain::HostPath;

async fn mutate(
    bound: &dyn BoundHostExec,
    tree: &TaskWorktree,
    request: ExecRequest,
) -> Result<ExecOutput, TaskWorktreeError> {
    let output = bound.run(request).await.map_err(|source| match source {
        source if source.is_busy() => TaskWorktreeError::HostBusy,
        ExecError::ScopeChanged(_) | ExecError::Spawn(_) => TaskWorktreeError::Execution(source),
        other => interrupted(tree, other),
    })?;
    if output.code.is_none() {
        return Err(interrupted(
            tree,
            ExecError::Unresolved("Git ended without an exit status.".into()),
        ));
    }
    Ok(output)
}

fn interrupted(tree: &TaskWorktree, source: ExecError) -> TaskWorktreeError {
    TaskWorktreeError::Interrupted {
        branch: tree.branch.clone(),
        path: tree.path.to_string(),
        source,
    }
}

async fn branch_exists(
    bound: &dyn BoundHostExec,
    check: ExecRequest,
    reference: &str,
) -> Result<bool, ExecError> {
    let out = bound.run(check).await?;
    if let Some(source) = out.post_pin_error {
        return Err(source);
    }
    if out.code == Some(0) && !out.truncated && !out.stopped_at_cap && out.stderr.is_empty() {
        if out.stdout.is_empty() {
            return Ok(false);
        }
        if out.stdout.strip_suffix(b"\n") == Some(reference.as_bytes()) {
            return Ok(true);
        }
    }
    Err(ExecError::Unresolved(
        "Git could not verify the task ref.".into(),
    ))
}

pub(super) async fn register(
    bound: &dyn BoundHostExec,
    root: &HostPath,
    tree: &TaskWorktree,
    start: &str,
    origin: &[PathPin],
) -> Result<Option<String>, TaskWorktreeError> {
    let args = [
        "worktree",
        "add",
        "-b",
        tree.branch.as_str(),
        "--",
        tree.path.as_str(),
        start,
    ];
    let mut request = crate::project_git::request(root, &args, 16_384, Duration::from_secs(120));
    let reference = format!("refs/heads/{}", tree.branch);
    let check = crate::project_git::request(
        root,
        &[
            "branch",
            "--list",
            "--format=%(refname)",
            "--",
            &tree.branch,
        ],
        1024,
        Duration::from_secs(10),
    )
    .with_stderr(256);
    request.pins.extend_from_slice(origin);
    request.dispatch_pins.push(PathPin::Absent {
        path: tree.path.to_string(),
    });
    if branch_exists(bound, check.clone(), &reference)
        .await
        .map_err(TaskWorktreeError::Execution)?
    {
        return Err(TaskWorktreeError::BranchExists);
    }
    if start != "HEAD" {
        if has_settings(bound, root, &tree.branch, origin).await? {
            return Err(TaskWorktreeError::StaleBranchConfig {
                branch: tree.branch.clone(),
            });
        }
        if super::symbolic_branch(bound, root, &reference, origin).await? {
            return Err(TaskWorktreeError::BranchExists);
        }
    }
    let output = mutate(bound, tree, request).await?;
    if let Some(source) = output.post_pin_error {
        // Git's own upstream settings change the config a saved host's review pinned.
        if output.code == Some(0) && bound.ssh_connection_generation().is_some() {
            return Ok(super::task_agent_identity(bound, &tree.path).await);
        }
        return Err(interrupted(tree, source));
    }
    if output.code == Some(0) {
        if start != "HEAD" {
            made_at(bound, tree, start, origin).await?;
            let why = match included_settings(bound, tree, origin).await {
                Ok(false) => None,
                Ok(true) => Some(format!("Check the Git section branch.{}.", tree.branch)),
                Err(_) => Some("The new checkout changed while it was checked.".to_owned()),
            };
            if let Some(why) = why {
                return Err(interrupted(tree, ExecError::Unresolved(why)));
            }
        }
        return Ok(super::task_agent_identity(bound, &tree.path).await);
    }
    // Git can write the branch before failing to create the sibling directory.
    let source = match branch_exists(bound, check, &reference).await {
        Ok(false) => return Err(TaskWorktreeError::Create),
        Ok(true) => ExecError::Unresolved("The task ref appeared during registration.".into()),
        Err(source) => source,
    };
    Err(interrupted(tree, source))
}

/// Git can include settings only where this branch is checked out, so HEAD must not move
/// before they are read.
async fn included_settings(
    bound: &dyn BoundHostExec,
    tree: &TaskWorktree,
    origin: &[PathPin],
) -> Result<bool, TaskWorktreeError> {
    let admin = super::git_directory(bound, &tree.path, "--absolute-git-dir", origin)
        .await?
        .ok_or(TaskWorktreeError::Selection)?;
    let mut pins = origin.to_vec();
    super::pin_selected_head(bound, &tree.path, &admin, &tree.branch, &mut pins).await?;
    has_settings(bound, &tree.path, &tree.branch, &pins).await
}

pub(super) async fn has_settings(
    bound: &dyn BoundHostExec,
    folder: &HostPath,
    branch: &str,
    origin: &[PathPin],
) -> Result<bool, TaskWorktreeError> {
    let pattern = format!(r"^branch\.{branch}\.");
    let args = ["config", "--name-only", "--get-regexp", &pattern];
    optional_read(bound, folder, &args, origin)
        .await
        .map(|settings| !settings.is_empty())
        .ok_or(TaskWorktreeError::Check)
}

pub(super) async fn optional_read(
    bound: &dyn BoundHostExec,
    root: &HostPath,
    args: &[&str],
    pins: &[PathPin],
) -> Option<String> {
    let mut request =
        crate::project_git::request(root, args, 16_384, Duration::from_secs(15)).with_stderr(256);
    request.pins = pins.to_vec();
    let output = bound.run(request).await.ok()?;
    if super::missing_setting(&output) {
        return Some(String::new());
    }
    if !super::complete_read(&output) {
        return None;
    }
    Some(
        std::str::from_utf8(&output.stdout)
            .ok()?
            .trim_end()
            .to_owned(),
    )
}

pub(super) async fn made_at(
    bound: &dyn BoundHostExec,
    tree: &TaskWorktree,
    commit: &str,
    origin: &[PathPin],
) -> Result<(), TaskWorktreeError> {
    let args = ["rev-parse", "HEAD^{commit}", "--symbolic-full-name", "HEAD"];
    let mut request = crate::project_git::request(&tree.path, &args, 1024, Duration::from_secs(10))
        .with_stderr(256);
    request.pins.extend_from_slice(origin);
    let reference = format!("refs/heads/{}", tree.branch);
    if let Ok(output) = bound.run(request).await
        && super::complete_read(&output)
        && std::str::from_utf8(&output.stdout)
            .is_ok_and(|text| text.lines().eq([commit, reference.as_str()]))
    {
        return Ok(());
    }
    Err(interrupted(
        tree,
        ExecError::Unresolved("The new checkout is not at the commit it was made from.".into()),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::BoxFuture;
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use tauminus_domain::OsFamily;

    const COMMIT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    struct RegistrationReplies(Mutex<VecDeque<(&'static str, ExecOutput)>>);

    impl BoundHostExec for RegistrationReplies {
        fn run_cancellable(
            &self,
            request: ExecRequest,
            _: Option<tokio::sync::watch::Receiver<bool>>,
        ) -> BoxFuture<'_, Result<ExecOutput, ExecError>> {
            let (expected, output) = self
                .0
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected Git call");
            assert!(
                request.argv.iter().any(|arg| arg == expected),
                "{:?}",
                request.argv
            );
            Box::pin(async move {
                match output.post_pin_error {
                    Some(error) if error.is_busy() => Err(error),
                    _ => Ok(output),
                }
            })
        }
    }

    fn output(code: Option<i32>) -> ExecOutput {
        ExecOutput {
            code,
            post_pin_error: None,
            stdout: Vec::new(),
            stderr: Vec::new(),
            truncated: false,
            stopped_at_cap: false,
        }
    }

    async fn register_with(
        start: &str,
        replies: Vec<(&'static str, ExecOutput)>,
    ) -> TaskWorktreeError {
        let bound = RegistrationReplies(Mutex::new(replies.into()));
        let root = HostPath::parse(OsFamily::Posix, "/project").unwrap();
        let tree = TaskWorktree {
            branch: "task/review".into(),
            path: HostPath::parse(OsFamily::Posix, "/project-task-review").unwrap(),
            identity: None,
            recovery: None,
        };
        let error = register(&bound, &root, &tree, start, &[])
            .await
            .unwrap_err();
        assert!(bound.0.into_inner().unwrap().is_empty());
        error
    }

    #[tokio::test]
    async fn sent_registration_without_an_exit_status_or_final_pins_is_unconfirmed() {
        for (code, post_pin_error) in [
            (None, None),
            (
                Some(0),
                Some(ExecError::ScopeChanged("checkout moved".into())),
            ),
        ] {
            let error = register_with(
                "HEAD",
                vec![
                    ("branch", output(Some(0))),
                    (
                        "add",
                        ExecOutput {
                            post_pin_error,
                            ..output(code)
                        },
                    ),
                ],
            )
            .await;
            assert!(
                matches!(&error, TaskWorktreeError::Interrupted { branch, path, .. }
                if branch == "task/review" && path == "/project-task-review")
            );
        }
    }

    #[tokio::test]
    async fn failed_registration_checks_whether_the_task_ref_appeared() {
        let present = || ExecOutput {
            stdout: b"refs/heads/task/review\n".to_vec(),
            ..output(Some(0))
        };
        let collision = register_with("HEAD", vec![("branch", present())]).await;
        assert!(matches!(collision, TaskWorktreeError::BranchExists));
        for (after, unconfirmed) in [
            (output(Some(0)), false),
            (present(), true),
            (output(Some(1)), true),
            (output(None), true),
            (
                ExecOutput {
                    truncated: true,
                    ..present()
                },
                true,
            ),
            (
                ExecOutput {
                    stderr: b"warning".to_vec(),
                    ..output(Some(0))
                },
                true,
            ),
            (
                ExecOutput {
                    stdout: b"refs/heads/task/other\n".to_vec(),
                    ..output(Some(0))
                },
                true,
            ),
        ] {
            let error = register_with(
                "HEAD",
                vec![
                    ("branch", output(Some(0))),
                    ("add", output(Some(128))),
                    ("branch", after),
                ],
            )
            .await;
            assert_eq!(
                matches!(error, TaskWorktreeError::Interrupted { .. }),
                unconfirmed,
                "{error}"
            );
        }
    }

    #[tokio::test]
    async fn a_busy_host_refuses_registration() {
        let busy = ExecOutput {
            post_pin_error: Some(ExecError::Unreachable(
                crate::ports::EXEC_CHANNELS_BUSY.into(),
            )),
            ..output(None)
        };
        let error = register_with("HEAD", vec![("branch", output(Some(0))), ("add", busy)]).await;
        assert!(matches!(error, TaskWorktreeError::HostBusy));
    }

    #[tokio::test]
    async fn a_checkout_made_off_its_commit_or_branch_stays_and_is_named() {
        let other = "b".repeat(40);
        for made in [
            format!("{other}\nrefs/heads/task/review\n"),
            format!("{COMMIT}\nrefs/heads/main\n"),
            format!("{COMMIT}\n"),
        ] {
            let error = register_with(
                COMMIT,
                vec![
                    ("branch", output(Some(0))),
                    ("config", output(Some(1))),
                    ("symbolic-ref", output(Some(1))),
                    ("add", output(Some(0))),
                    (
                        "--symbolic-full-name",
                        ExecOutput {
                            stdout: made.into_bytes(),
                            ..output(Some(0))
                        },
                    ),
                ],
            )
            .await;
            assert!(
                matches!(&error, TaskWorktreeError::Interrupted { branch, path, .. }
                    if branch == "task/review" && path == "/project-task-review"),
                "{error}"
            );
        }
    }
}
