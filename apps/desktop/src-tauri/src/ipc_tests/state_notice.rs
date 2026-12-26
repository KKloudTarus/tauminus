// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What the window is told when `state.db` could not be used (ADR 0042).

use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use tauminus_store::state::SqliteStateStore;
use tauri::App;
use tauri::test::MockRuntime;

use super::{Scratch, app_with_config, call};

const DAMAGED: &str = "this is not a database, however long it is made to be";

fn config_of(scratch: &Scratch) -> PathBuf {
    scratch.0.join("config")
}

fn seed(dir: &Path, name: &str, text: &str) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join(name), text).unwrap();
}

fn notice(app: &App<MockRuntime>) -> Value {
    call(app, "state_notice", json!({})).unwrap()
}

#[test]
fn a_healthy_start_has_no_state_notice() {
    let (app, _scratch) = app_with_config("state-notice-none", |_| {});
    assert_eq!(notice(&app), Value::Null);
}

#[test]
fn a_damaged_state_file_is_reported_with_its_folder_until_it_is_dismissed() {
    let (app, scratch) = app_with_config("state-notice-damaged", |config| {
        seed(config, "state.db", DAMAGED);
    });
    let config = config_of(&scratch);

    let shown = notice(&app);
    assert_eq!(shown["kind"], "setAside", "{shown}");
    assert_eq!(shown["folder"], config.display().to_string());
    let kept = shown["files"][0].as_str().unwrap();
    assert_eq!(
        std::fs::read_to_string(config.join(kept)).unwrap(),
        DAMAGED,
        "the damaged file is kept as it was"
    );
    assert_eq!(notice(&app), shown, "reading it does not dismiss it");

    call(&app, "state_notice_dismiss", json!({})).unwrap();
    assert_eq!(notice(&app), Value::Null);
    assert!(
        !config.join("state.db.quarantine").exists(),
        "no later start reports it again"
    );
    assert!(config.join(kept).exists(), "dismissing deletes nothing");
}

#[test]
fn a_file_that_cannot_be_set_aside_says_why_and_starts_empty_only_when_asked() {
    let (app, scratch) = app_with_config("state-notice-refused", |config| {
        seed(config, "state.db", DAMAGED);
        // The record of an earlier move that cannot be read stops the open.
        seed(config, "state.db.quarantine", "not a record");
    });
    let config = config_of(&scratch);

    let shown = notice(&app);
    assert_eq!(shown["kind"], "unavailable", "{shown}");
    assert_eq!(shown["folder"], config.display().to_string());
    assert_eq!(shown["canStartEmpty"], true);
    assert!(
        shown["reason"]
            .as_str()
            .unwrap()
            .contains("could not be set aside"),
        "{shown}"
    );
    assert_eq!(
        std::fs::read_to_string(config.join("state.db")).unwrap(),
        DAMAGED,
        "nothing moves before the user chooses"
    );
    let refused = call(&app, "state_notice_dismiss", json!({})).unwrap_err();
    assert_eq!(refused["code"], "store_failed");

    call(&app, "state_start_empty", json!({})).unwrap();
    assert_eq!(notice(&app)["kind"], "restartNeeded");
    let preserved = || {
        std::fs::read_dir(&config)
            .unwrap()
            .filter_map(|entry| std::fs::read_to_string(entry.unwrap().path()).ok())
            .filter(|text| text == DAMAGED)
            .count()
    };
    assert_eq!(preserved(), 1, "the damaged file is kept");

    // A second click must not set the fresh file aside too.
    let files = std::fs::read_dir(&config).unwrap().count();
    call(&app, "state_start_empty", json!({})).unwrap();
    assert_eq!(std::fs::read_dir(&config).unwrap().count(), files);

    // The next start opens the empty file and says where the old one is.
    let next = SqliteStateStore::open(&config).unwrap();
    assert_ne!(next.notice.unwrap().files, Vec::<String>::new());
}

#[test]
fn a_state_file_that_is_only_in_use_is_not_offered_a_fresh_start() {
    let mut held = None;
    let (app, _scratch) = app_with_config("state-notice-in-use", |config| {
        held = Some(SqliteStateStore::open(config).unwrap());
    });

    let shown = notice(&app);
    assert_eq!(shown["kind"], "unavailable", "{shown}");
    assert_eq!(shown["canStartEmpty"], false);
    let refused = call(&app, "state_start_empty", json!({})).unwrap_err();
    assert_eq!(refused["code"], "not_allowed");
}

#[test]
fn a_working_state_file_is_never_replaced() {
    let (app, scratch) = app_with_config("state-notice-working", |_| {});
    let refused = call(&app, "state_start_empty", json!({})).unwrap_err();
    assert_eq!(refused["code"], "not_allowed");
    let moved = std::fs::read_dir(config_of(&scratch))
        .unwrap()
        .any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains("broken")
        });
    assert!(!moved);
}

#[cfg(windows)]
#[test]
fn a_locked_recovery_record_cannot_reset_a_healthy_workspace() {
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt;
    use tauminus_app::state::StateStore;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let mut held = None;
    let (app, scratch) = app_with_config("state-notice-locked-record", |config| {
        seed(config, "state.db", DAMAGED);
        let opened = SqliteStateStore::open(config).unwrap();
        runtime
            .block_on(opened.store.put_setting("theme".into(), "dark".into()))
            .unwrap();
        drop(opened);
        held = Some(
            OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(config.join("state.db.quarantine"))
                .unwrap(),
        );
    });

    let shown = notice(&app);
    assert_eq!(shown["kind"], "unavailable", "{shown}");
    assert_eq!(shown["canStartEmpty"], false, "{shown}");
    let refused = call(&app, "state_start_empty", json!({})).unwrap_err();
    assert_eq!(refused["code"], "not_allowed");

    drop(held);
    let reopened = SqliteStateStore::open(&config_of(&scratch)).unwrap();
    assert_eq!(
        runtime
            .block_on(reopened.store.setting("theme".into()))
            .unwrap(),
        Some("dark".into())
    );
    assert!(
        reopened.notice.is_some(),
        "the pending notice survives the lock"
    );
}

#[cfg(windows)]
#[test]
fn a_start_empty_choice_is_rechecked_when_the_record_becomes_unreadable() {
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt;
    use tauminus_app::state::StateStore;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let mut record = Vec::new();
    let (app, scratch) = app_with_config("state-notice-lock-after-launch", |config| {
        seed(config, "state.db", DAMAGED);
        let opened = SqliteStateStore::open(config).unwrap();
        runtime
            .block_on(opened.store.put_setting("theme".into(), "dark".into()))
            .unwrap();
        drop(opened);
        record = std::fs::read(config.join("state.db.quarantine")).unwrap();
        seed(config, "state.db.quarantine", "not a record");
    });
    let config = config_of(&scratch);
    assert_eq!(notice(&app)["canStartEmpty"], true);
    let names = || {
        let mut names: Vec<_> = std::fs::read_dir(&config)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort_unstable();
        names
    };
    let before = names();
    let held = OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(config.join("state.db.quarantine"))
        .unwrap();
    let refused = call(&app, "state_start_empty", json!({})).unwrap_err();
    assert_eq!(refused["code"], "store_failed");
    assert!(
        refused["message"].as_str().unwrap().contains("unavailable"),
        "{refused}"
    );
    assert_eq!(
        names(),
        before,
        "no archive is created for the unreadable record"
    );
    drop(held);
    std::fs::write(config.join("state.db.quarantine"), record).unwrap();
    let recovered = call(&app, "state_start_empty", json!({})).unwrap_err();
    assert_eq!(recovered["code"], "store_failed");
    assert!(
        recovered["message"]
            .as_str()
            .unwrap()
            .contains("can be opened again"),
        "{recovered}"
    );
    assert_eq!(
        names(),
        before,
        "the launch-time choice cannot reset a repaired workspace"
    );
    let reopened = SqliteStateStore::open(&config).unwrap();
    assert_eq!(
        runtime
            .block_on(reopened.store.setting("theme".into()))
            .unwrap(),
        Some("dark".into())
    );
}
