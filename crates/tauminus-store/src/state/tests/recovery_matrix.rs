// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The same membership rules apply before moves, after installation and at
//! notice time. Each column expands every row of this table, rather than
//! constructing a separate special case for each review report.

use super::*;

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
        let result = SqliteStateStore::open_at(&dir.0, NOW + 20);
        assert!(
            result.is_err(),
            "phase {phase}: a later recovery forgot the original group's digest"
        );
        assert_eq!(unchanged_files(&dir), before);
    }
}

#[test]
fn a_missing_copied_wal_is_rebuilt_from_its_verified_origin_in_both_completed_phases() {
    for phase in [2, 3] {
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
            "phase {phase}: the unchanged DB alone is not a checkpoint"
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
            assert!(
                result.is_err(),
                "{case:?}: this group never contained a WAL, so a changed digest cannot be a checkpoint"
            );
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
