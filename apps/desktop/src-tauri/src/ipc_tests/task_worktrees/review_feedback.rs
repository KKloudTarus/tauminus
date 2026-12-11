// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::os::unix::fs::PermissionsExt as _;
use std::process::Command;

use super::{RemovalFixture, call, init_test_git, run_test_git};
use serde_json::{Value, json};

/// Give only this test's subprocess a fixture gh; other parallel tests keep their own PATH.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "a synchronous test, with no async runtime to block"
)]
fn task_feedback_verifies_checkout_project_and_pull_request_head() {
    const FIXTURE: &str = "TAUMINUS_REVIEW_FEEDBACK_FIXTURE";
    let Some(folder) = std::env::var_os(FIXTURE) else {
        let temp = tempfile::tempdir().unwrap();
        let script = temp.path().join("gh");
        std::fs::write(
            &script,
            r#"#!/bin/sh
set -eu
test "$1" = api && test "$2" = --hostname && test "$3" = github.com && test "$4" = graphql
test "$7" = -f && test "$8" = owner=up && test "${10}" = name=notes && test "${12}" = number=41
printf 'read\n' >> "$TAUMINUS_REVIEW_FEEDBACK_FIXTURE/calls"
cat "$TAUMINUS_REVIEW_FEEDBACK_FIXTURE/reply"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = std::env::join_paths(
            std::iter::once(temp.path().to_owned())
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let name = "ipc_tests::task_worktrees::review_feedback::task_feedback_verifies_checkout_project_and_pull_request_head";
        let out = Command::new(std::env::current_exe().unwrap())
            .args([name, "--exact", "--nocapture"])
            .env(FIXTURE, temp.path())
            .env("PATH", path)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains(&format!("test {name} ... ok")),
            "{stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        return;
    };
    let directory = std::path::PathBuf::from(folder);
    let fixture = RemovalFixture::new("github-review-feedback");
    run_test_git(
        &fixture.root,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/Fork/notes.git",
        ],
    );
    let task = std::path::Path::new(fixture.tree["path"].as_str().unwrap());
    let head = String::from_utf8(run_test_git(task, &["rev-parse", "HEAD"]))
        .unwrap()
        .trim()
        .to_owned();
    let selection = json!({"projectId":fixture.project["id"],"projectPath":fixture.project["path"],"path":fixture.tree["path"],"branch":fixture.tree["branch"],"identity":fixture.tree["identity"]});
    let read = |selection: &Value| {
        call(
            &fixture.app,
            "project_task_review_feedback",
            json!({"selection":selection,"head":head,"pr":"https://github.com/Up/notes/pull/41"}),
        )
    };
    let page = |nodes: Value| json!({"nodes":nodes,"pageInfo":{"more":false}});
    let mut response = json!({"data":{"repository":{"pullRequest":{
        "number":41,"headRefName":"task/review","headRefOid":head,
        "headRepository":{"nameWithOwner":"Fork/notes"},"baseRepository":{"nameWithOwner":"Up/notes"},
        "commits":{"nodes":[{"commit":{"oid":head,"statusCheckRollup":{"contexts":page(json!([{"__typename":"CheckRun","name":"lint","conclusion":"FAILURE"}]))}}}]},
        "reviewThreads":page(json!([])),"reviews":page(json!([{"body":"Review this branch.","state":"COMMENTED"}]))
    }}}});
    let reply = directory.join("reply");
    std::fs::write(&reply, serde_json::to_vec(&response).unwrap()).unwrap();
    let feedback = read(&selection).unwrap();
    assert!(feedback.as_str().unwrap().contains("Check lint (FAILURE)"));
    assert!(feedback.as_str().unwrap().contains("Review this branch."));
    response["data"]["repository"]["pullRequest"]["headRefOid"] = json!("replacement");
    std::fs::write(&reply, serde_json::to_vec(&response).unwrap()).unwrap();
    assert!(read(&selection).is_err());
    run_test_git(
        task,
        &["commit", "--allow-empty", "-m", "Advance task HEAD"],
    );
    assert!(read(&selection).is_err());
    let replacement = fixture.scratch.0.join("new-root");
    init_test_git(&replacement);
    call(
        &fixture.app,
        "project_set_path",
        json!({"id":fixture.project["id"],"path":replacement}),
    )
    .unwrap();
    assert!(read(&selection).is_err());
    assert_eq!(
        std::fs::read_to_string(directory.join("calls")).unwrap(),
        "read\nread\n"
    );
}
