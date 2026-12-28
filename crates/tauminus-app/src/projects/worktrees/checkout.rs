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
        Ok(output) if output.code == Some(0) => return made_at(bound, tree, &commit, origin).await,
        Ok(_) => TaskWorktreeError::Create,
        Err(error @ TaskWorktreeError::Interrupted { .. }) => return Err(error),
        Err(error) => error,
    };
    // Git did not make the checkout: take back the ref made above, as the end of a
    // checkout deletes it, so one that a worktree switched to stays.
    match super::delete_task_branch(bound, &common, &tree.branch, &commit, &[store]).await {
        Ok(()) => Err(failure),
        Err(left) => Err(interrupted(
            tree,
            ExecError::Unresolved(format!("The task ref stays as {}. {}", left.0, left.1)),
        )),
    }
}

/// Checks that the checkout Git just made is on its branch at `commit`, which the branch can
/// leave before the checkout is made. Otherwise both stay, and the error names them.
async fn made_at(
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
    let read = bound.run(request).await;
    let lines = read.as_ref().ok().and_then(|output| {
        let complete = output.code == Some(0) && output.post_pin_error.is_none();
        let text = std::str::from_utf8(&output.stdout)
            .ok()
            .filter(|_| complete)?;
        Some(text.lines().collect::<Vec<_>>())
    });
    if lines.is_some_and(|lines| lines == [commit, reference.as_str()]) {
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

    /// Replies to the calls after a failed checkout, and the name its ref stays under.
    type Case<'a> = (Vec<(&'a str, ExecOutput)>, Option<&'a str>);

    fn answer(code: Option<i32>, stdout: &str) -> ExecOutput {
        ExecOutput {
            stdout: stdout.as_bytes().to_vec(),
            ..output(code)
        }
    }

    /// What Git says of the checkout it just made: at the commit, on the task branch.
    fn made_at_commit() -> (&'static str, ExecOutput) {
        let made = format!("{COMMIT}\nrefs/heads/task/review\n");
        ("--symbolic-full-name", answer(Some(0), &made))
    }

    /// The calls that take back the ref of a checkout Git did not make, all answered.
    fn taken_back() -> Vec<(&'static str, ExecOutput)> {
        vec![
            ("list", output(Some(0))),
            ("-m", output(Some(0))),
            ("rev-parse", answer(Some(0), &format!("{COMMIT}\n"))),
            ("-D", output(Some(0))),
        ]
    }

    fn has_words(call: &[String], words: &[&str]) -> bool {
        call.windows(words.len())
            .any(|at| at.iter().map(String::as_str).eq(words.iter().copied()))
    }

    #[tokio::test]
    async fn the_task_ref_is_made_without_following_a_symbolic_ref() {
        let (result, calls) = register_with(vec![
            ("branch", output(Some(0))),
            common(),
            commit(),
            ("update-ref", output(Some(0))),
            ("add", output(Some(0))),
            made_at_commit(),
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
        assert!(has_words(&calls[3], &made), "{:?}", calls[3]);
        assert!(!calls[4].iter().any(|arg| arg == "-b"), "{:?}", calls[4]);
        assert_eq!(calls[4].last().map(String::as_str), Some("task/review"));
        assert!(has_words(&calls[5], &["-C", "/project-task-review"]));
    }

    #[tokio::test]
    async fn a_checkout_made_off_its_commit_or_branch_stays_and_is_named() {
        let other = "b".repeat(40);
        for made in [
            format!("{other}\nrefs/heads/task/review\n"),
            format!("{COMMIT}\nrefs/heads/main\n"),
            format!("{COMMIT}\n"),
        ] {
            // No call takes the ref or the checkout back.
            let error = failed(vec![
                ("branch", output(Some(0))),
                common(),
                commit(),
                ("update-ref", output(Some(0))),
                ("add", output(Some(0))),
                ("--symbolic-full-name", answer(Some(0), &made)),
            ])
            .await;
            assert!(
                matches!(&error, TaskWorktreeError::Interrupted { branch, path, .. }
                    if branch == "task/review" && path == "/project-task-review"),
                "{error}"
            );
        }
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
        let mut replies = vec![
            ("branch", output(Some(0))),
            common(),
            commit(),
            ("update-ref", output(Some(0))),
            ("add", busy),
        ];
        replies.extend(taken_back());
        let (result, calls) = register_with(replies).await;
        let error = result.unwrap_err();
        assert!(matches!(error, TaskWorktreeError::HostBusy), "{error}");
        assert!(has_words(&calls[6], &["branch", "-m", "task/review"]));
        assert!(has_words(&calls[8], &["branch", "-D"]));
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
        let present = answer(Some(0), "refs/heads/task/review\n");
        let collision = failed(vec![("branch", present)]).await;
        assert!(matches!(collision, TaskWorktreeError::BranchExists));
        let commit_line = format!("{COMMIT}\n");
        let other_line = format!("{}\n", "b".repeat(40));
        // Only a deletion Git confirms takes the ref back. Any doubt keeps it, under its own
        // name when Git gives that back, else under the name the deletion gave it.
        let cases: [Case; 5] = [
            (taken_back().split_off(1), None),
            (vec![("-m", output(Some(1)))], Some("task/review")),
            (
                vec![
                    ("-m", output(Some(0))),
                    ("rev-parse", answer(Some(0), &other_line)),
                    ("-m", output(Some(0))),
                ],
                Some("task/review"),
            ),
            (
                vec![
                    ("-m", output(Some(0))),
                    ("rev-parse", answer(Some(0), &commit_line)),
                    ("-D", output(Some(1))),
                    ("-m", output(Some(0))),
                ],
                Some("task/review"),
            ),
            (
                vec![
                    ("-m", output(Some(0))),
                    ("rev-parse", answer(Some(0), &commit_line)),
                    ("-D", output(None)),
                    ("-m", output(Some(128))),
                    ("--quiet", answer(Some(0), &commit_line)),
                ],
                Some("tauminus-removing/review-"),
            ),
        ];
        for (after, left) in cases {
            let mut replies = vec![
                ("branch", output(Some(0))),
                common(),
                commit(),
                ("update-ref", output(Some(0))),
                ("add", output(Some(128))),
                ("list", output(Some(0))),
            ];
            replies.extend(after);
            let error = failed(replies).await;
            match left {
                None => assert!(matches!(error, TaskWorktreeError::Create), "{error}"),
                Some(name) => {
                    let TaskWorktreeError::Interrupted { source, .. } = error else {
                        panic!("{error}");
                    };
                    let stays = format!("stays as {name}");
                    assert!(source.to_string().contains(&stays), "{source}");
                }
            }
        }
        // A worktree already has the branch: no deletion is tried.
        let taken = answer(
            Some(0),
            "worktree /project\0branch refs/heads/task/review\0\0",
        );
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
