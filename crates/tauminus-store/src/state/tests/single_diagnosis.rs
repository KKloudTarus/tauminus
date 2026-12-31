// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later
//! How often a start examines a workspace beside an undismissed notice (#1283).

use super::*;
use std::cell::Cell;
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, SystemTime};

/// A healthy workspace with an undismissed notice.
fn recovered(name: &str) -> Dir {
    let dir = Dir::new(name);
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    assert!(open(&dir).notice.is_some());
    dir
}

/// Lets the file times grow old enough to prove that nothing was written.
#[allow(
    clippy::disallowed_methods,
    reason = "a plain test thread, never an async worker"
)]
fn settle() {
    std::thread::sleep(files::SETTLED + Duration::from_millis(200));
}

/// Opens `dir`, runs `change` right after the first diagnosis, and returns
/// how many diagnoses the open made.
fn diagnoses(
    dir: &Dir,
    mut change: impl FnMut(&Path) + 'static,
) -> (Result<StateOpened, StateError>, usize) {
    let count = Rc::new(Cell::new(0));
    let seen = Rc::clone(&count);
    files::DIAGNOSED_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |dir| {
            seen.set(seen.get() + 1);
            if seen.get() == 1 {
                change(dir);
            }
        }));
    });
    let opened = SqliteStateStore::open_at(&dir.0, NOW + 10);
    files::DIAGNOSED_HOOK.with(|hook| *hook.borrow_mut() = None);
    (opened, count.get())
}

/// Writes garbage of the same length into the database file.
fn damage_in_place(db: &Path) {
    let length = usize::try_from(fs::metadata(db).unwrap().len()).unwrap();
    fs::write(db, vec![b'x'; length]).unwrap();
}

fn set_modified(path: &Path, time: SystemTime) {
    let file = fs::File::options().write(true).open(path).unwrap();
    file.set_modified(time).unwrap();
}

/// The damaged file was found by the second diagnosis and set aside.
fn assert_set_aside(tag: &str, dir: &Dir, opened: Result<StateOpened, StateError>) {
    let notice = opened.unwrap().notice.expect(tag);
    let archive = format!("state.db.broken-{}", files::format_stamp(NOW + 10));
    assert!(notice.files.contains(&archive), "{tag}: {notice:?}");
    assert!(dir.0.join(archive).exists(), "{tag}");
}

#[test]
fn a_healthy_start_beside_a_notice_diagnoses_once() {
    let dir = recovered("single-diagnosis");
    settle();
    let (opened, count) = diagnoses(&dir, |_| {});
    assert!(opened.unwrap().notice.is_some());
    assert_eq!(count, 1);
}

#[test]
fn a_change_after_the_first_diagnosis_is_diagnosed_again() {
    let damaged = recovered("single-diagnosis-damaged");
    let replaced = recovered("single-diagnosis-replaced");
    let sidecars = ["-wal", "-shm"].map(|suffix| {
        let dir = recovered(&format!("single-diagnosis{suffix}"));
        (suffix, dir)
    });
    settle();

    let (opened, count) = diagnoses(&damaged, |dir| damage_in_place(&files::main_path(dir)));
    assert_eq!(count, 2);
    assert_set_aside("damaged", &damaged, opened);

    // Same length and modification time, but another file.
    let (opened, count) = diagnoses(&replaced, |dir| {
        let db = files::main_path(dir);
        let modified = fs::metadata(&db).unwrap().modified().unwrap();
        let other = dir.join("other");
        fs::copy(&db, &other).unwrap();
        damage_in_place(&other);
        set_modified(&other, modified);
        fs::rename(&db, dir.join("kept")).unwrap();
        fs::rename(&other, &db).unwrap();
    });
    assert_eq!(count, 2);
    assert_set_aside("replaced", &replaced, opened);

    for (suffix, dir) in sidecars {
        let (opened, count) = diagnoses(&dir, move |dir| {
            fs::write(dir.join(format!("state.db{suffix}")), b"").unwrap();
        });
        assert!(opened.unwrap().notice.is_some(), "{suffix}");
        assert_eq!(count, 2, "{suffix}");
    }
}

/// Setting the modification time back does not hide a write.
#[cfg(unix)]
#[test]
fn a_restored_modification_time_does_not_hide_a_change() {
    let dir = recovered("single-diagnosis-restored-time");
    settle();
    let (opened, count) = diagnoses(&dir, |dir| {
        let db = files::main_path(dir);
        let modified = fs::metadata(&db).unwrap().modified().unwrap();
        damage_in_place(&db);
        set_modified(&db, modified);
    });
    assert_eq!(count, 2);
    assert_set_aside("restored time", &dir, opened);
}

/// Windows may record the time of a write only when its handle closes.
#[cfg(windows)]
#[test]
fn a_database_open_for_writing_elsewhere_is_diagnosed_again() {
    use std::io::Write as _;
    let dir = recovered("single-diagnosis-open-writer");
    settle();
    let writer = Rc::new(Cell::new(None));
    let kept = Rc::clone(&writer);
    let (opened, count) = diagnoses(&dir, move |dir| {
        let db = files::main_path(dir);
        let mut file = fs::File::options().write(true).open(db).unwrap();
        // The first bytes are already these, so the database stays healthy.
        file.write_all(b"SQLite format 3\0").unwrap();
        kept.set(Some(file));
    });
    assert!(opened.unwrap().notice.is_some());
    assert_eq!(count, 2);
    drop(writer);
}

/// A write in the same clock tick as the last one could leave the time as it
/// was, so a recent (here: future) time proves nothing.
#[test]
fn a_recently_written_database_is_diagnosed_again() {
    let dir = recovered("single-diagnosis-recent");
    let future = SystemTime::now() + Duration::from_secs(3600);
    set_modified(&dir.db(), future);
    let (opened, count) = diagnoses(&dir, |_| {});
    assert!(opened.unwrap().notice.is_some());
    assert_eq!(count, 2);
}

/// Only a healthy result is kept: damage is confirmed before files move.
#[test]
fn a_damaged_workspace_beside_a_notice_is_still_confirmed_and_set_aside() {
    let dir = recovered("single-diagnosis-corrupt");
    damage_in_place(&dir.db());
    settle();
    let (opened, count) = diagnoses(&dir, |_| {});
    assert_eq!(count, 2);
    assert_set_aside("corrupt", &dir, opened);
}

#[test]
fn a_refused_workspace_beside_a_notice_is_diagnosed_once_and_kept() {
    let dir = recovered("single-diagnosis-refused");
    let mut newer = fs::read(dir.db()).unwrap();
    newer[60..64].copy_from_slice(&999_i32.to_be_bytes());
    fs::write(dir.db(), newer).unwrap();
    settle();
    let before = file_image(&dir);
    let (opened, count) = diagnoses(&dir, |_| {});
    assert!(matches!(
        opened,
        Err(StateError::NewerVersion { found: 999, .. })
    ));
    assert_eq!(count, 1);
    assert_eq!(file_image(&dir), before);
}
