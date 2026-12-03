// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use tauminus_app::ProjectsError;
use tauminus_domain::{GitBranch, GitEntry, ProjectError};

use super::*;

#[test]
fn a_status_keeps_entries_and_branch() {
    let view = status_view(GitStatus {
        branch: GitBranch {
            head: Some("main".into()),
            oid: None,
            upstream: Some("origin/main".into()),
            ahead: 2,
            behind: 1,
        },
        entries: vec![GitEntry {
            path: "new name.txt".into(),
            state: ChangeState::Renamed,
            staged: true,
            source: Some("old name.txt".into()),
        }],
        truncated: false,
        skipped: 3,
    });
    assert_eq!(view.branch.head.as_deref(), Some("main"));
    assert_eq!((view.branch.ahead, view.branch.behind), (2, 1));
    assert_eq!(view.entries[0].state, ChangeStateView::Renamed);
    assert_eq!(view.entries[0].source.as_deref(), Some("old name.txt"));
    assert_eq!(view.skipped, 3);
}

#[test]
fn a_diff_serialises_by_kind() {
    let text = diff_view(FileDiff::Text {
        hunks: vec![Hunk {
            old_start: 1,
            old_count: 1,
            new_start: 1,
            new_count: 1,
            section: String::new(),
            lines: vec![DiffLine {
                kind: LineKind::Added,
                old: None,
                new: Some(1),
                text: "x".into(),
                no_newline: true,
            }],
        }],
        added: 1,
        removed: 0,
    });
    let json = serde_json::to_value(&text).unwrap();
    assert_eq!(json["kind"], "text");
    assert_eq!(json["hunks"][0]["lines"][0]["kind"], "added");
    assert_eq!(json["hunks"][0]["lines"][0]["noNewline"], true);
    assert_eq!(json["hunks"][0]["oldStart"], 1);
    let binary = serde_json::to_value(diff_view(FileDiff::Binary)).unwrap();
    assert_eq!(binary["kind"], "binary");
    let large = serde_json::to_value(diff_view(FileDiff::TooLarge {
        added: Some(9),
        removed: None,
    }))
    .unwrap();
    assert_eq!(large["kind"], "tooLarge");
    assert_eq!(large["added"], 9);
    assert!(large["removed"].is_null());
}

#[test]
fn errors_map_to_codes_and_keep_the_reason() {
    let code = |error: GitError| CommandError::from(error).code;
    assert_eq!(code(GitError::NotARepository), ErrorCode::Unsupported);
    assert_eq!(code(GitError::TimedOut), ErrorCode::Unavailable);
    assert_eq!(code(GitError::NothingStaged), ErrorCode::NotAllowed);
    assert_eq!(
        code(GitError::Status(GitStatusError::TooLarge)),
        ErrorCode::LimitReached
    );
    let failed = CommandError::from(GitError::Failed {
        code: Some(1),
        stderr: "pre-commit hook said no".into(),
    });
    assert_eq!(failed.code, ErrorCode::NotAllowed);
    assert!(failed.message.contains("pre-commit hook said no"));
    let empty = CommandError::from(GitError::EmptyMessage);
    assert_eq!(empty.code, ErrorCode::InvalidArgument);
    assert!(empty.message.starts_with("message: "), "{}", empty.message);
    let bad = CommandError::from(GitError::BadPath("../x".into()));
    assert!(bad.message.starts_with("path: "), "{}", bad.message);
    let gone = CommandError::from(GitError::Project(ProjectsError::Project(
        ProjectError::NoSuch(ProjectId::parse("p").unwrap()),
    )));
    assert_eq!(gone.code, ErrorCode::NotFound);
}
