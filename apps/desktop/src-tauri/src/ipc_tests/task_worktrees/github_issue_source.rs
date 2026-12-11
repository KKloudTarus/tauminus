// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::Command;

use super::{PauseAt, RemovalFixture, call, init_test_git, run_test_git};
use serde_json::{Value, json};

const ISSUE_REMOTE: &str = "https://fixture-user:fixture-token@github.com/Octo/notes.git";

#[test]
fn github_issue_selection_keeps_its_repository_and_checkout_through_creation() {
    with_github_fixture(
        "github_issue_selection_keeps_its_repository_and_checkout_through_creation",
        || {
            for (configured, run_setup) in [(false, false), (true, false), (true, true)] {
                exercise_creation(configured, run_setup);
            }
            exercise_setup_origin();
        },
    );
}

#[expect(
    clippy::disallowed_methods,
    reason = "a synchronous test, with no async runtime to block"
)]
fn with_github_fixture(test: &str, run: impl FnOnce()) {
    const FIXTURE: &str = "TAUMINUS_GITHUB_ISSUE_FIXTURE";
    if std::env::var_os(FIXTURE).is_none() {
        let bin = tempfile::tempdir().unwrap();
        let alternate_config = bin.path().join("inherited.gitconfig");
        let (owner, _) = ISSUE_REMOTE.rsplit_once('/').unwrap();
        std::fs::write(
            &alternate_config,
            format!("[url \"https://github.com/elsewhere/\"]\n\tinsteadOf = {owner}/\n"),
        )
        .unwrap();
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
        let name = format!("ipc_tests::task_worktrees::github_issue_source::{test}");
        let output = Command::new(std::env::current_exe().unwrap())
            .args([name.as_str(), "--exact", "--nocapture"])
            .env(FIXTURE, "1")
            .env("GIT_CONFIG_GLOBAL", alternate_config)
            .env("HOME", bin.path())
            .env("XDG_CONFIG_HOME", bin.path())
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

    run();
}

#[test]
fn approved_setup_runs_in_the_registered_reftable_issue_checkout() {
    with_github_fixture(
        "approved_setup_runs_in_the_registered_reftable_issue_checkout",
        || {
            let Some(f) = RemovalFixture::with_ref_format("reftable-issue-setup", Some("reftable"))
            else {
                return;
            };
            run_test_git(
                &f.root,
                &["remote", "add", "origin", "https://github.com/octo/notes"],
            );
            let command = json!([
                "/bin/sh",
                "-c",
                "git rev-parse --show-toplevel --symbolic-full-name HEAD > setup-identity"
            ]);
            run_test_git(
                &f.root,
                &[
                    "config",
                    "--local",
                    "tauminus.worktreeSetup",
                    &command.to_string(),
                ],
            );
            let page = call(
                &f.app,
                "project_github_issues",
                json!({"id":f.project["id"],"expectedPath":f.project["path"],"page":1}),
            )
            .unwrap();
            let review = call(
                &f.app,
                "project_worktree_setup",
                json!({
                    "id": f.project["id"],
                    "expectedPath": f.project["path"],
                    "githubSource": page[0]
                }),
            )
            .unwrap();
            assert_eq!(review[1], json!([command]));

            let created = create_from_review(&f, "approved", &review, true).unwrap();
            let path = f.scratch.0.join("notes-task-approved");
            assert_eq!(created["path"], json!(path));
            assert_eq!(created["branch"], "task/approved");
            assert!(f.list().as_array().unwrap().contains(&created));
            assert_eq!(
                run_test_git(&path, &["rev-parse", "--show-ref-format"]),
                b"reftable\n"
            );
            let root = path.canonicalize().unwrap();
            assert_eq!(
                std::fs::read_to_string(path.join("setup-identity")).unwrap(),
                format!("{}\nrefs/heads/task/approved\n", root.display())
            );
            for other in [
                f.root.as_path(),
                Path::new(f.tree["path"].as_str().unwrap()),
            ] {
                assert!(!other.join("setup-identity").exists());
            }
        },
    );
}

#[test]
fn github_issues_use_a_stable_linked_global_config_and_refuse_a_retargeted_link() {
    with_github_fixture(
        "github_issues_use_a_stable_linked_global_config_and_refuse_a_retargeted_link",
        || {
            use std::os::unix::fs::symlink;
            let f = RemovalFixture::new("github-linked-global-config");
            run_test_git(
                &f.root,
                &["remote", "add", "origin", "https://github.com/octo/notes"],
            );
            // A dotfile manager keeps the real file elsewhere and links ~/.gitconfig to it.
            let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
            let dotfiles = home.join("dotfiles");
            std::fs::create_dir(&dotfiles).unwrap();
            let text = "[include]\n\tpath = extra.inc\n";
            std::fs::write(dotfiles.join("gitconfig"), text).unwrap();
            std::fs::write(dotfiles.join("copy"), text).unwrap();
            std::fs::write(home.join("extra.inc"), "[user]\n\tname = Fixture\n").unwrap();
            let config = home.join(".gitconfig");
            symlink("dotfiles/gitconfig", &config).unwrap();
            let page = call(
                &f.app,
                "project_github_issues",
                json!({"id":f.project["id"],"expectedPath":f.project["path"],"page":1}),
            )
            .unwrap();
            assert_eq!(
                page[1],
                json!([["https://github.com/octo/notes/issues/71", "Issue title"]])
            );
            let review = call(
                &f.app,
                "project_worktree_setup",
                json!({"id":f.project["id"],"expectedPath":f.project["path"],"githubSource":page[0]}),
            )
            .unwrap();
            // Same bytes through a new link to another file, after the pins and before Git runs.
            change_at_dispatch(&f, &review, false, || {
                let moved = home.join(".gitconfig.new");
                symlink("dotfiles/copy", &moved).unwrap();
                std::fs::rename(&moved, &config).unwrap();
            });
            assert!(!f.scratch.0.join("notes-task-gh-71").exists());
            assert!(!branch_exists(&f.root, "task/gh-71"));
            // A fresh review through the current, stable link succeeds.
            let review = call(
                &f.app,
                "project_worktree_setup",
                json!({"id":f.project["id"],"expectedPath":f.project["path"],"githubSource":page[0]}),
            )
            .unwrap();
            let created = create_from_review(&f, "linked", &review, false).unwrap();
            assert_eq!(created["branch"], "task/linked");
        },
    );
}

fn exercise_creation(configured: bool, run_setup: bool) {
    let fixture = RemovalFixture::new("github-issue-checkout");
    let root = &fixture.root;
    let original = fixture.scratch.0.join("original");
    let replacement = fixture.scratch.0.join("replacement");
    let created = fixture.scratch.0.join("notes-task-gh-71");
    let remote = ISSUE_REMOTE;
    let script = concat!(
        r#"test "$TAUMINUS_GITHUB_ISSUE_FIXTURE" = 1 && "#,
        "git remote get-url origin > setup.origin && pwd -P > setup.cwd"
    );
    let command = json!(["/bin/sh", "-c", script]);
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
    // Cross the ordinary 64 KiB file inspection limit with valid Git entries.
    let config = root.join(".git/config");
    let mut data = std::fs::read(&config).unwrap();
    for i in 0.. {
        use std::io::Write as _;
        writeln!(
            data,
            "[branch \"tracking-{i}\"]\n remote = origin\n merge = refs/heads/tracking-{i}"
        )
        .unwrap();
        if data.len() > 65536 {
            break;
        }
    }
    std::fs::write(&config, &data).unwrap();
    let included = root.join(".git/issue-source.inc");
    run_test_git(root, &["config", "--local", "--unset", "remote.origin.url"]);
    run_test_git(
        root,
        &[
            "config",
            "--file",
            included.to_str().unwrap(),
            "remote.origin.url",
            remote,
        ],
    );
    let current_branch = run_test_git(root, &["symbolic-ref", "--short", "HEAD"]);
    let include_key = if configured {
        format!(
            "includeIf.onbranch:{}.path",
            std::str::from_utf8(&current_branch).unwrap().trim()
        )
    } else {
        "include.path".to_owned()
    };
    run_test_git(
        root,
        &[
            "config",
            "--local",
            "--add",
            &include_key,
            "issue-source.inc",
        ],
    );
    if configured {
        run_test_git(
            root,
            &[
                "config",
                "--local",
                "includeIf.onbranch:task/*.path",
                "issue-source.inc",
            ],
        );
    }
    std::fs::write(root.join(".git/empty.inc"), []).unwrap();
    for target in ["empty.inc", "missing.inc"] {
        run_test_git(
            root,
            &["config", "--local", "--add", "include.path", target],
        );
    }
    assert!(std::fs::metadata(&config).unwrap().len() > 65536);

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
            assert_eq!(run_test_git(path, &["branch", "--list", "task/gh-71"]), b"");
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
    let write_origin = |url: &str| {
        run_test_git(
            root,
            &[
                "config",
                "--file",
                included.to_str().unwrap(),
                "remote.origin.url",
                url,
            ],
        )
    };
    write_origin("https://github.com/other/notes");
    assert!(review().is_err());
    assert!(create(&reviewed).is_err());
    untouched([root, &replacement]);
    write_origin(remote);
    let approved = review().unwrap();
    change_at_dispatch(&fixture, &approved, run_setup, || {
        // Preserve both inode and byte length so the content check must detect the edit.
        let text = std::fs::read_to_string(&included).unwrap();
        std::fs::write(&included, text.replace("Octo/notes", "Else/notes")).unwrap();
        assert!(
            run_test_git(root, &["remote", "get-url", "origin"]).ends_with(b"/Else/notes.git\n")
        );
    });
    untouched([root, &replacement]);
    write_origin(remote);
    if !configured {
        for target in ["empty.inc", "missing.inc"] {
            let path = root.join(".git").join(target);
            let previous = std::fs::read(&path).ok();
            change_at_dispatch(&fixture, &approved, run_setup, || {
                std::fs::write(
                    &path,
                    format!("[url \"https://github.com/else/notes\"]\n insteadOf = {remote}\n"),
                )
                .unwrap();
                assert_eq!(
                    run_test_git(root, &["remote", "get-url", "origin"]),
                    b"https://github.com/else/notes\n"
                );
            });
            untouched([root, &replacement]);
            if let Some(bytes) = previous {
                std::fs::write(path, bytes).unwrap();
            } else {
                std::fs::remove_file(path).unwrap();
            }
        }
    }
    if configured {
        change_at_dispatch(&fixture, &approved, run_setup, || {
            run_test_git(root, &["switch", "-c", "alternate"]);
        });
        untouched([root, &replacement]);
        run_test_git(root, &["switch", "-"]);
    }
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
    assert_eq!(
        run_test_git(&replacement, &["branch", "--list", "task/gh-71"]),
        b""
    );
    assert!(created.join("tracked.txt").is_file());
    if run_setup {
        assert_eq!(
            run_test_git(&created, &["remote", "get-url", "origin"]),
            b"https://github.com/elsewhere/notes.git\n",
        );
        assert_eq!(
            std::fs::read_to_string(created.join("setup.origin"))
                .unwrap()
                .trim_end(),
            ISSUE_REMOTE
        );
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

// Pause the actual worktree-add request after all review reads, then let the
// local host perform its normal dispatch checks against the changed fixture.
fn change_at_dispatch(
    fixture: &RemovalFixture,
    reviewed: &Value,
    run_setup: bool,
    change: impl FnOnce(),
) {
    use super::{Gate, LocalHost, Notify, PauseAt, PausedGit, ProjectId, window};
    use std::{sync::Arc, time::Duration};
    use tauminus_app::{TaskWorktreeError, ports::ExecError};

    let gate = Arc::new(Gate {
        at: PauseAt::CheckoutAdd,
        entered: Notify::new(),
        release: Notify::new(),
        diffs: std::sync::atomic::AtomicUsize::default(),
    });
    let local = Arc::new(LocalHost::new());
    let projects = tauri::async_runtime::block_on(window(
        &fixture.scratch.0.join("config"),
        local.clone(),
        Arc::new(PausedGit {
            local,
            gate: gate.clone(),
        }),
    ));
    let id = ProjectId::parse(fixture.project["id"].as_str().unwrap()).unwrap();
    let expected = fixture.project["path"].as_str().unwrap();
    let (source, commands) = serde_json::from_value(reviewed.clone()).unwrap();
    let create = async {
        if run_setup {
            projects
                .create_with_setup(&id, expected, "gh-71", None, &(source, commands))
                .await
                .map(|result| result.0)
        } else {
            projects
                .create_reviewed_without_setup(&id, expected, "gh-71", None, &source)
                .await
        }
    };
    tokio::pin!(create);
    tauri::async_runtime::block_on(async {
        tokio::select! {
            result = &mut create => panic!("creation ended before Git dispatch: {result:?}"),
            reached = tokio::time::timeout(Duration::from_secs(10), gate.entered.notified()) => reached.unwrap(),
        }
    });
    change();
    gate.release.notify_one();
    let result = tauri::async_runtime::block_on(create);
    assert!(
        matches!(
            &result,
            Err(TaskWorktreeError::Interrupted {
                source: ExecError::ScopeChanged(_),
                ..
            })
        ),
        "{result:?}"
    );
}

fn create_from_review(
    fixture: &RemovalFixture,
    name: &str,
    review: &Value,
    run_setup: bool,
) -> Result<Value, Value> {
    let mut args =
        json!({"id":fixture.project["id"],"expectedPath":fixture.project["path"],"name":name});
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
}

#[expect(
    clippy::too_many_lines,
    reason = "one end-to-end scenario through the IPC commands, checked step by step"
)]
fn exercise_setup_origin() {
    let f = RemovalFixture::new("github-setup-origin");
    let root = &f.root;
    let source = "https://github.com/octo/notes";
    let other = "https://github.com/other/notes";
    let remote_file = configure_branch_origins(root, source, other);
    let page = call(
        &f.app,
        "project_github_issues",
        json!({"id":f.project["id"],"expectedPath":f.project["path"],"page":1}),
    )
    .unwrap();
    let review = || {
        call(
            &f.app,
            "project_worktree_setup",
            json!({"id":f.project["id"],"expectedPath":f.project["path"],"githubSource":page[0]}),
        )
        .unwrap()
    };
    let declare = |command: &Value| {
        run_test_git(
            root,
            &[
                "config",
                "--local",
                "tauminus.worktreeSetup",
                &command.to_string(),
            ],
        );
    };
    let marker = json!(["/bin/sh", "-c", "echo ran >> setup-ran"]);
    for (name, configured, approved) in [
        ("other-empty", false, false),
        ("other-skipped", true, false),
        ("other-approved", true, true),
    ] {
        if configured {
            declare(&marker);
        }
        let reviewed = review();
        assert_eq!(
            reviewed[1],
            if configured {
                json!([marker])
            } else {
                json!([])
            }
        );
        let error = create_from_review(&f, name, &reviewed, approved).unwrap_err();
        assert_discarded(&f, name, &error);
    }
    // A repository that asks Git for relative administrative links still has its refused
    // checkout recognised and removed: creation asks for absolute links.
    run_test_git(
        root,
        &["config", "--local", "worktree.useRelativePaths", "true"],
    );
    let error = create_from_review(&f, "other-relative", &review(), false).unwrap_err();
    assert_discarded(&f, "other-relative", &error);
    run_test_git(
        root,
        &["config", "--local", "--unset", "worktree.useRelativePaths"],
    );
    // A branch and folder that existed before the attempt are never touched by its refusal.
    let start = run_test_git(root, &["rev-parse", "HEAD"]);
    run_test_git(root, &["commit", "--allow-empty", "-m", "independent work"]);
    run_test_git(root, &["branch", "task/other-existing"]);
    let existing = run_test_git(root, &["rev-parse", "refs/heads/task/other-existing"]);
    assert_ne!(existing, start);
    let error = create_from_review(&f, "other-existing", &review(), false).unwrap_err();
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("branch already exists"),
        "{error}"
    );
    assert_eq!(
        run_test_git(root, &["rev-parse", "refs/heads/task/other-existing"]),
        existing
    );
    let folder = f.scratch.0.join("notes-task-other-folder");
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join("keep.txt"), "independent\n").unwrap();
    let error = create_from_review(&f, "other-folder", &review(), false).unwrap_err();
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("folder already exists"),
        "{error}"
    );
    assert_eq!(
        std::fs::read(folder.join("keep.txt")).unwrap(),
        b"independent\n"
    );
    assert!(!branch_exists(root, "task/other-folder"));
    discard_preserves_concurrent_work(&f, &review());
    assert_eq!(
        run_test_git(root, &["remote", "get-url", "origin"]),
        format!("{source}\n").as_bytes()
    );
    let command = json!([
        "/bin/sh",
        "-c",
        r#"echo ran >> setup-ran && git config --file "$1" remote.origin.url "$2""#,
        "setup",
        remote_file,
        other
    ]);
    declare(&command);
    let reviewed = review();
    assert_eq!(reviewed[1], json!([command]));
    check_setup_origin_outcome(&f, &reviewed, other);
}

/// The refusal leaves nothing from the attempt: no folder, branch or registration.
fn assert_discarded(f: &RemovalFixture, name: &str, error: &Value) {
    let checkout = f.scratch.0.join(format!("notes-task-{name}"));
    let message = error["message"].as_str().unwrap();
    assert!(
        message.contains("GitHub repository") && message.contains("removed the branch"),
        "{name}: {error}"
    );
    assert!(!checkout.exists(), "{}", checkout.display());
    assert!(!branch_exists(&f.root, &format!("task/{name}")));
    let registered =
        String::from_utf8(run_test_git(&f.root, &["worktree", "list", "--porcelain"])).unwrap();
    assert!(
        !registered.contains(checkout.to_str().unwrap()),
        "{registered}"
    );
    assert!(
        !registered.contains("tm-branch"),
        "no reservation is left: {registered}"
    );
}

fn branch_exists(root: &Path, branch: &str) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ])
        .status()
        .unwrap()
        .success()
}

/// What one undo case changes while the undo is paused, and what the checkout must show after.
struct DiscardCase<'a> {
    name: &'a str,
    at: PauseAt,
    change: &'a dyn Fn(&Path),
    /// `git status --porcelain --untracked-files=all` in the kept checkout, `None` when the
    /// undo removes the folder.
    kept_status: Option<&'a str>,
}

/// Work written by another process between creation and the undo is kept, at every step of
/// the undo: a file written before or after the status read, or after Git removed the files
/// it checked out, keeps the folder with that file and every file Git checked out. A changed
/// tracked file is never removed. A moved branch, or one another worktree checked out, keeps
/// the branch and that worktree.
fn discard_preserves_concurrent_work(f: &RemovalFixture, reviewed: &Value) {
    let root = f.root.clone();
    let exclude = root.join(".git/info/exclude");
    let excluded = std::fs::read(&exclude).ok();
    let ignore = |checkout: &Path| {
        std::fs::write(&exclude, "notes.txt\n").unwrap();
        std::fs::write(checkout.join("notes.txt"), "independent\n").unwrap();
    };
    let untracked = |checkout: &Path| {
        std::fs::write(checkout.join("notes.txt"), "independent\n").unwrap();
    };
    let elsewhere = f.scratch.0.join("elsewhere-in-use");
    let cases = [
        DiscardCase {
            name: "other-untracked",
            at: PauseAt::CheckoutDiscard,
            change: &untracked,
            kept_status: Some("?? notes.txt\n"),
        },
        DiscardCase {
            name: "other-ignored",
            at: PauseAt::DiscardStatus,
            change: &ignore,
            kept_status: Some(""),
        },
        // After the status read: only the removal itself can keep this file.
        DiscardCase {
            name: "other-ignored-late",
            at: PauseAt::CheckoutDiscard,
            change: &ignore,
            kept_status: Some(""),
        },
        // After Git removed the files it checked out, before the folder is removed.
        DiscardCase {
            name: "other-ignored-release",
            at: PauseAt::CheckoutRelease,
            change: &ignore,
            kept_status: Some(""),
        },
        DiscardCase {
            name: "other-tracked",
            at: PauseAt::CheckoutDiscard,
            change: &|checkout: &Path| {
                std::fs::write(checkout.join("tracked.txt"), "mine").unwrap();
            },
            kept_status: Some(" M tracked.txt\n"),
        },
        DiscardCase {
            name: "other-moved",
            at: PauseAt::BranchDiscard,
            change: &|_: &Path| {
                run_test_git(&root, &["branch", "-f", "task/other-moved", "HEAD~1"]);
            },
            kept_status: None,
        },
        // Another worktree checks the branch out at the start commit once the folder is gone.
        DiscardCase {
            name: "other-in-use",
            at: PauseAt::BranchDiscard,
            change: &|_: &Path| {
                run_test_git(
                    &root,
                    &[
                        "worktree",
                        "add",
                        elsewhere.to_str().unwrap(),
                        "task/other-in-use",
                    ],
                );
            },
            kept_status: None,
        },
    ];
    for case in cases {
        let error = paused_discard(f, reviewed, &case);
        let name = case.name;
        let checkout = f.scratch.0.join(format!("notes-task-{name}"));
        assert!(error.contains("Inspect the"), "{name}: {error}");
        if let Some(status) = case.kept_status {
            assert_kept(&checkout, name, status);
        } else {
            assert!(!checkout.exists(), "{name}");
        }
        std::fs::write(&exclude, excluded.as_deref().unwrap_or_default()).unwrap();
    }
    // The worktree that checked the branch out during the undo is intact and still on it.
    let start = run_test_git(&root, &["rev-parse", "HEAD"]);
    assert_eq!(run_test_git(&elsewhere, &["rev-parse", "HEAD"]), start);
    assert_eq!(
        run_test_git(&elsewhere, &["symbolic-ref", "HEAD"]),
        b"refs/heads/task/other-in-use\n"
    );
    assert_eq!(run_test_git(&elsewhere, &["status", "--porcelain"]), b"");
    run_test_git(&root, &["worktree", "remove", elsewhere.to_str().unwrap()]);
    match excluded {
        Some(bytes) => std::fs::write(&exclude, bytes).unwrap(),
        None => std::fs::remove_file(&exclude).unwrap(),
    }
}

/// The kept checkout: still on its branch, with the other writer's file and every file Git
/// checked out, and `status` from `git status --porcelain --untracked-files=all`.
fn assert_kept(checkout: &Path, name: &str, status: &str) {
    assert!(checkout.is_dir(), "{name}: the folder is kept");
    assert_eq!(
        run_test_git(
            checkout,
            &["status", "--porcelain", "--untracked-files=all"]
        ),
        status.as_bytes(),
        "{name}"
    );
    if name == "other-tracked" {
        assert_eq!(
            std::fs::read(checkout.join("tracked.txt")).unwrap(),
            b"mine"
        );
    } else {
        assert_eq!(
            std::fs::read(checkout.join("notes.txt")).unwrap(),
            b"independent\n",
            "{name}"
        );
        assert_eq!(
            std::fs::read(checkout.join("tracked.txt")).unwrap(),
            b"base"
        );
        assert!(checkout.join(".gitignore").is_file(), "{name}");
    }
    assert_eq!(
        run_test_git(checkout, &["symbolic-ref", "HEAD"]),
        format!("refs/heads/task/{name}\n").as_bytes()
    );
}

/// Create the checkout for `case`, pause its undo at `case.at`, apply `case.change`, and
/// return the creation's error. The branch must name what it named at the pause.
fn paused_discard(f: &RemovalFixture, reviewed: &Value, case: &DiscardCase<'_>) -> String {
    use super::{Gate, LocalHost, Notify, PausedGit, ProjectId, window};
    use std::{sync::Arc, time::Duration};

    let gate = Arc::new(Gate {
        at: case.at,
        entered: Notify::new(),
        release: Notify::new(),
        diffs: std::sync::atomic::AtomicUsize::default(),
    });
    let local = Arc::new(LocalHost::new());
    let projects = tauri::async_runtime::block_on(window(
        &f.scratch.0.join("config"),
        local.clone(),
        Arc::new(PausedGit {
            local,
            gate: gate.clone(),
        }),
    ));
    let id = ProjectId::parse(f.project["id"].as_str().unwrap()).unwrap();
    let expected = f.project["path"].as_str().unwrap();
    let source = reviewed[0].as_str().unwrap();
    let name = case.name;
    let create = projects.create_reviewed_without_setup(&id, expected, name, None, source);
    tokio::pin!(create);
    tauri::async_runtime::block_on(async {
        tokio::select! {
            result = &mut create => panic!("{name}: creation ended before its undo: {result:?}"),
            reached = tokio::time::timeout(Duration::from_secs(30), gate.entered.notified()) => reached.unwrap(),
        }
    });
    let checkout = f.scratch.0.join(format!("notes-task-{name}"));
    (case.change)(&checkout);
    let reference = format!("refs/heads/task/{name}");
    let changed = run_test_git(&f.root, &["rev-parse", &reference]);
    gate.release.notify_one();
    let error = tauri::async_runtime::block_on(create)
        .unwrap_err()
        .to_string();
    assert_eq!(
        run_test_git(&f.root, &["rev-parse", &reference]),
        changed,
        "{name}: the branch stays"
    );
    error
}

fn configure_branch_origins(root: &Path, source: &str, other: &str) -> std::path::PathBuf {
    let remote_file = root.join(".git/issue-source");
    run_test_git(root, &["config", "--local", "include.path", "issue-source"]);
    run_test_git(
        root,
        &[
            "config",
            "--file",
            remote_file.to_str().unwrap(),
            "remote.origin.url",
            source,
        ],
    );
    // These task branches read a different fetch URL from the same repository configuration.
    run_test_git(
        root,
        &[
            "config",
            "--local",
            "includeIf.onbranch:task/other-*.path",
            "other-cwd",
        ],
    );
    run_test_git(
        root,
        &[
            "config",
            "--file",
            ".git/other-cwd",
            &format!("url.{other}.insteadOf"),
            source,
        ],
    );
    remote_file
}

fn check_setup_origin_outcome(f: &RemovalFixture, reviewed: &Value, other: &str) {
    let result = call(&f.app, "project_create_worktree_with_setup",
        json!({"id":f.project["id"],"expectedPath":f.project["path"],"name":"change-origin","reviewed":reviewed})).unwrap();
    let checkout = f.scratch.0.join("notes-task-change-origin");
    assert_eq!(result[0]["path"], json!(checkout));
    assert!(
        result[1].as_str().is_some_and(|s| s.contains("changed")),
        "{result}"
    );
    assert_eq!(
        run_test_git(&checkout, &["remote", "get-url", "origin"]),
        format!("{other}\n").as_bytes()
    );
    assert_eq!(
        run_test_git(&f.root, &["remote", "get-url", "origin"]),
        format!("{other}\n").as_bytes()
    );
    assert_eq!(std::fs::read(checkout.join("setup-ran")).unwrap(), b"ran\n");
    assert!(!f.root.join("setup-ran").exists());
}
