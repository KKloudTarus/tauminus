// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The Git changes of a project over IPC: status, the diff of one file, and
//! stage, unstage and commit as separate actions (spec 12). Every command
//! runs `git` on the project's host; a change returns nothing, and the view
//! reads the status again.

use std::sync::Arc;

use serde::Serialize;
use specta::Type;
use tauminus_app::{GitChanges, GitError};
use tauminus_domain::{
    ChangeState, DiffLine, FileDiff, GitStatus, GitStatusError, Hunk, LineKind, ProjectId,
};
use tauri::State;

use crate::ipc::{CommandError, ErrorCode};
use crate::projects::invalid;

#[cfg(test)]
mod tests;

/// Git changes, or why they are off: they need the projects.
pub(crate) enum GitState {
    Ready(Arc<GitChanges>),
    Unavailable(String),
}

impl GitState {
    fn changes(&self) -> Result<&GitChanges, CommandError> {
        match self {
            Self::Ready(changes) => Ok(changes),
            Self::Unavailable(reason) => {
                Err(CommandError::new(ErrorCode::StoreFailed, reason.clone()))
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ChangeStateView {
    Modified,
    Added,
    Deleted,
    Renamed,
    Untracked,
    Conflicted,
}

/// One changed file, staged or not. A file changed on both sides is two
/// entries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GitEntryView {
    /// From the repository root, `/` between names.
    pub(crate) path: String,
    pub(crate) state: ChangeStateView,
    pub(crate) staged: bool,
    /// The old path of a staged rename or copy.
    pub(crate) source: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GitBranchView {
    /// `null` on a detached HEAD.
    pub(crate) head: Option<String>,
    /// `null` before the first commit.
    pub(crate) oid: Option<String>,
    pub(crate) upstream: Option<String>,
    pub(crate) ahead: u32,
    pub(crate) behind: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GitStatusView {
    pub(crate) branch: GitBranchView,
    pub(crate) entries: Vec<GitEntryView>,
    /// More than 20 000 entries: the rest are not listed.
    pub(crate) truncated: bool,
    /// Entries left out because their path is not UTF-8.
    pub(crate) skipped: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum LineKindView {
    Context,
    Added,
    Removed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DiffLineView {
    pub(crate) kind: LineKindView,
    /// Line number in the old file; `null` for an added line.
    pub(crate) old: Option<u32>,
    /// Line number in the new file; `null` for a removed line.
    pub(crate) new: Option<u32>,
    pub(crate) text: String,
    /// The line has no newline at its end.
    pub(crate) no_newline: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HunkView {
    pub(crate) old_start: u32,
    pub(crate) old_count: u32,
    pub(crate) new_start: u32,
    pub(crate) new_count: u32,
    /// The text after the second `@@`, often the enclosing function.
    pub(crate) section: String,
    pub(crate) lines: Vec<DiffLineView>,
}

/// The diff of one file against HEAD.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(crate) enum FileDiffView {
    Text {
        hunks: Vec<HunkView>,
        added: u32,
        removed: u32,
    },
    /// Git found the file binary; no bytes are sent.
    Binary,
    /// Over 2 MiB: only the counts show, `null` when Git gave none.
    TooLarge {
        added: Option<u32>,
        removed: Option<u32>,
    },
}

fn state_view(state: ChangeState) -> ChangeStateView {
    match state {
        ChangeState::Modified => ChangeStateView::Modified,
        ChangeState::Added => ChangeStateView::Added,
        ChangeState::Deleted => ChangeStateView::Deleted,
        ChangeState::Renamed => ChangeStateView::Renamed,
        ChangeState::Untracked => ChangeStateView::Untracked,
        ChangeState::Conflicted => ChangeStateView::Conflicted,
    }
}

pub(crate) fn status_view(status: GitStatus) -> GitStatusView {
    GitStatusView {
        branch: GitBranchView {
            head: status.branch.head,
            oid: status.branch.oid,
            upstream: status.branch.upstream,
            ahead: status.branch.ahead,
            behind: status.branch.behind,
        },
        entries: status
            .entries
            .into_iter()
            .map(|entry| GitEntryView {
                path: entry.path,
                state: state_view(entry.state),
                staged: entry.staged,
                source: entry.source,
            })
            .collect(),
        truncated: status.truncated,
        skipped: u32::try_from(status.skipped).unwrap_or(u32::MAX),
    }
}

fn line_view(line: DiffLine) -> DiffLineView {
    DiffLineView {
        kind: match line.kind {
            LineKind::Context => LineKindView::Context,
            LineKind::Added => LineKindView::Added,
            LineKind::Removed => LineKindView::Removed,
        },
        old: line.old,
        new: line.new,
        text: line.text,
        no_newline: line.no_newline,
    }
}

fn hunk_view(hunk: Hunk) -> HunkView {
    HunkView {
        old_start: hunk.old_start,
        old_count: hunk.old_count,
        new_start: hunk.new_start,
        new_count: hunk.new_count,
        section: hunk.section,
        lines: hunk.lines.into_iter().map(line_view).collect(),
    }
}

pub(crate) fn diff_view(diff: FileDiff) -> FileDiffView {
    match diff {
        FileDiff::Text {
            hunks,
            added,
            removed,
        } => FileDiffView::Text {
            hunks: hunks.into_iter().map(hunk_view).collect(),
            added,
            removed,
        },
        FileDiff::Binary => FileDiffView::Binary,
        FileDiff::TooLarge { added, removed } => FileDiffView::TooLarge { added, removed },
    }
}

impl From<GitError> for CommandError {
    fn from(error: GitError) -> Self {
        let error = match error {
            GitError::Project(inner) => return inner.into(),
            other => other,
        };
        let code = match &error {
            GitError::Project(_) => unreachable!("mapped above"),
            // The view shows no Changes for a folder outside a repository.
            GitError::NotARepository | GitError::RootElsewhere(_) => ErrorCode::Unsupported,
            GitError::GitMissing(_) | GitError::Unreachable(_) | GitError::TimedOut => {
                ErrorCode::Unavailable
            }
            // Git refused it, a hook included; the message is git's own.
            GitError::Failed { .. } | GitError::NothingStaged => ErrorCode::NotAllowed,
            GitError::EmptyMessage
            | GitError::BadMessage
            | GitError::MessageTooLong
            | GitError::NoPaths
            | GitError::BadPath(_) => ErrorCode::InvalidArgument,
            GitError::TooManyPaths | GitError::Status(GitStatusError::TooLarge) => {
                ErrorCode::LimitReached
            }
            GitError::Status(GitStatusError::Malformed(_)) | GitError::Diff(_) => {
                ErrorCode::ProtocolError
            }
        };
        let text = error.to_string();
        // A field error names its field first, as the projects do.
        let message = match &error {
            GitError::EmptyMessage | GitError::MessageTooLong | GitError::BadMessage => {
                format!("message: {text}")
            }
            GitError::NoPaths | GitError::BadPath(_) => format!("path: {text}"),
            _ => text,
        };
        Self::new(code, message)
    }
}

fn project_id(id: &str) -> Result<ProjectId, CommandError> {
    ProjectId::parse(id).map_err(invalid)
}

/// The branch and changed files of the project's repository. Only reads:
/// no lock is taken and no program the repository names is run.
#[tauri::command]
#[specta::specta]
pub(crate) async fn git_status(
    state: State<'_, GitState>,
    project: String,
) -> Result<GitStatusView, CommandError> {
    let status = state.changes()?.status(&project_id(&project)?).await?;
    Ok(status_view(status))
}

/// The diff of one file against HEAD, staged and unstaged together. An
/// untracked file shows as new. Only reads, as `git_status`.
#[tauri::command]
#[specta::specta]
pub(crate) async fn git_diff(
    state: State<'_, GitState>,
    project: String,
    path: String,
    untracked: bool,
) -> Result<FileDiffView, CommandError> {
    let diff = state
        .changes()?
        .diff(&project_id(&project)?, &path, untracked)
        .await?;
    Ok(diff_view(diff))
}

/// Stages the files as they are in the working tree, deletions included.
#[tauri::command]
#[specta::specta]
pub(crate) async fn git_stage(
    state: State<'_, GitState>,
    project: String,
    paths: Vec<String>,
) -> Result<(), CommandError> {
    Ok(state
        .changes()?
        .stage(&project_id(&project)?, &paths)
        .await?)
}

/// Takes the files out of the index; the working tree is kept.
#[tauri::command]
#[specta::specta]
pub(crate) async fn git_unstage(
    state: State<'_, GitState>,
    project: String,
    paths: Vec<String>,
) -> Result<(), CommandError> {
    Ok(state
        .changes()?
        .unstage(&project_id(&project)?, &paths)
        .await?)
}

/// Commits what is staged. Refused with nothing staged or no message. The
/// repository's hooks run, as in a terminal.
#[tauri::command]
#[specta::specta]
pub(crate) async fn git_commit(
    state: State<'_, GitState>,
    project: String,
    message: String,
) -> Result<(), CommandError> {
    Ok(state
        .changes()?
        .commit(&project_id(&project)?, &message)
        .await?)
}
