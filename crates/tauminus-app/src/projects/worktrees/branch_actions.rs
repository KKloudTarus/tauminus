// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::{TaskCheckout, TaskWorktreeError, pinned_read, worktree_repository};
use crate::ports::ExecRequest;
use std::fmt::Write as _;
use std::time::Duration;

fn changed() -> TaskWorktreeError {
    TaskWorktreeError::ActionChanged
}

impl TaskCheckout {
    /// Preview or push the selected commit to the same branch on the configured origin.
    /// The destination must be unchanged and the update must be a fast-forward.
    ///
    /// # Errors
    /// Returns an error for a changed selection, an unsupported origin, or an unconfirmed update.
    pub async fn push_branch(
        mut self,
        projects: &crate::Projects,
        project_root: &str,
        branch: &str,
        approved: Option<&str>,
    ) -> Result<String, TaskWorktreeError> {
        let src = format!("refs/heads/{branch}");
        let repo = worktree_repository(
            self.bound.as_ref(),
            &self.scope.root,
            &self.pins,
            Some(&src),
        )
        .await?;
        let head = self.action_oid(&src).await?;
        let url = self.push_url().await?;
        drop(self._project_guard.take());
        let git_transport =
            async |args: Vec<String>, dispatch: Option<crate::ports::LocalSetupDispatch>| {
                let mut argv = vec![
                    "git".to_owned(),
                    "-c".into(),
                    "core.hooksPath=".to_owned() + if cfg!(windows) { "NUL" } else { "/dev/null" },
                    "-c".into(),
                    "credential.helper=".into(),
                    "-c".into(),
                    "http.followRedirects=false".into(),
                ];
                if url.starts_with("https://github.com/") {
                    argv.extend([
                        "-c".into(),
                        "credential.https://github.com.helper=!gh auth git-credential".into(),
                    ]);
                }
                argv.extend(args);
                let mut request = ExecRequest::new(argv)
                    .limited(16384, Duration::from_secs(45))
                    .with_stderr(2048);
                request.pins.clone_from(&self.pins);
                request.env_remove = vec!["GIT_*".to_owned(), "SSH_ASKPASS".to_owned()];
                request.env = vec![
                    ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
                    (
                        "GIT_CONFIG_GLOBAL".into(),
                        if cfg!(windows) {
                            "NUL".into()
                        } else {
                            "/dev/null".into()
                        },
                    ),
                    ("GIT_TERMINAL_PROMPT".into(), "0".into()),
                    ("GIT_NO_REPLACE_OBJECTS".into(), "1".into()),
                    (
                        "GIT_ALLOW_PROTOCOL".into(),
                        if url.starts_with("https://") {
                            "https".into()
                        } else {
                            "git".into()
                        },
                    ),
                ];
                let out = self
                    .bound
                    .run_git_transport(
                        request,
                        repo.common_dir.to_string(),
                        head.len() == 64,
                        dispatch,
                    )
                    .await
                    .map_err(TaskWorktreeError::Execution)?;
                if out.code != Some(0)
                    || out.post_pin_error.is_some()
                    || out.truncated
                    || out.stopped_at_cap
                {
                    return Err(TaskWorktreeError::ActionFailed);
                }
                Ok::<Vec<u8>, TaskWorktreeError>(out.stdout)
            };
        let read_tip = async || {
            let bytes = git_transport(
                vec![
                    "ls-remote".into(),
                    "--refs".into(),
                    "--".into(),
                    url.clone(),
                    src.clone(),
                ],
                None,
            )
            .await?;
            if bytes.is_empty() {
                return Ok(None);
            }
            let line = std::str::from_utf8(&bytes)
                .map_err(|_| changed())?
                .trim_end_matches(['\r', '\n']);
            let (oid, remote_ref) = line.split_once('\t').ok_or_else(changed)?;
            if remote_ref != src
                || oid.len() != head.len()
                || !oid.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Err(changed());
            }
            Ok::<Option<String>, TaskWorktreeError>(Some(oid.to_owned()))
        };
        let before = read_tip().await?;
        if let Some(before) = &before {
            self.check_ancestor(before, &head).await?;
        }
        let preview = format!(
            "Push {src} to {url}\nRemote: {}\nNew commit: {head}\nCheckout: {}",
            before.as_deref().unwrap_or("(new branch)"),
            self.scope.root
        );
        let mut current = projects
            .task_checkout(
                &self.project,
                project_root,
                branch,
                self.scope.root.as_str(),
                &self.identity,
            )
            .await?;
        if current.push_url().await? != url || current.action_oid(&src).await? != head {
            return Err(changed());
        }
        if let Some(approved) = approved {
            if approved != preview {
                return Err(changed());
            }
            let lease = format!(
                "--force-with-lease={src}:{}",
                before.as_deref().unwrap_or("")
            );
            let guard = current._project_guard.take().ok_or_else(changed)?;
            let dispatch: crate::ports::LocalSetupDispatch =
                Box::new(move || Box::pin(async move { Ok(guard) }));
            git_transport(
                vec![
                    "push".into(),
                    "--porcelain".into(),
                    "--no-follow-tags".into(),
                    "--no-recurse-submodules".into(),
                    lease,
                    "--".into(),
                    url.clone(),
                    format!("{head}:{src}"),
                ],
                Some(dispatch),
            )
            .await
            .map_err(|_| TaskWorktreeError::ActionUnconfirmed)?;
            if read_tip()
                .await
                .map_err(|_| TaskWorktreeError::ActionUnconfirmed)?
                .as_deref()
                != Some(&head)
            {
                return Err(TaskWorktreeError::ActionUnconfirmed);
            }
        }
        Ok(preview)
    }
    async fn push_url(&self) -> Result<String, TaskWorktreeError> {
        let bytes = self
            .action_output(self.action_request(&["remote", "get-url", "--push", "--all", "origin"]))
            .await?;
        let address = std::str::from_utf8(&bytes)
            .map_err(|_| TaskWorktreeError::PushDestination)?
            .trim_end_matches(['\r', '\n']);
        if address.is_empty() || address.len() > 4096 || address.chars().any(char::is_control) {
            return Err(TaskWorktreeError::PushDestination);
        }
        if (address.starts_with("https://") || address.starts_with("git://"))
            && let Ok(url) = url::Url::parse(address)
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
        {
            let loopback_git = url.scheme() == "git"
                && url.host_str().is_some_and(|host| {
                    host.trim_start_matches('[')
                        .trim_end_matches(']')
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|address| address.is_loopback())
                });
            if url.scheme() == "https" || loopback_git {
                return Ok(url.to_string());
            }
        }
        Err(TaskWorktreeError::PushDestination)
    }

    /// Review and optionally fast-forward a local integration branch to this task's committed head.
    /// Git refuses a destination in use by a worktree or a non-fast-forward update.
    ///
    /// # Errors
    /// Returns an error if either branch moved or Git could not confirm the reserved update.
    pub async fn merge_to_branch(
        &self,
        branch: &str,
        destination: &str,
        approved: Option<&str>,
    ) -> Result<String, TaskWorktreeError> {
        if !valid_branch(destination) || destination == branch {
            return Err(TaskWorktreeError::ActionInput);
        }
        let target = format!("refs/heads/{destination}");
        let src = format!("refs/heads/{branch}");
        let repo = worktree_repository(
            self.bound.as_ref(),
            &self.scope.root,
            &self.pins,
            Some(&src),
        )
        .await?;
        let head = self.action_oid(&src).await?;
        let before = self.action_oid(&target).await?;
        self.check_ancestor(&before, &head).await?;
        if self.branch_in_use(&target).await? {
            return Err(TaskWorktreeError::ActionCheckedOut);
        }
        let mut preview = format!(
            "Fast-forward {destination} from {before} to {head}\nSource: {branch}\nCheckout: {}",
            self.scope.root
        );
        self.add_changed_paths(&before, &head, &mut preview).await?;
        if let Some(approved) = approved {
            if approved != preview {
                return Err(changed());
            }
            // Git's update-ref transaction atomically verifies the source and the old destination
            // before moving the selected branch. No working tree or index is modified.
            let transaction = format!(
                "start\nverify {src} {head}\nupdate {target} {head} {before}\nprepare\ncommit\n"
            );
            if self.branch_in_use(&target).await? {
                return Err(TaskWorktreeError::ActionCheckedOut);
            }
            let mut req = self.action_request(&["update-ref", "--no-deref", "--stdin"]);
            req.stdin = Some(transaction.into_bytes());
            req.atomic_stdin = true;
            let output = self
                .bound
                .run_git_branch_merge(req, repo.common_dir.to_string(), destination.to_owned())
                .await
                .map_err(|error| match error {
                    crate::ports::ExecError::Unresolved(_) => TaskWorktreeError::Execution(error),
                    _ => TaskWorktreeError::ActionUnconfirmed,
                })?;
            if output.code != Some(0)
                || output.post_pin_error.is_some()
                || output.truncated
                || output.stopped_at_cap
            {
                return Err(TaskWorktreeError::ActionUnconfirmed);
            }
            if self
                .action_oid(&target)
                .await
                .map_err(|_| TaskWorktreeError::ActionUnconfirmed)?
                != head
            {
                return Err(TaskWorktreeError::ActionUnconfirmed);
            }
        }
        Ok(preview)
    }

    async fn branch_in_use(&self, target: &str) -> Result<bool, TaskWorktreeError> {
        let output = pinned_read(
            self.bound.as_ref(),
            &self.scope.root,
            &["worktree", "list", "--porcelain", "-z"],
            1024 * 1024,
            &self.pins,
        )
        .await?;
        let line = format!("branch {target}");
        Ok(output
            .stdout
            .split(|&b| b == 0)
            .any(|field| field == line.as_bytes()))
    }
    fn action_request(&self, args: &[&str]) -> ExecRequest {
        let mut req =
            crate::project_git::request(&self.scope.root, args, 64 * 1024, Duration::from_secs(30))
                .with_stderr(2048);
        req.argv.splice(
            1..1,
            ["--no-replace-objects".into(), "--no-lazy-fetch".into()],
        );
        req.pins.clone_from(&self.pins);
        req
    }
    async fn action_output(&self, req: ExecRequest) -> Result<Vec<u8>, TaskWorktreeError> {
        let out = self
            .bound
            .run(req)
            .await
            .map_err(TaskWorktreeError::Execution)?;
        if out.post_pin_error.is_some()
            || out.truncated
            || out.stopped_at_cap
            || out.code != Some(0)
        {
            return Err(TaskWorktreeError::ActionFailed);
        }
        Ok(out.stdout)
    }
    async fn action_oid(&self, reference: &str) -> Result<String, TaskWorktreeError> {
        let bytes = self
            .action_output(self.action_request(&[
                "rev-parse",
                "--verify",
                "--end-of-options",
                reference,
            ]))
            .await?;
        let oid = std::str::from_utf8(&bytes).map_err(|_| changed())?.trim();
        if !(matches!(oid.len(), 40 | 64) && oid.bytes().all(|b| b.is_ascii_hexdigit())) {
            return Err(changed());
        }
        Ok(oid.to_owned())
    }
    async fn check_ancestor(&self, old: &str, new: &str) -> Result<(), TaskWorktreeError> {
        if old == new {
            return Err(TaskWorktreeError::ActionUpToDate);
        }
        let out = self
            .bound
            .run(self.action_request(&["merge-base", "--is-ancestor", old, new]))
            .await
            .map_err(TaskWorktreeError::Execution)?;
        if out.code != Some(0) || out.post_pin_error.is_some() {
            return Err(TaskWorktreeError::ActionDiverged);
        }
        Ok(())
    }
    async fn add_changed_paths(
        &self,
        old: &str,
        new: &str,
        preview: &mut String,
    ) -> Result<(), TaskWorktreeError> {
        let bytes = self
            .action_output(self.action_request(&[
                "diff-tree",
                "--no-commit-id",
                "--no-ext-diff",
                "--no-textconv",
                "--no-renames",
                "--name-only",
                "-r",
                "-z",
                old,
                new,
                "--",
            ]))
            .await?;
        for name in bytes.split(|&b| b == 0).filter(|p| !p.is_empty()) {
            let name = std::str::from_utf8(name).map_err(|_| TaskWorktreeError::ActionInput)?;
            write!(preview, "\n    {}", name.escape_debug()).expect("write to String");
        }
        Ok(())
    }
}

fn valid_branch(branch: &str) -> bool {
    !branch.is_empty()
        && branch.len() <= 255
        && branch.split('/').all(|part| {
            !part.is_empty()
                && part.as_bytes()[0].is_ascii_alphanumeric()
                && !part.ends_with(".lock")
                && !part.ends_with('.')
                && !part.contains("..")
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        })
}
