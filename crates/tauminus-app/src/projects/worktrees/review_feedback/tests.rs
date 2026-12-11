// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;
use serde_json::{Value, json};

fn page(nodes: &Value) -> Value {
    json!({"nodes": nodes, "pageInfo": {"more": false}})
}

fn reply() -> Value {
    json!({"data":{"repository":{"pullRequest":{
        "number": 41, "headRefName":"task/notes", "headRefOid":"abc",
        "headRepository":{"nameWithOwner":"Fork/notes"}, "baseRepository":{"nameWithOwner":"Up/notes"},
        "reviews":page(&json!([{"state":"CHANGES_REQUESTED","body":"Revisit the error path"}])),
        "reviewThreads":page(&json!([
            {"isResolved":false,"isOutdated":false,"comments":page(&json!([{"path":"src/a.rs","line":12,"body":"Handle the missing file"}]))},
            {"isResolved":true,"isOutdated":false,"comments":page(&json!([{"path":"old","line":1,"body":"already done"}]))}
        ])),
        "commits":{"nodes":[{"commit":{"oid":"abc","statusCheckRollup":{"contexts":page(&json!([
            {"__typename":"CheckRun","name":"lint","conclusion":"FAILURE"},
            {"__typename":"CheckRun","name":"build","conclusion":"SUCCESS"},
            {"__typename":"StatusContext","context":"legacy","state":"ERROR"}
        ]))}}}]}
    }}}})
}

fn source() -> ReviewSource {
    ReviewSource {
        origin: "fork/notes".into(),
        branch: "task/notes".into(),
        head: "abc".into(),
    }
}

#[test]
fn review_feedback_includes_failed_checks_and_current_review_comments() {
    let text = source()
        .format("up/notes", 41, &serde_json::to_vec(&reply()).unwrap())
        .unwrap();
    assert!(text.contains("https://github.com/up/notes/pull/41"));
    for expected in [
        "lint (FAILURE)",
        "legacy (ERROR)",
        "Revisit the error path",
        "src/a.rs:12",
        "Handle the missing file",
    ] {
        assert!(text.contains(expected), "{text}");
    }
    assert!(!text.contains("build"));
    assert!(!text.contains("already done"));
}

#[test]
fn review_feedback_rejects_another_pull_request_repository_branch_or_head() {
    for (field, value) in [
        ("/number", json!(42)),
        ("/headRefName", json!("task/other")),
        ("/headRefOid", json!("new")),
        ("/headRepository/nameWithOwner", json!("other/notes")),
        ("/baseRepository/nameWithOwner", json!("other/notes")),
        ("/commits/nodes/0/commit/oid", json!("new")),
    ] {
        let mut data = reply();
        *data
            .pointer_mut(&format!("/data/repository/pullRequest{field}"))
            .unwrap() = value;
        assert!(
            matches!(
                source().format("up/notes", 41, &serde_json::to_vec(&data).unwrap()),
                Err(TaskWorktreeError::ReviewChanged)
            ),
            "{field}"
        );
    }
}
