// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later
//! Finished archive notices: missing names, saved warnings and unlisted WAL copies.
use super::finished_archive_support::*;
use super::recovery_matrix::checkpoint_policy::archived_pair;
use super::*;

#[test]
fn p01_legacy_sole_archive_renamed() {
    for phase in [2, 3] {
        for keep_main in [true, false] {
            let dir = damaged("p01");
            to_main(&dir, phase);
            if !keep_main {
                fs::remove_file(dir.db()).unwrap();
            }
            fs::rename(preserved(&dir, ""), dir.0.join("elsewhere")).unwrap();
            for n in [10, 20] {
                go(
                    &format!("p01 main journal phase{phase} fresh={keep_main}"),
                    &dir,
                    NOW + n,
                );
            }
            let after = value(&dir);
            let name = format!("state.db.broken-{STAMP}");
            assert!(
                after["paths"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|p| p.as_str().unwrap().ends_with(&name)),
                "phase{phase} fresh={keep_main}: missing name left the journal: {after}"
            );
            dismiss_ends_notice("p01", &dir, NOW + 30);
        }
    }
}

#[test]
fn p02_legacy_pair_db_renamed() {
    let dir = archived_pair(3, false);
    to_main(&dir, 3);
    fs::rename(preserved(&dir, ""), dir.0.join("elsewhere")).unwrap();
    for n in [10, 20] {
        go("p02 legacy pair, database renamed", &dir, NOW + n);
    }
    dismiss_ends_notice("p02", &dir, NOW + 30);
}

#[test]
fn p03_current_phase2_installed_sole_renamed() {
    let dir = damaged("p03");
    let mut v = value(&dir);
    v["phase"] = 2.into();
    put(&dir, &v);
    fs::rename(preserved(&dir, ""), dir.0.join("elsewhere")).unwrap();
    for n in [10, 20] {
        go(
            "p03 current phase2 fresh installed, archive renamed",
            &dir,
            NOW + n,
        );
    }
    let name = format!("state.db.broken-{STAMP}");
    let after = value(&dir);
    assert!(
        after["paths"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p.as_str().unwrap().ends_with(&name)),
        "missing name was removed from the journal: {after}"
    );
    dismiss_ends_notice("p03", &dir, NOW + 30);
}

#[test]
fn f2_saved_missing_warning_survives_a_foreign_wal_at_the_missing_name() {
    for legacy in [false, true] {
        let second = true;
        let dir = Dir::new("f2-foreign-wal");
        let (_, foreign) = archived_in_phase_two(&dir, true);
        drop(SqliteStateStore::open_at(&dir.0, NOW + 1).unwrap());
        if legacy {
            to_main(&dir, 3);
        }
        fs::rename(preserved(&dir, "-wal"), dir.0.join("w")).unwrap();
        go(
            &format!("f2 wal legacy={legacy} second={second} missing"),
            &dir,
            NOW + 5,
        );
        if second {
            fs::write(dir.db(), garbage()).unwrap();
            go(
                &format!("f2 wal legacy={legacy} second={second} recovery"),
                &dir,
                NOW + 10,
            );
        }
        let moved = dir.0.join("w");
        let moved_bytes = fs::read(&moved).unwrap();
        fs::write(preserved(&dir, "-wal"), &foreign).unwrap();
        let name = format!("state.db.broken-{STAMP}-wal");
        for n in [20, 30] {
            let opened = SqliteStateStore::open_at(&dir.0, NOW + n)
                .unwrap_or_else(|e| panic!("f2 wal legacy={legacy} second={second} at {n}: {e:?}"));
            futures_block(opened.store.put_setting("review".into(), "saved".into())).unwrap();
            let notice = opened.notice.expect("undismissed recovery notice");
            assert_well_named("f2-wal", &notice);
            assert!(
                notice.warnings.iter().any(|warning| {
                    warning.contains(&name)
                        && warning.contains("could not be verified as the original")
                        && !claims_missing(warning, &name)
                }),
                "f2 wal legacy={legacy} second={second} at {n}: saved warning lost or false: {notice:?}"
            );
            drop(opened.store);
        }
        assert_eq!(fs::read(&moved).unwrap(), moved_bytes);
        dismiss_ends_notice("f2-wal", &dir, NOW + 40);
    }
}

#[test]
fn f2_saved_missing_database_warning_survives_another_file_at_the_name() {
    for legacy in [false, true] {
        let second = true;
        let dir = damaged("f2-foreign-db");
        if legacy {
            to_main(&dir, 3);
        }
        let archive = preserved(&dir, "");
        fs::rename(&archive, dir.0.join("e")).unwrap();
        go(
            &format!("f2 db legacy={legacy} second={second} missing"),
            &dir,
            NOW + 5,
        );
        if second {
            fs::write(dir.db(), garbage()).unwrap();
            go(
                &format!("f2 db legacy={legacy} second={second} recovery"),
                &dir,
                NOW + 10,
            );
        }
        let saved = dir.0.join("e");
        let saved_bytes = fs::read(&saved).unwrap();
        fs::write(&archive, b"another file").unwrap();
        let name = format!("state.db.broken-{STAMP}");
        for n in [20, 30] {
            let opened = SqliteStateStore::open_at(&dir.0, NOW + n)
                .unwrap_or_else(|e| panic!("f2 db legacy={legacy} second={second} at {n}: {e:?}"));
            futures_block(opened.store.put_setting("review".into(), "saved".into())).unwrap();
            let notice = opened.notice.expect("undismissed recovery notice");
            assert_well_named("f2-db", &notice);
            assert!(
                notice.warnings.iter().any(|warning| {
                    warning.contains(&name)
                        && warning.contains("could not be verified as the original")
                        && !claims_missing(warning, &name)
                }),
                "f2 db legacy={legacy} second={second} at {n}: saved warning lost or false: {notice:?}"
            );
            drop(opened.store);
        }
        assert_eq!(fs::read(&saved).unwrap(), saved_bytes);
        dismiss_ends_notice("f2-db", &dir, NOW + 40);
    }
}

#[test]
fn f2_saved_missing_wal_warning_survives_database_changes() {
    for kind in ["pair", "partial"] {
        for how in ["rewritten", "renamed", "dir"] {
            let (dir, db) = if kind == "pair" {
                let d = archived_pair(3, false);
                fs::rename(preserved(&d, "-wal"), d.0.join("w")).unwrap();
                let p = PathBuf::from(preserved(&d, ""));
                (d, p)
            } else {
                let d = partial();
                let p = partial_db(&d);
                fs::remove_file(preserved(&d, "")).ok();
                (d, p)
            };
            fs::write(dir.db(), garbage()).unwrap();
            go(&format!("f2 change {kind} {how} saved"), &dir, NOW + 20);
            let saved: Vec<String> = value(&dir)["warnings"]
                .as_object()
                .unwrap()
                .values()
                .filter_map(|value| {
                    value
                        .as_str()
                        .or_else(|| value.get("text").and_then(|text| text.as_str()))
                        .map(str::to_owned)
                })
                .collect();
            assert!(!saved.is_empty(), "f2 change {kind} {how}: nothing saved");
            match how {
                "rewritten" => fs::write(&db, b"rewritten").unwrap(),
                "renamed" => fs::rename(&db, dir.0.join("e")).unwrap(),
                _ => {
                    fs::remove_file(&db).unwrap();
                    fs::create_dir(&db).unwrap();
                }
            }
            go(&format!("f2 change {kind} {how} changed"), &dir, NOW + 30);
            fs::write(dir.db(), garbage()).unwrap();
            for n in [40, 50] {
                let opened = SqliteStateStore::open_at(&dir.0, NOW + n)
                    .unwrap_or_else(|e| panic!("f2 change {kind} {how} at {n}: {e:?}"));
                futures_block(opened.store.put_setting("review".into(), "saved".into())).unwrap();
                let notice = opened.notice.expect("undismissed recovery notice");
                assert_well_named("f2-change", &notice);
                let shown = notice.warnings.join(" ");
                for warning in &saved {
                    if notice
                        .warnings
                        .iter()
                        .any(|current| current.contains(warning))
                    {
                        continue;
                    }
                    let names: Vec<&str> = warning
                        .split_whitespace()
                        .map(|word| {
                            word.trim_matches(|c: char| {
                                !c.is_ascii_alphanumeric() && c != '-' && c != '_' && c != '.'
                            })
                        })
                        .filter(|word| word.contains(".broken-"))
                        .collect();
                    assert!(
                        !names.is_empty() && names.iter().all(|name| shown.contains(name)),
                        "f2 change {kind} {how} at {n}: saved warning lost: {warning}: {notice:?}"
                    );
                }
                drop(opened.store);
            }
            dismiss_ends_notice("f2-change", &dir, NOW + 60);
        }
    }
}

#[test]
fn f6_legacy_missing_state_saved_on_first_sight() {
    for journal in ["main", "current-unproven"] {
        let dir = archived_pair(3, journal == "current-unproven");
        if journal == "main" {
            to_main(&dir, 3);
        } else {
            fs::remove_file(dir.db()).unwrap();
        }
        let name = format!("state.db.broken-{STAMP}-wal");
        fs::rename(preserved(&dir, "-wal"), dir.0.join("w")).unwrap();
        let moved = dir.0.join("w");
        let moved_bytes = fs::read(&moved).unwrap();
        let opened = SqliteStateStore::open_at(&dir.0, NOW + 10)
            .unwrap_or_else(|error| panic!("f6 {journal} first: {error:?}"));
        futures_block(opened.store.put_setting("review".into(), "saved".into())).unwrap();
        let notice = opened.notice.expect("undismissed recovery notice");
        assert_well_named("f6-first", &notice);
        assert!(
            notice
                .warnings
                .iter()
                .any(|warning| warning.contains(&name)),
            "f6 {journal} first: no warning naming {name}: {notice:?}"
        );
        drop(opened.store);
        let saved = value(&dir);
        assert!(
            saved["warnings"]
                .as_object()
                .is_some_and(|warnings| !warnings.is_empty()),
            "f6 {journal}: missing state was not saved on first sight: {saved}"
        );
        let foreign_dir = Dir::new("f6-foreign-wal");
        let (_, foreign) = partial_archive_with_distinct_wals(&foreign_dir);
        fs::write(preserved(&dir, "-wal"), &foreign).unwrap();
        for n in [20, 30] {
            let opened = SqliteStateStore::open_at(&dir.0, NOW + n)
                .unwrap_or_else(|error| panic!("f6 {journal} at {n}: {error:?}"));
            futures_block(opened.store.put_setting("review".into(), "saved".into())).unwrap();
            let notice = opened.notice.expect("undismissed recovery notice");
            assert_well_named("f6", &notice);
            assert!(
                notice.warnings.iter().any(|warning| {
                    warning.contains(&name)
                        && warning.contains("could not be verified as the original")
                        && !claims_missing(warning, &name)
                }),
                "f6 {journal} at {n}: foreign WAL listed as a pair without the saved warning: {notice:?}"
            );
            drop(opened.store);
        }
        assert_eq!(fs::read(&moved).unwrap(), moved_bytes);
        dismiss_ends_notice("f6", &dir, NOW + 40);
    }
}

#[test]
fn f7_legacy_phase2_unlisted_archived_wal_warns_and_is_listed_separately() {
    let dir = Dir::new("f7");
    partial_archive_with_distinct_wals(&dir);
    fs::rename(dir.0.join("state.db-wal"), preserved(&dir, "-wal")).unwrap();
    fs::remove_file(dir.0.join("state.db-shm")).unwrap();
    write_record(&dir, 2, &[preserved(&dir, "")]);
    let original_db = fs::read(preserved(&dir, "")).unwrap();
    let original_wal = fs::read(preserved(&dir, "-wal")).unwrap();
    let wal_name = format!("state.db.broken-{STAMP}-wal");
    for n in [10, 20] {
        let opened = match SqliteStateStore::open_at(&dir.0, NOW + n) {
            Ok(opened) => opened,
            Err(refusal) => {
                let choice = SqliteStateStore::recovery_choice(&dir.0, &refusal)
                    .unwrap_or_else(|error| panic!("f7 at {n}: no choice: {error:?}"));
                SqliteStateStore::start_empty_for_choice(&dir.0, NOW + n, &choice)
                    .unwrap_or_else(|error| panic!("f7 at {n}: choice failed: {error:?}"))
            }
        };
        futures_block(opened.store.put_setting("review".into(), "saved".into())).unwrap();
        let notice = opened.notice.expect("undismissed recovery notice");
        assert_well_named("f7", &notice);
        assert!(
            notice.warnings.iter().any(|warning| {
                warning.contains(&wal_name)
                    && (warning.contains("kept separately")
                        || warning.contains("could not be verified"))
            }),
            "f7 at {n}: unlisted archived WAL is not warned: {notice:?}"
        );
        assert!(
            notice.files.iter().any(|name| name.ends_with("-wal")),
            "f7 at {n}: unlisted archived WAL is not listed: {notice:?}"
        );
        drop(opened.store);
    }
    assert_eq!(fs::read(preserved(&dir, "")).unwrap(), original_db);
    assert_eq!(fs::read(preserved(&dir, "-wal")).unwrap(), original_wal);
    dismiss_ends_notice("f7", &dir, NOW + 30);
}

#[test]
fn low_kept_separately_list_only_concerns_its_archive() {
    let dir = partial();
    let db = partial_db(&dir);
    fs::write(dir.db(), garbage()).unwrap();
    go("low-separate second", &dir, NOW + 20);
    let v = value(&dir);
    let second = format!("state.db.broken-{}", v["time"].as_str().unwrap());
    fs::write(dir.0.join(&second), b"rewritten").unwrap();
    for n in [30, 40] {
        let opened = SqliteStateStore::open_at(&dir.0, NOW + n)
            .unwrap_or_else(|error| panic!("low-separate at {n}: {error:?}"));
        futures_block(opened.store.put_setting("review".into(), "saved".into())).unwrap();
        let notice = opened.notice.expect("undismissed recovery notice");
        assert_well_named("low-separate", &notice);
        let unrelated: Vec<_> = notice
            .warnings
            .iter()
            .filter(|warning| warning.contains(&second))
            .collect();
        assert!(!unrelated.is_empty(), "low-separate at {n}: {notice:?}");
        for warning in unrelated {
            assert!(
                !warning.contains("kept separately"),
                "low-separate at {n}: unrelated archive got the list: {warning}"
            );
        }
        let concerned: Vec<_> = notice
            .warnings
            .iter()
            .filter(|warning| warning.contains("kept separately"))
            .collect();
        assert!(!concerned.is_empty(), "low-separate at {n}: {notice:?}");
        for warning in concerned {
            assert_eq!(
                warning.matches("kept separately").count(),
                1,
                "low-separate at {n}: repeated sentence: {warning}"
            );
        }
        drop(opened.store);
    }
    drop(db);
    dismiss_ends_notice("low-separate", &dir, NOW + 50);
}

#[test]
fn p04_partial_archive_changes_then_another_recovery() {
    for how in ["rewritten", "renamed"] {
        let dir = partial();
        let db = partial_db(&dir);
        go(&format!("p04 {how} before"), &dir, NOW + 11);
        if how == "rewritten" {
            fs::write(&db, b"rewritten").unwrap();
        } else {
            fs::rename(&db, dir.0.join("elsewhere")).unwrap();
        }
        go(&format!("p04 {how} changed"), &dir, NOW + 12);
        fs::write(dir.db(), garbage()).unwrap();
        for n in [20, 30] {
            go(&format!("p04 {how} after next quarantine"), &dir, NOW + n);
        }
        dismiss_ends_notice("p04", &dir, NOW + 40);
    }
}

#[test]
fn p05_stray_wal_rebuild_then_other_error() {
    let dir = partial();
    let db = partial_db(&dir);
    fs::write(dir.db(), garbage()).unwrap();
    go("p05 second", &dir, NOW + 20);
    let v = value(&dir);
    let second = format!("state.db.broken-{}", v["time"].as_str().unwrap());
    fs::write(format!("{}-wal", db.display()), b"stray").unwrap();
    go("p05 stray beside partial", &dir, NOW + 21);
    fs::write(dir.0.join(&second), b"rewritten").unwrap();
    for n in [30, 40] {
        go("p05 second rewritten", &dir, NOW + n);
    }
    dismiss_ends_notice("p05", &dir, NOW + 50);
}

#[test]
fn p06_phase2_crash_other_error_loses_separate() {
    let dir = partial();
    let first_db = partial_db(&dir);
    let first_name = first_db.file_name().unwrap().to_str().unwrap().to_owned();
    fs::write(dir.db(), garbage()).unwrap();
    go("p06 second", &dir, NOW + 20);
    let mut v = value(&dir);
    let second = format!("state.db.broken-{}", v["time"].as_str().unwrap());
    // The journal as a crash leaves it between create_fresh and phase 3.
    v["phase"] = 2.into();
    v["warnings"] = serde_json::json!({});
    put(&dir, &v);
    fs::write(dir.0.join(&second), b"rewritten").unwrap();
    for n in [30, 40] {
        go("p06 crash before phase 3, other rewritten", &dir, NOW + n);
        let notice = SqliteStateStore::open_at(&dir.0, NOW + n)
            .unwrap()
            .notice
            .unwrap();
        let shown = notice.warnings.join(" ");
        assert!(
            shown.contains(&first_name),
            "old partial database name lost: {notice:?}"
        );
        assert!(
            shown.contains(&format!("state.db.broken-{STAMP}-wal")),
            "old missing WAL name lost: {notice:?}"
        );
        assert!(
            shown.contains("separate"),
            "separate WAL list lost: {notice:?}"
        );
    }
    dismiss_ends_notice("p06", &dir, NOW + 50);
}

#[test]
fn p11_rotation_drops_carried_warning() {
    let dir = archived_pair(3, false);
    fs::rename(preserved(&dir, "-wal"), dir.0.join("w")).unwrap();
    let name = format!("state.db.broken-{STAMP}");
    for i in 0..70 {
        fs::write(dir.db(), garbage()).unwrap();
        let opened = SqliteStateStore::open_at(&dir.0, NOW + 20 + i)
            .unwrap_or_else(|why| panic!("recovery {i}: {why:?}"));
        let notice = opened.notice.unwrap();
        let seen = notice.warnings.iter().any(|w| w.contains(&name));
        assert!(seen, "recovery {i}: saved warning was evicted: {notice:?}");
        assert!(
            notice.files.contains(&name),
            "recovery {i}: file vanished: {notice:?}"
        );
        futures_block(opened.store.put_setting("theme".into(), "light".into())).unwrap();
        drop(opened.store);
    }
    dismiss_ends_notice("p11", &dir, NOW + 100);
}

/// H1: a legacy phase 1 journal naming only the database must report the
/// unlisted WAL candidate in its refusal and keep it listed and warned.
#[test]
fn h1_legacy_listed_database_reports_an_unlisted_wal() {
    for wal_at in ["archive", "active"] {
        for wal_kind in ["original", "foreign"] {
            let dir = Dir::new("h1-unlisted-wal");
            let (_, foreign) = partial_archive_with_distinct_wals(&dir);
            let original_wal = fs::read(dir.0.join("state.db-wal")).unwrap();
            let keep = if wal_kind == "foreign" {
                &foreign
            } else {
                &original_wal
            };
            if wal_at == "archive" {
                fs::remove_file(dir.0.join("state.db-wal")).unwrap();
                fs::remove_file(dir.0.join("state.db-shm")).unwrap();
                fs::write(preserved(&dir, "-wal"), keep).unwrap();
            } else {
                fs::remove_file(preserved(&dir, "-wal")).unwrap();
                fs::remove_file(dir.0.join("state.db-shm")).unwrap();
                fs::write(dir.0.join("state.db-wal"), keep).unwrap();
            }
            write_record(&dir, 1, &[preserved(&dir, "")]);
            let before: Vec<_> = ["", "-wal", "-shm"]
                .into_iter()
                .filter_map(|suffix| {
                    let path = PathBuf::from(preserved(&dir, suffix));
                    let bytes = fs::read(&path).ok()?;
                    Some((path, bytes))
                })
                .collect();
            let first = SqliteStateStore::open_at(&dir.0, NOW + 10);
            if let Err(error) = &first {
                let shown = error.to_string();
                assert!(
                    shown.contains("Committed changes may be missing"),
                    "{wal_at}/{wal_kind}: refusal hides missing commits: {shown}"
                );
                assert!(
                    shown.contains(&format!("state.db.broken-{STAMP}")),
                    "{wal_at}/{wal_kind}: refusal omits database: {shown}"
                );
            }
            drop(first);
            for n in [10, 20] {
                go(&format!("h1 {wal_at}/{wal_kind}"), &dir, NOW + n + 5);
            }
            let opened = SqliteStateStore::open_at(&dir.0, NOW + 40).unwrap();
            let notice = opened.notice.unwrap();
            let shown = notice.warnings.join(" ");
            assert!(
                shown.contains("Committed changes may be missing"),
                "{wal_at}/{wal_kind}: missing-commit warning absent: {notice:?}"
            );
            assert!(
                notice
                    .files
                    .iter()
                    .any(|name| name.contains("-wal") || name == "state.db-wal"),
                "{wal_at}/{wal_kind}: WAL candidate is not listed: {notice:?}"
            );
            drop(opened.store);
            for (path, bytes) in &before {
                assert_eq!(
                    fs::read(path).ok().as_deref(),
                    Some(bytes.as_slice()),
                    "{wal_at}/{wal_kind}: original archive changed: {}",
                    path.display()
                );
            }
            dismiss_ends_notice("h1", &dir, NOW + 50);
        }
    }
}

#[test]
fn p14_stray_shm_beside_good_archive_when_other_changed() {
    let dir = Dir::new("p14");
    fs::create_dir_all(&dir.0).unwrap();
    for (n, b) in [(0, b"first".repeat(900)), (10, garbage())] {
        fs::write(dir.db(), b).unwrap();
        drop(SqliteStateStore::open_at(&dir.0, NOW + n).unwrap());
    }
    fs::write(preserved(&dir, "-shm"), b"stray").unwrap();
    let v = value(&dir);
    let second = format!("state.db.broken-{}", v["time"].as_str().unwrap());
    fs::write(dir.0.join(&second), b"rewritten").unwrap();
    for n in [20, 30] {
        let opened = open_or_choice("p14", &dir, NOW + n);
        let notice = opened.notice.unwrap();
        assert!(
            notice
                .warnings
                .iter()
                .any(|warning| warning.contains(&second)),
            "the rewritten archive is not warned: {notice:?}"
        );
        assert!(
            !notice
                .warnings
                .iter()
                .any(|warning| warning.contains(&format!("state.db.broken-{STAMP}"))),
            "the intact archive with a stray shm is reported unverified: {notice:?}"
        );
        futures_block(opened.store.put_setting("theme".into(), "dark".into())).unwrap();
        drop(opened.store);
    }
    fs::write(dir.db(), garbage()).unwrap();
    go("p14 after next", &dir, NOW + 40);
    dismiss_ends_notice("p14", &dir, NOW + 50);
}

#[test]
fn p15_restored_after_saved_warning() {
    let dir = damaged("p15");
    let a = preserved(&dir, "");
    fs::rename(&a, dir.0.join("e")).unwrap();
    go("p15 renamed", &dir, NOW + 5);
    fs::write(dir.db(), garbage()).unwrap();
    go("p15 second recovery", &dir, NOW + 10);
    fs::rename(dir.0.join("e"), &a).unwrap();
    go("p15 restored", &dir, NOW + 20);
    dismiss_ends_notice("p15", &dir, NOW + 30);
}

/// Copy and original of the partial database both change, then another
/// database is damaged.
#[test]
fn p17_partial_and_origin_change_then_another_recovery() {
    for how in [
        "database-rewritten",
        "database-renamed",
        "separate-wal-rewritten",
    ] {
        let dir = partial();
        let db = partial_db(&dir);
        go(&format!("p17 {how} before"), &dir, NOW + 11);
        match how {
            "separate-wal-rewritten" => {
                for n in dir.names() {
                    if n.ends_with("-wal") {
                        fs::write(dir.0.join(n), b"rewritten wal").unwrap();
                    }
                }
            }
            _ => {
                for p in [db, PathBuf::from(preserved(&dir, ""))] {
                    if !p.exists() {
                        continue;
                    }
                    if how == "database-rewritten" {
                        fs::write(&p, b"rewritten").unwrap();
                    } else {
                        let mut to = p.clone().into_os_string();
                        to.push(".moved");
                        fs::rename(&p, to).unwrap();
                    }
                }
            }
        }
        go(&format!("p17 {how} changed"), &dir, NOW + 12);
        fs::write(dir.db(), garbage()).unwrap();
        for n in [20, 30] {
            go(&format!("p17 {how} after next quarantine"), &dir, NOW + n);
        }
        dismiss_ends_notice("p17", &dir, NOW + 40);
    }
}

/// Files put back at their names are never called missing. A journal without
/// proofs keeps saying that they could not be verified; one with proofs ends
/// the warning when the content matches, also for a copy.
#[test]
fn put_back_archive_files_are_not_called_missing() {
    for legacy in [false, true] {
        for what in ["sole", "db", "wal", "both"] {
            for second in [false, true] {
                for copy in [false, true] {
                    let tag = format!("legacy={legacy} {what} second={second} copy={copy}");
                    let dir = if what == "sole" {
                        damaged("put-back")
                    } else {
                        archived_pair(3, false)
                    };
                    if legacy {
                        to_main(&dir, 3);
                    }
                    let suffixes: &[&str] = match what {
                        "sole" | "db" => &[""],
                        "wal" => &["-wal"],
                        _ => &["", "-wal"],
                    };
                    let away = |suffix: &str| dir.0.join(format!("away{suffix}"));
                    for suffix in suffixes {
                        fs::rename(preserved(&dir, suffix), away(suffix)).unwrap();
                    }
                    go(&format!("{tag} away"), &dir, NOW + 5);
                    if second {
                        fs::write(dir.db(), garbage()).unwrap();
                        go(&format!("{tag} second"), &dir, NOW + 10);
                    }
                    for suffix in suffixes {
                        if copy {
                            fs::copy(away(suffix), preserved(&dir, suffix)).unwrap();
                        } else {
                            fs::rename(away(suffix), preserved(&dir, suffix)).unwrap();
                        }
                    }
                    for n in [20, 30, 40] {
                        if n == 40 {
                            fs::write(dir.db(), garbage()).unwrap();
                        }
                        let (_, notice) = go_notice(&format!("{tag} back {n}"), &dir, NOW + n);
                        assert_well_named(&tag, &notice);
                        for suffix in suffixes {
                            let name = format!("state.db.broken-{STAMP}{suffix}");
                            assert!(
                                !notice.warnings.iter().any(|w| claims_missing(w, &name)),
                                "{tag} at {n}: {name} called missing: {notice:?}"
                            );
                            if legacy {
                                assert!(
                                    notice.warnings.iter().any(|w| w.contains(&name)
                                        && w.contains("could not be verified as the original")),
                                    "{tag} at {n}: {name} not named: {notice:?}"
                                );
                            }
                        }
                        if what == "sole" {
                            let wal = format!("state.db.broken-{STAMP}-wal");
                            assert!(
                                !notice.warnings.iter().any(|w| w.contains(&wal)),
                                "{tag} at {n}: names a WAL that never existed: {notice:?}"
                            );
                        }
                        if !legacy && (second || !copy) {
                            assert!(notice.warnings.is_empty(), "{tag} at {n}: {notice:?}");
                        }
                    }
                    dismiss_ends_notice(&tag, &dir, NOW + 50);
                }
            }
        }
    }
}

#[test]
fn a_warning_tells_absent_names_from_files_it_cannot_verify() {
    let dir = archived_pair(3, false);
    to_main(&dir, 3);
    for suffix in ["", "-wal"] {
        fs::rename(preserved(&dir, suffix), dir.0.join(format!("away{suffix}"))).unwrap();
    }
    go("mixed away", &dir, NOW + 5);
    fs::rename(dir.0.join("away"), preserved(&dir, "")).unwrap();
    let (_, notice) = go_notice("mixed", &dir, NOW + 10);
    let db = format!("state.db.broken-{STAMP}");
    assert!(
        notice.warnings.iter().any(|warning| {
            claims_missing(warning, &format!("{db}-wal"))
                && !claims_missing(warning, &db)
                && warning.contains(&format!(
                    "the file now at {db} could not be verified as the original"
                ))
        }),
        "{notice:?}"
    );
    // Moved away again: the name is absent, so the warning says so again.
    fs::remove_file(preserved(&dir, "")).unwrap();
    go("mixed away again", &dir, NOW + 20);
    dismiss_ends_notice("mixed", &dir, NOW + 30);
}
