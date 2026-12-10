// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use tauminus_domain::settings::{Registry, Scope, SyncPolicy};

use super::*;
use crate::settings::{MemorySettingsStore, SettingsBook};
use crate::state::MemoryStateStore;
use crate::vault::IdentityInput;
use crate::vault::tests::{secret, vault};

pub(crate) const TOKEN: &str = "ghp_fixtureForgeToken0123456789";
pub(crate) const OTHER_TOKEN: &str = "ghp_fixtureOtherProjectToken42";

pub(crate) fn api() -> ProjectId {
    ProjectId::parse("api").unwrap()
}

pub(crate) struct Rig {
    pub(crate) state: Arc<MemoryStateStore>,
    pub(crate) vault: Arc<Vault>,
    pub(crate) settings: Arc<SettingsBook>,
    pub(crate) credentials: Arc<VaultForgeCredentials>,
}

/// A vault holding one record whose password is `password`, chosen for
/// both services.
pub(crate) async fn rig(password: &str) -> (Rig, String) {
    let (_, vault) = vault();
    vault.create(secret("fixture master 1")).await.unwrap();
    let id = vault
        .save_identity(IdentityInput {
            name: "GitHub bot".into(),
            password: Some(secret(password)),
            ..IdentityInput::default()
        })
        .await
        .unwrap();
    let state = Arc::new(MemoryStateStore::new());
    let settings = Arc::new(
        SettingsBook::open(
            Registry::builtin(),
            Arc::new(MemorySettingsStore::new()),
            Arc::clone(&state) as Arc<dyn StateStore>,
        )
        .await
        .unwrap(),
    );
    for service in [ForgeService::Github, ForgeService::Linear] {
        settings
            .write(&Scope::App, service.setting(), Value::Text(id.clone()))
            .await
            .unwrap();
    }
    let credentials = Arc::new(VaultForgeCredentials::new(
        Arc::clone(&settings),
        Arc::clone(&vault),
        Some(Arc::clone(&state) as Arc<dyn StateStore>),
    ));
    (
        Rig {
            state,
            vault,
            settings,
            credentials,
        },
        id,
    )
}

#[tokio::test]
async fn no_record_chosen_leaves_the_cli_to_its_own_sign_in() {
    let (rig, _) = rig(TOKEN).await;
    rig.settings
        .write(
            &Scope::App,
            ForgeService::Github.setting(),
            Value::Text(String::new()),
        )
        .await
        .unwrap();
    assert!(
        rig.credentials
            .token(ForgeService::Github, &api())
            .await
            .unwrap()
            .is_none()
    );
    // Locking the vault changes nothing when no record is chosen.
    rig.vault.lock().await;
    assert!(
        rig.credentials
            .token(ForgeService::Github, &api())
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn the_chosen_record_gives_its_password_and_never_prints_it() {
    let (rig, id) = rig(TOKEN).await;
    assert_eq!(rig.credentials.chosen(ForgeService::Linear), Some(id));
    for service in [ForgeService::Github, ForgeService::Linear] {
        let token = rig
            .credentials
            .token(service, &api())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(token.expose(), TOKEN);
        assert!(!format!("{token:?}").contains(TOKEN));
    }
}

#[tokio::test]
async fn a_locked_vault_asks_for_an_unlock() {
    let (rig, _) = rig(TOKEN).await;
    rig.vault.lock().await;
    let error = rig
        .credentials
        .token(ForgeService::Linear, &api())
        .await
        .unwrap_err();
    assert_eq!(error, ForgeCredentialError::Locked(ForgeService::Linear));
    assert!(error.to_string().starts_with("Unlock the vault"));
}

#[tokio::test]
async fn a_deleted_or_empty_record_is_missing() {
    let (rig, id) = rig(TOKEN).await;
    rig.vault.delete_identity(id).await.unwrap();
    assert_eq!(
        rig.credentials
            .token(ForgeService::Github, &api())
            .await
            .unwrap_err(),
        ForgeCredentialError::Missing(ForgeService::Github)
    );
    let empty = rig
        .vault
        .save_identity(IdentityInput {
            name: "No secret".into(),
            ..IdentityInput::default()
        })
        .await
        .unwrap();
    rig.settings
        .write(
            &Scope::App,
            ForgeService::Github.setting(),
            Value::Text(empty),
        )
        .await
        .unwrap();
    assert_eq!(
        rig.credentials
            .token(ForgeService::Github, &api())
            .await
            .unwrap_err(),
        ForgeCredentialError::Missing(ForgeService::Github)
    );
}

#[tokio::test]
async fn a_secret_that_is_not_one_word_is_refused_without_repeating_it() {
    let quoted = "fixture-secret \"two words\"";
    let (rig, _) = rig(quoted).await;
    let error = rig
        .credentials
        .token(ForgeService::Github, &api())
        .await
        .unwrap_err();
    assert_eq!(error, ForgeCredentialError::NotToken(ForgeService::Github));
    assert!(!error.to_string().contains("fixture-secret"));
    assert!(!format!("{error:?}").contains("fixture-secret"));
}

#[test]
fn the_choice_is_a_device_setting_that_never_syncs() {
    let registry = Registry::builtin();
    for service in [ForgeService::Github, ForgeService::Linear] {
        let def = registry.get(service.setting()).unwrap();
        assert!(def.device, "{}", def.id);
        assert!(!def.host, "{}", def.id);
        assert_eq!(def.sync, SyncPolicy::Local, "{}", def.id);
    }
}

/// A second record, for a project's own choice.
pub(crate) async fn other_record(rig: &Rig) -> String {
    rig.vault
        .save_identity(IdentityInput {
            name: "Other bot".into(),
            password: Some(secret(OTHER_TOKEN)),
            ..IdentityInput::default()
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn a_project_choice_wins_over_the_device_and_goes_back_to_it() {
    let (rig, device) = rig(TOKEN).await;
    let other = other_record(&rig).await;
    let web = ProjectId::parse("web").unwrap();
    let choice = rig
        .credentials
        .set_choice(ForgeService::Github, &web, Some(&other))
        .await
        .unwrap();
    assert_eq!(
        choice,
        ForgeChoice {
            project: Some(other.clone()),
            device: Some(device.clone())
        }
    );
    let token = |project: ProjectId| {
        let credentials = Arc::clone(&rig.credentials);
        async move {
            credentials
                .token(ForgeService::Github, &project)
                .await
                .unwrap()
                .unwrap()
                .expose()
                .to_owned()
        }
    };
    assert_eq!(token(web.clone()).await, OTHER_TOKEN);
    assert_eq!(
        token(api()).await,
        TOKEN,
        "no override: the device's record"
    );
    // Linear keeps the device's record: a choice is per service.
    assert_eq!(
        rig.credentials
            .token(ForgeService::Linear, &web)
            .await
            .unwrap()
            .unwrap()
            .expose(),
        TOKEN
    );
    let back = rig
        .credentials
        .set_choice(ForgeService::Github, &web, None)
        .await
        .unwrap();
    assert_eq!(back.project, None);
    assert_eq!(token(web).await, TOKEN);
}

#[tokio::test]
async fn a_project_choice_is_a_device_row_the_settings_book_ignores() {
    let (rig, _) = rig(TOKEN).await;
    let other = other_record(&rig).await;
    rig.credentials
        .set_choice(ForgeService::Linear, &api(), Some(&other))
        .await
        .unwrap();
    let rows = rig.state.settings().await.unwrap();
    assert!(rows.contains(&("forge.project.linear.api".to_owned(), other.clone())));
    // The book reopens over the same state.db and lists no such setting.
    let book = SettingsBook::open(
        Registry::builtin(),
        Arc::new(MemorySettingsStore::new()),
        Arc::clone(&rig.state) as Arc<dyn StateStore>,
    )
    .await
    .unwrap();
    assert!(
        book.entries(None)
            .iter()
            .all(|entry| !entry.def.id.starts_with(PROJECT_ROW))
    );
    // A bad id is refused before anything is written.
    assert_eq!(
        rig.credentials
            .set_choice(ForgeService::Linear, &api(), Some("not an id!"))
            .await,
        Err(ForgeCredentialError::BadRecord)
    );
    rig.credentials.forget_project(&api()).await.unwrap();
    assert!(
        rig.state
            .settings()
            .await
            .unwrap()
            .iter()
            .all(|(id, _)| !id.starts_with(PROJECT_ROW))
    );
}

#[tokio::test]
async fn a_locked_vault_asks_for_an_unlock_for_a_project_choice_too() {
    let (rig, _) = rig(TOKEN).await;
    let other = other_record(&rig).await;
    rig.credentials
        .set_choice(ForgeService::Github, &api(), Some(&other))
        .await
        .unwrap();
    rig.vault.lock().await;
    assert_eq!(
        rig.credentials
            .token(ForgeService::Github, &api())
            .await
            .unwrap_err(),
        ForgeCredentialError::Locked(ForgeService::Github)
    );
}
