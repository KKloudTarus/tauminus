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
fn a_legacy_archive_warning_reaches_the_window_and_stays_until_dismissal() {
    let database = "state.db.broken-20261201T000000Z";
    let wal = format!("{database}-wal");
    let (app, scratch) = app_with_config("state-notice-legacy-warning", |config| {
        drop(SqliteStateStore::open_at(config, 1).unwrap());
        seed(
            config,
            database,
            "a surviving archive with no verifiable WAL",
        );
        let record = json!({
            "phase": 3,
            "time": "20261201T000000Z",
            "paths": [config.join(database).display().to_string(), config.join(&wal).display().to_string()],
        });
        seed(config, "state.db.quarantine", &record.to_string());
    });
    let shown = notice(&app);
    assert_eq!(shown["kind"], "setAside", "{shown}");
    let warnings = shown["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{shown}");
    let warning = warnings[0].as_str().unwrap();
    assert!(
        warning.contains("Committed changes may be missing"),
        "{warning}"
    );
    assert!(
        warning.contains(database) && warning.contains(&wal),
        "{warning}"
    );
    assert_eq!(notice(&app), shown);
    call(
        &app,
        "state_notice_dismiss",
        json!({"generation": shown["generation"]}),
    )
    .unwrap();
    assert_eq!(notice(&app), Value::Null);
    assert!(config_of(&scratch).join(database).exists());
}

#[test]
fn an_old_start_empty_choice_cannot_archive_a_different_source_with_the_same_error() {
    let (app, scratch) = app_with_config("state-notice-same-error-new-source", |config| {
        seed(config, "state.db", &"x".repeat(4096));
        seed(config, "state.db.quarantine", "malformed recovery journal");
    });
    let config = config_of(&scratch);
    let displayed = notice(&app);
    assert_eq!(displayed["canStartEmpty"], true, "{displayed}");
    let journal = std::fs::read(config.join("state.db.quarantine")).unwrap();
    let third = b"a different damaged workspace with fifty bytes!!!!!";
    std::fs::write(config.join("state.db"), third).unwrap();
    let refused = call(&app, "state_start_empty", json!({}));
    assert!(
        refused.is_err(),
        "the old displayed choice must not authorize a different file: {refused:?}"
    );
    assert_eq!(std::fs::read(config.join("state.db")).unwrap(), third);
    assert_eq!(
        std::fs::read(config.join("state.db.quarantine")).unwrap(),
        journal
    );
    // A fresh observation under the same folder's lock can authorize this source.
    // Avoid replacing Tauri managed state: it can retain background references.
    let current = SqliteStateStore::open(&config).unwrap_err();
    let choice = SqliteStateStore::recovery_choice(&config, &current).unwrap();
    drop(SqliteStateStore::start_empty_for_choice(&config, 1_796_083_210, &choice).unwrap());
    assert!(
        std::fs::read_dir(&config)
            .unwrap()
            .map(Result::unwrap)
            .any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("state.db.broken-")
                    && std::fs::read(entry.path()).is_ok_and(|bytes| bytes == third)
            })
    );
}

#[test]
fn a_healthy_start_has_no_state_notice() {
    let (app, _scratch) = app_with_config("state-notice-none", |_| {});
    assert_eq!(notice(&app), Value::Null);
}

#[test]
fn a_healthy_phase_two_replacement_rejects_the_old_window_reset_and_keeps_its_theme() {
    use tauminus_app::state::StateStore;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let record = r#"{"phase":2,"time":"20261201T000000Z","paths":[]}"#;
    let mut healthy = Vec::new();
    let (app, scratch) = app_with_config("state-notice-healthy-phase-two", |config| {
        let opened = SqliteStateStore::open(config).unwrap();
        runtime
            .block_on(opened.store.put_setting("theme".into(), "dark".into()))
            .unwrap();
        drop(opened);
        healthy = std::fs::read(config.join("state.db")).unwrap();
        let mut newer = healthy.clone();
        newer[60..64].copy_from_slice(&999_i32.to_be_bytes());
        std::fs::write(config.join("state.db"), newer).unwrap();
        seed(config, "state.db.quarantine", record);
    });
    let shown = notice(&app);
    assert_eq!(shown["canStartEmpty"], true);
    assert!(shown["reason"].as_str().unwrap().contains("schema 999"));
    let config = config_of(&scratch);
    std::fs::write(config.join("state.db"), &healthy).unwrap();
    for _ in 0..2 {
        let error = call(&app, "state_start_empty", json!({})).unwrap_err();
        assert_eq!(error["code"], "store_failed");
        assert!(
            error["message"]
                .as_str()
                .unwrap()
                .contains("quit and reopen")
        );
        assert_eq!(
            notice(&app)["kind"],
            "unavailable",
            "no false restart-needed success"
        );
        assert_eq!(std::fs::read(config.join("state.db")).unwrap(), healthy);
        assert_eq!(
            std::fs::read_to_string(config.join("state.db.quarantine")).unwrap(),
            record
        );
        assert!(!std::fs::read_dir(&config).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".broken-")
        }));
    }
    let reopened = SqliteStateStore::open(&config).unwrap();
    assert_eq!(
        runtime
            .block_on(reopened.store.setting("theme".into()))
            .unwrap(),
        Some("dark".into())
    );
}

#[test]
fn a_newer_database_under_phase_one_is_refused_until_a_fresh_start_empty_choice() {
    let mut original = Vec::new();
    let record = r#"{"phase":1,"time":"20261201T000000Z","paths":[]}"#;
    let (app, scratch) = app_with_config("state-notice-newer-phase-one", |config| {
        drop(SqliteStateStore::open(config).unwrap());
        original = std::fs::read(config.join("state.db")).unwrap();
        assert_eq!(&original[..16], b"SQLite format 3\0");
        original[60..64].copy_from_slice(&999_i32.to_be_bytes());
        std::fs::write(config.join("state.db"), &original).unwrap();
        seed(config, "state.db.quarantine", record);
    });
    let config = config_of(&scratch);
    let shown = notice(&app);
    assert_eq!(shown["kind"], "unavailable");
    assert_eq!(shown["canStartEmpty"], true);
    assert!(shown["reason"].as_str().unwrap().contains("schema 999"));
    assert_eq!(std::fs::read(config.join("state.db")).unwrap(), original);
    assert_eq!(
        std::fs::read_to_string(config.join("state.db.quarantine")).unwrap(),
        record
    );
    call(&app, "state_start_empty", json!({})).unwrap();
    assert_eq!(notice(&app)["kind"], "restartNeeded");
    let reopened = SqliteStateStore::open(&config).unwrap();
    assert!(
        reopened
            .notice
            .unwrap()
            .files
            .iter()
            .any(|name| { std::fs::read(config.join(name)).is_ok_and(|bytes| bytes == original) })
    );
}

#[test]
fn an_old_newer_version_prompt_cannot_reset_a_restored_file_with_a_new_bad_record() {
    let mut healthy = Vec::new();
    let (app, scratch) = app_with_config("state-notice-changed-condition", |config| {
        drop(SqliteStateStore::open(config).unwrap());
        healthy = std::fs::read(config.join("state.db")).unwrap();
        let mut newer = healthy.clone();
        assert_eq!(&newer[..16], b"SQLite format 3\0");
        newer[60..64].copy_from_slice(&999_i32.to_be_bytes());
        std::fs::write(config.join("state.db"), newer).unwrap();
    });
    let shown = notice(&app);
    assert_eq!(shown["canStartEmpty"], true);
    assert!(shown["reason"].as_str().unwrap().contains("newer version"));
    let config = config_of(&scratch);
    std::fs::write(config.join("state.db"), &healthy).unwrap();
    seed(&config, "state.db.quarantine", "a newly malformed record");
    for _ in 0..2 {
        let error = call(&app, "state_start_empty", json!({})).unwrap_err();
        assert_eq!(error["code"], "store_failed");
        assert!(
            error["message"]
                .as_str()
                .unwrap()
                .contains("restart Tauminus")
        );
        assert_eq!(std::fs::read(config.join("state.db")).unwrap(), healthy);
        assert_eq!(
            std::fs::read_to_string(config.join("state.db.quarantine")).unwrap(),
            "a newly malformed record"
        );
        assert!(!std::fs::read_dir(&config).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".broken-")
        }));
    }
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

    call(
        &app,
        "state_notice_dismiss",
        json!({"generation": shown["generation"]}),
    )
    .unwrap();
    assert_eq!(notice(&app), Value::Null);
    assert!(
        !config.join("state.db.quarantine").exists(),
        "no later start reports it again"
    );
    assert!(config.join(kept).exists(), "dismissing deletes nothing");
}

#[test]
fn dismissing_an_old_notice_preserves_a_different_genuine_notice() {
    let mut unseen_record = Vec::new();
    let (app, scratch) = app_with_config("state-notice-replaced-before-dismiss", |config| {
        seed(config, "state.db", DAMAGED);
        drop(
            SqliteStateStore::open_at(config, 1_000_000_000)
                .unwrap()
                .store,
        );
        let first_record = std::fs::read(config.join("state.db.quarantine")).unwrap();
        std::fs::remove_file(config.join("state.db.quarantine")).unwrap();
        seed(config, "state.db", "another damaged workspace");
        drop(
            SqliteStateStore::open_at(config, 2_000_000_000)
                .unwrap()
                .store,
        );
        unseen_record = std::fs::read(config.join("state.db.quarantine")).unwrap();
        std::fs::write(config.join("state.db.quarantine"), first_record).unwrap();
    });
    let config = config_of(&scratch);
    let displayed = notice(&app);
    assert_eq!(displayed["kind"], "setAside");
    // Replacing contents in place also keeps the native file identity.
    std::fs::write(config.join("state.db.quarantine"), &unseen_record).unwrap();
    let refused = call(
        &app,
        "state_notice_dismiss",
        json!({"generation": displayed["generation"]}),
    );
    assert!(
        refused.is_err(),
        "an old click must not dismiss an unseen record"
    );
    assert_eq!(
        std::fs::read(config.join("state.db.quarantine")).unwrap(),
        unseen_record
    );
    // The full desktop mock owns background consumers of StateDb. Actual
    // close/reopen durability is checked by the real store regression;
    // this IPC case checks that the new generation can still be displayed.
    let pending = notice(&app);
    assert_eq!(pending["kind"], "setAside");
    assert_ne!(pending["files"], displayed["files"]);
    assert_ne!(pending["generation"], displayed["generation"]);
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
    let refused = call(
        &app,
        "state_notice_dismiss",
        json!({"generation": "no-notice"}),
    )
    .unwrap_err();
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
