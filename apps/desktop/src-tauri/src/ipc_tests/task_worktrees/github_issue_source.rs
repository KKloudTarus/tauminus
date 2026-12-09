// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::Command;

use super::{RemovalFixture, call, init_test_git, run_test_git};
use serde_json::{Value, json};

#[test]
fn github_issue_selection_keeps_its_repository_and_checkout_through_creation() {
    const FIXTURE: &str = "TAUMINUS_GITHUB_ISSUE_FIXTURE";
    if std::env::var_os(FIXTURE).is_none() {
        let bin = tempfile::tempdir().unwrap();
        let gh = bin.path().join("gh");
        std::fs::write(&gh, r#"#!/bin/sh
set -eu
test "$1" = api && test "$2" = --hostname && test "$3" = github.com
test "$6" = 'repos/octo/notes/issues?state=open&per_page=50&page=1'
printf '%s\n' '[{"number":71,"title":"Issue title","pr":false},{"number":72,"title":"Pull request","pr":true}]'
"#).unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = std::env::join_paths(
            std::iter::once(bin.path().to_owned())
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let name = "ipc_tests::task_worktrees::github_issue_source::github_issue_selection_keeps_its_repository_and_checkout_through_creation";
        let output = Command::new(std::env::current_exe().unwrap())
            .args([name, "--exact", "--nocapture"])
            .env(FIXTURE, "1")
            .env("PATH", path)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains(&format!("test {name} ... ok")),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    for (configured, run_setup) in [(false, false), (true, false), (true, true)] {
        exercise_creation(configured, run_setup);
    }
}

fn exercise_creation(configured: bool, run_setup: bool) {
    let fixture = RemovalFixture::new("github-issue-checkout");
    let root = &fixture.root;
    let original = fixture.scratch.0.join("original");
    let replacement = fixture.scratch.0.join("replacement");
    let created = fixture.scratch.0.join("notes-task-gh-71");
    let remote = "https://fixture-user:fixture-token@github.com/Octo/notes.git";
    let command = json!(["/bin/sh", "-c", "pwd -P > setup.cwd"]);
    let configure = |path: &Path| {
        run_test_git(path, &["remote", "add", "origin", remote]);
        if configured {
            run_test_git(
                path,
                &[
                    "config",
                    "--local",
                    "tauminus.worktreeSetup",
                    &command.to_string(),
                ],
            );
        }
    };
    configure(root);
    init_test_git(&replacement);
    run_test_git(
        &replacement,
        &["commit", "--allow-empty", "-m", "replacement"],
    );
    configure(&replacement);
    let list = |path: &Value| {
        call(
            &fixture.app,
            "project_github_issues",
            json!({"id":fixture.project["id"],"expectedPath":path,"page":1}),
        )
    };
    let page = list(&fixture.project["path"]).unwrap();
    assert_eq!(
        page[1],
        json!([["https://github.com/octo/notes/issues/71", "Issue title"]])
    );
    assert_eq!(page[2], false);
    assert!(!page.to_string().contains("fixture-token"));
    assert!(list(&json!(replacement)).is_err());
    let review = || {
        call(
            &fixture.app,
            "project_worktree_setup",
            json!({"id":fixture.project["id"],"expectedPath":fixture.project["path"],"githubSource":page[0]}),
        )
    };
    let create = |review: &Value| {
        let mut args = json!({"id":fixture.project["id"],"expectedPath":fixture.project["path"],"name":"gh-71"});
        if run_setup {
            args["reviewed"] = review.clone();
            call(&fixture.app, "project_create_worktree_with_setup", args).map(|v| {
                assert!(v[1].is_null(), "{v}");
                v[0].clone()
            })
        } else {
            args["reviewedOrigin"] = review[0].clone();
            call(&fixture.app, "project_create_worktree", args)
        }
    };
    let swap = || {
        std::fs::rename(root, &original).unwrap();
        std::fs::rename(&replacement, root).unwrap();
    };
    let restore = || {
        std::fs::rename(root, &replacement).unwrap();
        std::fs::rename(&original, root).unwrap();
    };
    let untouched = |roots: [&Path; 2]| {
        assert!(!created.exists());
        for path in roots {
            assert!(run_test_git(path, &["branch", "--list", "task/gh-71"]).is_empty());
            assert!(!path.join("setup.cwd").exists());
        }
    };
    swap();
    assert!(
        review().is_err(),
        "same origin, different checkout before review"
    );
    untouched([root, &original]);
    restore();
    let reviewed = review().unwrap();
    assert_eq!(reviewed[0], page[0]);
    assert_eq!(
        reviewed[1],
        if configured {
            json!([command])
        } else {
            json!([])
        }
    );
    swap();
    assert!(
        create(&reviewed).is_err(),
        "same origin, different checkout after review"
    );
    untouched([root, &original]);
    restore();
    run_test_git(
        root,
        &[
            "remote",
            "set-url",
            "origin",
            "https://github.com/other/notes",
        ],
    );
    assert!(review().is_err());
    assert!(
        create(&reviewed).is_err(),
        "different origin in the original checkout"
    );
    untouched([root, &replacement]);
    run_test_git(root, &["remote", "set-url", "origin", remote]);
    let tree = create(&review().unwrap()).unwrap();
    assert_eq!(tree["path"], json!(created));
    assert_eq!(
        run_test_git(&created, &["branch", "--show-current"]),
        b"task/gh-71\n"
    );
    assert_eq!(
        run_test_git(root, &["rev-parse", "refs/heads/task/gh-71"]),
        run_test_git(&created, &["rev-parse", "HEAD"])
    );
    assert!(run_test_git(&replacement, &["branch", "--list", "task/gh-71"]).is_empty());
    assert!(created.join("tracked.txt").is_file());
    if run_setup {
        assert_eq!(
            std::fs::read_to_string(created.join("setup.cwd"))
                .unwrap()
                .trim_end(),
            created.canonicalize().unwrap().to_str().unwrap()
        );
    } else {
        assert!(!created.join("setup.cwd").exists());
    }
    assert!(!root.join("setup.cwd").exists());
}
