// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::fmt::Write as _;

use super::{
    CommitTarget, GitChanges, GitError, GitHost, MAX_DIFF_BYTES, ProjectScope, SMALL_OUTPUT, check,
};
use tauminus_domain::{
    ProjectId,
    git_status::{FileDiff, visit_numstat_z},
};

struct BranchRange {
    base_ref: String,
    tip: String,
    head_ref: String,
    head: String,
    ancestor: String,
}

impl GitChanges {
    /// Prepare editable local PR text for the committed branch. No fetch, push or publication.
    ///
    /// # Errors
    /// Refuses missing, ambiguous or moving branches and incomplete comparisons.
    pub async fn pull_request_text(
        &self,
        id: &ProjectId,
        scope: &ProjectScope,
        base: &str,
    ) -> Result<String, GitError> {
        self.pinned_pull_request_text(id, scope, base, &[]).await
    }

    pub(crate) async fn pinned_pull_request_text(
        &self,
        id: &ProjectId,
        scope: &ProjectScope,
        base: &str,
        pins: &[crate::ports::PathPin],
    ) -> Result<String, GitError> {
        let state = self.project(id, scope)?;
        let _operation = state.operation.lock().await;
        let host = GitHost::inspect_pinned(self.exec.as_ref(), &state, false, pins).await?;
        host.pull_request_text(base).await
    }
    pub(crate) async fn task_committed_diff(
        &self,
        id: &ProjectId,
        scope: &ProjectScope,
        base: &str,
        pins: &[crate::ports::PathPin],
    ) -> Result<(String, String, Vec<FileDiff>), GitError> {
        let state = self.project(id, scope)?;
        let _operation = state.operation.lock().await;
        let host = GitHost::inspect_pinned(self.exec.as_ref(), &state, true, pins).await?;
        let range = host.branch_range(base).await?;
        let files = host.committed_patch(&range.ancestor, &range.head).await?;
        host.confirm_range(&range).await?;
        Ok((range.ancestor, range.head, files))
    }
}

impl GitHost<'_> {
    async fn pull_request_text(&self, base: &str) -> Result<String, GitError> {
        let range = self.branch_range(base).await?;
        let branch = range
            .head_ref
            .strip_prefix("refs/heads/")
            .ok_or_else(|| GitError::Unavailable("Select a local branch".into()))?;
        let text = self
            .draft_for_range(
                &range.base_ref,
                &range.tip,
                branch,
                &range.ancestor,
                &range.head,
            )
            .await?;
        self.confirm_range(&range).await?;
        Ok(text)
    }

    async fn branch_range(&self, base: &str) -> Result<BranchRange, GitError> {
        if base.is_empty() || base.len() > 1024 || base.chars().any(char::is_control) {
            return Err(GitError::Unavailable(
                "Enter a local base branch or a remote-tracking ref".into(),
            ));
        }
        let base_ref = if base.starts_with("refs/remotes/") || base.starts_with("refs/heads/") {
            base.to_owned()
        } else {
            format!("refs/heads/{base}")
        };
        let valid = self
            .runner
            .read(&["check-ref-format", &base_ref], SMALL_OUTPUT)
            .await?;
        if valid.code != Some(0) || valid.truncated {
            return Err(GitError::Unavailable("Invalid base branch name".into()));
        }
        let initial = self.head_state().await?;
        let (CommitTarget::Symbolic(head_ref), Some(head)) = initial else {
            return Err(GitError::Unavailable(
                "Check out a branch with a commit before drafting a pull request".into(),
            ));
        };
        let tip = self.ref_oid(&base_ref).await?.ok_or_else(|| {
            GitError::Unavailable("Base branch not found in this checkout".into())
        })?;
        let ancestor = self.parse_oid(
            self.runner
                .read(&["merge-base", &tip, &head], SMALL_OUTPUT)
                .await?,
        )?;
        Ok(BranchRange {
            base_ref,
            tip,
            head_ref,
            head,
            ancestor,
        })
    }

    async fn confirm_range(&self, range: &BranchRange) -> Result<(), GitError> {
        let (reference, oid) = self.head_state().await?;
        if !matches!(reference, CommitTarget::Symbolic(name) if name == range.head_ref)
            || oid.as_ref() != Some(&range.head)
            || self.ref_oid(&range.base_ref).await?.as_ref() != Some(&range.tip)
        {
            return Err(GitError::ScopeChanged(
                "The branch changed. Refresh the comparison.".into(),
            ));
        }
        Ok(())
    }

    async fn draft_for_range(
        &self,
        base_ref: &str,
        tip: &str,
        branch: &str,
        ancestor: &str,
        head: &str,
    ) -> Result<String, GitError> {
        let output = check(
            self.runner
                .read(
                    &[
                        "diff",
                        "--no-ext-diff",
                        "--no-textconv",
                        "--no-relative",
                        "--ignore-submodules=none",
                        "--no-renames",
                        "--numstat",
                        "-z",
                        ancestor,
                        head,
                        "--",
                    ],
                    MAX_DIFF_BYTES,
                )
                .await?,
            false,
        )?;
        if output.truncated || output.stopped_at_cap {
            return Err(GitError::Unavailable(
                "The branch comparison exceeds the draft size limit".into(),
            ));
        }
        if output.stdout.is_empty() {
            return Err(GitError::Unavailable(
                "This branch has no committed changes relative to the base".into(),
            ));
        }
        let mut count = 0_usize;
        let mut files = String::new();
        visit_numstat_z(&output.stdout, |path, _, stats| {
            count += 1;
            if count <= 12 {
                let name = String::from_utf8_lossy(path);
                // Indented Markdown code keeps names literal when pasted into a forge.
                let _ = write!(files, "    {}  ", name.escape_debug());
                if stats.binary {
                    files.push_str("(binary)\n");
                } else {
                    let _ = writeln!(files, "(+{}, -{})", stats.additions, stats.deletions);
                }
            }
        })?;
        if count > 12 {
            let _ = writeln!(files, "    … and {} more paths", count - 12);
        }
        Ok(format!(
            "## Summary\n\nCommitted changes in {count} {}.\n\n    Base: {} ({tip})\n    Head: {} ({head})\n\n## Changed paths\n\n{files}",
            if count == 1 { "path" } else { "paths" },
            base_ref.escape_debug(),
            branch.escape_debug()
        ))
    }

    async fn committed_patch(&self, old: &str, head: &str) -> Result<Vec<FileDiff>, GitError> {
        use tauminus_domain::git_status::{DiffContent, parse_diff_with_numstat};
        let too_large =
            || GitError::Unavailable("The committed comparison exceeds the preview limit.".into());
        let names = check(
            self.runner
                .read(
                    &[
                        "diff",
                        "--no-ext-diff",
                        "--no-textconv",
                        "--name-only",
                        "--no-renames",
                        "--no-relative",
                        "-z",
                        old,
                        head,
                        "--",
                    ],
                    MAX_DIFF_BYTES,
                )
                .await?,
            false,
        )?;
        if names.truncated || names.stopped_at_cap {
            return Err(too_large());
        }
        if names.stdout.is_empty() {
            return Ok(Vec::new());
        }
        let paths = names.stdout.strip_suffix(&[0]).ok_or_else(too_large)?;
        let mut files = Vec::new();
        let mut bytes = 0;
        for (i, name) in paths.split(|&b| b == 0).enumerate() {
            if i >= super::MAX_BATCH_PATHS {
                return Err(too_large());
            }
            let path = std::str::from_utf8(name)
                .map_err(|_| GitError::Unavailable("A changed filename is not UTF-8.".into()))?;
            super::operand(self.repo().identity.toplevel.family(), path)?;
            let mut args = super::diff_args();
            args.extend(["--no-renames", "--numstat", old, head, "--"]);
            let exact = super::exact_diff_pathspec(path);
            args.push(&exact);
            let mut request = self.runner.request(&args, super::DIFF_OUTPUT, true, false);
            request
                .env
                .retain(|(name, _)| name != "GIT_LITERAL_PATHSPECS");
            request
                .env
                .push(("GIT_LITERAL_PATHSPECS".into(), "0".into()));
            let output = check(self.runner.read_request(request.clone()).await?, false)?;
            if output.truncated
                || output.stopped_at_cap
                || bytes + output.stdout.len() > MAX_DIFF_BYTES
            {
                return Err(too_large());
            }
            let diff = parse_diff_with_numstat(path, &output.stdout, false)?;
            self.check_diff_content(&diff, &output, request, false)
                .await?;
            if matches!(diff.content, DiffContent::TooLarge { .. }) {
                return Err(too_large());
            }
            bytes += output.stdout.len();
            files.push(diff);
        }
        Ok(files)
    }
}
