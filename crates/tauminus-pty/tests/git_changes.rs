// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! `GitChanges` over This computer with the real `git`: status, diff, stage,
//! unstage and commit in a fresh repository.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use tauminus_app::ports::HostExec;
use tauminus_app::{FindProject, GitChanges, GitError};
use tauminus_domain::{
    ChangeState, FileDiff, HostPath, HostRef, Label, OsFamily, Project, ProjectId, ProjectOrigin,
};
use tauminus_pty::LocalHost;

fn family() -> OsFamily {
    if cfg!(windows) {
        OsFamily::Windows
    } else {
        OsFamily::Posix
    }
}

/// A fresh, empty folder under the target directory, so the path is a long
/// one on Windows (a short `RUNNER~1` name would not match what git prints).
fn folder(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("git-changes-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

fn changes_for(dir: &Path) -> (GitChanges, ProjectId) {
    let id = ProjectId::parse("p").unwrap();
    let project = Project {
        id: id.clone(),
        host: HostRef::Local,
        path: HostPath::parse(family(), dir.to_str().unwrap()).unwrap(),
        name: Label::parse("p").unwrap(),
        origin: ProjectOrigin::Manual,
        order: 0,
    };
    let find: FindProject = Arc::new(move |_| Ok(project.clone()));
    let exec: Arc<dyn HostExec> = Arc::new(LocalHost::new());
    (GitChanges::new(exec, find), id)
}

fn git_installed() -> bool {
    Command::new("git")
        .arg("--version")
        .stdout(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[tokio::test]
async fn status_diff_stage_unstage_and_commit_on_a_real_repository() {
    if !git_installed() {
        return;
    }
    let dir = folder("flow");
    git(&dir, &["init", "-q", "-b", "main"]);
    git(&dir, &["config", "user.name", "Tauminus Test"]);
    git(&dir, &["config", "user.email", "test@example.invalid"]);
    git(&dir, &["config", "commit.gpgsign", "false"]);
    git(&dir, &["config", "core.autocrlf", "false"]);
    std::fs::write(dir.join("with space.txt"), "one\ntwo\n").unwrap();
    let (changes, id) = changes_for(&dir);

    // Before the first commit: untracked, shown as new.
    let status = changes.status(&id).await.unwrap();
    assert_eq!(status.branch.head.as_deref(), Some("main"));
    assert_eq!(status.branch.oid, None);
    assert_eq!(status.entries.len(), 1);
    assert_eq!(status.entries[0].path, "with space.txt");
    assert_eq!(status.entries[0].state, ChangeState::Untracked);
    let diff = changes.diff(&id, "with space.txt", true).await.unwrap();
    assert!(
        matches!(
            diff,
            FileDiff::Text {
                added: 2,
                removed: 0,
                ..
            }
        ),
        "{diff:?}"
    );

    // Nothing staged yet.
    assert!(matches!(
        changes.commit(&id, "first").await,
        Err(GitError::NothingStaged)
    ));

    changes
        .stage(&id, &["with space.txt".to_owned()])
        .await
        .unwrap();
    let status = changes.status(&id).await.unwrap();
    assert!(status.has_staged());
    assert_eq!(status.entries[0].state, ChangeState::Added);
    // Unstaging before the first commit works too.
    changes
        .unstage(&id, &["with space.txt".to_owned()])
        .await
        .unwrap();
    assert!(!changes.status(&id).await.unwrap().has_staged());
    changes
        .stage(&id, &["with space.txt".to_owned()])
        .await
        .unwrap();
    changes.commit(&id, "first").await.unwrap();
    let status = changes.status(&id).await.unwrap();
    assert!(status.branch.oid.is_some());
    assert!(status.entries.is_empty(), "{:?}", status.entries);

    // A change after the commit diffs against HEAD with line numbers.
    std::fs::write(dir.join("with space.txt"), "one\n2\n").unwrap();
    let FileDiff::Text {
        hunks,
        added,
        removed,
    } = changes.diff(&id, "with space.txt", false).await.unwrap()
    else {
        panic!("expected a text diff");
    };
    assert_eq!((added, removed), (1, 1));
    let removed_line = hunks[0].lines.iter().find(|l| l.text == "two").unwrap();
    assert_eq!(removed_line.old, Some(2));

    // Unstaging a staged rename by its new path undoes it whole.
    std::fs::write(dir.join("with space.txt"), "one\ntwo\n").unwrap();
    git(&dir, &["mv", "with space.txt", "renamed.txt"]);
    let status = changes.status(&id).await.unwrap();
    assert!(
        status
            .entries
            .iter()
            .any(|e| e.state == ChangeState::Renamed && e.staged),
        "{:?}",
        status.entries
    );
    changes
        .unstage(&id, &["renamed.txt".to_owned()])
        .await
        .unwrap();
    assert!(!changes.status(&id).await.unwrap().has_staged());
    assert!(matches!(
        changes.commit(&id, "nothing").await,
        Err(GitError::NothingStaged)
    ));
    std::fs::rename(dir.join("renamed.txt"), dir.join("with space.txt")).unwrap();

    // A file git finds binary is a marker.
    std::fs::write(dir.join("blob.bin"), [0_u8, 159, 146, 150, 0, 1]).unwrap();
    assert_eq!(
        changes.diff(&id, "blob.bin", true).await.unwrap(),
        FileDiff::Binary
    );

    // A failed command brings back git's own reason.
    let Err(GitError::Failed { stderr, .. }) =
        changes.stage(&id, &["no such file".to_owned()]).await
    else {
        panic!("expected a failure");
    };
    assert!(stderr.contains("no such file"), "{stderr}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_folder_outside_any_repository_is_not_a_repository() {
    if !git_installed() {
        return;
    }
    // The target directory sits inside the checkout, which is a repository,
    // so use the system's temporary folder instead.
    let dir = std::env::temp_dir().join(format!("tauminus-no-repo-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // Resolve a short name such as RUNNER~1 to the long one git prints.
    let dir = long_path(&dir);
    let (changes, id) = changes_for(&dir);
    let result = changes.status(&id).await;
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        matches!(result, Err(GitError::NotARepository)),
        "{result:?}"
    );
}

/// The path without `\\?\`, with every component's long name.
fn long_path(dir: &Path) -> PathBuf {
    let canonical = std::fs::canonicalize(dir).unwrap();
    let text = canonical.to_str().unwrap();
    PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(text))
}
