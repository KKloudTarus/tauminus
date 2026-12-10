// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use tauminus_domain::settings::{Registry, Scope, SyncPolicy};

use super::*;
use crate::settings::{MemorySettingsStore, SettingsBook};
use crate::state::MemoryStateStore;
use crate::vault::IdentityInput;
use crate::vault::tests::{secret, vault};

pub(crate) const TOKEN: &str = "ghp_fixtureForgeToken0123456789";

pub(crate) struct Rig {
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
    let settings = Arc::new(
        SettingsBook::open(
            Registry::builtin(),
            Arc::new(MemorySettingsStore::new()),
            Arc::new(MemoryStateStore::new()),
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
    ));
    (
        Rig {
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
            .token(ForgeService::Github)
            .await
            .unwrap()
            .is_none()
    );
    // Locking the vault changes nothing when no record is chosen.
    rig.vault.lock().await;
    assert!(
        rig.credentials
            .token(ForgeService::Github)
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
        let token = rig.credentials.token(service).await.unwrap().unwrap();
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
        .token(ForgeService::Linear)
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
            .token(ForgeService::Github)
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
            .token(ForgeService::Github)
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
        .token(ForgeService::Github)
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
