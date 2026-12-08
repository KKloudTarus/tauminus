// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use serde_json::{Value, json};

use super::{app, call};

#[test]
fn saved_project_and_ipc_replies_exclude_vault_credentials() {
    const MASTER: &str = "fixture-project-master-228";
    const PASSWORD: &str = "fixture-project-identity-password-228";
    const NAME: &str = "Fixture workbench";

    let (app, dir) = app("project-vault-canary");
    call(&app, "vault_create", json!({"password": MASTER})).unwrap();
    let identity = call(
        &app,
        "identity_save",
        json!({"identity":{"name":"Project fixture identity","password":PASSWORD}}),
    )
    .unwrap();
    assert!(identity.is_string());
    let identities = call(&app, "identities_list", json!({})).unwrap();
    assert_eq!(identities[0]["id"], identity);
    assert_eq!(identities[0]["hasPassword"], true);

    let folder = dir.0.join("home").join("work");
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.to_str().unwrap();
    let added = call(
        &app,
        "project_add",
        json!({"input":{"host":null,"path":path,"name":NAME}}),
    )
    .unwrap();
    let id = added["added"]["id"].as_str().unwrap();
    assert_eq!(added["added"]["name"], NAME);
    assert_eq!(added["added"]["path"].as_str(), Some(path));

    let file = std::fs::read_to_string(dir.0.join("config/projects.json")).unwrap();
    let document: Value = serde_json::from_str(&file).unwrap();
    let listed = call(&app, "projects_list", json!({})).unwrap();
    for rows in [&document["local"], &listed] {
        let project = rows
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == id)
            .unwrap();
        assert_eq!(project["name"], NAME);
        assert_eq!(project["path"].as_str(), Some(path));
    }

    for (receiver, text) in [
        ("projects.json", file),
        ("project_add", added.to_string()),
        ("projects_list", listed.to_string()),
    ] {
        for marker in [MASTER, PASSWORD] {
            assert!(
                !text.contains(marker),
                "vault credential appeared in {receiver}"
            );
        }
    }
}
