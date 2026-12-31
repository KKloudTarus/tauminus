// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The same membership rules apply before moves, after installation and at
//! notice time. Each column expands every row of this table, rather than
//! constructing a separate special case for each review report.

use super::*;

pub(super) mod checkpoint_policy {
    use super::*;

    pub(in crate::state::tests) fn archived_pair(phase: u8, legacy: bool) -> Dir {
        let dir = Dir::new("checkpoint-policy");
        partial_archive_with_distinct_wals(&dir);
        fs::remove_file(preserved(&dir, "-wal")).unwrap();
        fs::rename(preserved(&dir, ""), dir.db()).unwrap();
        let record = files::begin(&dir.0, NOW, vec![]).unwrap();
        files::finish_renames(&dir.0, record).unwrap();
        if phase == 3 {
            drop(SqliteStateStore::open_at(&dir.0, NOW + 1).unwrap());
        }
        let path = dir.0.join("state.db.quarantine");
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        value["phase"] = serde_json::json!(phase);
        if legacy {
            for group in value["groups"].as_object_mut().unwrap().values_mut() {
                for member in group
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .filter_map(serde_json::Value::as_object_mut)
                {
                    member.remove("checkpoint");
                }
            }
        }
        fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
        dir
    }

    #[test]
    fn changed_same_identity_bytes_are_not_checkpoint_evidence() {
        for phase in [1, 2, 3] {
            let dir = archived_pair(phase, false);
            let archive = preserved(&dir, "");
            let conn = Connection::open(&archive).unwrap();
            conn.execute("UPDATE quarantine_theme SET value='foreign'", [])
                .unwrap();
            drop(conn);
            let before = unchanged_files(&dir);
            let result = SqliteStateStore::open_at(&dir.0, NOW + 10);
            if phase == 3 {
                let opened = result.unwrap();
                assert_ne!(opened.notice.unwrap().warnings, Vec::<String>::new());
                drop(opened.store);
            } else {
                assert!(
                    result.is_err(),
                    "phase {phase}: arbitrary changed bytes cannot prove the committed image"
                );
            }
            assert_eq!(unchanged_files(&dir), before);
        }
    }

    #[test]
    fn an_ordinary_read_and_close_still_leaves_a_complete_archive() {
        for phase in [1, 2, 3] {
            let dir = archived_pair(phase, false);
            assert_eq!(number_and_theme(preserved(&dir, "")), (2, "dark".into()));
            let opened = SqliteStateStore::open_at(&dir.0, NOW + 10).unwrap();
            futures_block(opened.store.put_setting("theme".into(), "light".into())).unwrap();
            assert!(!format!("{:?}", opened.notice).contains("Committed changes may be missing"));
        }
    }

    #[test]
    fn an_unverifiable_legacy_checkpoint_warns_without_blocking_an_installed_workspace() {
        let dir = archived_pair(3, true);
        assert_eq!(number_and_theme(preserved(&dir, "")), (2, "dark".into()));
        let journal = dir.0.join("state.db.quarantine");
        let before = fs::read(&journal).unwrap();
        for _ in 0..2 {
            let opened = SqliteStateStore::open_at(&dir.0, NOW + 10).unwrap();
            futures_block(opened.store.put_setting("theme".into(), "light".into())).unwrap();
            let notice = opened.notice.unwrap();
            let shown = format!("{notice:?}");
            assert!(
                shown.contains("Committed changes may be missing"),
                "{shown}"
            );
            assert!(
                shown.contains(&format!("state.db.broken-{STAMP}-wal")),
                "{shown}"
            );
            assert_eq!(fs::read(&journal).unwrap(), before);
        }
    }

    #[test]
    fn missing_legacy_wals_warn_only_after_a_workspace_is_installed() {
        for journal in [Journal::Main, Journal::Current] {
            for phase in [2, 3] {
                let dir = archived_pair(3, true);
                assert_eq!(number_and_theme(preserved(&dir, "")), (2, "dark".into()));
                let path = dir.0.join("state.db.quarantine");
                let mut value: serde_json::Value =
                    serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                value["phase"] = serde_json::json!(phase);
                if matches!(journal, Journal::Main) {
                    value = serde_json::json!({"phase":phase,"time":value["time"],"paths":value["paths"]});
                }
                fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
                let journal_before = fs::read(&path).unwrap();
                let opened = SqliteStateStore::open_at(&dir.0, NOW + 10).unwrap();
                futures_block(opened.store.put_setting("theme".into(), "light".into())).unwrap();
                let notice = opened.notice.unwrap();
                assert!(
                    notice
                        .warnings
                        .iter()
                        .any(|warning| warning.contains(&format!("state.db.broken-{STAMP}-wal"))),
                    "{journal:?}/{phase}: {notice:?}"
                );
                if phase == 3 {
                    if matches!(journal, Journal::Main) {
                        // A legacy missing state is saved the first time it is seen.
                        let after: serde_json::Value =
                            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                        assert!(
                            after["warnings"]
                                .as_object()
                                .is_some_and(|warnings| !warnings.is_empty()),
                            "{journal:?}/{phase}: missing state was not saved: {after}"
                        );
                    } else {
                        assert_eq!(fs::read(&path).unwrap(), journal_before);
                    }
                }
                futures_block(opened.store.dismiss_notice(notice.generation)).unwrap();
                drop(opened.store);
                assert!(
                    SqliteStateStore::open_at(&dir.0, NOW + 20)
                        .unwrap()
                        .notice
                        .is_none()
                );
                assert!(PathBuf::from(preserved(&dir, "")).exists());
            }
            for phase in [1, 2, 3] {
                let dir = archived_pair(2, true);
                assert_eq!(number_and_theme(preserved(&dir, "")), (2, "dark".into()));
                let path = dir.0.join("state.db.quarantine");
                let mut value: serde_json::Value =
                    serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                value["phase"] = serde_json::json!(phase);
                if matches!(journal, Journal::Main) {
                    value = serde_json::json!({"phase":phase,"time":value["time"],"paths":value["paths"]});
                }
                fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
                let before = unchanged_files(&dir);
                if phase == 3 {
                    // A finished archive in phase 3 gives a warning, never an error.
                    let opened = SqliteStateStore::open_at(&dir.0, NOW + 10)
                        .unwrap_or_else(|error| panic!("{journal:?}/{phase}: {error:?}"));
                    let notice = opened.notice.expect("undismissed recovery notice");
                    assert!(
                        notice.warnings.iter().any(|warning| {
                            warning.contains(&format!("state.db.broken-{STAMP}-wal"))
                        }),
                        "{journal:?}/{phase}: {notice:?}"
                    );
                    futures_block(opened.store.put_setting("theme".into(), "light".into()))
                        .unwrap();
                    for (name, bytes) in &before {
                        if name.starts_with("state.db.broken-") {
                            assert_eq!(
                                fs::read(dir.0.join(name)).unwrap(),
                                *bytes,
                                "{journal:?}/{phase}: {name}"
                            );
                        }
                    }
                    futures_block(opened.store.dismiss_notice(notice.generation)).unwrap();
                    drop(opened.store);
                    assert!(
                        SqliteStateStore::open_at(&dir.0, NOW + 20)
                            .unwrap()
                            .notice
                            .is_none()
                    );
                    continue;
                }
                let refusal = open_err(&dir);
                assert!(
                    SqliteStateStore::start_empty_after(&dir.0, NOW + 10, &refusal).is_err(),
                    "{journal:?}/{phase}"
                );
                assert_eq!(unchanged_files(&dir), before);
            }
        }
    }
}

mod review_6539113777 {
    use super::*;

    #[test]
    fn unresolved_archives_do_not_disable_saving_in_an_installed_workspace() {
        for restored_pair in [false, true] {
            let dir = checkpoint_policy::archived_pair(3, false);
            if restored_pair {
                for suffix in ["", "-wal"] {
                    let path = PathBuf::from(preserved(&dir, suffix));
                    let backup = dir.0.join(format!("backup{suffix}"));
                    fs::copy(&path, &backup).unwrap();
                    fs::rename(&path, dir.0.join(format!("old-identity{suffix}"))).unwrap();
                    fs::rename(backup, path).unwrap();
                }
            } else {
                fs::rename(
                    preserved(&dir, "-wal"),
                    dir.0.join("wal-kept-outside-the-record"),
                )
                .unwrap();
            }
            let journal = fs::read(dir.0.join("state.db.quarantine")).unwrap();
            let archives: Vec<_> = unchanged_files(&dir)
                .into_iter()
                .filter(|(name, _)| name.starts_with("state.db.broken-"))
                .collect();
            for _ in 0..2 {
                let opened = SqliteStateStore::open_at(&dir.0, NOW + 10).unwrap();
                let notice = opened.notice.unwrap();
                assert!(!notice.warnings.is_empty(), "{restored_pair}: {notice:?}");
                futures_block(opened.store.put_setting("theme".into(), "light".into())).unwrap();
                drop(opened.store);
                assert_eq!(
                    fs::read(dir.0.join("state.db.quarantine")).unwrap(),
                    journal
                );
                let after: Vec<_> = unchanged_files(&dir)
                    .into_iter()
                    .filter(|(name, _)| name.starts_with("state.db.broken-"))
                    .collect();
                assert_eq!(after, archives);
            }
            let opened = SqliteStateStore::open_at(&dir.0, NOW + 20).unwrap();
            futures_block(
                opened
                    .store
                    .dismiss_notice(opened.notice.unwrap().generation),
            )
            .unwrap();
            assert!(
                futures_block(opened.store.pending_notice())
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    fn a_moved_shared_memory_index_is_rebuildable_without_losing_committed_data() {
        let dir = checkpoint_policy::archived_pair(3, false);
        fs::rename(
            preserved(&dir, "-shm"),
            dir.0.join("index-kept-outside-the-record"),
        )
        .unwrap();
        for _ in 0..2 {
            let opened = SqliteStateStore::open_at(&dir.0, NOW + 10).unwrap();
            let notice = opened.notice.unwrap();
            assert!(notice.warnings.is_empty(), "{notice:?}");
            assert_eq!(read_kept_pairs(&dir, &notice.files), [(2, "dark".into())]);
            futures_block(opened.store.put_setting("theme".into(), "light".into())).unwrap();
        }
    }

    #[test]
    fn rotation_keeps_the_newest_group_ahead_of_older_journal_only_entries() {
        for earlier in [61, 62, 64] {
            let dir = Dir::new("mixed-notice-rotation");
            fs::create_dir_all(&dir.0).unwrap();
            let mut paths = Vec::new();
            for index in 0..earlier {
                let name = format!("state.db.quarantine.broken-20261101T{index:06}Z");
                fs::write(dir.0.join(&name), b"an older journal").unwrap();
                paths.push(dir.0.join(name).display().to_string());
            }
            write_record(&dir, 3, &paths);
            fs::write(dir.db(), garbage()).unwrap();
            fs::write(dir.0.join("state.db-wal"), b"kept WAL").unwrap();
            fs::write(dir.0.join("state.db-shm"), b"kept SHM").unwrap();
            for _ in 0..2 {
                let opened = SqliteStateStore::open_at(&dir.0, NOW).unwrap();
                let notice = opened.notice.unwrap();
                for suffix in ["", "-wal", "-shm"] {
                    assert!(
                        notice
                            .files
                            .contains(&format!("state.db.broken-{STAMP}{suffix}")),
                        "{earlier}: {notice:?}"
                    );
                }
                assert!(notice.files.len() <= 64);
            }
        }
    }

    #[test]
    fn a_legacy_two_wal_choice_expires_when_an_archived_candidate_is_replaced() {
        let dir = Dir::new("legacy-stale-archived-choice");
        partial_archive_with_distinct_wals(&dir);
        write_record(&dir, 1, &[]);
        let refusal = open_err(&dir);
        // Nothing proves which WAL belongs to the database, so no choice that
        // would fail is offered. One observed earlier still expires.
        assert_eq!(
            SqliteStateStore::recovery_choice(&dir.0, &refusal).unwrap_err(),
            refusal
        );
        let choice = crate::state::StateRecoveryChoice {
            generation: files::recovery_generation(&dir.0).unwrap(),
            refusal,
        };
        fs::rename(
            preserved(&dir, ""),
            dir.0.join("original-database-outside-the-record"),
        )
        .unwrap();
        fs::rename(
            preserved(&dir, "-wal"),
            dir.0.join("competitor-outside-the-record"),
        )
        .unwrap();
        let replacement = Dir::new("legacy-stale-choice-replacement");
        partial_archive_with_distinct_wals(&replacement);
        let database = preserved(&replacement, "");
        let connection = Connection::open(&database).unwrap();
        connection
            .execute("UPDATE quarantine_theme SET value='foreign'", [])
            .unwrap();
        drop(connection);
        fs::copy(database, preserved(&dir, "")).unwrap();
        let before = unchanged_files(&dir);
        assert!(SqliteStateStore::start_empty_for_choice(&dir.0, NOW + 10, &choice).is_err());
        assert_eq!(unchanged_files(&dir), before);
    }

    #[test]
    fn failed_journal_publication_reuses_only_a_verified_link_of_the_same_record() {
        for decoy in [false, true] {
            let dir = Dir::new("malformed-journal-retry-link");
            fs::create_dir_all(&dir.0).unwrap();
            fs::write(dir.db(), garbage()).unwrap();
            fs::write(dir.0.join("state.db.quarantine"), b"malformed journal").unwrap();
            if decoy {
                fs::write(
                    dir.0.join(format!("state.db.quarantine.broken-{STAMP}")),
                    b"malformed journal",
                )
                .unwrap();
            }
            fs::create_dir(dir.0.join("state.db.quarantine.tmp")).unwrap();
            for index in 0..3 {
                let refusal = open_err(&dir);
                assert!(
                    SqliteStateStore::start_empty_after(&dir.0, NOW + index, &refusal).is_err()
                );
                assert_eq!(
                    dir.names()
                        .iter()
                        .filter(|name| name.starts_with("state.db.quarantine.broken-"))
                        .count(),
                    if decoy { 2 } else { 1 },
                    "decoy {decoy}, retry {index}"
                );
            }
        }
    }

    #[test]
    fn partial_salvage_explains_missing_commits_before_consent_and_names_separate_wals_afterward() {
        let dir = informed_partial_choice::pending_without_original_wal(Some(false));
        let refusal = open_err(&dir);
        let shown = refusal.to_string();
        assert!(
            shown
                .to_ascii_lowercase()
                .contains("committed changes may be missing"),
            "{shown}"
        );
        assert!(
            shown.contains(&format!("state.db.broken-{STAMP}")),
            "{shown}"
        );
        let choice = SqliteStateStore::recovery_choice(&dir.0, &refusal).unwrap();
        let opened = SqliteStateStore::start_empty_for_choice(&dir.0, NOW + 10, &choice).unwrap();
        let notice = opened.notice.unwrap();
        let warnings = notice.warnings.join(" ");
        for wal in notice.files.iter().filter(|name| name.ends_with("-wal")) {
            assert!(
                warnings.contains(wal) && warnings.contains("separate"),
                "{notice:?}"
            );
        }
    }

    #[test]
    fn a_new_unresolved_warning_cannot_be_dismissed_with_an_older_success_notice() {
        let dir = checkpoint_policy::archived_pair(3, false);
        let opened = SqliteStateStore::open_at(&dir.0, NOW + 10).unwrap();
        let old = opened.notice.unwrap();
        assert_eq!(old.warnings, Vec::<String>::new());
        fs::rename(
            preserved(&dir, "-wal"),
            dir.0.join("wal-moved-after-the-notice"),
        )
        .unwrap();
        let current = futures_block(opened.store.pending_notice())
            .unwrap()
            .unwrap();
        assert_ne!(current.warnings, Vec::<String>::new());
        assert_ne!(current.generation, old.generation);
        assert!(futures_block(opened.store.dismiss_notice(old.generation)).is_err());
        assert!(dir.0.join("state.db.quarantine").exists());
        futures_block(opened.store.dismiss_notice(current.generation)).unwrap();
    }

    #[test]
    fn a_checkpoint_completed_before_archival_needs_no_database_byte_change_on_close() {
        for phase in [1, 2, 3] {
            let dir = Dir::new("unchanged-checkpoint-image");
            partial_archive_with_distinct_wals(&dir);
            fs::remove_file(preserved(&dir, "-wal")).unwrap();
            fs::rename(preserved(&dir, ""), dir.db()).unwrap();
            let source = Connection::open(dir.db()).unwrap();
            source
                .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
                .unwrap();
            let images: Vec<_> = ["", "-wal", "-shm"]
                .into_iter()
                .map(|suffix| {
                    (
                        suffix,
                        fs::read(dir.0.join(format!("state.db{suffix}"))).unwrap(),
                    )
                })
                .collect();
            drop(source);
            for (suffix, bytes) in images {
                fs::write(dir.0.join(format!("state.db{suffix}")), bytes).unwrap();
            }
            let record = files::begin(&dir.0, NOW, vec![]).unwrap();
            files::finish_renames(&dir.0, record).unwrap();
            if phase == 3 {
                drop(SqliteStateStore::open_at(&dir.0, NOW + 1).unwrap());
            }
            let path = dir.0.join("state.db.quarantine");
            let mut record: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            record["phase"] = serde_json::json!(phase);
            fs::write(path, serde_json::to_vec(&record).unwrap()).unwrap();
            let before = fs::read(preserved(&dir, "")).unwrap();
            assert_eq!(number_and_theme(preserved(&dir, "")), (2, "dark".into()));
            assert_eq!(fs::read(preserved(&dir, "")).unwrap(), before);
            let opened = SqliteStateStore::open_at(&dir.0, NOW + 20).unwrap();
            assert_eq!(opened.notice.unwrap().warnings, Vec::<String>::new());
            futures_block(opened.store.put_setting("theme".into(), "light".into())).unwrap();
        }
    }
}

#[test]
fn a_renamed_sole_standalone_archive_stays_unresolved_until_dismissal() {
    let dir = Dir::new("renamed-sole-standalone");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    let opened = SqliteStateStore::open_at(&dir.0, NOW).unwrap();
    let expected = format!("state.db.broken-{STAMP}");
    assert_eq!(opened.notice.unwrap().files, vec![expected.clone()]);
    drop(opened.store);
    let renamed = dir.0.join("renamed-archive-elsewhere");
    fs::rename(dir.0.join(&expected), &renamed).unwrap();
    let bytes = fs::read(&renamed).unwrap();
    for now in [NOW + 10, NOW + 20] {
        let opened = SqliteStateStore::open_at(&dir.0, now).unwrap();
        let notice = opened.notice.unwrap();
        assert!(notice.files.contains(&expected), "at {now}: {notice:?}");
        let shown = notice.warnings.join(" ");
        assert!(
            shown.contains(&expected) && shown.contains("missing at this path"),
            "at {now}: {notice:?}"
        );
        futures_block(opened.store.put_setting("theme".into(), "light".into())).unwrap();
        if now == NOW + 20 {
            futures_block(opened.store.dismiss_notice(notice.generation)).unwrap();
            drop(opened.store);
            assert!(
                SqliteStateStore::open_at(&dir.0, now + 1)
                    .unwrap()
                    .notice
                    .is_none()
            );
        } else {
            drop(opened.store);
        }
        assert_eq!(fs::read(&renamed).unwrap(), bytes);
    }
}

#[test]
fn a_missing_historical_wal_does_not_block_quarantining_a_new_damaged_database() {
    for (main_journal, legacy) in [(false, false), (false, true), (true, true)] {
        let dir = checkpoint_policy::archived_pair(3, legacy);
        let journal = dir.0.join("state.db.quarantine");
        if main_journal {
            let value: serde_json::Value =
                serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
            let main = serde_json::json!({
                "phase": 3,
                "time": value["time"],
                "paths": value["paths"],
            });
            fs::write(&journal, serde_json::to_vec(&main).unwrap()).unwrap();
        }
        fs::rename(
            preserved(&dir, "-wal"),
            dir.0.join("historical-wal-kept-elsewhere"),
        )
        .unwrap();
        let opened = SqliteStateStore::open_at(&dir.0, NOW + 10).unwrap();
        let warning = opened.notice.unwrap().warnings.join(" ");
        assert!(
            warning.contains("Committed changes may be missing")
                && warning.contains(&format!("state.db.broken-{STAMP}-wal")),
            "{main_journal}: {warning}"
        );
        futures_block(opened.store.put_setting("theme".into(), "light".into())).unwrap();
        drop(opened.store);
        fs::write(dir.db(), garbage()).unwrap();
        for now in [NOW + 20, NOW + 21] {
            let opened = SqliteStateStore::open_at(&dir.0, now).unwrap();
            let notice = opened.notice.unwrap();
            let shown = notice.warnings.join(" ");
            assert!(
                shown.contains("Committed changes may be missing")
                    && shown.contains(&format!("state.db.broken-{STAMP}-wal")),
                "{main_journal} at {now}: {notice:?}"
            );
            let databases: Vec<_> = notice
                .files
                .iter()
                .filter(|name| {
                    name.starts_with("state.db.broken-")
                        && !name.ends_with("-wal")
                        && !name.ends_with("-shm")
                })
                .collect();
            assert_eq!(databases.len(), 2, "{main_journal} at {now}: {notice:?}");
            assert!(
                databases
                    .iter()
                    .any(|name| *name == &format!("state.db.broken-{STAMP}")),
                "{main_journal} at {now}: {notice:?}"
            );
            futures_block(opened.store.put_setting("theme".into(), "dark".into())).unwrap();
            let generation = notice.generation.clone();
            drop(opened.store);
            if now == NOW + 21 {
                let reopened = SqliteStateStore::open_at(&dir.0, now).unwrap();
                futures_block(reopened.store.dismiss_notice(generation)).unwrap();
                drop(reopened.store);
                let done = SqliteStateStore::open_at(&dir.0, now + 1).unwrap();
                assert!(done.notice.is_none(), "{main_journal}");
                assert!(PathBuf::from(preserved(&dir, "")).exists());
                assert!(dir.0.join("historical-wal-kept-elsewhere").exists());
            }
        }
    }
}

#[test]
fn a_rewritten_historical_archive_does_not_block_quarantining_a_new_damaged_database() {
    let dir = Dir::new("rewritten-history");
    fs::create_dir_all(&dir.0).unwrap();
    for (now, bytes) in [(NOW, b"first".repeat(900)), (NOW + 10, garbage())] {
        fs::write(dir.db(), bytes).unwrap();
        drop(SqliteStateStore::open_at(&dir.0, now).unwrap());
    }
    let rewritten = format!("state.db.broken-{STAMP}");
    fs::write(dir.0.join(&rewritten), b"rewritten").unwrap();
    fs::write(dir.db(), b"third".repeat(900)).unwrap();
    for now in [NOW + 20, NOW + 21] {
        let opened = SqliteStateStore::open_at(&dir.0, now).unwrap();
        let notice = opened.notice.unwrap();
        assert_eq!(notice.files.len(), 3, "at {now}: {notice:?}");
        // Only the archive that changed is in doubt.
        assert_eq!(notice.warnings.len(), 1, "at {now}: {notice:?}");
        assert!(
            notice.warnings[0].contains(&rewritten),
            "at {now}: {notice:?}"
        );
        futures_block(opened.store.put_setting("theme".into(), "dark".into())).unwrap();
        drop(opened.store);
        assert_eq!(fs::read(dir.0.join(&rewritten)).unwrap(), b"rewritten");
    }
}

#[test]
fn a_rewritten_historical_archive_leaves_the_choice_for_a_newer_database_usable() {
    let dir = Dir::new("rewritten-history-newer");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    drop(SqliteStateStore::open_at(&dir.0, NOW).unwrap());
    let rewritten = format!("state.db.broken-{STAMP}");
    fs::write(dir.0.join(&rewritten), b"rewritten").unwrap();
    let conn = Connection::open(dir.db()).unwrap();
    conn.pragma_update(None, "user_version", 999).unwrap();
    drop(conn);
    let refusal = open_err(&dir);
    assert!(
        matches!(refusal, StateError::NewerVersion { .. }),
        "{refusal:?}"
    );
    let choice = SqliteStateStore::recovery_choice(&dir.0, &refusal).unwrap();
    drop(SqliteStateStore::start_empty_for_choice(&dir.0, NOW + 10, &choice).unwrap());
    let opened = SqliteStateStore::open_at(&dir.0, NOW + 20).unwrap();
    let notice = opened.notice.unwrap();
    assert_eq!(notice.files.len(), 2, "{notice:?}");
    assert!(notice.warnings.join(" ").contains(&rewritten), "{notice:?}");
    futures_block(opened.store.put_setting("theme".into(), "dark".into())).unwrap();
}

#[test]
fn a_record_with_many_saved_warnings_stays_readable() {
    let dir = Dir::new("many-warnings");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    drop(SqliteStateStore::open_at(&dir.0, NOW).unwrap());
    let mut record = files::read_record(&dir.0).unwrap().unwrap();
    for day in 0..70 {
        let stamp = format!("20200101T{day:06}Z");
        record
            .paths
            .insert(0, preserved(&dir, "").replace(STAMP, &stamp));
        record
            .warnings
            .insert(stamp, "Committed changes may be missing".into());
    }
    files::notice_pending(&dir.0, record).unwrap();
    let read = files::read_record(&dir.0).unwrap().unwrap();
    // Each warning goes exactly when the file it is about does.
    assert!(!read.warnings.is_empty() && read.warnings.len() < 70);
    for day in 0..70 {
        let stamp = format!("20200101T{day:06}Z");
        assert_eq!(
            read.warnings.contains_key(&stamp),
            read.paths.iter().any(|path| path.contains(&stamp)),
            "{stamp}"
        );
    }
}

#[test]
fn a_later_group_error_keeps_an_earlier_saved_partial_warning() {
    let dir = informed_partial_choice::pending_without_original_wal(Some(false));
    let refusal = open_err(&dir);
    let choice = SqliteStateStore::recovery_choice(&dir.0, &refusal).unwrap();
    let opened = SqliteStateStore::start_empty_for_choice(&dir.0, NOW + 10, &choice).unwrap();
    let first = opened.notice.unwrap();
    let first_warning = first.warnings.join(" ");
    let first_database = first
        .files
        .iter()
        .find(|name| {
            name.starts_with("state.db.broken-")
                && !name.ends_with("-wal")
                && !name.ends_with("-shm")
        })
        .unwrap()
        .clone();
    let separate: Vec<String> = first
        .files
        .iter()
        .filter(|name| name.ends_with("-wal"))
        .cloned()
        .collect();
    assert!(!separate.is_empty(), "{first:?}");
    assert!(first_warning.contains(&first_database), "{first:?}");
    assert!(
        first_warning.contains(&format!("state.db.broken-{STAMP}-wal")),
        "{first:?}"
    );
    assert!(first_warning.contains("separate"), "{first:?}");
    for wal in &separate {
        assert!(first_warning.contains(wal), "{first:?}");
    }
    futures_block(opened.store.put_setting("theme".into(), "light".into())).unwrap();
    drop(opened.store);

    fs::write(dir.db(), garbage()).unwrap();
    let second = SqliteStateStore::open_at(&dir.0, NOW + 20).unwrap();
    let second_notice = second.notice.unwrap();
    let second_archive = second_notice
        .files
        .iter()
        .find(|name| {
            name.starts_with("state.db.broken-")
                && !name.ends_with("-wal")
                && !name.ends_with("-shm")
                && fs::read(dir.0.join(name)).is_ok_and(|bytes| bytes == garbage())
        })
        .unwrap()
        .clone();
    futures_block(second.store.put_setting("theme".into(), "dark".into())).unwrap();
    drop(second.store);
    fs::write(dir.0.join(&second_archive), b"rewritten second archive").unwrap();

    for now in [NOW + 30, NOW + 31] {
        let opened = SqliteStateStore::open_at(&dir.0, now).unwrap();
        let notice = opened.notice.unwrap();
        let shown = notice.warnings.join(" ");
        assert!(shown.contains(&first_database), "at {now}: {notice:?}");
        assert!(
            shown.contains(&format!("state.db.broken-{STAMP}-wal")),
            "at {now}: {notice:?}"
        );
        assert!(shown.contains("separate"), "at {now}: {notice:?}");
        for wal in &separate {
            assert!(shown.contains(wal), "at {now}: {notice:?}");
        }
        assert!(
            notice
                .warnings
                .iter()
                .any(|warning| warning.contains("could not be verified")),
            "at {now}: {notice:?}"
        );
        futures_block(opened.store.put_setting("theme".into(), "usable".into())).unwrap();
        if now == NOW + 31 {
            futures_block(opened.store.dismiss_notice(notice.generation)).unwrap();
            drop(opened.store);
            assert!(
                SqliteStateStore::open_at(&dir.0, now + 1)
                    .unwrap()
                    .notice
                    .is_none()
            );
        } else {
            drop(opened.store);
        }
    }
}

pub(super) mod informed_partial_choice {
    use super::*;

    pub(in crate::state::tests) fn pending_without_original_wal(replacement: Option<bool>) -> Dir {
        let dir = Dir::new("observed-partial-choice");
        let (_, foreign) = partial_archive_with_distinct_wals(&dir);
        fs::remove_file(preserved(&dir, "-wal")).unwrap();
        fs::rename(preserved(&dir, ""), dir.db()).unwrap();
        let record = files::begin(&dir.0, NOW, vec![]).unwrap();
        files::MOVE_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(|from, to| {
                if from.file_name().unwrap() == "state.db-wal" {
                    return Err(std::io::ErrorKind::PermissionDenied.into());
                }
                fs::rename(from, to)
            }));
        });
        let result = files::finish_renames(&dir.0, record);
        files::MOVE_HOOK.with(|hook| *hook.borrow_mut() = None);
        assert!(matches!(result, Err(StateError::Unavailable(_))));
        fs::rename(
            dir.0.join("state.db-wal"),
            dir.0.join("wal-outside-recorded-locations"),
        )
        .unwrap();
        if let Some(archived) = replacement {
            fs::write(
                if archived {
                    PathBuf::from(preserved(&dir, "-wal"))
                } else {
                    dir.0.join("state.db-wal")
                },
                foreign,
            )
            .unwrap();
        }
        dir
    }

    #[test]
    fn a_fresh_choice_warns_about_the_partial_database_after_every_wal_location_is_lost() {
        for replacement in [None, Some(false), Some(true)] {
            let dir = pending_without_original_wal(replacement);
            let refusal = open_err(&dir);
            let choice = SqliteStateStore::recovery_choice(&dir.0, &refusal).unwrap();
            let opened =
                SqliteStateStore::start_empty_for_choice(&dir.0, NOW + 10, &choice).unwrap();
            let notice = opened.notice.unwrap();
            assert!(
                notice
                    .warnings
                    .iter()
                    .any(|warning| warning.contains("Committed changes may be missing")),
                "{replacement:?}: {notice:?}"
            );
            assert_eq!(read_kept_pairs(&dir, &notice.files), [(1, "dark".into())]);
            drop(opened.store);
            let reopened = SqliteStateStore::open_at(&dir.0, NOW + 20).unwrap();
            assert_eq!(reopened.notice.unwrap().warnings, notice.warnings);
            futures_block(reopened.store.put_setting("theme".into(), "light".into())).unwrap();
        }
    }

    #[test]
    fn removing_an_archived_candidate_after_observation_requires_a_new_choice() {
        let dir = pending_without_original_wal(Some(false));
        let refusal = open_err(&dir);
        let choice = SqliteStateStore::recovery_choice(&dir.0, &refusal).unwrap();
        fs::remove_file(preserved(&dir, "")).unwrap();
        let before = unchanged_files(&dir);
        assert!(SqliteStateStore::start_empty_for_choice(&dir.0, NOW + 10, &choice).is_err());
        assert_eq!(unchanged_files(&dir), before);
    }

    #[test]
    fn rotating_complete_groups_does_not_dismiss_a_partial_archive_warning() {
        for replacement in [None, Some(false)] {
            let dir = pending_without_original_wal(replacement);
            let refusal = open_err(&dir);
            let choice = SqliteStateStore::recovery_choice(&dir.0, &refusal).unwrap();
            let opened =
                SqliteStateStore::start_empty_for_choice(&dir.0, NOW + 10, &choice).unwrap();
            let warnings = opened.notice.unwrap().warnings;
            assert_ne!(warnings, Vec::<String>::new());
            drop(opened.store);
            for index in 0..65 {
                fs::write(dir.db(), garbage()).unwrap();
                let opened = SqliteStateStore::open_at(&dir.0, NOW + 20 + index).unwrap();
                let notice = opened.notice.unwrap();
                assert_eq!(
                    notice.warnings, warnings,
                    "recovery {index} dismissed the warning without permission"
                );
                assert!(notice.files.len() <= 64);
                drop(opened.store);
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Journal {
    Main,
    Current,
}
#[derive(Clone, Copy, Debug)]
enum Arrival {
    BeforeJournal,
    AfterJournal,
}
#[derive(Clone, Copy, Debug)]
struct Case {
    phase: u8,
    journal: Journal,
    arrival: Arrival,
}

macro_rules! recovery_table {
    ($check:ident) => {
        #[test]
        fn phase_1_main_before() {
            $check(Case {
                phase: 1,
                journal: Journal::Main,
                arrival: Arrival::BeforeJournal,
            });
        }
        #[test]
        fn phase_1_main_after() {
            $check(Case {
                phase: 1,
                journal: Journal::Main,
                arrival: Arrival::AfterJournal,
            });
        }
        #[test]
        fn phase_1_current_before() {
            $check(Case {
                phase: 1,
                journal: Journal::Current,
                arrival: Arrival::BeforeJournal,
            });
        }
        #[test]
        fn phase_1_current_after() {
            $check(Case {
                phase: 1,
                journal: Journal::Current,
                arrival: Arrival::AfterJournal,
            });
        }
        #[test]
        fn phase_2_main_before() {
            $check(Case {
                phase: 2,
                journal: Journal::Main,
                arrival: Arrival::BeforeJournal,
            });
        }
        #[test]
        fn phase_2_main_after() {
            $check(Case {
                phase: 2,
                journal: Journal::Main,
                arrival: Arrival::AfterJournal,
            });
        }
        #[test]
        fn phase_2_current_before() {
            $check(Case {
                phase: 2,
                journal: Journal::Current,
                arrival: Arrival::BeforeJournal,
            });
        }
        #[test]
        fn phase_2_current_after() {
            $check(Case {
                phase: 2,
                journal: Journal::Current,
                arrival: Arrival::AfterJournal,
            });
        }
        #[test]
        fn phase_3_main_before() {
            $check(Case {
                phase: 3,
                journal: Journal::Main,
                arrival: Arrival::BeforeJournal,
            });
        }
        #[test]
        fn phase_3_main_after() {
            $check(Case {
                phase: 3,
                journal: Journal::Main,
                arrival: Arrival::AfterJournal,
            });
        }
        #[test]
        fn phase_3_current_before() {
            $check(Case {
                phase: 3,
                journal: Journal::Current,
                arrival: Arrival::BeforeJournal,
            });
        }
        #[test]
        fn phase_3_current_after() {
            $check(Case {
                phase: 3,
                journal: Journal::Current,
                arrival: Arrival::AfterJournal,
            });
        }
    };
}

fn set_phase(dir: &Dir, case: Case) {
    let paths = [preserved(dir, "")];
    match case.journal {
        Journal::Main => write_record(dir, case.phase, &paths),
        Journal::Current => {
            let journal = dir.0.join("state.db.quarantine");
            let mut value: serde_json::Value =
                serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
            value["phase"] = serde_json::json!(case.phase);
            fs::write(journal, serde_json::to_vec(&value).unwrap()).unwrap();
        }
    }
    if case.phase == 3 {
        let fresh = Dir::new("matrix-active-healthy");
        drop(open(&fresh));
        fs::copy(fresh.db(), dir.db()).unwrap();
    }
}

fn archive_case(case: Case, change: impl Fn(&Dir)) -> (Dir, Vec<u8>, Vec<u8>) {
    let dir = Dir::new("whole-group-recovery-table");
    let (database, foreign_wal) = archived_in_phase_two(&dir, false);
    if matches!(case.arrival, Arrival::BeforeJournal) {
        change(&dir);
    }
    set_phase(&dir, case);
    if matches!(case.arrival, Arrival::AfterJournal) {
        change(&dir);
    }
    (dir, database, foreign_wal)
}

fn listed_values(dir: &Dir, opened: StateOpened) -> Vec<(i64, String)> {
    let names = opened.notice.unwrap().files;
    drop(opened.store);
    names
        .iter()
        .filter(|name| {
            name.starts_with("state.db.broken-")
                && !name.ends_with("-wal")
                && !name.ends_with("-shm")
        })
        .map(|name| number_and_theme(dir.0.join(name)))
        .collect()
}

mod foreign_sidecars {
    use super::*;
    recovery_table!(check);

    fn check(case: Case) {
        let foreign = Dir::new("matrix-foreign-source");
        let (_, wal) = archived_in_phase_two(&foreign, false);
        let (dir, original, _) = archive_case(case, |dir| {
            fs::write(preserved(dir, "-wal"), &wal).unwrap();
        });
        let opened = match SqliteStateStore::open_at(&dir.0, NOW + 10) {
            Ok(opened) => opened,
            Err(error) => SqliteStateStore::start_empty_after(&dir.0, NOW + 20, &error)
                .unwrap_or_else(|why| panic!("{case:?}: {why:?}")),
        };
        assert_eq!(
            listed_values(&dir, opened),
            [(1, "dark".into())],
            "{case:?}"
        );
        assert_eq!(fs::read(preserved(&dir, "")).unwrap(), original, "{case:?}");
        assert_eq!(fs::read(preserved(&dir, "-wal")).unwrap(), wal, "{case:?}");
    }
}

mod restored_standalone {
    use super::*;
    recovery_table!(check);

    fn check(case: Case) {
        let (dir, original, _) = archive_case(case, |dir| {
            let path = preserved(dir, "");
            let kept = dir.0.join("backup-kept.db");
            fs::rename(&path, &kept).unwrap();
            fs::copy(kept, &path).unwrap();
        });
        let opened = SqliteStateStore::open_at(&dir.0, NOW + 10)
            .unwrap_or_else(|why| panic!("{case:?}: {why:?}"));
        let shown = futures_block(opened.store.pending_notice())
            .unwrap()
            .unwrap();
        assert!(
            shown.files.contains(&format!("state.db.broken-{STAMP}")),
            "{case:?}"
        );
        futures_block(opened.store.put_setting("theme".into(), "light".into())).unwrap();
        futures_block(opened.store.dismiss_notice(shown.generation)).unwrap();
        drop(opened);
        let reopened = open(&dir);
        assert!(reopened.notice.is_none(), "{case:?}");
        assert_eq!(
            futures_block(reopened.store.setting("theme".into())).unwrap(),
            Some("light".into()),
            "{case:?}"
        );
        assert_eq!(fs::read(preserved(&dir, "")).unwrap(), original);
    }
}

fn unchanged_files(dir: &Dir) -> Vec<(String, Vec<u8>)> {
    dir.names()
        .into_iter()
        .filter(|name| name != "state.db.lock")
        .map(|name| {
            let bytes = fs::read(dir.0.join(&name)).unwrap();
            (name, bytes)
        })
        .collect()
}

#[test]
fn legacy_and_current_healthy_restorations_never_borrow_an_old_wal() {
    for journal in [Journal::Main, Journal::Current] {
        for arrival in [Arrival::BeforeJournal, Arrival::AfterJournal] {
            let dir = Dir::new("matrix-healthy-restoration-old-wal");
            partial_archive_with_distinct_wals(&dir);
            fs::remove_file(preserved(&dir, "-wal")).unwrap();
            let healthy = Dir::new("matrix-restored-light");
            seeded(&healthy);
            raw(&healthy)
                .execute(
                    "INSERT OR REPLACE INTO device_settings (id,value) VALUES ('theme','light')",
                    [],
                )
                .unwrap();
            let replacement = fs::read(healthy.db()).unwrap();
            if matches!(journal, Journal::Current) {
                fs::rename(preserved(&dir, ""), dir.db()).unwrap();
                let record = files::begin(&dir.0, NOW, vec![]).unwrap();
                interrupt_archive(&dir, record, "state.db-wal");
            }
            if matches!(arrival, Arrival::BeforeJournal) {
                fs::write(dir.db(), &replacement).unwrap();
            }
            if matches!(journal, Journal::Main) {
                write_record(&dir, 1, &[]);
            }
            if matches!(arrival, Arrival::AfterJournal) {
                fs::write(dir.db(), &replacement).unwrap();
            }
            let before = unchanged_files(&dir);
            let refusal = open_err(&dir);
            assert!(
                matches!(refusal, StateError::Unavailable(_)),
                "{journal:?}/{arrival:?}: {refusal:?}"
            );
            if let Ok(choice) = SqliteStateStore::recovery_choice(&dir.0, &refusal) {
                assert!(
                    SqliteStateStore::start_empty_for_choice(&dir.0, NOW + 10, &choice).is_err()
                );
            }
            assert_eq!(unchanged_files(&dir), before, "{journal:?}/{arrival:?}");
        }
    }
}

fn read_kept_pairs(dir: &Dir, names: &[String]) -> Vec<(i64, String)> {
    names
        .iter()
        .filter(|name| {
            name.starts_with("state.db.broken-")
                && !name.ends_with("-wal")
                && !name.ends_with("-shm")
        })
        .filter_map(|name| {
            let bytes = fs::read(dir.0.join(name)).unwrap();
            if !bytes.starts_with(b"SQLite format 3") {
                return None;
            }
            let copy = Dir::new("matrix-inspect-only-a-copy");
            fs::create_dir_all(&copy.0).unwrap();
            fs::write(copy.db(), bytes).unwrap();
            let wal = format!("{name}-wal");
            if names.contains(&wal) {
                fs::copy(dir.0.join(wal), copy.0.join("state.db-wal")).unwrap();
            }
            Some(number_and_theme(copy.db()))
        })
        .collect()
}

#[test]
fn legacy_pairing_distinguishes_archived_and_active_wal_candidates_in_both_orders() {
    for original_wal_archived in [false, true] {
        for replacement_first in [false, true] {
            let dir = Dir::new("matrix-legacy-competing-pairs");
            let (_, foreign) = partial_archive_with_distinct_wals(&dir);
            fs::remove_file(preserved(&dir, "-wal")).unwrap();
            if original_wal_archived {
                fs::rename(dir.0.join("state.db-wal"), preserved(&dir, "-wal")).unwrap();
            }
            write_record(&dir, 1, &[]);
            if replacement_first {
                fs::write(dir.db(), garbage()).unwrap();
            }
            if original_wal_archived {
                fs::write(dir.0.join("state.db-wal"), &foreign).unwrap();
            }
            if !replacement_first {
                fs::write(dir.db(), garbage()).unwrap();
            }
            let before = unchanged_files(&dir);
            let refusal = open_err(&dir);
            match SqliteStateStore::start_empty_after(&dir.0, NOW + 10, &refusal) {
                Ok(opened) => {
                    let names = opened.notice.unwrap().files;
                    assert!(
                        read_kept_pairs(&dir, &names).contains(&(2, "dark".into())),
                        "{original_wal_archived}/{replacement_first}: {names:?}"
                    );
                    if original_wal_archived {
                        assert_eq!(
                            fs::read(dir.0.join("state.db-wal")).unwrap_or_else(|_| {
                                names
                                    .iter()
                                    .find_map(|name| {
                                        fs::read(dir.0.join(name))
                                            .ok()
                                            .filter(|bytes| *bytes == foreign)
                                    })
                                    .unwrap()
                            }),
                            foreign
                        );
                    }
                }
                Err(error) => {
                    let reason = error.to_string();
                    for name in [
                        format!("state.db.broken-{STAMP}"),
                        "state.db-wal".into(),
                        "state.db".into(),
                    ] {
                        assert!(reason.contains(&name), "{reason}");
                    }
                    assert_eq!(unchanged_files(&dir), before);
                }
            }
        }
    }
}

#[test]
fn later_recovery_keeps_the_verification_of_earlier_groups_in_both_completed_phases() {
    for phase in [2, 3] {
        let dir = Dir::new("matrix-phase-handoff-proof");
        let (_, foreign) = archived_in_phase_two(&dir, true);
        if phase == 3 {
            drop(SqliteStateStore::open_at(&dir.0, NOW + 1).unwrap());
        }
        fs::write(dir.db(), garbage()).unwrap();
        let recovered = match SqliteStateStore::open_at(&dir.0, NOW + 5) {
            Ok(opened) => opened,
            Err(refusal) => {
                SqliteStateStore::start_empty_after(&dir.0, NOW + 10, &refusal).unwrap()
            }
        };
        drop(recovered);
        fs::write(preserved(&dir, "-wal"), &foreign).unwrap();
        let before = unchanged_files(&dir);
        let opened = SqliteStateStore::open_at(&dir.0, NOW + 20).unwrap();
        let warning = opened.notice.unwrap().warnings.join(" ");
        assert!(
            warning.contains(&format!("state.db.broken-{STAMP}-wal")),
            "phase {phase}: {warning}"
        );
        drop(opened.store);
        assert_eq!(unchanged_files(&dir), before);
    }
}

#[test]
fn a_missing_copied_wal_is_rebuilt_from_its_verified_origin_in_both_completed_phases() {
    for (phase, rewritten) in [2, 3]
        .into_iter()
        .flat_map(|phase| [false, true].map(|rewritten| (phase, rewritten)))
    {
        let dir = Dir::new("matrix-missing-copy-wal");
        partial_archive_with_distinct_wals(&dir);
        fs::remove_file(preserved(&dir, "-wal")).unwrap();
        fs::rename(preserved(&dir, ""), dir.db()).unwrap();
        fs::remove_file(dir.0.join("state.db-shm")).unwrap();
        let record = files::begin(&dir.0, NOW, vec![]).unwrap();
        files::finish_renames(&dir.0, record).unwrap();
        drop(SqliteStateStore::open_at(&dir.0, NOW + 1).unwrap());
        let foreign = b"unrelated shared memory";
        fs::write(preserved(&dir, "-shm"), foreign).unwrap();
        let copied = SqliteStateStore::open_at(&dir.0, NOW + 10).unwrap();
        let names = copied.notice.unwrap().files;
        drop(copied.store);
        let copy = names
            .iter()
            .find(|name| {
                name.starts_with("state.db.broken-")
                    && !name.ends_with("-wal")
                    && !name.ends_with("-shm")
                    && **name != format!("state.db.broken-{STAMP}")
            })
            .unwrap();
        let moved = dir.0.join("copy-wal-kept-elsewhere");
        fs::rename(dir.0.join(format!("{copy}-wal")), &moved).unwrap();
        if rewritten {
            let replacement = Dir::new("rewritten-recovery-copy");
            fs::create_dir_all(&replacement.0).unwrap();
            fs::copy(dir.0.join(copy), replacement.db()).unwrap();
            let connection = Connection::open(replacement.db()).unwrap();
            connection
                .execute("UPDATE quarantine_theme SET value='foreign'", [])
                .unwrap();
            drop(connection);
            fs::write(dir.0.join(copy), fs::read(replacement.db()).unwrap()).unwrap();
        }
        let moved_bytes = fs::read(&moved).unwrap();
        let record = dir.0.join("state.db.quarantine");
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
        value["phase"] = serde_json::json!(phase);
        fs::write(record, serde_json::to_vec(&value).unwrap()).unwrap();
        let reopened = SqliteStateStore::open_at(&dir.0, NOW + 20).unwrap();
        let values = read_kept_pairs(&dir, &reopened.notice.unwrap().files);
        assert_eq!(
            values,
            [(2, "dark".into())],
            "phase {phase}, rewritten={rewritten}: only the verified committed image is complete"
        );
        assert_eq!(fs::read(preserved(&dir, "-shm")).unwrap(), foreign);
        assert_eq!(fs::read(moved).unwrap(), moved_bytes);
    }
}

#[test]
fn bounded_notices_rotate_whole_groups_for_legacy_and_current_history() {
    for journal in [Journal::Main, Journal::Current] {
        for sidecars in [false, true] {
            let dir = Dir::new("matrix-whole-group-rotation");
            fs::create_dir_all(&dir.0).unwrap();
            for index in 0..65 {
                fs::write(dir.db(), garbage()).unwrap();
                if sidecars {
                    fs::write(dir.0.join("state.db-wal"), b"kept WAL bytes").unwrap();
                    fs::write(dir.0.join("state.db-shm"), b"kept SHM bytes").unwrap();
                }
                let opened = SqliteStateStore::open_at(&dir.0, NOW + index).unwrap_or_else(|why| {
                    panic!("{journal:?}, sidecars={sidecars}, recovery={index}: {why:?}")
                });
                let names = opened.notice.as_ref().unwrap().files.clone();
                assert!(names.len() <= 64);
                if sidecars {
                    for name in &names {
                        let base = name
                            .strip_suffix("-wal")
                            .or_else(|| name.strip_suffix("-shm"))
                            .unwrap_or(name);
                        for suffix in ["", "-wal", "-shm"] {
                            assert!(
                                names.contains(&format!("{base}{suffix}")),
                                "{journal:?}/{index}: split group {names:?}"
                            );
                        }
                    }
                }
                futures_block(opened.store.put_setting("theme".into(), "light".into())).unwrap();
                drop(opened);
                if matches!(journal, Journal::Main) {
                    let record = dir.0.join("state.db.quarantine");
                    let value: serde_json::Value =
                        serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
                    fs::write(record, serde_json::to_vec(&serde_json::json!({"phase":3,"time":value["time"],"paths":value["paths"]})).unwrap()).unwrap();
                }
            }
            let archived = dir
                .names()
                .into_iter()
                .filter(|name| name.starts_with("state.db.broken-"))
                .count();
            assert_eq!(archived, if sidecars { 195 } else { 65 });
        }
    }
}

mod unpublished_retries {
    use super::*;
    recovery_table!(check);

    fn check(case: Case) {
        let foreign = Dir::new("matrix-unpublished-foreign");
        let (_, wal) = archived_in_phase_two(&foreign, false);
        let (dir, original, _) = archive_case(case, |dir| {
            fs::write(preserved(dir, "-wal"), &wal).unwrap();
        });
        let temporary = dir.0.join("state.db.quarantine.tmp");
        fs::create_dir(&temporary).unwrap();
        for attempt in 0..3 {
            let result = SqliteStateStore::open_at(&dir.0, NOW + 10 + attempt);
            if let Err(error) = result {
                let _ = SqliteStateStore::start_empty_after(&dir.0, NOW + 20 + attempt, &error);
            }
            let copies = dir
                .names()
                .iter()
                .filter(|name| {
                    name.starts_with("state.db.broken-")
                        && !name.ends_with("-wal")
                        && !name.ends_with("-shm")
                })
                .count();
            assert!(copies <= 2, "{case:?}, retry {attempt}: {copies} DB copies");
            assert_eq!(fs::read(preserved(&dir, "")).unwrap(), original);
            assert_eq!(fs::read(preserved(&dir, "-wal")).unwrap(), wal);
        }
        fs::remove_dir(temporary).unwrap();
        let opened = match SqliteStateStore::open_at(&dir.0, NOW + 30) {
            Ok(opened) => opened,
            Err(error) => SqliteStateStore::start_empty_after(&dir.0, NOW + 40, &error)
                .unwrap_or_else(|why| panic!("{case:?}: {why:?}")),
        };
        assert_eq!(listed_values(&dir, opened), [(1, "dark".into())]);
        let copies = dir
            .names()
            .iter()
            .filter(|name| {
                name.starts_with("state.db.broken-")
                    && !name.ends_with("-wal")
                    && !name.ends_with("-shm")
            })
            .count();
        assert!(
            copies <= 2,
            "{case:?}: successful retry retained {copies} DB copies"
        );
    }
}

#[test]
fn a_changed_standalone_database_cannot_claim_to_be_a_checkpoint() {
    for phase in [1, 2, 3] {
        for arrival in [Arrival::BeforeJournal, Arrival::AfterJournal] {
            let case = Case {
                phase,
                journal: Journal::Current,
                arrival,
            };
            let (dir, _, _) = archive_case(case, |dir| {
                Connection::open(preserved(dir, ""))
                    .unwrap()
                    .execute("UPDATE quarantine_theme SET value='foreign'", [])
                    .unwrap();
            });
            let before = unchanged_files(&dir);
            let result = SqliteStateStore::open_at(&dir.0, NOW + 10);
            if phase == 3 {
                let opened = result.unwrap();
                assert_ne!(opened.notice.unwrap().warnings, Vec::<String>::new());
                drop(opened.store);
            } else {
                assert!(
                    result.is_err(),
                    "{case:?}: this group never contained a WAL, so a changed digest cannot be a checkpoint"
                );
            }
            assert_eq!(unchanged_files(&dir), before);
        }
    }
}

/// A file that SQLite would ignore is no candidate, in either place.
#[test]
fn a_file_without_a_wal_header_never_hides_the_committed_wal() {
    for original_wal_archived in [false, true] {
        let dir = Dir::new("matrix-junk-beside-the-wal");
        partial_archive_with_distinct_wals(&dir);
        fs::remove_file(preserved(&dir, "-wal")).unwrap();
        let junk = b"not a write-ahead log";
        let junk_path = if original_wal_archived {
            fs::rename(dir.0.join("state.db-wal"), preserved(&dir, "-wal")).unwrap();
            dir.0.join("state.db-wal")
        } else {
            PathBuf::from(preserved(&dir, "-wal"))
        };
        fs::write(&junk_path, junk).unwrap();
        write_record(&dir, 1, &[]);
        let before = unchanged_files(&dir);
        let refusal = open_err(&dir);
        match SqliteStateStore::start_empty_after(&dir.0, NOW + 10, &refusal) {
            Ok(opened) => assert_eq!(
                read_kept_pairs(&dir, &opened.notice.unwrap().files),
                [(2, "dark".into())]
            ),
            Err(error) => {
                assert!(original_wal_archived, "{error:?}");
                assert_eq!(unchanged_files(&dir), before);
            }
        }
        assert_eq!(fs::read(junk_path).unwrap(), junk);
    }
}

#[test]
fn an_active_wal_the_journal_does_not_name_never_moves_beside_the_named_database() {
    let dir = Dir::new("matrix-named-database-later-wal");
    let (original, foreign) = archived_in_phase_two(&dir, false);
    write_record(&dir, 1, &[preserved(&dir, "")]);
    fs::write(dir.0.join("state.db-wal"), &foreign).unwrap();
    let refusal = open_err(&dir);
    assert!(matches!(refusal, StateError::Quarantine(_)), "{refusal:?}");
    assert_eq!(fs::read(dir.0.join("state.db-wal")).unwrap(), foreign);
    assert!(!PathBuf::from(preserved(&dir, "-wal")).exists());
    let opened = SqliteStateStore::start_empty_after(&dir.0, NOW + 10, &refusal).unwrap();
    let names = opened.notice.as_ref().unwrap().files.clone();
    assert_eq!(listed_values(&dir, opened), [(1, "dark".into())]);
    assert!(
        names
            .iter()
            .any(|name| fs::read(dir.0.join(name)).unwrap() == foreign),
        "{names:?}"
    );
    assert_eq!(fs::read(preserved(&dir, "")).unwrap(), original);
}
