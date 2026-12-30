// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later
//! Regressions for the follow-up to the review of #1178.

use super::finished_archive_support::*;
use super::recovery_matrix::checkpoint_policy::archived_pair;
use super::*;

/// The refused database decides nothing about the finished archive, so its
/// record waits for a start that can open the workspace.
#[test]
fn a_newer_workspace_beside_a_legacy_notice_is_refused_without_a_write() {
    let dir = Dir::new("review-1271-phase-three-schema-999");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    let recovered = open(&dir);
    assert!(recovered.notice.is_some());
    drop(recovered);
    to_main(&dir, 3);
    let mut newer = fs::read(dir.db()).unwrap();
    newer[60..64].copy_from_slice(&999_i32.to_be_bytes());
    fs::write(dir.db(), newer).unwrap();
    let before = file_image(&dir);
    assert!(before.iter().any(|(name, _)| name.contains(".broken-")));
    for now in [NOW + 1, NOW + 2] {
        let refusal = SqliteStateStore::open_at(&dir.0, now).unwrap_err();
        assert!(
            matches!(refusal, StateError::NewerVersion { found: 999, .. }),
            "at {now}: {refusal:?}"
        );
        assert_eq!(file_image(&dir), before, "at {now}");
    }
}

#[test]
fn only_an_absent_archived_wal_is_listed_as_missing() {
    let dir = archived_pair(3, false);
    let wal = PathBuf::from(preserved(&dir, "-wal"));
    let name = wal.file_name().unwrap().to_str().unwrap().to_owned();
    fs::rename(&wal, dir.0.join("moved-wal")).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    drop(SqliteStateStore::open_at(&dir.0, NOW + 5).unwrap());

    let notice_at = |now| {
        let opened = SqliteStateStore::open_at(&dir.0, now).unwrap();
        opened.notice.expect("undismissed notice")
    };
    let absent = notice_at(NOW + 10);
    assert!(absent.missing.contains(&name), "{absent:?}");
    assert!(absent.files.contains(&name), "{absent:?}");

    fs::write(&wal, b"another write-ahead log").unwrap();
    for now in [NOW + 20, NOW + 30] {
        let replaced = notice_at(now);
        assert!(!replaced.missing.contains(&name), "at {now}: {replaced:?}");
        assert!(replaced.files.contains(&name), "at {now}: {replaced:?}");
        let unverified = format!("the file now at {name} could not be verified");
        assert!(
            (replaced.warnings.iter()).any(|warning| warning.contains(&unverified)),
            "at {now}: {replaced:?}"
        );
        assert_eq!(fs::read(&wal).unwrap(), b"another write-ahead log");
    }

    fs::remove_file(&wal).unwrap();
    let absent = notice_at(NOW + 40);
    assert!(absent.missing.contains(&name), "{absent:?}");
}
