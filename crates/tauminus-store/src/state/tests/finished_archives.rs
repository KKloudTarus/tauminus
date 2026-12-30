// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;

#[test]
fn trimming_history_protects_an_archive_with_a_saved_warning() {
    let dir = Dir::new("finished-warning-retention");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    drop(SqliteStateStore::open_at(&dir.0, NOW).unwrap());
    let mut record = files::read_record(&dir.0).unwrap().unwrap();
    let stamp = record.stamp.clone();
    let old = preserved(&dir, "");
    record.groups.remove(&stamp);
    record
        .warnings
        .insert(stamp.clone(), "Committed changes may be missing".into());
    for index in 0..65 {
        record.paths.push(
            dir.0
                .join(format!("state.db.broken-20250101T0000{index:02}Z"))
                .display()
                .to_string(),
        );
    }
    files::trim_record_for_test(&mut record).unwrap();
    assert!(record.paths.contains(&old));
    assert!(record.warnings.contains_key(&stamp));
}

#[test]
fn a_missing_finished_archive_remains_named_across_journal_formats_and_restarts() {
    for legacy in [false, true] {
        for phase in [2, 3] {
            let dir = Dir::new("finished-archive-missing");
            fs::create_dir_all(&dir.0).unwrap();
            fs::write(dir.db(), garbage()).unwrap();
            drop(SqliteStateStore::open_at(&dir.0, NOW).unwrap());
            let journal = dir.0.join("state.db.quarantine");
            let mut record: serde_json::Value =
                serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
            record["phase"] = phase.into();
            if legacy {
                record = serde_json::json!({
                    "phase": phase, "time": record["time"], "paths": record["paths"],
                });
            }
            fs::write(&journal, serde_json::to_vec(&record).unwrap()).unwrap();
            let archive = PathBuf::from(preserved(&dir, ""));
            let name = archive.file_name().unwrap().to_str().unwrap().to_owned();
            fs::rename(&archive, dir.0.join("moved-archive")).unwrap();
            for later in [10, 20] {
                let opened = SqliteStateStore::open_at(&dir.0, NOW + later).unwrap();
                let notice = opened.notice.unwrap();
                assert!(
                    notice.files.contains(&name),
                    "legacy={legacy}, phase={phase}"
                );
                assert!(
                    notice
                        .warnings
                        .iter()
                        .any(|warning| warning.contains(&name))
                );
                futures_block(opened.store.put_setting("theme".into(), "dark".into())).unwrap();
            }
        }
    }
}
