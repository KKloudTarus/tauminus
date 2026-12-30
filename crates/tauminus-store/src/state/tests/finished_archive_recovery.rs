// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later
//! Finished archive recovery choices, observations and refusal rules.
use super::finished_archive_support::*;
use super::recovery_matrix::checkpoint_policy::archived_pair;
use super::*;

#[test]
fn f1_phase3_finished_archive_with_moved_members_never_refuses() {
    for legacy in [false, true] {
        for mask in 0..8u8 {
            let dir = archived_pair(3, false);
            if legacy {
                to_main(&dir, 3);
            }
            for suffix in ["", "-wal", "-shm"] {
                let _ = fs::remove_file(dir.0.join(format!("state.db{suffix}")));
            }
            let other = Dir::new("f1-elsewhere");
            fs::create_dir_all(&other.0).unwrap();
            let mut moved = Vec::new();
            for (bit, suffix) in [(1u8, ""), (2, "-wal"), (4, "-shm")] {
                if mask & bit == 0 {
                    continue;
                }
                let path = PathBuf::from(preserved(&dir, suffix));
                if path.exists() {
                    let to = other.0.join(path.file_name().unwrap());
                    let bytes = fs::read(&path).unwrap();
                    fs::rename(&path, &to).unwrap();
                    moved.push((to, bytes));
                }
            }
            let kept: Vec<_> = ["", "-wal", "-shm"]
                .into_iter()
                .filter_map(|suffix| {
                    let path = PathBuf::from(preserved(&dir, suffix));
                    let bytes = fs::read(&path).ok()?;
                    Some((path, bytes))
                })
                .collect();
            for n in [10, 20] {
                let opened = SqliteStateStore::open_at(&dir.0, NOW + n)
                    .unwrap_or_else(|e| panic!("f1 legacy={legacy} mask={mask}: {e:?}"));
                futures_block(opened.store.put_setting("review".into(), "saved".into())).unwrap();
                let notice = opened.notice.expect("undismissed recovery notice");
                for (bit, suffix) in [(1u8, ""), (2, "-wal")] {
                    if mask & bit == 0 {
                        continue;
                    }
                    let name = format!("state.db.broken-{STAMP}{suffix}");
                    assert!(
                        notice.files.contains(&name)
                            && notice
                                .warnings
                                .iter()
                                .any(|warning| claims_missing(warning, &name)),
                        "f1 legacy={legacy} mask={mask}: no missing warning for {name}: {notice:?}"
                    );
                }
                drop(opened.store);
            }
            for (path, bytes) in kept.into_iter().chain(moved) {
                assert_eq!(
                    fs::read(&path).unwrap(),
                    bytes,
                    "moved original changed: {}",
                    path.display()
                );
            }
            dismiss_ends_notice("f1", &dir, NOW + 30);
        }
    }
}

#[cfg(unix)]
fn break_archive(dir: &Dir, how: &str) {
    use std::os::unix::fs::PermissionsExt as _;
    let archive = PathBuf::from(preserved(dir, ""));
    match how {
        "dir" => {
            fs::remove_file(&archive).unwrap();
            fs::create_dir(&archive).unwrap();
        }
        "symlink" => {
            fs::rename(&archive, dir.0.join("e")).unwrap();
            std::os::unix::fs::symlink(dir.0.join("e"), &archive).unwrap();
        }
        _ => fs::set_permissions(&archive, fs::Permissions::from_mode(0o000)).unwrap(),
    }
}

#[cfg(unix)]
fn set_active_db(dir: &Dir, active: &str, newer: &[u8]) {
    let path = dir.db();
    let _ = fs::remove_file(&path);
    let _ = fs::remove_file(dir.0.join("state.db-wal"));
    let _ = fs::remove_file(dir.0.join("state.db-shm"));
    match active {
        "damaged" => fs::write(&path, garbage()).unwrap(),
        "newer" => fs::write(&path, newer).unwrap(),
        _ => sparse(&path, files::MAX_COPY_DB_BYTES + 1),
    }
}

#[cfg(unix)]
fn f3_reopened(tag: &str, dir: &Dir, history: &str) {
    for now in [NOW + 20, NOW + 30] {
        let opened = SqliteStateStore::open_at(&dir.0, now)
            .unwrap_or_else(|error| panic!("{tag} at {now}: {error:?}"));
        futures_block(opened.store.put_setting("review".into(), "saved".into())).unwrap();
        let notice = opened
            .notice
            .unwrap_or_else(|| panic!("{tag} at {now}: no notice"));
        assert_well_named(tag, &notice);
        assert!(
            notice
                .warnings
                .iter()
                .any(|warning| warning.contains(history)),
            "{tag} at {now}: unreadable archive warning lost: {notice:?}"
        );
        drop(opened.store);
    }
}

#[cfg(unix)]
#[test]
fn f3_unreadable_finished_archive_never_stops_active_recovery() {
    use std::os::unix::fs::PermissionsExt as _;
    let seed = Dir::new("f3-newer-seed");
    drop(SqliteStateStore::open_at(&seed.0, NOW).unwrap());
    set_version(&seed, 999);
    let newer = fs::read(seed.db()).unwrap();
    for phase in [1u8, 2, 3] {
        let actives: &[&str] = if phase == 2 {
            &["damaged", "newer", "oversize"]
        } else {
            &["newer", "oversize"]
        };
        for active in actives {
            for how in ["dir", "symlink", "chmod"] {
                for legacy in if phase == 1 {
                    vec![false]
                } else {
                    vec![false, true]
                } {
                    let dir = archived_pair(if phase == 1 { 3 } else { phase }, false);
                    set_active_db(&dir, active, &newer);
                    if phase == 1 {
                        let paths: Vec<String> = value(&dir)["paths"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|path| path.as_str().unwrap().to_owned())
                            .collect();
                        files::begin(&dir.0, NOW + 5, paths).unwrap();
                    } else if legacy {
                        to_main(&dir, phase);
                    }
                    let original = fs::read(preserved(&dir, "")).unwrap();
                    let sidecars: Vec<_> = ["-wal", "-shm"]
                        .into_iter()
                        .filter_map(|suffix| {
                            let path = PathBuf::from(preserved(&dir, suffix));
                            let bytes = fs::read(&path).ok()?;
                            Some((path, bytes))
                        })
                        .collect();
                    break_archive(&dir, how);
                    let tag = format!("f3 phase={phase} active={active} how={how} legacy={legacy}");
                    let refusal = open_err(&dir);
                    let choice = SqliteStateStore::recovery_choice(&dir.0, &refusal)
                        .unwrap_or_else(|error| {
                            panic!("{tag}: no choice after {refusal:?}: {error:?}")
                        });
                    let opened =
                        SqliteStateStore::start_empty_for_choice(&dir.0, NOW + 10, &choice)
                            .unwrap_or_else(|error| {
                                panic!("{tag}: choice failed after {refusal:?}: {error:?}")
                            });
                    futures_block(opened.store.put_setting("review".into(), "saved".into()))
                        .unwrap();
                    let notice = opened.notice.unwrap_or_else(|| panic!("{tag}: no notice"));
                    assert_well_named(&tag, &notice);
                    let history = format!("state.db.broken-{STAMP}");
                    assert!(
                        notice
                            .warnings
                            .iter()
                            .any(|warning| warning.contains(&history)),
                        "{tag}: unreadable archive not warned: {notice:?}"
                    );
                    drop(opened.store);
                    f3_reopened(&tag, &dir, &history);
                    dismiss_ends_notice(&tag, &dir, NOW + 40);
                    match how {
                        "chmod" => {
                            fs::set_permissions(
                                PathBuf::from(preserved(&dir, "")),
                                fs::Permissions::from_mode(0o600),
                            )
                            .unwrap();
                            assert_eq!(fs::read(preserved(&dir, "")).unwrap(), original, "{tag}");
                        }
                        "symlink" => {
                            let target = fs::read_link(preserved(&dir, "")).unwrap();
                            assert_eq!(target, dir.0.join("e"), "{tag}");
                            assert_eq!(fs::read(dir.0.join("e")).unwrap(), original, "{tag}");
                        }
                        _ => assert!(PathBuf::from(preserved(&dir, "")).is_dir(), "{tag}"),
                    }
                    for (path, bytes) in sidecars {
                        assert_eq!(fs::read(&path).unwrap(), bytes, "{tag}: {}", path.display());
                    }
                }
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn f3_choice_refused_as_stale_when_archive_observation_changes() {
    for how in ["dir", "symlink", "chmod"] {
        let dir = archived_pair(3, false);
        let seed = Dir::new("f3-stale-seed");
        drop(SqliteStateStore::open_at(&seed.0, NOW).unwrap());
        set_version(&seed, 999);
        let newer = fs::read(seed.db()).unwrap();
        set_active_db(&dir, "newer", &newer);
        let original = fs::read(preserved(&dir, "")).unwrap();
        break_archive(&dir, how);
        let refusal = open_err(&dir);
        let choice = SqliteStateStore::recovery_choice(&dir.0, &refusal)
            .unwrap_or_else(|error| panic!("{how}: no choice: {error:?}"));
        let archive = PathBuf::from(preserved(&dir, ""));
        match how {
            "dir" => {
                fs::remove_dir(&archive).unwrap();
                fs::write(&archive, &original).unwrap();
            }
            "symlink" => {
                fs::remove_file(&archive).unwrap();
                let bytes = fs::read(dir.0.join("e")).unwrap();
                fs::write(&archive, bytes).unwrap();
            }
            _ => {
                fs::set_permissions(
                    &archive,
                    std::os::unix::fs::PermissionsExt::from_mode(0o600),
                )
                .unwrap();
            }
        }
        let before = file_image(&dir);
        let error = SqliteStateStore::start_empty_for_choice(&dir.0, NOW + 10, &choice)
            .expect_err("changed archive observation must expire the choice");
        assert!(
            error.to_string().contains("changed") || error.to_string().contains("restart"),
            "{how}: {error:?}"
        );
        assert_eq!(
            file_image(&dir),
            before,
            "{how}: stale choice changed files"
        );
        let refusal = open_err(&dir);
        let fresh = SqliteStateStore::recovery_choice(&dir.0, &refusal)
            .unwrap_or_else(|error| panic!("{how}: fresh choice: {error:?}"));
        let opened = SqliteStateStore::start_empty_for_choice(&dir.0, NOW + 20, &fresh)
            .unwrap_or_else(|error| panic!("{how}: fresh choice failed: {error:?}"));
        futures_block(opened.store.put_setting("review".into(), "saved".into())).unwrap();
        drop(opened.store);
        assert_eq!(fs::read(&archive).unwrap(), original, "{how}");
        dismiss_ends_notice("f3-stale", &dir, NOW + 30);
    }
}

#[test]
fn f4_phase2_changed_own_archive_never_offers_a_choice_that_fails() {
    for legacy in [false, true] {
        for how in ["wal-moved", "db-rewritten", "db-renamed", "all-renamed"] {
            let dir = archived_pair(3, false);
            let mut v = value(&dir);
            v["phase"] = 2.into();
            put(&dir, &v);
            if legacy {
                to_main(&dir, 2);
            }
            for suffix in ["", "-wal", "-shm"] {
                let _ = fs::remove_file(dir.0.join(format!("state.db{suffix}")));
            }
            match how {
                "wal-moved" => {
                    fs::rename(preserved(&dir, "-wal"), dir.0.join("w")).unwrap();
                }
                "db-rewritten" => {
                    fs::write(preserved(&dir, ""), b"rewritten").unwrap();
                }
                "db-renamed" => {
                    fs::rename(preserved(&dir, ""), dir.0.join("e")).unwrap();
                }
                _ => {
                    fs::rename(preserved(&dir, ""), dir.0.join("e")).unwrap();
                    fs::rename(preserved(&dir, "-wal"), dir.0.join("w")).unwrap();
                }
            }
            let tag = format!("f4 legacy={legacy} how={how}");
            let opened = match SqliteStateStore::open_at(&dir.0, NOW + 10) {
                Ok(opened) => opened,
                Err(refusal) => match SqliteStateStore::recovery_choice(&dir.0, &refusal) {
                    Ok(choice) => {
                        SqliteStateStore::start_empty_for_choice(&dir.0, NOW + 10, &choice)
                            .unwrap_or_else(|error| {
                                panic!("{tag}: offered choice refused: {error:?} after {refusal:?}")
                            })
                    }
                    Err(error) => {
                        assert!(
                            !format!("{error:?}").contains("recovery condition changed"),
                            "{tag}: stale choice instead of the same refusal: {refusal:?} / {error:?}"
                        );
                        continue;
                    }
                },
            };
            futures_block(opened.store.put_setting("review".into(), "saved".into())).unwrap();
            let notice = opened.notice.expect("undismissed recovery notice");
            assert_well_named(&tag, &notice);
            drop(opened.store);
            for now in [NOW + 20, NOW + 30] {
                let reopened = SqliteStateStore::open_at(&dir.0, now)
                    .unwrap_or_else(|error| panic!("{tag} at {now}: {error:?}"));
                futures_block(reopened.store.put_setting("review".into(), "saved".into())).unwrap();
                assert!(reopened.notice.is_some(), "{tag} at {now}");
                drop(reopened.store);
            }
            dismiss_ends_notice(&tag, &dir, NOW + 40);
        }
    }
}

#[test]
fn low_unlisted_wal_over_the_copy_limit_is_not_copied() {
    let dir = Dir::new("low-copy-limit");
    partial_archive_with_distinct_wals(&dir);
    fs::remove_file(dir.0.join("state.db-wal")).unwrap();
    fs::remove_file(dir.0.join("state.db-shm")).unwrap();
    fs::remove_file(preserved(&dir, "-wal")).unwrap();
    sparse(
        &PathBuf::from(preserved(&dir, "-wal")),
        files::MAX_COPY_WAL_BYTES + 1,
    );
    write_record(&dir, 1, &[preserved(&dir, "")]);
    let opened = open_or_choice("low-copy-limit", &dir, NOW + 10);
    futures_block(opened.store.put_setting("review".into(), "saved".into())).unwrap();
    let notice = opened.notice.expect("undismissed recovery notice");
    assert_well_named("low-copy-limit", &notice);
    let wal_name = format!("state.db.broken-{STAMP}-wal");
    assert!(
        notice.warnings.iter().any(|warning| {
            warning.contains(&wal_name)
                && (warning.contains("could not be copied") || warning.contains("not copied"))
        }),
        "oversize unlisted WAL copy is not warned: {notice:?}"
    );
    let wals = || -> Vec<(String, u64)> {
        dir.names()
            .into_iter()
            .filter(|name| name.starts_with("state.db.broken-") && name.ends_with("-wal"))
            .map(|name| {
                let len = fs::metadata(dir.0.join(&name)).unwrap().len();
                (name, len)
            })
            .collect()
    };
    let after_first = wals();
    assert_eq!(
        after_first.len(),
        1,
        "oversize WAL was copied: {after_first:?}"
    );
    drop(opened.store);
    for n in [20, 30] {
        let reopened = SqliteStateStore::open_at(&dir.0, NOW + n)
            .unwrap_or_else(|error| panic!("low-copy-limit at {n}: {error:?}"));
        futures_block(reopened.store.put_setting("review".into(), "saved".into())).unwrap();
        let notice = reopened.notice.expect("undismissed recovery notice");
        assert!(
            notice.warnings.iter().any(|warning| {
                warning.contains(&wal_name)
                    && (warning.contains("could not be copied") || warning.contains("not copied"))
            }),
            "low-copy-limit at {n}: copy warning lost: {notice:?}"
        );
        drop(reopened.store);
        assert_eq!(wals(), after_first, "low-copy-limit at {n}: copied again");
    }
    dismiss_ends_notice("low-copy-limit", &dir, NOW + 40);
}

#[cfg(unix)]
#[test]
fn low_failed_unlisted_wal_copy_is_warned_and_not_retried() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = Dir::new("low-copy-error");
    partial_archive_with_distinct_wals(&dir);
    fs::remove_file(dir.0.join("state.db-wal")).unwrap();
    fs::remove_file(dir.0.join("state.db-shm")).unwrap();
    let fresh = Dir::new("low-copy-error-fresh");
    drop(SqliteStateStore::open_at(&fresh.0, NOW).unwrap());
    fs::copy(fresh.db(), dir.db()).unwrap();
    write_record(&dir, 2, &[preserved(&dir, "")]);
    let source = PathBuf::from(preserved(&dir, "-wal"));
    let original = fs::read(&source).unwrap();
    fs::set_permissions(&source, fs::Permissions::from_mode(0o000)).unwrap();
    let opened = open_or_choice("low-copy-error", &dir, NOW + 10);
    futures_block(opened.store.put_setting("review".into(), "saved".into())).unwrap();
    let notice = opened.notice.expect("undismissed recovery notice");
    assert_well_named("low-copy-error", &notice);
    let wal_name = format!("state.db.broken-{STAMP}-wal");
    assert!(
        notice.warnings.iter().any(|warning| {
            warning.contains(&wal_name)
                && (warning.contains("could not be copied") || warning.contains("not copied"))
        }),
        "failed WAL copy is not warned: {notice:?}"
    );
    drop(opened.store);
    fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(fs::read(&source).unwrap(), original);
    let wals = || -> Vec<String> {
        dir.names()
            .into_iter()
            .filter(|name| name.ends_with("-wal"))
            .collect()
    };
    let after_first = wals();
    for n in [20, 30] {
        let reopened = SqliteStateStore::open_at(&dir.0, NOW + n)
            .unwrap_or_else(|error| panic!("low-copy-error at {n}: {error:?}"));
        futures_block(reopened.store.put_setting("review".into(), "saved".into())).unwrap();
        drop(reopened.store);
        assert_eq!(wals(), after_first, "low-copy-error at {n}: copied again");
    }
    dismiss_ends_notice("low-copy-error", &dir, NOW + 40);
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
            let doubt = if how == "wal-moved" {
                format!("state.db.broken-{STAMP}-wal")
            } else {
                format!("state.db.broken-{STAMP}")
            };
            for n in [10, 20] {
                let (_, notice) = go_notice(
                    &format!("p07 active absent legacy={legacy} {how}"),
                    &dir,
                    NOW + n,
                );
                assert!(
                    has_doubt(&notice, &doubt),
                    "p07 legacy={legacy} {how}: doubt warning with {doubt} missing: {notice:?}"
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
            let doubt = format!("state.db.broken-{STAMP}");
            let (_, notice) = go_notice(
                &format!("p09 {how} legacy={legacy} healthy active"),
                &dir,
                NOW + 9,
            );
            assert!(
                has_doubt(&notice, &doubt),
                "p09 {how} legacy={legacy} healthy: doubt warning with {doubt} missing: {notice:?}"
            );
            fs::write(dir.db(), garbage()).unwrap();
            for n in [10, 20] {
                let (_, notice) = go_notice(&format!("p09 {how} legacy={legacy}"), &dir, NOW + n);
                assert!(
                    has_doubt(&notice, &doubt),
                    "p09 {how} legacy={legacy} at {n}: doubt warning with {doubt} missing: {notice:?}"
                );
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
        let doubt = format!("state.db.broken-{STAMP}");
        go("p10 first", &dir, NOW);
        fs::write(preserved(&dir, "-shm"), b"stray").unwrap();
        let (_, notice) = go_notice("p10 stray, healthy active", &dir, NOW + 5);
        assert!(
            has_doubt(&notice, &doubt),
            "p10 stray: doubt warning with {doubt} missing: {notice:?}"
        );
        if active == "damaged" {
            fs::write(dir.db(), garbage()).unwrap();
        } else {
            set_version(&dir, 999);
        }
        for n in [10, 20] {
            let (_, notice) = go_notice(&format!("p10 {active}"), &dir, NOW + n);
            assert!(
                has_doubt(&notice, &doubt),
                "p10 {active} at {n}: doubt warning with {doubt} missing: {notice:?}"
            );
        }
        dismiss_ends_notice("p10", &dir, NOW + 30);
    }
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
                    // until the user keeps it separately. No Start empty
                    // choice may be offered for it, and the observation is
                    // unchanged on every restart.
                    assert_eq!(phase, 2, "{tag}: sidecar refusal outside phase 2");
                    let refusal = error.to_string();
                    let files = file_image(&dir);
                    let record = fs::read(journal(&dir)).unwrap();
                    for n in [10, 20] {
                        let next = SqliteStateStore::open_at(&dir.0, NOW + n).unwrap_err();
                        assert_eq!(next.to_string(), refusal, "{tag}");
                        assert_eq!(file_image(&dir), files, "{tag}");
                        assert_eq!(fs::read(journal(&dir)).unwrap(), record, "{tag}");
                    }
                    let choice = SqliteStateStore::recovery_choice(&dir.0, &error)
                        .expect_err("a phase 2 sidecar refusal must not offer a choice");
                    assert_eq!(
                        choice.to_string(),
                        refusal,
                        "{tag}: same check must refuse the choice"
                    );
                    assert_eq!(file_image(&dir), files, "{tag}: choice changed files");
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
        let doubt = if how == "wal-moved" {
            format!("state.db.broken-{STAMP}-wal")
        } else {
            format!("state.db.broken-{STAMP}")
        };
        for n in [10, 20, 30] {
            let (_, notice) =
                go_notice(&format!("p13 phase1 pending, history {how}"), &dir, NOW + n);
            assert!(
                has_doubt(&notice, &doubt),
                "p13 {how} at {n}: doubt warning with {doubt} missing: {notice:?}"
            );
        }
        dismiss_ends_notice("p13", &dir, NOW + 40);
    }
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

/// A crash between the renames, then the moved database changed: a choice is
/// offered only when it can be applied, and following the advice works.
#[test]
fn a_phase_one_choice_is_offered_only_when_it_works() {
    for (legacy, moved, how) in [false, true].into_iter().flat_map(|legacy| {
        (1..=2).flat_map(move |moved| {
            ["none", "db-rewritten", "db-folder", "wal-rewritten"]
                .map(move |how| (legacy, moved, how))
        })
    }) {
        let tag = format!("legacy={legacy} moved={moved} {how}");
        let dir = archived_pair(3, false);
        for suffix in ["", "-wal", "-shm"] {
            let _ = fs::remove_file(dir.0.join(format!("state.db{suffix}")));
        }
        fs::remove_file(journal(&dir)).unwrap();
        fs::write(dir.db(), vec![7; 8192]).unwrap();
        fs::rename(preserved(&dir, "-wal"), dir.0.join("state.db-wal")).unwrap();
        fs::remove_file(preserved(&dir, "")).unwrap();
        let _ = files::begin(&dir.0, NOW, vec![]).unwrap();
        if legacy {
            put(
                &dir,
                &serde_json::json!({"phase":1,"time":STAMP,"paths":[]}),
            );
        }
        for suffix in &["", "-wal"][..moved] {
            fs::rename(
                dir.0.join(format!("state.db{suffix}")),
                preserved(&dir, suffix),
            )
            .unwrap();
        }
        let wal = if moved == 2 {
            PathBuf::from(preserved(&dir, "-wal"))
        } else {
            dir.0.join("state.db-wal")
        };
        match how {
            "db-rewritten" => fs::write(preserved(&dir, ""), b"rewritten").unwrap(),
            "wal-rewritten" => fs::write(wal, b"rewritten").unwrap(),
            "none" => {}
            _ => {
                fs::remove_file(preserved(&dir, "")).unwrap();
                fs::create_dir(preserved(&dir, "")).unwrap();
            }
        }
        let Err(refusal) = SqliteStateStore::open_at(&dir.0, NOW + 10) else {
            continue;
        };
        if let Ok(choice) = SqliteStateStore::recovery_choice(&dir.0, &refusal) {
            SqliteStateStore::start_empty_for_choice(&dir.0, NOW + 10, &choice).unwrap_or_else(
                |error| panic!("{tag}: offered choice refused: {error:?} after {refusal:?}"),
            );
            continue;
        }
        let other = Dir::new("phase-one-moved");
        fs::create_dir_all(&other.0).unwrap();
        for name in dir.names() {
            if name.starts_with("state.db.broken-") || name.starts_with("state.db-") {
                fs::rename(dir.0.join(&name), other.0.join(&name)).unwrap();
            }
        }
        drop(open_or_choice(&tag, &dir, NOW + 20));
    }
}

/// An unfinished recovery from an earlier build, whose archive was moved
/// away: with nothing left to protect, the workspace starts and warns.
#[test]
fn a_legacy_phase_two_without_its_archive_starts_with_a_warning() {
    for step_by_step in [false, true] {
        let dir = archived_pair(3, false);
        to_main(&dir, 2);
        for suffix in ["", "-wal", "-shm"] {
            let _ = fs::remove_file(dir.0.join(format!("state.db{suffix}")));
        }
        fs::rename(preserved(&dir, "-wal"), dir.0.join("w")).unwrap();
        if step_by_step {
            let refusal = open_err(&dir);
            assert!(SqliteStateStore::recovery_choice(&dir.0, &refusal).is_err());
        }
        fs::rename(preserved(&dir, ""), dir.0.join("e")).unwrap();
        let kept = [
            fs::read(dir.0.join("e")).unwrap(),
            fs::read(dir.0.join("w")).unwrap(),
        ];
        let opened = SqliteStateStore::open_at(&dir.0, NOW + 10)
            .unwrap_or_else(|error| panic!("step_by_step={step_by_step}: {error:?}"));
        let notice = opened.notice.expect("undismissed recovery notice");
        for suffix in ["", "-wal"] {
            let name = format!("state.db.broken-{STAMP}{suffix}");
            assert!(
                notice.warnings.iter().any(|w| claims_missing(w, &name)),
                "{name}: {notice:?}"
            );
        }
        drop(opened.store);
        go("legacy phase two reopened", &dir, NOW + 20);
        assert_eq!(fs::read(dir.0.join("e")).unwrap(), kept[0]);
        assert_eq!(fs::read(dir.0.join("w")).unwrap(), kept[1]);
        dismiss_ends_notice("legacy phase two", &dir, NOW + 30);
    }
}
