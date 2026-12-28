// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::{TaskWorktree, TaskWorktreeError, object_id};
use crate::ports::{BoundHostExec, ExecError, ExecOutput, ExecRequest, PathPin};
use std::time::Duration;
use tauminus_domain::HostPath;

async fn mutate(
    bound: &dyn BoundHostExec,
    tree: &TaskWorktree,
    request: ExecRequest,
) -> Result<ExecOutput, TaskWorktreeError> {
    let output = bound.run(request).await.map_err(|source| match source {
        // The connection refused the command, so the host ran nothing.
        source if source.is_busy() => TaskWorktreeError::HostBusy,
        ExecError::ScopeChanged(_) | ExecError::Spawn(_) => TaskWorktreeError::Execution(source),
        other => interrupted(tree, other),
    })?;
    if let Some(source) = output.post_pin_error {
        return Err(interrupted(tree, source));
    }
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

/// The commit `start` names, as the full id the task ref is made at.
async fn start_commit(
    bound: &dyn BoundHostExec,
    root: &HostPath,
    start: &str,
    origin: &[PathPin],
) -> Result<String, TaskWorktreeError> {
    let spec = format!("{start}^{{commit}}");
    let mut request = crate::project_git::request(
        root,
        &["rev-parse", "--verify", &spec],
        256,
        Duration::from_secs(10),
    )
    .with_stderr(256);
    request.pins.extend_from_slice(origin);
    let output = bound
        .run(request)
        .await
        .map_err(TaskWorktreeError::Execution)?;
    object_id(&output.stdout)
        .filter(|_| output.code == Some(0) && output.post_pin_error.is_none())
        .map(str::to_owned)
        .ok_or(TaskWorktreeError::Create)
}

/// Makes the task ref, then its checkout. `worktree add -b` writes through a symbolic
/// reference that appeared after the check of the name, so the ref is made by `update-ref
/// --no-deref` expecting no ref, which Git refuses for a symbolic reference too.
pub(super) async fn register(
    bound: &dyn BoundHostExec,
    root: &HostPath,
    tree: &TaskWorktree,
    start: &str,
    origin: &[PathPin],
) -> Result<(), TaskWorktreeError> {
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
    if branch_exists(bound, check, &reference)
        .await
        .map_err(TaskWorktreeError::Execution)?
    {
        return Err(TaskWorktreeError::BranchExists);
    }
    // A failed checkout's ref is taken back here: what refused the checkout may be a pin of
    // `origin`, or `root` leading to another repository by then.
    let common = super::git_directory(bound, root, "--git-common-dir", origin)
        .await?
        .ok_or(TaskWorktreeError::Create)?;
    let store = super::directory_pin(bound, &common).await?;
    let commit = start_commit(bound, root, start, origin).await?;
    let mut create = crate::project_git::request(
        root,
        &["update-ref", "--no-deref", &reference, &commit, ""],
        1024,
        Duration::from_secs(15),
    );
    create.pins.extend_from_slice(origin);
    if mutate(bound, tree, create).await?.code != Some(0) {
        return Err(TaskWorktreeError::Create);
    }
    let args = [
        "worktree",
        "add",
        "--",
        tree.path.as_str(),
        tree.branch.as_str(),
    ];
    let mut add = crate::project_git::request(root, &args, 16_384, Duration::from_secs(120));
    // Setup review pins on the source checkout hold through the registration.
    add.pins.extend_from_slice(origin);
    add.dispatch_pins.push(PathPin::Absent {
        path: tree.path.to_string(),
    });
    let failure = match mutate(bound, tree, add).await {
        Ok(output) if output.code == Some(0) => return Ok(()),
        Ok(_) => TaskWorktreeError::Create,
        Err(error @ TaskWorktreeError::Interrupted { .. }) => return Err(error),
        Err(error) => error,
    };
    // Git did not make the checkout: take back the ref made above, as the end of a
    // checkout deletes it, so one that another worktree switched to stays.
    match super::delete_task_branch(bound, &common, &tree.branch, &commit, &[store]).await {
        Ok(()) => Err(failure),
        Err(error) => Err(interrupted(
            tree,
            ExecError::Unresolved(format!("The task ref stays. {error}")),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::{BoxFuture, DirIdentity};
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use tauminus_domain::OsFamily;

    const COMMIT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    struct RegistrationReplies {
        replies: Mutex<VecDeque<(&'static str, ExecOutput)>>,
        calls: Mutex<Vec<Vec<String>>>,
    }

    impl BoundHostExec for RegistrationReplies {
        fn dir_identity<'a>(
            &'a self,
            _: &'a str,
        ) -> BoxFuture<'a, Result<Option<DirIdentity>, ExecError>> {
            Box::pin(async {
                Ok(Some(DirIdentity {
                    device: 1,
                    inode: 1,
                }))
            })
        }

        fn run_cancellable(
            &self,
            request: ExecRequest,
            _: Option<tokio::sync::watch::Receiver<bool>>,
        ) -> BoxFuture<'_, Result<ExecOutput, ExecError>> {
            let (expected, output) = self
                .replies
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected Git call");
            assert!(
                request.argv.iter().any(|arg| arg == expected),
                "{:?}",
                request.argv
            );
            self.calls.lock().unwrap().push(request.argv.clone());
            // A busy connection refuses the command: such a reply carries it as its pin error.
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

    fn common() -> (&'static str, ExecOutput) {
        (
            "--git-common-dir",
            ExecOutput {
                stdout: b"/project/.git\n".to_vec(),
                ..output(Some(0))
            },
        )
    }

    fn commit() -> (&'static str, ExecOutput) {
        (
            "rev-parse",
            ExecOutput {
                stdout: format!("{COMMIT}\n").into_bytes(),
                ..output(Some(0))
            },
        )
    }

    async fn register_with(
        replies: Vec<(&'static str, ExecOutput)>,
    ) -> (Result<(), TaskWorktreeError>, Vec<Vec<String>>) {
        let bound = RegistrationReplies {
            replies: Mutex::new(replies.into()),
            calls: Mutex::default(),
        };
        let root = HostPath::parse(OsFamily::Posix, "/project").unwrap();
        let tree = TaskWorktree {
            branch: "task/review".into(),
            path: HostPath::parse(OsFamily::Posix, "/project-task-review").unwrap(),
            identity: None,
        };
        let result = register(&bound, &root, &tree, "HEAD", &[]).await;
        assert!(bound.replies.into_inner().unwrap().is_empty());
        (result, bound.calls.into_inner().unwrap())
    }

    async fn failed(replies: Vec<(&'static str, ExecOutput)>) -> TaskWorktreeError {
        register_with(replies).await.0.unwrap_err()
    }

    #[tokio::test]
    async fn the_task_ref_is_made_without_following_a_symbolic_ref() {
        let (result, calls) = register_with(vec![
            ("branch", output(Some(0))),
            common(),
            commit(),
            ("update-ref", output(Some(0))),
            ("add", output(Some(0))),
        ])
        .await;
        result.unwrap();
        // Git writes `worktree add -b` through a symbolic ref that appeared after the check.
        let made = [
            "update-ref",
            "--no-deref",
            "refs/heads/task/review",
            COMMIT,
            "",
        ];
        assert!(
            calls[3]
                .windows(made.len())
                .any(|words| words.iter().map(String::as_str).eq(made)),
            "{:?}",
            calls[3]
        );
        assert!(!calls[4].iter().any(|arg| arg == "-b"), "{:?}", calls[4]);
        assert_eq!(calls[4].last().map(String::as_str), Some("task/review"));
    }

    #[tokio::test]
    async fn a_refused_ref_stops_before_any_checkout() {
        let error = failed(vec![
            ("branch", output(Some(0))),
            common(),
            commit(),
            ("update-ref", output(Some(128))),
        ])
        .await;
        assert!(matches!(error, TaskWorktreeError::Create), "{error}");
    }

    #[tokio::test]
    async fn a_checkout_the_busy_host_never_ran_takes_back_its_ref() {
        let busy = ExecOutput {
            post_pin_error: Some(ExecError::Unreachable(
                crate::ports::EXEC_CHANNELS_BUSY.into(),
            )),
            ..output(None)
        };
        let (result, calls) = register_with(vec![
            ("branch", output(Some(0))),
            common(),
            commit(),
            ("update-ref", output(Some(0))),
            ("add", busy),
            ("list", output(Some(0))),
            ("symbolic-ref", output(Some(1))),
            ("update-ref", output(Some(0))),
            ("list", output(Some(0))),
        ])
        .await;
        let error = result.unwrap_err();
        assert!(matches!(error, TaskWorktreeError::HostBusy), "{error}");
        let deleted = [
            "update-ref",
            "--no-deref",
            "-d",
            "refs/heads/task/review",
            COMMIT,
        ];
        assert!(
            calls[7]
                .windows(deleted.len())
                .any(|words| words.iter().map(String::as_str).eq(deleted)),
            "{:?}",
            calls[7]
        );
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
            let error = failed(vec![
                ("branch", output(Some(0))),
                common(),
                commit(),
                ("update-ref", output(Some(0))),
                (
                    "add",
                    ExecOutput {
                        post_pin_error,
                        ..output(code)
                    },
                ),
            ])
            .await;
            assert!(
                matches!(&error, TaskWorktreeError::Interrupted { branch, path, .. }
                if branch == "task/review" && path == "/project-task-review")
            );
        }
    }

    #[tokio::test]
    async fn an_existing_task_ref_is_refused_and_a_failed_checkout_takes_back_its_own() {
        let present = ExecOutput {
            stdout: b"refs/heads/task/review\n".to_vec(),
            ..output(Some(0))
        };
        let collision = failed(vec![("branch", present)]).await;
        assert!(matches!(collision, TaskWorktreeError::BranchExists));
        // What the removal of the ref made for the failed checkout answers: only an
        // exit status of 0 shows it is gone. Git's refusal ends the removal there.
        for (after, unconfirmed) in [
            (output(Some(0)), false),
            (output(Some(1)), true),
            (output(None), true),
            (
                ExecOutput {
                    post_pin_error: Some(ExecError::ScopeChanged("ref moved".into())),
                    ..output(Some(0))
                },
                true,
            ),
        ] {
            let refused = after.code.is_some_and(|code| code != 0);
            let mut replies = vec![
                ("branch", output(Some(0))),
                common(),
                commit(),
                ("update-ref", output(Some(0))),
                ("add", output(Some(128))),
                ("list", output(Some(0))),
                ("symbolic-ref", output(Some(1))),
                ("update-ref", after),
            ];
            if !refused {
                replies.push(("list", output(Some(0))));
            }
            let error = failed(replies).await;
            assert_eq!(
                matches!(error, TaskWorktreeError::Interrupted { .. }),
                unconfirmed,
                "{error}"
            );
        }
        // A worktree already has the branch: no deletion is tried.
        let taken = ExecOutput {
            stdout: b"worktree /project\0branch refs/heads/task/review\0\0".to_vec(),
            ..output(Some(0))
        };
        let error = failed(vec![
            ("branch", output(Some(0))),
            common(),
            commit(),
            ("update-ref", output(Some(0))),
            ("add", output(Some(128))),
            ("list", taken),
        ])
        .await;
        assert!(
            matches!(error, TaskWorktreeError::Interrupted { .. }),
            "{error}"
        );
    }
}
