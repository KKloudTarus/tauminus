// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later
//! Regression matrix for the pho-veteran review of #1178.

use super::finished_archive_support::*;
use super::recovery_matrix::checkpoint_policy::archived_pair;
use super::*;
use sha2::{Digest as _, Sha256};
use std::path::Path;

const OLD_STAMP: &str = "20261130T000000Z";

fn journal_path(dir: &Dir) -> PathBuf {
    dir.0.join("state.db.quarantine")
}

fn save(opened: &StateOpened) {
    futures_block(opened.store.put_setting("review".into(), "saved".into())).unwrap();
}

fn checkpoint_db(source_db: &Path, source_wal: &Path) -> Vec<u8> {
    let scratch = Dir::new("review-checkpoint-pair");
    fs::create_dir_all(&scratch.0).unwrap();
    fs::copy(source_db, scratch.db()).unwrap();
    fs::copy(source_wal, scratch.0.join("state.db-wal")).unwrap();
    let conn = Connection::open(scratch.db()).unwrap();
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    let _ = conn.close();
    fs::read(scratch.db()).unwrap()
}

fn edited_db(source_db: &Path, source_wal: Option<&Path>) -> Vec<u8> {
    let scratch = Dir::new("review-edited-pair");
    fs::create_dir_all(&scratch.0).unwrap();
    fs::copy(source_db, scratch.db()).unwrap();
    if let Some(wal) = source_wal {
        fs::copy(wal, scratch.0.join("state.db-wal")).unwrap();
    }
    let conn = Connection::open(scratch.db()).unwrap();
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA wal_autocheckpoint=0;
         PRAGMA wal_checkpoint(TRUNCATE);
         UPDATE quarantine_theme SET value='foreign';",
    )
    .unwrap();
    let _ = conn.close();
    fs::read(scratch.db()).unwrap()
}

fn fingerprint(path: &Path) -> (u64, Option<Vec<u8>>) {
    let len = fs::metadata(path).unwrap().len();
    if len <= 1024 * 1024 {
        (len, Some(fs::read(path).unwrap()))
    } else {
        (len, None)
    }
}

fn foreign_wal_bytes() -> Vec<u8> {
    let source = Dir::new("review-foreign-wal");
    partial_archive_with_distinct_wals(&source).1
}

fn expect_warning(tag: &str, notice: &tauminus_app::state::QuarantineNotice, name: &str) {
    assert!(
        notice.warnings.iter().any(|warning| {
            warning.contains(name)
                && (warning.contains("Committed changes may be missing")
                    || warning.contains("could not be verified"))
        }),
        "{tag}: warning for {name} missing: {notice:?}"
    );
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
fn whole_group_warning_keeps_surviving_proof_across_history() {
    for away in ["", "-wal"] {
        for copy in [false, true] {
            for rewritten in [false, true] {
                let tag = format!("away={away:?} copy={copy} rewritten={rewritten}");
                let dir = archived_pair(3, false);
                let survivor_suffix = if away.is_empty() { "-wal" } else { "" };
                let survivor = format!("state.db.broken-{STAMP}{survivor_suffix}");
                let moved = dir.0.join("moved-away-member");
                fs::rename(preserved(&dir, away), &moved).unwrap();
                let first = SqliteStateStore::open_at(&dir.0, NOW + 5).unwrap();
                expect_warning(
                    &tag,
                    first.notice.as_ref().unwrap(),
                    &format!("state.db.broken-{STAMP}{away}"),
                );
                save(&first);
                drop(first.store);

                fs::write(dir.db(), garbage()).unwrap();
                let second = SqliteStateStore::open_at(&dir.0, NOW + 10).unwrap();
                expect_warning(
                    &tag,
                    second.notice.as_ref().unwrap(),
                    &format!("state.db.broken-{STAMP}{away}"),
                );
                save(&second);
                drop(second.store);

                if rewritten {
                    let survivor_path = PathBuf::from(preserved(&dir, survivor_suffix));
                    if survivor_suffix == "-wal" {
                        fs::write(&survivor_path, foreign_wal_bytes()).unwrap();
                    } else {
                        let bytes = edited_db(&survivor_path, Some(&moved));
                        fs::write(&survivor_path, bytes).unwrap();
                    }
                }
                let archive = preserved(&dir, away);
                if copy {
                    fs::copy(&moved, &archive).unwrap();
                } else {
                    fs::rename(&moved, &archive).unwrap();
                }

                for n in [20, 30] {
                    let opened = SqliteStateStore::open_at(&dir.0, NOW + n)
                        .unwrap_or_else(|error| panic!("{tag} at {n}: {error:?}"));
                    let notice = opened.notice.clone().expect("undismissed notice");
                    save(&opened);
                    if rewritten {
                        expect_warning(&tag, &notice, &survivor);
                        let shown = notice.warnings.join(" ");
                        assert!(
                            shown.contains(&format!("state.db.broken-{STAMP}{survivor_suffix}")),
                            "{tag} at {n}: {notice:?}"
                        );
                    } else {
                        assert!(
                            notice.warnings.is_empty(),
                            "{tag} at {n}: unchanged return kept a warning: {notice:?} journal={}",
                            fs::read_to_string(journal_path(&dir)).unwrap()
                        );
                        assert_eq!(
                            number_and_theme(dir.0.join(format!("state.db.broken-{STAMP}"))),
                            (2, "dark".into()),
                            "{tag} at {n}"
                        );
                    }
                    drop(opened.store);
                }
                if !rewritten {
                    dismiss_ends_notice(&tag, &dir, NOW + 40);
                }
            }
        }
    }
}

#[test]
fn a_verified_checkpoint_image_resolves_a_warning_for_its_pair() {
    let dir = archived_pair(3, false);
    let moved = dir.0.join("moved-database");
    fs::rename(preserved(&dir, ""), &moved).unwrap();
    let first = SqliteStateStore::open_at(&dir.0, NOW + 5).unwrap();
    expect_warning(
        "checkpoint first",
        first.notice.as_ref().unwrap(),
        &format!("state.db.broken-{STAMP}"),
    );
    save(&first);
    drop(first.store);
    fs::write(dir.db(), garbage()).unwrap();
    let second = SqliteStateStore::open_at(&dir.0, NOW + 10).unwrap();
    save(&second);
    drop(second.store);

    let image = checkpoint_db(&moved, &PathBuf::from(preserved(&dir, "-wal")));
    fs::write(preserved(&dir, ""), &image).unwrap();
    let wal = PathBuf::from(preserved(&dir, "-wal"));
    fs::rename(&wal, dir.0.join("checkpointed-wal-away")).unwrap();
    fs::remove_file(preserved(&dir, "-shm")).unwrap();
    for n in [20, 30] {
        let opened = SqliteStateStore::open_at(&dir.0, NOW + n)
            .unwrap_or_else(|error| panic!("checkpoint at {n}: {error:?}"));
        let notice = opened.notice.clone().expect("undismissed notice");
        assert!(
            notice.warnings.is_empty(),
            "checkpoint at {n}: verified checkpoint image did not resolve: {notice:?}"
        );
        save(&opened);
        drop(opened.store);
    }
}

fn legacy_history_collision(oversize: bool) -> Dir {
    let dir = Dir::new("review-history-collision");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    let older = dir.0.join(format!("state.db.broken-{OLD_STAMP}"));
    if oversize {
        sparse(&older, files::MAX_COPY_DB_BYTES + 1);
    } else {
        fs::write(
            &older,
            b"one older archive of sixty two bytes kept in history!!",
        )
        .unwrap();
    }
    fs::write(
        preserved(&dir, ""),
        b"unrelated file at the planned destination",
    )
    .unwrap();
    write_record(&dir, 1, &[older.display().to_string()]);
    dir
}

#[test]
fn a_phase_one_history_collision_refuses_identically_and_a_fresh_choice_recovers() {
    for oversize in [false, true] {
        let dir = legacy_history_collision(oversize);
        let older = dir.0.join(format!("state.db.broken-{OLD_STAMP}"));
        let unrelated = PathBuf::from(preserved(&dir, ""));
        let before_unrelated = fs::read(&unrelated).unwrap();
        let before_older = fingerprint(&older);
        let refusal = open_err(&dir);
        let shown = refusal.to_string();
        assert!(
            shown.contains("state.db.broken-") && shown.contains("state.db"),
            "oversize={oversize}: {shown}"
        );
        for now in [NOW + 1, NOW + 2] {
            let next = SqliteStateStore::open_at(&dir.0, now).unwrap_err();
            assert_eq!(next.to_string(), shown, "oversize={oversize} at {now}");
        }
        let choice = SqliteStateStore::recovery_choice(&dir.0, &refusal)
            .unwrap_or_else(|error| panic!("oversize={oversize}: no choice: {error:?}"));
        let opened = SqliteStateStore::start_empty_for_choice(&dir.0, NOW + 10, &choice)
            .unwrap_or_else(|error| panic!("oversize={oversize}: choice failed: {error:?}"));
        let notice = opened.notice.clone().expect("undismissed notice");
        save(&opened);
        assert_eq!(fingerprint(&older), before_older);
        assert_eq!(fs::read(&unrelated).unwrap(), before_unrelated);
        assert!(
            notice
                .files
                .iter()
                .any(|name| name == &format!("state.db.broken-{OLD_STAMP}")),
            "oversize={oversize}: older archive lost from notice: {notice:?}"
        );
        drop(opened.store);
        let reopened = SqliteStateStore::open_at(&dir.0, NOW + 20).unwrap();
        let notice = reopened.notice.clone().expect("undismissed notice");
        save(&reopened);
        assert!(
            notice
                .files
                .iter()
                .any(|name| name == &format!("state.db.broken-{OLD_STAMP}")),
            "oversize={oversize}: older archive lost after restart: {notice:?}"
        );
        drop(reopened.store);
        assert_eq!(fs::read(&unrelated).unwrap(), before_unrelated);
    }
}

fn current_phase_one_with_history(oversize: bool, old_now: u64) -> Dir {
    let dir = Dir::new("review-current-history");
    fs::create_dir_all(&dir.0).unwrap();
    if oversize {
        sparse(&dir.db(), files::MAX_COPY_DB_BYTES + 1);
        drop(SqliteStateStore::start_empty(&dir.0, old_now).unwrap());
    } else {
        fs::write(
            dir.db(),
            b"older archive bytes kept by a finished quarantine of 62 bytes",
        )
        .unwrap();
        drop(SqliteStateStore::open_at(&dir.0, old_now).unwrap());
    }
    let previous = files::read_record(&dir.0).unwrap().unwrap();
    for suffix in ["", "-wal", "-shm"] {
        let _ = fs::remove_file(dir.0.join(format!("state.db{suffix}")));
    }
    fs::write(dir.db(), garbage()).unwrap();
    files::begin(&dir.0, NOW, previous.paths.clone()).unwrap();
    fs::write(
        preserved(&dir, ""),
        b"unrelated file at the current planned destination",
    )
    .unwrap();
    dir
}

#[test]
fn a_current_history_collision_keeps_completed_groups_in_place() {
    for oversize in [false, true] {
        let dir = current_phase_one_with_history(oversize, NOW - 86_400);
        let older = dir.0.join(format!("state.db.broken-{OLD_STAMP}"));
        let unrelated = PathBuf::from(preserved(&dir, ""));
        let before_unrelated = fs::read(&unrelated).unwrap();
        let older_proof = fingerprint(&older);
        let refusal = open_err(&dir);
        let choice = SqliteStateStore::recovery_choice(&dir.0, &refusal).unwrap_or_else(|error| {
            panic!("oversize={oversize}: Start empty not offered: {error:?} after {refusal:?}")
        });
        let opened = SqliteStateStore::start_empty_for_choice(&dir.0, NOW + 10, &choice)
            .unwrap_or_else(|error| panic!("oversize={oversize}: choice failed: {error:?}"));
        let notice = opened.notice.clone().expect("undismissed notice");
        save(&opened);
        assert_eq!(fingerprint(&older), older_proof);
        assert_eq!(fs::read(&unrelated).unwrap(), before_unrelated);
        assert!(
            notice
                .files
                .iter()
                .any(|name| name == &format!("state.db.broken-{OLD_STAMP}")),
            "oversize={oversize}: completed group left the notice: {notice:?}"
        );
        let copies = dir
            .names()
            .into_iter()
            .filter(|name| {
                name.starts_with("state.db.broken-")
                    && !name.ends_with("-wal")
                    && !name.ends_with("-shm")
                    && fingerprint(&dir.0.join(name)) == older_proof
            })
            .count();
        assert_eq!(
            copies, 1,
            "oversize={oversize}: a completed historical group was copied: {notice:?}"
        );
        drop(opened.store);
        let reopened = SqliteStateStore::open_at(&dir.0, NOW + 20).unwrap();
        save(&reopened);
        drop(reopened.store);
        assert_eq!(fs::read(&unrelated).unwrap(), before_unrelated);
        assert_eq!(fingerprint(&older), older_proof);
    }
}

#[cfg(unix)]
#[test]
fn a_half_linked_wal_is_one_interrupted_move_but_distinct_files_compete() {
    let dir = Dir::new("review-half-linked-wal");
    partial_archive_with_distinct_wals(&dir);
    fs::remove_file(preserved(&dir, "-wal")).unwrap();
    fs::hard_link(dir.0.join("state.db-wal"), preserved(&dir, "-wal")).unwrap();
    write_record(&dir, 1, &[]);
    let opened = SqliteStateStore::open_at(&dir.0, NOW + 10).unwrap();
    let notice = opened.notice.clone().expect("undismissed notice");
    assert!(
        !dir.0.join("state.db-wal").exists()
            || fs::read(dir.0.join("state.db-wal")).unwrap_or_default()
                != fs::read(preserved(&dir, "-wal")).unwrap(),
        "{notice:?}"
    );
    assert_eq!(
        number_and_theme(dir.0.join(format!("state.db.broken-{STAMP}"))),
        (2, "dark".into())
    );
    save(&opened);
    drop(opened.store);

    let other = Dir::new("review-distinct-equal-wals");
    partial_archive_with_distinct_wals(&other);
    fs::remove_file(preserved(&other, "-wal")).unwrap();
    let wal = fs::read(other.0.join("state.db-wal")).unwrap();
    fs::write(preserved(&other, "-wal"), &wal).unwrap();
    write_record(&other, 1, &[]);
    let before = unchanged_files(&other);
    let refusal = open_err(&other);
    assert!(matches!(refusal, StateError::Quarantine(_)), "{refusal:?}");
    assert_eq!(unchanged_files(&other), before);
    assert!(
        SqliteStateStore::recovery_choice(&other.0, &refusal).is_err(),
        "two distinct equal files are still competing"
    );
    assert_eq!(unchanged_files(&other), before);
}

#[test]
fn schema_999_phase_two_refusal_and_stale_reset_preserve_the_journal_bytes() {
    let dir = Dir::new("review-phase-two-schema-999");
    let opened = open(&dir);
    futures_block(opened.store.put_setting("theme".into(), "dark".into())).unwrap();
    drop(opened);
    let healthy = fs::read(dir.db()).unwrap();
    let mut newer = healthy.clone();
    newer[60..64].copy_from_slice(&999_i32.to_be_bytes());
    fs::write(dir.db(), newer).unwrap();
    write_record(&dir, 2, &[]);
    let journal = fs::read(dir.0.join("state.db.quarantine")).unwrap();
    let refusal = open_err(&dir);
    assert!(
        matches!(refusal, StateError::NewerVersion { found: 999, .. }),
        "{refusal:?}"
    );
    assert_eq!(
        fs::read(dir.0.join("state.db.quarantine")).unwrap(),
        journal,
        "the initial schema refusal rewrote an unchanged journal"
    );
    for now in [NOW + 1, NOW + 2] {
        let again = open_err(&dir);
        assert!(
            matches!(again, StateError::NewerVersion { found: 999, .. }),
            "at {now}: {again:?}"
        );
        assert_eq!(
            fs::read(dir.0.join("state.db.quarantine")).unwrap(),
            journal,
            "at {now}"
        );
    }

    fs::write(dir.db(), &healthy).unwrap();
    for now in [NOW + 10, NOW + 11] {
        let stale = SqliteStateStore::start_empty_after(&dir.0, now, &refusal).unwrap_err();
        assert!(
            stale.to_string().contains("quit and reopen"),
            "at {now}: {stale:?}"
        );
        assert_eq!(
            fs::read(dir.0.join("state.db.quarantine")).unwrap(),
            journal
        );
        assert_eq!(fs::read(dir.db()).unwrap(), healthy);
        assert!(!dir.names().iter().any(|name| name.contains(".broken-")));
    }
    let reopened = open(&dir);
    assert!(reopened.notice.is_some());
    assert_eq!(
        futures_block(reopened.store.setting("theme".into())).unwrap(),
        Some("dark".into())
    );
}

#[test]
fn schema_diagnosis_and_partial_warning_are_both_reported() {
    for replacement in [false, true] {
        let dir = newer_phase_one_missing_wal(replacement);
        for now in [NOW + 10, NOW + 11] {
            let refusal = open_err_at(&dir, now);
            let shown = refusal.to_string();
            assert!(
                shown.contains("Committed changes may be missing"),
                "replacement={replacement} at {now}: {shown}"
            );
            assert!(
                shown.contains(&format!("state.db.broken-{STAMP}")),
                "replacement={replacement} at {now}: {shown}"
            );
            assert!(
                shown.contains(&format!("state.db.broken-{STAMP}-wal")),
                "replacement={replacement} at {now}: {shown}"
            );
            if replacement {
                assert!(
                    shown.contains("state.db-wal"),
                    "replacement at {now}: {shown}"
                );
            }
            assert!(
                shown.contains("schema 999")
                    && shown.to_ascii_lowercase().contains("newer version"),
                "replacement={replacement} at {now}: schema reason lost: {shown}"
            );
            assert!(
                shown.to_ascii_lowercase().contains("compatible")
                    || shown.to_ascii_lowercase().contains("newer build"),
                "replacement={replacement} at {now}: no compatible build hint: {shown}"
            );
        }
        let refusal = open_err(&dir);
        let choice = SqliteStateStore::recovery_choice(&dir.0, &refusal)
            .unwrap_or_else(|error| panic!("replacement={replacement}: {error:?}"));
        let opened = SqliteStateStore::start_empty_for_choice(&dir.0, NOW + 20, &choice)
            .unwrap_or_else(|error| panic!("replacement={replacement}: {error:?}"));
        save(&opened);
        drop(opened.store);
    }
}

fn open_err_at(dir: &Dir, now: u64) -> StateError {
    SqliteStateStore::open_at(&dir.0, now).unwrap_err()
}

#[test]
fn a_missing_expected_database_from_a_frozen_group_stays_named() {
    let dir = Dir::new("review-frozen-missing-db");
    partial_archive_with_distinct_wals(&dir);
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
    let interrupted = files::finish_renames(&dir.0, record);
    files::MOVE_HOOK.with(|hook| *hook.borrow_mut() = None);
    assert!(matches!(interrupted, Err(StateError::Unavailable(_))));
    let archived = PathBuf::from(preserved(&dir, ""));
    assert!(archived.exists());
    fs::rename(&archived, dir.0.join("archived-database-moved-aside")).unwrap();

    let refusal = open_err(&dir);
    let choice = SqliteStateStore::recovery_choice(&dir.0, &refusal)
        .unwrap_or_else(|error| panic!("no Start empty choice: {error:?} after {refusal:?}"));
    let opened = SqliteStateStore::start_empty_for_choice(&dir.0, NOW + 10, &choice)
        .unwrap_or_else(|error| panic!("choice failed: {error:?}"));
    let db_name = format!("state.db.broken-{STAMP}");
    let false_wal = format!("{db_name}-wal");
    let check_only_database_missing =
        |tag: &str, notice: &tauminus_app::state::QuarantineNotice| {
            assert_eq!(notice.missing, vec![db_name.clone()], "{tag}: {notice:?}");
            assert!(
                notice.files.contains(&db_name),
                "{tag}: missing database lost: {notice:?}"
            );
            assert!(
                notice
                    .warnings
                    .iter()
                    .any(|warning| warning.contains(&db_name)),
                "{tag}: no warning naming the missing database: {notice:?}"
            );
            assert!(
                !notice
                    .warnings
                    .iter()
                    .any(|warning| warning.contains(&false_wal)),
                "{tag}: warning names a WAL that never existed: {notice:?}"
            );
        };
    let notice = opened.notice.clone().expect("undismissed notice");
    save(&opened);
    check_only_database_missing("first notice", &notice);
    assert!(
        notice.files.iter().any(|name| name.ends_with("-wal")
            && fs::read(dir.0.join(name)).is_ok_and(|bytes| !bytes.is_empty())),
        "surviving WAL lost: {notice:?}"
    );
    drop(opened.store);
    for now in [NOW + 20, NOW + 30] {
        let reopened = SqliteStateStore::open_at(&dir.0, now)
            .unwrap_or_else(|error| panic!("at {now}: {error:?}"));
        let notice = reopened.notice.clone().expect("undismissed notice");
        save(&reopened);
        check_only_database_missing(&format!("at {now}"), &notice);
        assert!(
            notice.files.iter().any(|name| name.ends_with("-wal")),
            "at {now}: surviving WAL lost: {notice:?}"
        );
        drop(reopened.store);
    }
    let moved_aside = dir.0.join("archived-database-moved-aside");
    fs::copy(&moved_aside, preserved(&dir, "")).unwrap();
    for now in [NOW + 35, NOW + 36] {
        let reopened = SqliteStateStore::open_at(&dir.0, now)
            .unwrap_or_else(|error| panic!("restored at {now}: {error:?}"));
        let notice = reopened.notice.clone().expect("undismissed notice");
        save(&reopened);
        assert!(
            notice.missing.is_empty() && notice.warnings.is_empty(),
            "restored database at {now} did not end the warning: {notice:?}"
        );
        drop(reopened.store);
    }
    dismiss_ends_notice("frozen missing", &dir, NOW + 40);
}

#[test]
fn a_missing_archived_recovery_journal_stays_named() {
    for damaged_database in [false, true] {
        let dir = Dir::new("review-journal-archive");
        fs::create_dir_all(&dir.0).unwrap();
        if damaged_database {
            fs::write(dir.db(), garbage()).unwrap();
        }
        fs::write(dir.0.join("state.db.quarantine"), b"malformed record bytes").unwrap();
        let started = SqliteStateStore::start_empty(&dir.0, NOW).unwrap();
        let journal_archive = format!("state.db.quarantine.broken-{STAMP}");
        assert!(
            started
                .notice
                .as_ref()
                .unwrap()
                .files
                .contains(&journal_archive)
        );
        save(&started);
        drop(started.store);
        let archive = dir.0.join(&journal_archive);
        fs::rename(&archive, dir.0.join("journal-moved-elsewhere")).unwrap();
        for now in [NOW + 10, NOW + 20] {
            let opened = SqliteStateStore::open_at(&dir.0, now)
                .unwrap_or_else(|error| panic!("damaged={damaged_database} at {now}: {error:?}"));
            let notice = opened.notice.clone().expect("undismissed notice");
            save(&opened);
            assert!(
                notice.files.contains(&journal_archive),
                "damaged={damaged_database} at {now}: journal archive lost: {notice:?}"
            );
            assert!(
                notice
                    .warnings
                    .iter()
                    .any(|warning| warning.contains(&journal_archive)),
                "damaged={damaged_database} at {now}: no journal warning: {notice:?}"
            );
            drop(opened.store);
        }
        fs::copy(dir.0.join("journal-moved-elsewhere"), &archive).unwrap();
        for now in [NOW + 30, NOW + 40] {
            let opened = SqliteStateStore::open_at(&dir.0, now)
                .unwrap_or_else(|error| panic!("restored at {now}: {error:?}"));
            let notice = opened.notice.clone().expect("undismissed notice");
            save(&opened);
            assert!(
                !notice
                    .warnings
                    .iter()
                    .any(|warning| warning.contains(&journal_archive)),
                "restored copy kept journal warning at {now}: {notice:?}"
            );
            assert!(
                notice.files.contains(&journal_archive),
                "restored journal path lost at {now}: {notice:?}"
            );
            drop(opened.store);
        }
        dismiss_ends_notice("journal archive", &dir, NOW + 50);
    }
}

#[cfg(windows)]
#[test]
fn a_held_newer_database_keeps_schema_and_partial_reasons_windows() {
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt;

    for replace in [false, true] {
        let dir = Dir::new("review-windows-held-newer");
        fs::create_dir_all(&dir.0).unwrap();
        seeded(&dir);
        let connection = Connection::open(dir.db()).unwrap();
        connection
            .execute_batch(
                "PRAGMA journal_mode=WAL;
                 PRAGMA wal_autocheckpoint=0;
                 CREATE TABLE quarantine_payload (value TEXT NOT NULL);
                 PRAGMA user_version=999;
                 PRAGMA wal_checkpoint(TRUNCATE);
                 INSERT INTO quarantine_payload VALUES ('committed in WAL');",
            )
            .unwrap();
        let snapshots: Vec<_> = ["", "-wal", "-shm"]
            .into_iter()
            .map(|suffix| {
                (
                    suffix,
                    fs::read(dir.0.join(format!("state.db{suffix}"))).unwrap(),
                )
            })
            .collect();
        drop(connection);
        for (suffix, bytes) in snapshots {
            fs::write(dir.0.join(format!("state.db{suffix}")), bytes).unwrap();
        }
        let held = OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(dir.db())
            .unwrap();
        let first = SqliteStateStore::start_empty(&dir.0, NOW).unwrap_err();
        assert!(matches!(first, StateError::Unavailable(_)), "{first:?}");
        drop(held);
        let replacement = foreign_wal_bytes();
        if replace {
            fs::write(dir.0.join("state.db-wal"), &replacement).unwrap();
        } else {
            fs::rename(
                dir.0.join("state.db-wal"),
                dir.0.join("original-wal-kept-elsewhere"),
            )
            .unwrap();
        }
        for now in [NOW + 10, NOW + 11] {
            let refusal = open_err_at(&dir, now);
            let shown = refusal.to_string();
            assert!(
                shown.contains("Committed changes may be missing")
                    && shown.contains(&format!("state.db.broken-{STAMP}"))
                    && shown.contains(&format!("state.db.broken-{STAMP}-wal")),
                "replace={replace} at {now}: {shown}"
            );
            assert!(
                shown.contains("schema 999")
                    && shown.to_ascii_lowercase().contains("newer version")
                    && shown.to_ascii_lowercase().contains("compatible"),
                "replace={replace} at {now}: {shown}"
            );
        }
        let refusal = open_err(&dir);
        let choice = SqliteStateStore::recovery_choice(&dir.0, &refusal).unwrap();
        let opened = SqliteStateStore::start_empty_for_choice(&dir.0, NOW + 20, &choice).unwrap();
        save(&opened);
    }
}

#[cfg(windows)]
#[test]
fn a_held_wal_then_moved_archived_database_stays_named_windows() {
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt;

    let dir = Dir::new("review-windows-held-wal");
    partial_archive_with_distinct_wals(&dir);
    fs::remove_file(preserved(&dir, "-wal")).unwrap();
    fs::rename(preserved(&dir, ""), dir.db()).unwrap();
    let record = files::begin(&dir.0, NOW, vec![]).unwrap();
    let held = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(dir.0.join("state.db-wal"))
        .unwrap();
    let interrupted = files::finish_renames(&dir.0, record);
    drop(held);
    assert!(matches!(interrupted, Err(StateError::Unavailable(_))));
    let archived = PathBuf::from(preserved(&dir, ""));
    assert!(archived.exists());
    fs::rename(&archived, dir.0.join("archived-database-moved-aside")).unwrap();
    let refusal = open_err(&dir);
    let choice = SqliteStateStore::recovery_choice(&dir.0, &refusal).unwrap();
    let opened = SqliteStateStore::start_empty_for_choice(&dir.0, NOW + 10, &choice).unwrap();
    let db_name = format!("state.db.broken-{STAMP}");
    let false_wal = format!("{db_name}-wal");
    let check_only_database_missing =
        |tag: &str, notice: &tauminus_app::state::QuarantineNotice| {
            assert_eq!(notice.missing, vec![db_name.clone()], "{tag}: {notice:?}");
            assert!(
                notice.files.contains(&db_name),
                "{tag}: missing database lost: {notice:?}"
            );
            assert!(
                notice
                    .warnings
                    .iter()
                    .any(|warning| warning.contains(&db_name)),
                "{tag}: no warning naming the missing database: {notice:?}"
            );
            assert!(
                !notice
                    .warnings
                    .iter()
                    .any(|warning| warning.contains(&false_wal)),
                "{tag}: warning names a WAL that never existed: {notice:?}"
            );
        };
    let notice = opened.notice.clone().expect("undismissed notice");
    save(&opened);
    check_only_database_missing("first notice", &notice);
    assert!(
        notice.files.iter().any(|name| name.ends_with("-wal")),
        "{notice:?}"
    );
    drop(opened.store);
    for now in [NOW + 20, NOW + 30] {
        let reopened = SqliteStateStore::open_at(&dir.0, now).unwrap();
        let notice = reopened.notice.clone().expect("undismissed notice");
        save(&reopened);
        check_only_database_missing(&format!("at {now}"), &notice);
        assert!(
            notice.files.iter().any(|name| name.ends_with("-wal")),
            "{notice:?}"
        );
        drop(reopened.store);
    }
    dismiss_ends_notice("windows held wal", &dir, NOW + 40);
}

#[test]
fn legacy_unverified_warning_stays_text_only_across_second_damage_and_restarts() {
    let dir = Dir::new("review-legacy-unverified-second-damage");
    fs::create_dir_all(&dir.0).unwrap();
    drop(SqliteStateStore::open_at(&dir.0, NOW - 5).unwrap());
    let archived_db = PathBuf::from(preserved(&dir, ""));
    let archived_wal = PathBuf::from(preserved(&dir, "-wal"));
    fs::write(&archived_db, garbage()).unwrap();
    fs::write(&archived_wal, garbage()).unwrap();
    write_record(
        &dir,
        3,
        &[
            archived_db.display().to_string(),
            archived_wal.display().to_string(),
        ],
    );
    let db_name = format!("state.db.broken-{STAMP}");
    let wal_name = format!("{db_name}-wal");
    let expect_legacy_warning = |tag: &str, notice: &tauminus_app::state::QuarantineNotice| {
        assert!(
            notice.warnings.iter().any(|warning| {
                warning.contains("Committed changes may be missing")
                    && warning.contains(&db_name)
                    && warning.contains(&wal_name)
            }),
            "{tag}: legacy unverified warning lost: {notice:?}"
        );
    };

    let first = SqliteStateStore::open_at(&dir.0, NOW + 1).unwrap();
    let notice = first.notice.clone().expect("undismissed notice");
    expect_legacy_warning("first notice", &notice);
    save(&first);
    drop(first.store);

    fs::write(dir.db(), garbage()).unwrap();
    let second = SqliteStateStore::open_at(&dir.0, NOW + 10).unwrap();
    let notice = second.notice.clone().expect("undismissed notice");
    expect_legacy_warning("second damage first notice", &notice);
    save(&second);
    drop(second.store);
    let saved = files::read_record(&dir.0).unwrap().unwrap();
    let warning = saved
        .warnings
        .get(STAMP)
        .expect("saved legacy unverified warning");
    assert!(
        warning.whole.is_empty() && warning.missing.is_empty(),
        "legacy unverified warning must stay text-only: {warning:?}"
    );

    for now in [NOW + 20, NOW + 30] {
        let opened = SqliteStateStore::open_at(&dir.0, now)
            .unwrap_or_else(|error| panic!("restart at {now}: {error:?}"));
        let notice = opened.notice.clone().expect("undismissed notice");
        expect_legacy_warning(&format!("restart at {now}"), &notice);
        save(&opened);
        drop(opened.store);
    }
    dismiss_ends_notice("legacy unverified second damage", &dir, NOW + 40);
}

#[test]
fn salvaged_replacement_wal_warning_uses_origin_name_not_metadata_stamp() {
    use super::recovery_matrix::informed_partial_choice::pending_without_original_wal;

    let dir = pending_without_original_wal(Some(true));
    let replacement = PathBuf::from(preserved(&dir, "-wal"));
    let size = files::MAX_COPY_WAL_BYTES + 1;
    sparse(&replacement, size);
    let refusal = open_err(&dir);
    let choice = SqliteStateStore::recovery_choice(&dir.0, &refusal)
        .unwrap_or_else(|error| panic!("no choice after {refusal:?}: {error:?}"));
    let opened = SqliteStateStore::start_empty_for_choice(&dir.0, NOW + 10, &choice)
        .unwrap_or_else(|error| panic!("choice failed after {refusal:?}: {error:?}"));
    let notice = opened.notice.clone().expect("undismissed notice");
    save(&opened);
    let fake = "state.db.broken-19700101T000000Z-wal";
    let origin = format!("state.db.broken-{STAMP}-wal");
    let expect_origin_warning = |tag: &str, notice: &tauminus_app::state::QuarantineNotice| {
        assert!(
            !notice.warnings.iter().any(|warning| warning.contains(fake))
                && !notice.files.iter().any(|name| name == fake)
                && !notice.missing.iter().any(|name| name == fake),
            "{tag}: metadata stamp leaked into notice: {notice:?}"
        );
        assert!(
            notice
                .warnings
                .iter()
                .any(|warning| warning.contains(&origin)),
            "{tag}: origin WAL name missing from warning: {notice:?}"
        );
        assert!(
            notice.files.iter().any(|name| name == &origin),
            "{tag}: origin WAL missing from files: {notice:?}"
        );
    };
    expect_origin_warning("first notice", &notice);
    assert_eq!(
        fs::metadata(&replacement).unwrap().len(),
        size,
        "real replacement WAL changed"
    );
    drop(opened.store);

    let reopened = SqliteStateStore::open_at(&dir.0, NOW + 20)
        .unwrap_or_else(|error| panic!("restart: {error:?}"));
    let notice = reopened.notice.clone().expect("undismissed notice");
    expect_origin_warning("restart", &notice);
    save(&reopened);
    drop(reopened.store);
}

#[test]
fn n1_copied_wal_warning_names_the_actual_copy_not_its_origin() {
    use super::recovery_matrix::informed_partial_choice::pending_without_original_wal;

    let dir = pending_without_original_wal(Some(true));
    let refusal = open_err(&dir);
    let choice = SqliteStateStore::recovery_choice(&dir.0, &refusal)
        .unwrap_or_else(|error| panic!("no choice after {refusal:?}: {error:?}"));
    let opened = SqliteStateStore::start_empty_for_choice(&dir.0, NOW + 10, &choice)
        .unwrap_or_else(|error| panic!("choice failed after {refusal:?}: {error:?}"));
    let notice = opened.notice.clone().expect("undismissed notice");
    save(&opened);
    let kept_wals: Vec<&String> = notice
        .files
        .iter()
        .filter(|name| name.ends_with("-wal"))
        .collect();
    assert!(!kept_wals.is_empty(), "{notice:?}");
    let shown = notice.warnings.join(" ");
    for wal in &kept_wals {
        assert!(
            shown.contains(wal.as_str()),
            "kept WAL {wal} is not named in the warning: {notice:?}"
        );
    }
    drop(opened.store);

    let reopened = SqliteStateStore::open_at(&dir.0, NOW + 20)
        .unwrap_or_else(|error| panic!("restart: {error:?}"));
    let notice = reopened.notice.clone().expect("undismissed notice");
    let shown = notice.warnings.join(" ");
    for wal in notice.files.iter().filter(|name| name.ends_with("-wal")) {
        assert!(
            shown.contains(wal.as_str()),
            "kept WAL {wal} is not named after restart: {notice:?}"
        );
    }
    save(&reopened);
    drop(reopened.store);
}

#[test]
fn n1_copied_pair_warning_names_kept_copy_after_origin_removed_and_copy_rewritten() {
    let dir = Dir::new("review-n1-copied-pair");
    partial_archive_with_distinct_wals(&dir);
    fs::remove_file(preserved(&dir, "-wal")).unwrap();
    fs::rename(preserved(&dir, ""), dir.db()).unwrap();
    fs::remove_file(dir.0.join("state.db-shm")).unwrap();
    let record = files::begin(&dir.0, NOW, vec![]).unwrap();
    files::finish_renames(&dir.0, record).unwrap();
    drop(SqliteStateStore::open_at(&dir.0, NOW + 1).unwrap());
    fs::write(preserved(&dir, "-shm"), b"unrelated shared memory").unwrap();
    let copied = SqliteStateStore::open_at(&dir.0, NOW + 10).unwrap();
    let names = copied.notice.clone().expect("undismissed notice").files;
    drop(copied.store);
    let copy = names
        .iter()
        .find(|name| {
            name.starts_with("state.db.broken-")
                && !name.ends_with("-wal")
                && !name.ends_with("-shm")
                && **name != format!("state.db.broken-{STAMP}")
        })
        .expect("rebuilt copy")
        .clone();
    let origin = format!("state.db.broken-{STAMP}");
    for suffix in ["", "-wal", "-shm"] {
        let _ = fs::remove_file(dir.0.join(format!("{origin}{suffix}")));
    }
    fs::write(dir.0.join(&copy), garbage()).unwrap();
    let shown_for = |tag: &str, notice: &tauminus_app::state::QuarantineNotice| {
        let shown = notice.warnings.join(" ");
        assert!(
            shown.contains(&copy),
            "{tag}: warning must name the rewritten copy {copy}: {notice:?}"
        );
        assert!(
            !shown.contains(&origin),
            "{tag}: warning names removed origin {origin}: {notice:?}"
        );
    };
    let opened = SqliteStateStore::open_at(&dir.0, NOW + 20)
        .unwrap_or_else(|error| panic!("open copied pair: {error:?}"));
    let notice = opened.notice.clone().expect("undismissed notice");
    save(&opened);
    shown_for("first notice", &notice);
    drop(opened.store);
    let reopened = SqliteStateStore::open_at(&dir.0, NOW + 30)
        .unwrap_or_else(|error| panic!("restart copied pair: {error:?}"));
    let notice = reopened.notice.clone().expect("undismissed notice");
    save(&reopened);
    shown_for("restart", &notice);
    drop(reopened.store);
}

fn interrupt_wal_move() {
    files::MOVE_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(|from, to| {
            if from.file_name().unwrap() == "state.db-wal" {
                return Err(std::io::ErrorKind::PermissionDenied.into());
            }
            fs::rename(from, to)
        }));
    });
}

fn clear_move_hook() {
    files::MOVE_HOOK.with(|hook| *hook.borrow_mut() = None);
}

#[test]
fn n2_second_retarget_replaces_old_wal_name_in_warning_text() {
    let dir = Dir::new("review-n2-second-retarget");
    partial_archive_with_distinct_wals(&dir);
    fs::remove_file(preserved(&dir, "-wal")).unwrap();
    fs::rename(preserved(&dir, ""), dir.db()).unwrap();
    let record = files::begin(&dir.0, NOW, vec![]).unwrap();
    interrupt_wal_move();
    let interrupted = files::finish_renames(&dir.0, record);
    clear_move_hook();
    assert!(matches!(interrupted, Err(StateError::Unavailable(_))));
    let archived = PathBuf::from(preserved(&dir, ""));
    fs::rename(&archived, dir.0.join("archived-database-moved-aside")).unwrap();

    let refusal = open_err(&dir);
    let choice = SqliteStateStore::recovery_choice(&dir.0, &refusal)
        .unwrap_or_else(|error| panic!("no first choice: {error:?} after {refusal:?}"));
    interrupt_wal_move();
    let blocked = SqliteStateStore::start_empty_for_choice(&dir.0, NOW + 10, &choice);
    clear_move_hook();
    assert!(
        blocked.is_err(),
        "held WAL must stop the first choice from completing: {:?}",
        blocked.as_ref().err()
    );
    let journal = files::read_record(&dir.0)
        .unwrap()
        .expect("phase one record");
    let old_stamp = journal
        .destinations
        .get("-wal")
        .expect("retargeted WAL path")
        .clone();
    let old_name = format!("state.db.broken-{old_stamp}-wal");
    assert!(
        !dir.0.join(&old_name).exists(),
        "held WAL was moved to {old_name}"
    );

    fs::write(dir.db(), garbage()).unwrap();
    let refusal = open_err_at(&dir, NOW + 15);
    let choice = SqliteStateStore::recovery_choice(&dir.0, &refusal)
        .unwrap_or_else(|error| panic!("no second choice: {error:?} after {refusal:?}"));
    let opened = SqliteStateStore::start_empty_for_choice(&dir.0, NOW + 20, &choice)
        .unwrap_or_else(|error| panic!("second choice failed: {error:?}"));
    let notice = opened.notice.clone().expect("undismissed notice");
    save(&opened);
    let shown = notice.warnings.join(" ");
    assert!(
        !shown.contains(&old_name),
        "old WAL name {old_name} remained in warning text: {notice:?}"
    );
    drop(opened.store);
    let reopened = SqliteStateStore::open_at(&dir.0, NOW + 30)
        .unwrap_or_else(|error| panic!("restart: {error:?}"));
    let notice = reopened.notice.clone().expect("undismissed notice");
    save(&reopened);
    let shown = notice.warnings.join(" ");
    assert!(
        !shown.contains(&old_name),
        "old WAL name {old_name} returned after restart: {notice:?}"
    );
    drop(reopened.store);
}

#[cfg(windows)]
#[test]
fn n2_second_retarget_with_held_wal_replaces_old_wal_name_windows() {
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt;

    let dir = Dir::new("review-n2-held-wal-windows");
    partial_archive_with_distinct_wals(&dir);
    fs::remove_file(preserved(&dir, "-wal")).unwrap();
    fs::rename(preserved(&dir, ""), dir.db()).unwrap();
    let record = files::begin(&dir.0, NOW, vec![]).unwrap();
    let held = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(dir.0.join("state.db-wal"))
        .unwrap();
    let interrupted = files::finish_renames(&dir.0, record);
    assert!(matches!(interrupted, Err(StateError::Unavailable(_))));
    let archived = PathBuf::from(preserved(&dir, ""));
    fs::rename(&archived, dir.0.join("archived-database-moved-aside")).unwrap();

    let refusal = open_err(&dir);
    let choice = SqliteStateStore::recovery_choice(&dir.0, &refusal)
        .unwrap_or_else(|error| panic!("no first choice: {error:?} after {refusal:?}"));
    let blocked = SqliteStateStore::start_empty_for_choice(&dir.0, NOW + 10, &choice);
    assert!(
        blocked.is_err(),
        "held WAL must stop the first choice from completing: {:?}",
        blocked.as_ref().err()
    );
    let journal = files::read_record(&dir.0)
        .unwrap()
        .expect("phase one record");
    let old_stamp = journal
        .destinations
        .get("-wal")
        .expect("retargeted WAL path")
        .clone();
    let old_name = format!("state.db.broken-{old_stamp}-wal");
    assert!(!dir.0.join(&old_name).exists(), "held WAL was moved");

    fs::write(dir.db(), garbage()).unwrap();
    let refusal = open_err_at(&dir, NOW + 15);
    let choice = SqliteStateStore::recovery_choice(&dir.0, &refusal)
        .unwrap_or_else(|error| panic!("no second choice: {error:?} after {refusal:?}"));
    let blocked = SqliteStateStore::start_empty_for_choice(&dir.0, NOW + 20, &choice);
    assert!(
        blocked.is_err(),
        "held WAL must stop the second choice from completing: {:?}",
        blocked.as_ref().err()
    );
    drop(held);

    let opened = SqliteStateStore::open_at(&dir.0, NOW + 30)
        .unwrap_or_else(|error| panic!("resume after release: {error:?}"));
    let notice = opened.notice.clone().expect("undismissed notice");
    save(&opened);
    let shown = notice.warnings.join(" ");
    assert!(
        !shown.contains(&old_name),
        "old WAL name {old_name} remained in warning text: {notice:?}"
    );
    drop(opened.store);
    let reopened = SqliteStateStore::open_at(&dir.0, NOW + 40)
        .unwrap_or_else(|error| panic!("restart: {error:?}"));
    let notice = reopened.notice.clone().expect("undismissed notice");
    save(&reopened);
    let shown = notice.warnings.join(" ");
    assert!(
        !shown.contains(&old_name),
        "old WAL name {old_name} returned after restart: {notice:?}"
    );
    drop(reopened.store);
}

#[test]
fn n2_file_name_token_replacement_keeps_prefixes_and_unrelated_names() {
    let db = "state.db.broken-20261201T000010Z";
    let new_db = "state.db.broken-20261201T000020Z";
    let wal = format!("{db}-wal");
    let new_wal = format!("{new_db}-wal");
    let text =
        format!("{wal}. {wal}2 prefix-{wal} {wal}, unrelated state.db.broken-20261201T000030Z-wal");
    assert_eq!(
        files::replace_file_name_token(&text, &wal, &new_wal),
        format!(
            "{new_wal}. {wal}2 prefix-{wal} {new_wal}, unrelated state.db.broken-20261201T000030Z-wal"
        )
    );
    assert_eq!(
        files::replace_file_name_token(&format!("{db}-wal and {db}."), db, new_db),
        format!("{db}-wal and {new_db}.")
    );
}

fn sha256_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut text = String::new();
    for byte in Sha256::digest(bytes) {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

fn record_with_whole(warning_stamp: &str, whole: &serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "phase": 3,
        "time": STAMP,
        "paths": [],
        "warnings": {
            warning_stamp: {
                "text": "Committed changes may be missing",
                "whole": whole,
            }
        },
    })
}

fn valid_whole(index: usize, path_stamp: Option<&str>) -> serde_json::Value {
    let mut member = serde_json::json!({
        "index": index,
        "identity": "unix:1:2",
        "proof": "a".repeat(64),
    });
    if let Some(stamp) = path_stamp {
        member["path_stamp"] = serde_json::Value::String(stamp.to_owned());
    }
    member
}

fn assert_record_rejected(record: &serde_json::Value, reason: &str) {
    let dir = Dir::new("review-rejected-record");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(
        dir.0.join("state.db.quarantine"),
        serde_json::to_vec(record).unwrap(),
    )
    .unwrap();
    assert!(files::read_record(&dir.0).is_err(), "{reason}: {record}");
}

#[test]
fn saved_warning_whole_proof_rejects_malformed_original_path_stamps() {
    let proof = "a".repeat(64);
    let long = "x".repeat(200);
    let bad = [
        "20261201T000000Z/../escape",
        "20261201T000000Z-wal",
        r"20261201T000000Z\..\escape",
        "20261201T000000Z\0tail",
        "20261201T00000",
        long.as_str(),
        "../20261201T000000Z",
    ];
    for stamp in bad {
        let whole = serde_json::json!([
            valid_whole(0, None),
            valid_whole(1, Some(stamp)),
            {"index": 2, "absent": true},
        ]);
        assert_record_rejected(
            &record_with_whole(STAMP, &whole),
            &format!("malformed original stamp accepted: {stamp:?}"),
        );
    }

    let misplaced = [
        serde_json::json!([
            valid_whole(0, Some(OLD_STAMP)),
            valid_whole(1, None),
            {"index": 2, "absent": true},
        ]),
        serde_json::json!([
            valid_whole(0, None),
            valid_whole(1, None),
            valid_whole(2, Some(OLD_STAMP)),
        ]),
        serde_json::json!([
            valid_whole(0, None),
            {"index": 1, "absent": true, "path_stamp": OLD_STAMP},
            {"index": 2, "absent": true},
        ]),
        serde_json::json!([
            valid_whole(0, None),
            {"index": 1, "path_stamp": OLD_STAMP},
            {"index": 2, "absent": true},
        ]),
    ];
    for whole in misplaced {
        assert_record_rejected(
            &record_with_whole(STAMP, &whole),
            "semantically misplaced path_stamp accepted",
        );
    }

    let dir = Dir::new("review-valid-path-stamp");
    fs::create_dir_all(&dir.0).unwrap();
    let valid = record_with_whole(
        STAMP,
        &serde_json::json!([
            valid_whole(0, None),
            valid_whole(1, Some(OLD_STAMP)),
            {"index": 2, "absent": true},
        ]),
    );
    fs::write(
        dir.0.join("state.db.quarantine"),
        serde_json::to_vec(&valid).unwrap(),
    )
    .unwrap();
    let record = files::read_record(&dir.0)
        .expect("valid partial original stamp")
        .expect("record");
    assert_eq!(
        record.warnings.get(STAMP).unwrap().whole[1]
            .path_stamp
            .as_deref(),
        Some(OLD_STAMP)
    );
    // Legacy control without whole proofs still reads.
    let legacy = serde_json::json!({
        "phase": 3,
        "time": STAMP,
        "paths": [],
        "warnings": {STAMP: "legacy text warning"},
    });
    let legacy_dir = Dir::new("review-legacy-warning-control");
    fs::create_dir_all(&legacy_dir.0).unwrap();
    fs::write(
        legacy_dir.0.join("state.db.quarantine"),
        serde_json::to_vec(&legacy).unwrap(),
    )
    .unwrap();
    assert!(files::read_record(&legacy_dir.0).unwrap().is_some());
    // Keep the proof string used by the contradictory-vector matrix.
    assert_eq!(proof.len(), 64);
}

#[test]
fn whole_group_proof_vector_requires_three_ordered_members() {
    let proof = "a".repeat(64);
    for whole in [
        serde_json::json!([
            valid_whole(0, None),
            valid_whole(1, None),
            valid_whole(1, None),
        ]),
        serde_json::json!([valid_whole(0, None), valid_whole(1, None)]),
        serde_json::json!([
            valid_whole(0, None),
            valid_whole(1, None),
            valid_whole(2, None),
            valid_whole(2, None),
        ]),
        serde_json::json!([
            {"index": 0, "absent": true, "identity": "unix:1:2", "proof": proof},
            valid_whole(1, None),
            {"index": 2, "absent": true},
        ]),
        serde_json::json!([
            valid_whole(2, None),
            valid_whole(0, None),
            valid_whole(1, None)
        ]),
    ] {
        assert_record_rejected(
            &record_with_whole(STAMP, &whole),
            "incomplete/contradictory whole vector accepted",
        );
    }

    // Every warning entry is validated for path_stamp.
    let second_invalid = serde_json::json!({
        "phase": 3,
        "time": STAMP,
        "paths": [],
        "warnings": {
            STAMP: {"text": "valid", "whole": [
                valid_whole(0, None),
                valid_whole(1, None),
                {"index": 2, "absent": true},
            ]},
            OLD_STAMP: {"text": "invalid", "whole": [
                valid_whole(0, None),
                valid_whole(1, Some("../bad")),
                {"index": 2, "absent": true},
            ]},
        },
    });
    assert_record_rejected(&second_invalid, "second warning entry not validated");
}

#[test]
fn malformed_warning_record_is_refused_without_mutation() {
    let dir = Dir::new("review-bad-metadata-unchanged");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.db(), b"damaged workspace").unwrap();
    let record = record_with_whole(
        STAMP,
        &serde_json::json!([
            valid_whole(0, None),
            valid_whole(1, Some("../bad")),
            {"index": 2, "absent": true},
        ]),
    );
    let journal = serde_json::to_vec(&record).unwrap();
    fs::write(dir.0.join("state.db.quarantine"), &journal).unwrap();
    let before = unchanged_files(&dir);
    let error = open_err(&dir);
    assert!(matches!(error, StateError::Quarantine(_)), "{error:?}");
    assert_eq!(
        fs::read(dir.0.join("state.db.quarantine")).unwrap(),
        journal
    );
    assert_eq!(unchanged_files(&dir), before);
}

#[test]
fn a_checkpoint_database_does_not_resolve_a_warning_while_a_wal_remains() {
    for (wal_case, remove_shm, expect_clear) in [
        ("original", false, false),
        ("original", true, false),
        ("new", false, false),
        ("absent", true, true),
        ("absent", false, true),
    ] {
        let dir = archived_pair(3, false);
        let moved = dir.0.join("moved-database");
        fs::rename(preserved(&dir, ""), &moved).unwrap();
        let first = SqliteStateStore::open_at(&dir.0, NOW + 5).unwrap();
        expect_warning(
            &format!("checkpoint {wal_case} first"),
            first.notice.as_ref().unwrap(),
            &format!("state.db.broken-{STAMP}"),
        );
        save(&first);
        drop(first.store);
        fs::write(dir.db(), garbage()).unwrap();
        let second = SqliteStateStore::open_at(&dir.0, NOW + 10).unwrap();
        save(&second);
        drop(second.store);
        // Isolate the saved whole warning from the observed history group.
        let journal = dir.0.join("state.db.quarantine");
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
        value["groups"] = serde_json::json!({});
        let mut kept_paths = vec![preserved(&dir, "")];
        if wal_case != "absent" {
            kept_paths.push(preserved(&dir, "-wal"));
        }
        if !remove_shm {
            kept_paths.push(preserved(&dir, "-shm"));
        }
        value["paths"] = serde_json::json!(kept_paths);
        value["phase"] = serde_json::json!(3);
        fs::write(&journal, serde_json::to_vec(&value).unwrap()).unwrap();

        let wal_path = PathBuf::from(preserved(&dir, "-wal"));
        let image = checkpoint_db(&moved, &wal_path);
        fs::write(preserved(&dir, ""), &image).unwrap();
        match wal_case {
            "new" => fs::write(&wal_path, foreign_wal_bytes()).unwrap(),
            "absent" => fs::rename(&wal_path, dir.0.join("checkpoint-wal-away")).unwrap(),
            _ => {}
        }
        if remove_shm {
            fs::remove_file(preserved(&dir, "-shm")).unwrap();
        }
        for n in [20, 30] {
            let opened = SqliteStateStore::open_at(&dir.0, NOW + n)
                .unwrap_or_else(|error| panic!("{wal_case} at {n}: {error:?}"));
            let notice = opened.notice.clone().expect("undismissed notice");
            save(&opened);
            if expect_clear {
                assert!(
                    notice.warnings.is_empty(),
                    "{wal_case}/{remove_shm} at {n}: checkpoint with no WAL did not resolve: {notice:?}"
                );
            } else {
                assert!(
                    !notice.warnings.is_empty(),
                    "{wal_case}/{remove_shm} at {n}: checkpoint resolved while WAL remained: {notice:?}"
                );
            }
            drop(opened.store);
        }
    }
}

#[test]
fn unresolved_missing_name_stays_listed_at_the_display_cap() {
    let dir = Dir::new("review-notice-cap-unresolved");
    fs::create_dir_all(&dir.0).unwrap();
    let mut paths = Vec::new();
    for index in 0..64_u64 {
        let stamp = files::format_stamp(NOW - 100_000 + index);
        let name = format!("state.db.broken-{stamp}");
        fs::write(dir.0.join(&name), b"kept archive").unwrap();
        paths.push(dir.0.join(&name).display().to_string());
    }
    let missing_stamp = files::format_stamp(NOW + 50);
    let missing_name = format!("state.db.broken-{missing_stamp}");
    let warning = files::SavedWarning::missing(
        format!(
            "Committed changes may be missing: the preserved file {missing_name} is missing at this path. Keep the surviving files together for recovery."
        ),
        vec![files::MissingProof {
            index: 0,
            identity: Some("unix:9:9".into()),
            proof: Some("b".repeat(64)),
        }],
    );
    let mut warnings = std::collections::BTreeMap::new();
    warnings.insert(missing_stamp.clone(), warning);
    let record = files::Record {
        phase: files::Phase::NoticePending,
        stamp: STAMP.into(),
        paths,
        planned: std::collections::BTreeMap::default(),
        wal_digest: None,
        frozen: true,
        destinations: std::collections::BTreeMap::default(),
        groups: std::collections::BTreeMap::default(),
        warnings,
        unlisted_skipped: std::collections::BTreeMap::default(),
        journal_proofs: std::collections::BTreeMap::default(),
    };
    let notice = record.notice(&dir.0, "generation");
    assert!(notice.files.len() <= 64, "{}", notice.files.len());
    assert!(
        notice.files.contains(&missing_name),
        "unresolved missing name dropped at display cap: {notice:?}"
    );
    assert!(
        notice.missing.contains(&missing_name),
        "unresolved missing name lost its missing mark: {notice:?}"
    );
    assert!(
        notice
            .warnings
            .iter()
            .any(|warning| warning.contains(&missing_name)),
        "unresolved missing name lost its warning: {notice:?}"
    );
}

#[test]
fn journal_proofs_rotate_with_paths_and_decode_after_roundtrip() {
    let dir = Dir::new("review-journal-proof-rotation");
    drop(SqliteStateStore::open_at(&dir.0, NOW).unwrap());
    let mut paths = Vec::new();
    let mut expected = std::collections::BTreeMap::new();
    let mut newest_name = String::new();
    for index in 0..65_u64 {
        let stamp = files::format_stamp(NOW - 10_000 + index);
        let name = format!("state.db.quarantine.broken-{stamp}");
        let path = dir.0.join(&name);
        if index < 64 {
            let bytes = format!("recovery journal {index}").into_bytes();
            fs::write(&path, &bytes).unwrap();
            expected.insert(name.clone(), sha256_hex(&bytes));
        } else {
            newest_name = name.clone();
            expected.insert(name.clone(), sha256_hex(b"missing recovery journal"));
        }
        paths.push(path.display().to_string());
    }
    let journal_proofs = expected
        .iter()
        .map(|(name, proof)| {
            (
                name.clone(),
                files::PathProof {
                    identity: format!("test-identity-{}", name.len()),
                    proof: proof.clone(),
                },
            )
        })
        .collect();
    let record = files::Record {
        phase: files::Phase::NoticePending,
        stamp: STAMP.into(),
        paths,
        planned: std::collections::BTreeMap::default(),
        wal_digest: None,
        frozen: true,
        destinations: std::collections::BTreeMap::default(),
        groups: std::collections::BTreeMap::default(),
        warnings: std::collections::BTreeMap::default(),
        unlisted_skipped: std::collections::BTreeMap::default(),
        journal_proofs,
    };
    files::notice_pending(&dir.0, record).unwrap();
    let written = files::read_record(&dir.0)
        .expect("rotated record must decode")
        .expect("record");
    assert!(written.paths.len() <= 64, "{}", written.paths.len());
    assert!(
        written.journal_proofs.len() <= 64,
        "{}",
        written.journal_proofs.len()
    );
    let retained: std::collections::BTreeSet<String> = written
        .paths
        .iter()
        .filter_map(|path| Path::new(path).file_name())
        .filter_map(|name| name.to_str())
        .filter(|name| name.starts_with("state.db.quarantine.broken-"))
        .map(str::to_owned)
        .collect();
    assert_eq!(
        written
            .journal_proofs
            .keys()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>(),
        retained
    );
    for (name, proof) in &written.journal_proofs {
        assert_eq!(&proof.proof, expected.get(name).unwrap(), "{name}");
    }
    assert!(written.journal_proofs.contains_key(&newest_name));

    let opened = SqliteStateStore::open_at(&dir.0, NOW + 1).unwrap();
    let notice = opened.notice.clone().expect("undismissed notice");
    save(&opened);
    assert!(
        notice.files.contains(&newest_name),
        "newest missing journal lost from notice: {notice:?}"
    );
    assert!(
        notice
            .warnings
            .iter()
            .any(|warning| warning.contains(&newest_name)),
        "unresolved journal warning evidence dropped: {notice:?}"
    );
}
