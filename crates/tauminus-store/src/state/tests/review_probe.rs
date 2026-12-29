// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later
//! Review regressions for finished archives and missing journal names.
use super::recovery_matrix::checkpoint_policy::archived_pair;
use super::recovery_matrix::informed_partial_choice::pending_without_original_wal;
use super::*;
use std::path::Path;

fn journal(dir: &Dir) -> PathBuf {
    dir.0.join("state.db.quarantine")
}
fn value(dir: &Dir) -> serde_json::Value {
    serde_json::from_slice(&fs::read(journal(dir)).unwrap()).unwrap()
}
fn put(dir: &Dir, v: &serde_json::Value) {
    fs::write(journal(dir), serde_json::to_vec(v).unwrap()).unwrap();
}
fn to_main(dir: &Dir, phase: u8) {
    let v = value(dir);
    put(
        dir,
        &serde_json::json!({"phase":phase,"time":v["time"],"paths":v["paths"]}),
    );
}

fn open_or_choice(tag: &str, dir: &Dir, now: u64) -> StateOpened {
    match SqliteStateStore::open_at(&dir.0, now) {
        Ok(opened) => opened,
        Err(error) => {
            let choice = SqliteStateStore::recovery_choice(&dir.0, &error)
                .unwrap_or_else(|e| panic!("{tag}: choice after {error:?}: {e:?}"));
            SqliteStateStore::start_empty_for_choice(&dir.0, now, &choice)
                .unwrap_or_else(|e| panic!("{tag}: reset after {error:?}: {e:?}"))
        }
    }
}

fn claims_missing(warning: &str, name: &str) -> bool {
    warning
        .split(" is missing at this path")
        .next()
        .filter(|_| warning.contains(" is missing at this path"))
        .and_then(|before| before.rsplit("the preserved file ").next())
        .is_some_and(|names| names.split(" and ").any(|listed| listed == name))
}

/// Opens, saves, and checks that every listed missing name and saved warning
/// is still reported and that existing listed archive files are unchanged.
fn go(tag: &str, dir: &Dir, now: u64) -> bool {
    let before = match fs::read(journal(dir)) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            serde_json::json!({"phase":3,"time":STAMP,"paths":[],"warnings":{}})
        }
        Err(error) => panic!("{tag}: {error}"),
    };
    let listed: Vec<(PathBuf, Vec<u8>)> = before["paths"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| {
            let path = PathBuf::from(p.as_str().unwrap());
            let bytes = fs::read(&path).ok()?;
            Some((path, bytes))
        })
        .collect();
    let opened = match SqliteStateStore::open_at(&dir.0, now) {
        Ok(opened) => (opened, true),
        Err(error) => {
            let choice = SqliteStateStore::recovery_choice(&dir.0, &error)
                .unwrap_or_else(|e| panic!("{tag}: choice after {error:?}: {e:?}"));
            let opened = SqliteStateStore::start_empty_for_choice(&dir.0, now, &choice)
                .unwrap_or_else(|e| panic!("{tag}: reset after {error:?}: {e:?}"));
            (opened, false)
        }
    };
    let (opened, direct) = opened;
    futures_block(opened.store.put_setting("review".into(), "saved".into())).unwrap();
    let notice = opened.notice.expect("undismissed recovery notice");
    for path in before["paths"].as_array().unwrap() {
        let path = Path::new(path.as_str().unwrap());
        let name = path.file_name().unwrap().to_str().unwrap();
        let pending_destination = before["phase"] == 1
            && before["time"]
                .as_str()
                .is_some_and(|stamp| name.starts_with(&format!("state.db.broken-{stamp}")));
        if pending_destination {
            continue;
        }
        if path.exists() {
            assert!(
                !notice
                    .warnings
                    .iter()
                    .any(|warning| claims_missing(warning, name)),
                "{tag}: restored name still reported missing: {name}: {notice:?}"
            );
        } else {
            assert!(
                notice.files.iter().any(|file| file == name),
                "{tag}: missing expected name {name}: {notice:?}"
            );
            assert!(
                notice
                    .warnings
                    .iter()
                    .any(|warning| claims_missing(warning, name)),
                "{tag}: no missing warning for {name}: {notice:?}"
            );
        }
    }
    if let Some(warnings) = before["warnings"].as_object() {
        for warning in warnings.values().filter_map(|v| v.as_str()) {
            if warning.contains("is missing at this path") {
                continue;
            }
            assert!(
                notice
                    .warnings
                    .iter()
                    .any(|current| current.contains(warning)),
                "{tag}: saved warning lost: {warning}: {notice:?}"
            );
        }
    }
    for (path, bytes) in listed {
        assert_eq!(
            fs::read(&path).ok().as_deref(),
            Some(bytes.as_slice()),
            "{tag}: listed archive file changed: {}",
            path.display()
        );
    }
    drop(opened.store);
    direct
}

fn dismiss_ends_notice(tag: &str, dir: &Dir, now: u64) {
    let opened = open_or_choice(tag, dir, now);
    let notice = opened.notice.expect("notice before dismissal");
    futures_block(opened.store.put_setting("review".into(), "dismiss".into())).unwrap();
    futures_block(opened.store.dismiss_notice(notice.generation)).unwrap();
    assert!(
        futures_block(opened.store.pending_notice())
            .unwrap()
            .is_none(),
        "{tag}: notice survived dismissal"
    );
    drop(opened.store);
    let reopened = open_or_choice(tag, dir, now + 1);
    assert!(
        reopened.notice.is_none(),
        "{tag}: notice returned after dismissal"
    );
}

fn damaged(name: &str) -> Dir {
    let dir = Dir::new(name);
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    drop(SqliteStateStore::open_at(&dir.0, NOW).unwrap());
    dir
}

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

fn partial() -> Dir {
    let dir = pending_without_original_wal(Some(false));
    let e = open_err(&dir);
    let c = SqliteStateStore::recovery_choice(&dir.0, &e).unwrap();
    drop(SqliteStateStore::start_empty_for_choice(&dir.0, NOW + 10, &c).unwrap());
    dir
}
fn partial_db(dir: &Dir) -> PathBuf {
    let v = value(dir);
    let (s, _) = v["groups"]
        .as_object()
        .unwrap()
        .iter()
        .find(|(_, g)| !g[0].is_null() && !g[0]["incomplete"].is_null())
        .unwrap();
    dir.0.join(format!("state.db.broken-{s}"))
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
fn p07_phase3_active_missing() {
    for legacy in [false, true] {
        for how in ["wal-moved", "db-rewritten"] {
            let dir = archived_pair(3, false);
            if legacy {
                to_main(&dir, 3);
            }
            if how == "wal-moved" {
                fs::rename(preserved(&dir, "-wal"), dir.0.join("w")).unwrap();
            } else {
                fs::write(preserved(&dir, ""), b"rewritten").unwrap();
            }
            fs::remove_file(dir.db()).unwrap();
            for n in [10, 20] {
                go(
                    &format!("p07 active absent legacy={legacy} {how}"),
                    &dir,
                    NOW + n,
                );
            }
            dismiss_ends_notice("p07", &dir, NOW + 30);
        }
    }
}

#[test]
fn p08_phase2_damaged_fresh_and_missing_wal() {
    for legacy in [false, true] {
        let dir = archived_pair(3, false);
        let mut v = value(&dir);
        v["phase"] = 2.into();
        put(&dir, &v);
        if legacy {
            to_main(&dir, 2);
        }
        fs::rename(preserved(&dir, "-wal"), dir.0.join("w")).unwrap();
        fs::write(dir.db(), garbage()).unwrap();
        for n in [10, 20] {
            go(
                &format!("p08 phase2 damaged fresh legacy={legacy}"),
                &dir,
                NOW + n,
            );
        }
        dismiss_ends_notice("p08", &dir, NOW + 30);
    }
}

#[cfg(unix)]
#[test]
fn p09_archive_not_readable_blocks() {
    use std::os::unix::fs::PermissionsExt as _;
    for how in ["dir", "symlink", "chmod"] {
        for legacy in [false, true] {
            let dir = damaged("p09");
            if legacy {
                to_main(&dir, 3);
            }
            let a = preserved(&dir, "");
            match how {
                "dir" => {
                    fs::remove_file(&a).unwrap();
                    fs::create_dir(&a).unwrap();
                }
                "symlink" => {
                    fs::rename(&a, dir.0.join("e")).unwrap();
                    std::os::unix::fs::symlink(dir.0.join("e"), &a).unwrap();
                }
                _ => fs::set_permissions(&a, fs::Permissions::from_mode(0o000)).unwrap(),
            }
            go(
                &format!("p09 {how} legacy={legacy} healthy active"),
                &dir,
                NOW + 9,
            );
            fs::write(dir.db(), garbage()).unwrap();
            for n in [10, 20] {
                go(&format!("p09 {how} legacy={legacy}"), &dir, NOW + n);
            }
            if how == "chmod" {
                let _ = fs::set_permissions(&a, fs::Permissions::from_mode(0o600));
            }
            dismiss_ends_notice("p09", &dir, NOW + 30);
        }
    }
}

#[test]
fn p10_oversize_history_with_stray_sidecar() {
    for active in ["damaged", "newer"] {
        let dir = Dir::new("p10");
        fs::create_dir_all(&dir.0).unwrap();
        fs::write(dir.db(), garbage()).unwrap();
        sparse(&dir.0.join("state.db-wal"), files::MAX_COPY_WAL_BYTES + 1);
        go("p10 first", &dir, NOW);
        fs::write(preserved(&dir, "-shm"), b"stray").unwrap();
        go("p10 stray, healthy active", &dir, NOW + 5);
        if active == "damaged" {
            fs::write(dir.db(), garbage()).unwrap();
        } else {
            set_version(&dir, 999);
        }
        for n in [10, 20] {
            go(&format!("p10 {active}"), &dir, NOW + n);
        }
        dismiss_ends_notice("p10", &dir, NOW + 30);
    }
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

#[test]
fn p12_competing_variants() {
    for listed in [vec![""], vec!["", "-wal"], vec!["-wal"]] {
        for phase in [1u8, 2] {
            for keep in [
                "archive",
                "active",
                "original-at-archive",
                "original-at-active",
            ] {
                let dir = Dir::new("p12");
                partial_archive_with_distinct_wals(&dir);
                let act = dir.0.join("state.db-wal");
                let arc = PathBuf::from(preserved(&dir, "-wal"));
                match keep {
                    "archive" => fs::rename(&act, dir.0.join("w")).unwrap(),
                    "active" | "original-at-active" => fs::rename(&arc, dir.0.join("w")).unwrap(),
                    _ => fs::rename(&act, &arc).unwrap(),
                }
                if keep == "original-at-active" {
                    fs::remove_file(dir.0.join("state.db-shm")).unwrap();
                }
                let paths: Vec<_> = listed.iter().map(|s| preserved(&dir, s)).collect();
                write_record(&dir, phase, &paths);
                let tag = format!("p12 phase{phase} listed={listed:?} kept={keep}");
                let sidecar = match SqliteStateStore::open_at(&dir.0, NOW + 10) {
                    Ok(opened) => {
                        drop(opened.store);
                        None
                    }
                    Err(error)
                        if matches!(error, StateError::Unavailable(_))
                            && error
                                .to_string()
                                .contains("not part of the installed fresh database") =>
                    {
                        Some(error)
                    }
                    Err(_) => None,
                };
                if let Some(error) = sidecar {
                    // An unexplained active sidecar blocks a phase 2 restart
                    // until the user keeps it separately.
                    let refusal = error.to_string();
                    let files = file_image(&dir);
                    let record = fs::read(journal(&dir)).unwrap();
                    for n in [10, 20] {
                        let next = SqliteStateStore::open_at(&dir.0, NOW + n).unwrap_err();
                        assert_eq!(next.to_string(), refusal, "{tag}");
                        assert_eq!(file_image(&dir), files, "{tag}");
                        assert_eq!(fs::read(journal(&dir)).unwrap(), record, "{tag}");
                    }
                    if let Err(choice) = SqliteStateStore::recovery_choice(&dir.0, &error) {
                        assert!(
                            !choice.to_string().contains("recovery condition changed"),
                            "{tag}: stale choice: {choice:?}"
                        );
                    }
                    continue;
                }
                for n in [10, 20] {
                    if go(&tag, &dir, NOW + n) {
                        break;
                    }
                }
                dismiss_ends_notice("p12", &dir, NOW + 30);
            }
        }
    }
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
fn p13_phase1_history_changed() {
    for how in ["db-rewritten", "db-renamed", "wal-moved"] {
        let dir = archived_pair(3, false);
        fs::write(dir.db(), garbage()).unwrap();
        files::begin(
            &dir.0,
            NOW + 5,
            value(&dir)["paths"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| p.as_str().unwrap().to_string())
                .collect(),
        )
        .unwrap();
        match how {
            "db-rewritten" => fs::write(preserved(&dir, ""), b"rewritten").unwrap(),
            "db-renamed" => fs::rename(preserved(&dir, ""), dir.0.join("e")).unwrap(),
            _ => fs::rename(preserved(&dir, "-wal"), dir.0.join("w")).unwrap(),
        }
        for n in [10, 20, 30] {
            go(&format!("p13 phase1 pending, history {how}"), &dir, NOW + n);
        }
        dismiss_ends_notice("p13", &dir, NOW + 40);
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

#[test]
fn p16_newer_variants() {
    for how in ["db-archived-wal-lost", "oversize-replacement", "shm-only"] {
        let dir = newer_phase_one_missing_wal(false);
        match how {
            "db-archived-wal-lost" => fs::rename(dir.db(), preserved(&dir, "")).unwrap(),
            "oversize-replacement" => {
                sparse(&dir.0.join("state.db-wal"), files::MAX_COPY_WAL_BYTES + 1);
            }
            _ => {
                let _ = fs::remove_file(dir.0.join("state.db-shm"));
            }
        }
        for n in [10, 20] {
            go(&format!("p16 {how}"), &dir, NOW + n);
        }
        dismiss_ends_notice("p16", &dir, NOW + 30);
    }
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

#[cfg(windows)]
#[test]
fn a_finished_archive_held_open_on_windows_still_allows_recovery() {
    use std::os::windows::fs::OpenOptionsExt as _;
    let dir = damaged("finished-archive-held-open");
    let archive = preserved(&dir, "");
    let original = fs::read(&archive).unwrap();
    let held = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&archive)
        .unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    for n in [10, 20] {
        let opened = open_or_choice("held-open", &dir, NOW + n);
        futures_block(opened.store.put_setting("review".into(), "saved".into())).unwrap();
        let notice = opened.notice.unwrap();
        assert!(
            notice
                .warnings
                .iter()
                .any(|warning| warning.contains(&format!("state.db.broken-{STAMP}"))),
            "{notice:?}"
        );
        drop(opened.store);
    }
    drop(held);
    assert_eq!(fs::read(&archive).unwrap(), original);
    dismiss_ends_notice("held-open", &dir, NOW + 30);
}
