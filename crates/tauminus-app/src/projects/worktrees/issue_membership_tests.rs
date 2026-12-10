// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;
use crate::ports::{BoxFuture, ExecRequest};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use tokio::process::Command;
use tokio::sync::watch;

// The repos are stable for the duration of the test. Let real Git answer all
// registration and origin queries from the application, using only local config.
struct FixtureGit;

fn git() -> Command {
    let mut cmd = Command::new("git");
    cmd.env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    cmd
}

fn identity(path: &str) -> DirIdentity {
    let meta = std::fs::metadata(path).unwrap();
    DirIdentity {
        device: meta.dev(),
        inode: meta.ino(),
    }
}

impl BoundHostExec for FixtureGit {
    fn dir_identity<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Option<DirIdentity>, ExecError>> {
        Box::pin(async move { Ok(Some(identity(path))) })
    }

    fn inspect_file<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Option<PinnedFile>, ExecError>> {
        Box::pin(async move {
            Ok(Some(PinnedFile {
                id: identity(path),
                generation: None,
                bytes: std::fs::read(path).unwrap(),
            }))
        })
    }

    fn run_cancellable(
        &self,
        request: ExecRequest,
        _: Option<watch::Receiver<bool>>,
    ) -> BoxFuture<'_, Result<ExecOutput, ExecError>> {
        Box::pin(async move {
            assert_eq!(request.argv.first().unwrap(), "git");
            let out = git().args(&request.argv[1..]).output().await.unwrap();
            Ok(ExecOutput {
                code: out.status.code(),
                stdout: out.stdout,
                stderr: out.stderr,
                post_pin_error: None,
                truncated: false,
                stopped_at_cap: false,
            })
        })
    }
}

async fn run(dir: &Path, args: &[&str]) {
    let out = git().current_dir(dir).args(args).output().await.unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

async fn init_repo(parent: &Path, name: &str) -> PathBuf {
    run(parent, &["init", "-b", "main", name]).await;
    let root = parent.join(name);
    run(
        &root,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--allow-empty",
            "-m",
            "base",
        ],
    )
    .await;
    run(
        &root,
        &["remote", "add", "origin", "https://github.com/octo/notes"],
    )
    .await;
    root
}

#[tokio::test]
async fn created_issue_identity_requires_a_registered_checkout_of_the_reviewed_project() {
    let expected = "octo/notes";
    let branch = "task/chosen";
    for reviewed_owns_checkout in [true, false] {
        let fixture = tempfile::tempdir().unwrap();
        let parent = fixture.path().canonicalize().unwrap();
        let root = init_repo(&parent, "notes").await;
        let owner = if reviewed_owns_checkout {
            root.clone()
        } else {
            run(&root, &["branch", branch]).await;
            init_repo(&parent, "mirror").await
        };
        // The expected path, GitHub origin and symbolic branch agree in both cases.
        let checkout = parent.join("notes-task-chosen");
        run(
            &owner,
            &["worktree", "add", "-b", branch, checkout.to_str().unwrap()],
        )
        .await;
        let path = |p: &Path| {
            HostPath::parse(tauminus_domain::OsFamily::Posix, p.to_str().unwrap()).unwrap()
        };
        let (root, checkout) = (path(&root), path(&checkout));
        let (_, pins) = setup::source_pins(&FixtureGit, &root).await.unwrap();
        assert_eq!(
            pinned_github_origin(&FixtureGit, &checkout, &[])
                .await
                .as_deref(),
            Some(expected)
        );
        assert_eq!(
            created_issue_checkout(&FixtureGit, &root, &checkout, branch, &pins, expected)
                .await
                .is_some(),
            reviewed_owns_checkout
        );
    }
}
