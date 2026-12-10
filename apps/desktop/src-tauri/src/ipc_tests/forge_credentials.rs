// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The issue readers signed in with a vault record (spec 29-R1), through
//! the commands the view calls and a stand-in `linear` CLI on `PATH`. The
//! parent process checks that the token reached no reply and no output.

use serde_json::json;

use super::{SecretFlowCanaries, app, call, init_test_git, run_test_git};

const TOKEN: &str = "lin_api_fixture29r1Token";
const PROJECT: &str = "6622a0fa-7fc7-432a-9f73-e4f0a08c6365";
const TOOL_DIR: &str = "TAUMINUS_TEST_FORGE_TOOL_DIR";

/// Records `vault` when the CLI got the token in `LINEAR_API_KEY`, `cli`
/// when it got none, and `leak` when an argument carried it.
const LINEAR: &str = r#"#!/bin/sh
set -eu
dir="$TAUMINUS_TEST_FORGE_TOOL_DIR"
for arg in "$@"; do
  case "$arg" in *lin_api_fixture29r1Token*) echo argv >> "$dir/leak" ;; esac
done
if test "${LINEAR_API_KEY:-}" = lin_api_fixture29r1Token; then
  echo vault >> "$dir/calls"
elif test -z "${LINEAR_API_KEY:-}"; then
  echo cli >> "$dir/calls"
else
  echo other >> "$dir/calls"
fi
cat "$dir/response"
"#;

#[test]
fn linear_issues_use_the_chosen_vault_record_and_a_locked_vault_runs_nothing() {
    use std::os::unix::fs::PermissionsExt as _;
    use tauri::Manager as _;

    const MASTER: &str = "fixture-29r1-master";
    let canaries = SecretFlowCanaries(vec![MASTER, TOKEN]);
    if canaries.checked_child_with(
        linear_issues_use_the_chosen_vault_record_and_a_locked_vault_runs_nothing,
        |command| {
            let bin = tempfile::tempdir().unwrap();
            let tool = bin.path().join("linear");
            std::fs::write(&tool, LINEAR).unwrap();
            std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o700)).unwrap();
            let mut paths = vec![bin.path().to_owned()];
            paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
            command
                .env("PATH", std::env::join_paths(paths).unwrap())
                .env(TOOL_DIR, bin.path())
                .env_remove("LINEAR_API_KEY");
            bin
        },
    ) {
        return;
    }
    let tools = std::path::PathBuf::from(std::env::var_os(TOOL_DIR).unwrap());
    let calls = || {
        std::fs::read_to_string(tools.join("calls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let (app, scratch) = app("forge-linear-vault-record");
    app.manage(canaries);
    let project = linear_project(&app, &scratch.0, &tools);
    let list = || {
        call(
            &app,
            "project_linear_issues",
            json!({"id":project["id"],"expectedPath":project["path"],"expectedProject":null,"after":null}),
        )
    };
    let choose = |record: &serde_json::Value| {
        call(
            &app,
            "settings_set",
            json!({"id": "forge.linearCredential", "value": {"text": record}}),
        )
        .unwrap();
    };
    let page = json!([
        PROJECT,
        [["https://linear.app/octo/issue/ENG-9", "Private fix"]],
        null
    ]);

    // No record chosen: the CLI's own sign-in, as before.
    assert_eq!(list().unwrap(), page);
    assert_eq!(calls(), ["cli"]);

    // A private project whose only credential is in the vault.
    call(&app, "vault_create", json!({"password": MASTER})).unwrap();
    let record = call(
        &app,
        "identity_save",
        json!({"identity": {"name": "Linear bot", "password": TOKEN}}),
    )
    .unwrap();
    choose(&record);
    assert_eq!(list().unwrap(), page);
    assert_eq!(calls(), ["cli", "vault"]);

    // Locked: the view is told to unlock, and the CLI never runs.
    call(&app, "vault_lock", json!({})).unwrap();
    let locked = list().unwrap_err();
    assert_eq!(locked["code"], "vault_locked", "{locked}");
    assert_eq!(calls(), ["cli", "vault"]);
    call(&app, "vault_unlock", json!({"password": MASTER})).unwrap();
    assert_eq!(list().unwrap(), page);
    assert_eq!(calls(), ["cli", "vault", "vault"]);

    // Clearing the choice goes back to the CLI's sign-in.
    choose(&json!(""));
    call(&app, "vault_lock", json!({})).unwrap();
    assert_eq!(list().unwrap(), page);
    assert_eq!(calls(), ["cli", "vault", "vault", "cli"]);
    assert!(
        !tools.join("leak").exists(),
        "the token reached an argument"
    );

    // The choice is a device setting: listed with no secret in it.
    let settings = call(&app, "settings_list", json!({})).unwrap();
    let chosen = settings
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "forge.linearCredential")
        .unwrap();
    assert_eq!(chosen["device"], true, "{chosen}");
}

/// A committed repository configured for one Linear project, added as a
/// project, and the CLI's canned reply.
fn linear_project(
    app: &tauri::App<tauri::test::MockRuntime>,
    scratch: &std::path::Path,
    tools: &std::path::Path,
) -> serde_json::Value {
    let root = scratch.join("notes");
    init_test_git(&root);
    std::fs::write(root.join("tracked.txt"), b"base").unwrap();
    run_test_git(&root, &["add", "tracked.txt"]);
    run_test_git(&root, &["commit", "-m", "fixture"]);
    run_test_git(
        &root,
        &["config", "--local", "tauminus.linearProject", PROJECT],
    );
    let project =
        call(app, "project_add", json!({"input":{"path":root}})).unwrap()["added"].clone();
    std::fs::write(
        tools.join("response"),
        json!({"data":{"project":{"id":PROJECT,"issues":{
            "nodes":[{"identifier":"ENG-9","title":"Private fix",
                "url":"https://linear.app/octo/issue/ENG-9/private-fix","state":{"type":"started"}}],
            "pageInfo":{"hasNextPage":false,"endCursor":null}}}}})
        .to_string(),
    )
    .unwrap();
    project
}

const DEVICE_TOKEN: &str = "ghp_fixture29r1DeviceToken";
const PROJECT_TOKEN: &str = "ghp_fixture29r1ProjectToken";

/// Records which token `gh` got in `GH_TOKEN`, and `leak` when an argument
/// carried one.
const GH: &str = r#"#!/bin/sh
set -eu
dir="$TAUMINUS_TEST_FORGE_TOOL_DIR"
for arg in "$@"; do
  case "$arg" in *ghp_fixture29r1*) echo argv >> "$dir/leak" ;; esac
done
test "$1" = api && test "$2" = --hostname && test "$3" = github.com
test "$6" = 'repos/octo/notes/issues?state=open&per_page=50&page=1'
case "${GH_TOKEN:-}" in
  ghp_fixture29r1DeviceToken) echo device >> "$dir/calls" ;;
  ghp_fixture29r1ProjectToken) echo project >> "$dir/calls" ;;
  '') echo cli >> "$dir/calls" ;;
  *) echo other >> "$dir/calls" ;;
esac
printf '%s\n' '[{"number":71,"title":"Private issue","pr":false}]'
"#;

#[test]
fn github_issues_use_the_project_then_device_record_and_a_locked_vault_runs_nothing() {
    use tauri::Manager as _;

    const MASTER: &str = "fixture-29r1-github-master";
    let canaries = SecretFlowCanaries(vec![MASTER, DEVICE_TOKEN, PROJECT_TOKEN]);
    if canaries.checked_child_with(
        github_issues_use_the_project_then_device_record_and_a_locked_vault_runs_nothing,
        gh_tools,
    ) {
        return;
    }
    let tools = std::path::PathBuf::from(std::env::var_os(TOOL_DIR).unwrap());
    let calls = || {
        std::fs::read_to_string(tools.join("calls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let (app, scratch) = app("forge-github-vault-record");
    app.manage(canaries);
    let project = github_project(&app, &scratch.0);
    // The page without its opaque source: the issues and whether more follow.
    let list = || {
        call(
            &app,
            "project_github_issues",
            json!({"id":project["id"],"expectedPath":project["path"],"page":1}),
        )
        .map(|reply| {
            assert!(reply[0].as_str().unwrap().starts_with("github:octo/notes:"));
            json!([reply[1], reply[2]])
        })
    };
    let page = json!([
        [["https://github.com/octo/notes/issues/71", "Private issue"]],
        false
    ]);
    let choose_for_project = |record: serde_json::Value| {
        call(
            &app,
            "project_forge_credential_set",
            json!({"id": project["id"], "service": "github", "credentialRecord": record}),
        )
        .unwrap()
    };

    // Nothing chosen: the CLI's own sign-in.
    assert_eq!(list().unwrap(), page);
    assert_eq!(calls(), ["cli"]);

    call(&app, "vault_create", json!({"password": MASTER})).unwrap();
    let save = |name: &str, token: &str| {
        call(
            &app,
            "identity_save",
            json!({"identity": {"name": name, "password": token}}),
        )
        .unwrap()
    };
    let device = save("Device bot", DEVICE_TOKEN);
    let own = save("Project bot", PROJECT_TOKEN);
    call(
        &app,
        "settings_set",
        json!({"id": "forge.githubCredential", "value": {"text": device}}),
    )
    .unwrap();
    assert_eq!(list().unwrap(), page);
    assert_eq!(calls(), ["cli", "device"]);

    // The project's own record wins over the device's.
    assert_eq!(
        choose_for_project(own.clone()),
        json!({"credentialRecord": own, "deviceCredentialRecord": device})
    );
    assert_eq!(list().unwrap(), page);
    assert_eq!(calls(), ["cli", "device", "project"]);

    // Locked: the view is told to unlock, and gh never runs.
    call(&app, "vault_lock", json!({})).unwrap();
    let locked = list().unwrap_err();
    assert_eq!(locked["code"], "vault_locked", "{locked}");
    assert_eq!(calls(), ["cli", "device", "project"]);
    call(&app, "vault_unlock", json!({"password": MASTER})).unwrap();

    // Use the default for this device again.
    assert_eq!(
        choose_for_project(serde_json::Value::Null),
        json!({"credentialRecord": null, "deviceCredentialRecord": device})
    );
    assert_eq!(list().unwrap(), page);
    assert_eq!(calls(), ["cli", "device", "project", "device"]);
    assert!(!tools.join("leak").exists(), "a token reached an argument");

    // A project that does not exist takes no choice.
    let missing = call(
        &app,
        "project_forge_credential_set",
        json!({"id": "no-such-project", "service": "github", "credentialRecord": own}),
    )
    .unwrap_err();
    assert_eq!(missing["code"], "not_found", "{missing}");
}

/// The child's `PATH` with the stand-in `gh` first, an empty Git config, and
/// no inherited GitHub token.
fn gh_tools(command: &mut std::process::Command) -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt as _;
    let bin = tempfile::tempdir().unwrap();
    let tool = bin.path().join("gh");
    std::fs::write(&tool, GH).unwrap();
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o700)).unwrap();
    let config = bin.path().join("gitconfig");
    std::fs::write(&config, "").unwrap();
    let mut paths = vec![bin.path().to_owned()];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    command
        .env("PATH", std::env::join_paths(paths).unwrap())
        .env(TOOL_DIR, bin.path())
        .env("HOME", bin.path())
        .env("XDG_CONFIG_HOME", bin.path())
        .env("GIT_CONFIG_GLOBAL", &config)
        .env_remove("GH_TOKEN")
        .env_remove("GITHUB_TOKEN");
    bin
}

/// A committed repository whose origin is github.com/octo/notes, added as a
/// project.
fn github_project(
    app: &tauri::App<tauri::test::MockRuntime>,
    scratch: &std::path::Path,
) -> serde_json::Value {
    let root = scratch.join("notes");
    init_test_git(&root);
    std::fs::write(root.join("tracked.txt"), b"base").unwrap();
    run_test_git(&root, &["add", "tracked.txt"]);
    run_test_git(&root, &["commit", "-m", "fixture"]);
    run_test_git(
        &root,
        &["remote", "add", "origin", "https://github.com/octo/notes"],
    );
    call(app, "project_add", json!({"input":{"path":root}})).unwrap()["added"].clone()
}
