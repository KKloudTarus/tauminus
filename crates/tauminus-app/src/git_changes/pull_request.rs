// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::fmt::Write as _;

use super::{
    CommitTarget, GitChanges, GitError, GitHost, MAX_DIFF_BYTES, ProjectScope, SMALL_OUTPUT, check,
};
use tauminus_domain::{ProjectId, git_status::visit_numstat_z};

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
}

impl GitHost<'_> {
    async fn pull_request_text(&self, base: &str) -> Result<String, GitError> {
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
        let (CommitTarget::Symbolic(head_ref), Some(head)) = &initial else {
            return Err(GitError::Unavailable(
                "Check out a branch with a commit before drafting a pull request".into(),
            ));
        };
        let branch = head_ref
            .strip_prefix("refs/heads/")
            .ok_or_else(|| GitError::Unavailable("Select a local branch".into()))?;
        let tip = self.ref_oid(&base_ref).await?.ok_or_else(|| {
            GitError::Unavailable("Base branch not found in this checkout".into())
        })?;
        let ancestor = self.parse_oid(
            self.runner
                .read(&["merge-base", &tip, head], SMALL_OUTPUT)
                .await?,
        )?;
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
                        &ancestor,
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
        if self.head_state().await? != initial
            || self.ref_oid(&base_ref).await?.as_ref() != Some(&tip)
        {
            return Err(GitError::ScopeChanged(
                "The branch changed. Generate a new draft.".into(),
            ));
        }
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
}
