// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::fmt::Write as _;

use super::{
    CommitTarget, GitChanges, GitError, GitHost, MAX_DIFF_BYTES, MAX_STATUS_BYTES, ProjectScope,
    SMALL_OUTPUT, check,
};
use tauminus_domain::{
    ProjectId,
    git_status::{DiffStats, FileDiff, visit_numstat_z},
};

/// Changed files listed in one committed comparison. Each listed file is read separately.
pub const MAX_COMMITTED_FILES: usize = 1000;
/// Patch bytes kept across the previews of one committed comparison. One file keeps at most
/// `MAX_DIFF_BYTES`; a file past either limit stays listed with its counts and no hunks.
pub const MAX_COMMITTED_PREVIEW_BYTES: usize = 4 * MAX_DIFF_BYTES;

/// Committed changes from the merge base to the task branch head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommittedComparison {
    pub merge_base: String,
    pub head: String,
    /// Changed files in Git order, at most `MAX_COMMITTED_FILES`.
    pub files: Vec<FileDiff>,
    /// Changed files Git listed. Past the listing byte limit this counts complete records only.
    pub total_files: usize,
    /// Set when `files` omits changed files.
    pub truncated: bool,
}

struct CommittedFiles {
    files: Vec<FileDiff>,
    total: usize,
    truncated: bool,
}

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
    ) -> Result<CommittedComparison, GitError> {
        let state = self.project(id, scope)?;
        let _operation = state.operation.lock().await;
        let host = GitHost::inspect_pinned(self.exec.as_ref(), &state, true, pins).await?;
        let range = host.branch_range(base).await?;
        let listed = host.committed_patch(&range.ancestor, &range.head).await?;
        host.confirm_range(&range).await?;
        Ok(CommittedComparison {
            merge_base: range.ancestor,
            head: range.head,
            files: listed.files,
            total_files: listed.total,
            truncated: listed.truncated,
        })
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

    /// List every changed path once, then read each preview with its own size limit.
    ///
    /// Previews are admitted smallest first by changed line count. A preview that does not
    /// fit the remaining budget is skipped alone, so a small change later in the order still
    /// gets its hunks. Each listed text file costs one Git process (two when the private-key
    /// check needs full context); binary files are described from the listing.
    async fn committed_patch(&self, old: &str, head: &str) -> Result<CommittedFiles, GitError> {
        let (listed, total, capped) = self.committed_listing(old, head).await?;
        let mut paths = Vec::with_capacity(listed.len());
        for (name, stats) in &listed {
            let path = std::str::from_utf8(name)
                .map_err(|_| GitError::Unavailable("A changed filename is not UTF-8.".into()))?;
            super::operand(self.repo().identity.toplevel.family(), path)?;
            if super::protected_git_filename(path) {
                return Err(GitError::Unavailable(
                    "This file cannot be previewed.".into(),
                ));
            }
            paths.push((path, *stats));
        }
        let mut order: Vec<usize> = (0..paths.len()).collect();
        order.sort_by_key(|&i| {
            let stats = paths[i].1;
            (
                stats.binary,
                u64::from(stats.additions) + u64::from(stats.deletions),
            )
        });
        let mut previews: Vec<Option<FileDiff>> = vec![None; paths.len()];
        let mut budget = MAX_COMMITTED_PREVIEW_BYTES;
        for i in order {
            let (path, stats) = paths[i];
            previews[i] = Some(if stats.binary {
                FileDiff {
                    metadata: Vec::new(),
                    path: path.to_owned(),
                    orig_path: None,
                    content: tauminus_domain::git_status::DiffContent::Binary { stats },
                }
            } else {
                self.committed_file(old, head, path, stats, &mut budget)
                    .await?
            });
        }
        Ok(CommittedFiles {
            files: previews.into_iter().flatten().collect(),
            total,
            truncated: capped || total > listed.len(),
        })
    }

    /// The first `MAX_COMMITTED_FILES` changed paths with their counts, the number of complete
    /// records Git listed, and whether the listing reached its byte limit.
    async fn committed_listing(
        &self,
        old: &str,
        head: &str,
    ) -> Result<(Vec<(Vec<u8>, DiffStats)>, usize, bool), GitError> {
        let listing = check(
            self.runner
                .read(
                    &[
                        "diff",
                        "--no-ext-diff",
                        "--no-textconv",
                        "--numstat",
                        "--no-renames",
                        "--no-relative",
                        "-z",
                        old,
                        head,
                        "--",
                    ],
                    MAX_STATUS_BYTES,
                )
                .await?,
            false,
        )?;
        let capped = listing.truncated || listing.stopped_at_cap;
        // A capped stream may end inside a record. Each record ends with NUL without renames.
        let complete = if capped {
            listing
                .stdout
                .iter()
                .rposition(|&b| b == 0)
                .map_or(&[][..], |end| &listing.stdout[..=end])
        } else {
            &listing.stdout[..]
        };
        let mut total = 0_usize;
        let mut listed = Vec::new();
        visit_numstat_z(complete, |path, _, stats| {
            total += 1;
            if listed.len() < MAX_COMMITTED_FILES {
                listed.push((path.to_vec(), stats));
            }
        })?;
        Ok((listed, total, capped))
    }

    /// Read one committed file. A patch over the per-file limit, or over what is left of
    /// `budget`, is returned without hunks; otherwise its bytes are taken from `budget`.
    async fn committed_file(
        &self,
        old: &str,
        head: &str,
        path: &str,
        stats: DiffStats,
        budget: &mut usize,
    ) -> Result<FileDiff, GitError> {
        use tauminus_domain::git_status::{DiffContent, parse_diff_with_numstat};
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
        let cut = output.truncated || output.stopped_at_cap;
        let mut diff = parse_diff_with_numstat(path, &output.stdout, cut)?;
        self.check_diff_content(&diff, &output, request, false)
            .await?;
        if let DiffContent::TooLarge { stats: kept, .. } = &mut diff.content {
            kept.get_or_insert(stats);
        } else if output.stdout.len() > *budget {
            diff = FileDiff::oversized(path, Some(stats));
        } else {
            *budget -= output.stdout.len();
        }
        Ok(diff)
    }
}
