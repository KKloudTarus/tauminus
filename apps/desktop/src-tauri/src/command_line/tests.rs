// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Install, remove and update over a `Path` in memory and a helper in a
//! temporary folder.

use std::sync::{Arc, Mutex};

use super::windows::tests::Memory;
use super::windows::{Stored, UserPath};
use super::*;

struct Setup {
    folder: tempfile::TempDir,
    memory: Arc<Memory>,
    command: CommandLine,
    /// What this build's helper holds, `None` without one.
    helper: Arc<Mutex<Option<&'static str>>>,
}

fn setup() -> Setup {
    let folder = tempfile::tempdir().unwrap();
    let memory = Arc::new(Memory::default());
    let helper = Arc::new(Mutex::new(Some("build one")));
    let source = folder.path().join("helper");
    let now = Arc::clone(&helper);
    let command = CommandLine {
        copy: folder.path().join("data").join("bin").join(NAME),
        helper: Arc::new(move || {
            let content = (*now.lock().unwrap())?;
            fs::write(&source, content).unwrap();
            Some(source.clone())
        }),
        shells: Box::new(UserPath(Arc::clone(&memory))),
        changing: Mutex::default(),
    };
    Setup {
        folder,
        memory,
        command,
        helper,
    }
}

fn installed(view: &Result<CommandLineView, String>) -> bool {
    view.as_ref().unwrap().installed
}

#[test]
fn install_puts_a_copy_at_the_stable_path_and_remove_takes_it_away() {
    let Setup {
        folder,
        memory,
        command,
        ..
    } = setup();
    assert!(!installed(&command.view()));
    // Nothing is installed, so an update touches nothing.
    command.refresh().unwrap();
    assert!(!command.copy.exists());
    assert!(installed(&command.install()));
    assert_eq!(fs::read_to_string(&command.copy).unwrap(), "build one");
    assert_eq!(
        fs::read_to_string(command.record()).unwrap(),
        digest_hex(b"build one")
    );
    let bin = folder.path().join("data").join("bin");
    let value = memory.value.lock().unwrap().clone().unwrap();
    assert_eq!(
        String::from_utf16(&value.units).unwrap(),
        bin.to_str().unwrap()
    );
    assert!(!installed(&command.remove()));
    assert!(!command.copy.exists());
    assert!(!command.record().exists());
    assert_eq!(
        memory.value.lock().unwrap().clone(),
        Some(Stored {
            expand: true,
            units: Vec::new()
        })
    );
}

#[test]
fn an_update_replaces_the_installed_copy_at_the_same_path() {
    // The folder lives as long as the test does.
    let Setup {
        folder: _folder,
        command,
        helper,
        ..
    } = setup();
    command.install().unwrap();
    *helper.lock().unwrap() = Some("build two");
    command.refresh().unwrap();
    assert_eq!(fs::read_to_string(&command.copy).unwrap(), "build two");
    assert_eq!(
        fs::read_to_string(command.record()).unwrap(),
        digest_hex(b"build two")
    );
    // An older copy of ours stays recognised across updates.
    *helper.lock().unwrap() = Some("build three");
    command.refresh().unwrap();
    assert_eq!(fs::read_to_string(&command.copy).unwrap(), "build three");
    // A copy that was deleted is not installed, and Install brings it back
    // without a second entry.
    fs::remove_file(&command.copy).unwrap();
    assert!(!installed(&command.view()));
    assert!(installed(&command.install()));
    assert_eq!(fs::read_to_string(&command.copy).unwrap(), "build three");
}

#[test]
fn a_build_without_a_helper_or_an_unreadable_path_changes_nothing() {
    let Setup {
        folder: _folder,
        command,
        helper,
        memory,
    } = setup();
    *helper.lock().unwrap() = None;
    assert!(command.install().unwrap_err().contains("no helper"));
    assert!(memory.value.lock().unwrap().is_none() && !command.copy.exists());
    *helper.lock().unwrap() = Some("build one");
    *memory.unreadable.lock().unwrap() = true;
    assert!(command.install().is_err());
    assert!(command.view().is_err());
    assert!(!command.copy.exists());
    assert!(!command.copy.parent().unwrap().exists());
    assert_eq!(*memory.writes.lock().unwrap(), 0);
    *memory.unreadable.lock().unwrap() = false;
    *memory.unwritable.lock().unwrap() = true;
    assert!(command.install().is_err());
    assert!(!command.copy.exists());
    assert!(!command.copy.parent().unwrap().exists());
    assert!(memory.value.lock().unwrap().is_none());
    assert_eq!(*memory.writes.lock().unwrap(), 0);
}

#[test]
fn a_foreign_file_survives_install_refresh_and_remove() {
    let Setup {
        folder: _folder,
        command,
        helper,
        memory,
    } = setup();
    fs::create_dir_all(command.copy.parent().unwrap()).unwrap();
    fs::write(&command.copy, "foreign").unwrap();

    assert!(command.install().unwrap_err().contains("not Tauminus's"));
    assert_eq!(fs::read_to_string(&command.copy).unwrap(), "foreign");
    assert!(memory.value.lock().unwrap().is_none());
    assert_eq!(*memory.writes.lock().unwrap(), 0);

    command.refresh().unwrap();
    assert_eq!(fs::read_to_string(&command.copy).unwrap(), "foreign");

    assert!(!installed(&command.remove()));
    assert_eq!(fs::read_to_string(&command.copy).unwrap(), "foreign");

    fs::remove_file(&command.copy).unwrap();
    assert!(installed(&command.install()));
    *helper.lock().unwrap() = Some("build two");
    command.refresh().unwrap();
    assert_eq!(fs::read_to_string(&command.copy).unwrap(), "build two");
}

#[test]
fn a_copy_left_behind_after_remove_is_taken_over_by_the_next_install() {
    let Setup {
        folder,
        command,
        helper,
        memory,
    } = setup();
    assert!(installed(&command.install()));
    // Simulate a running copy surviving `remove`: Path goes, copy and record stay.
    command.shells.remove(&command.copy).unwrap();
    assert!(!installed(&command.view()));
    assert!(command.is_ours());

    *helper.lock().unwrap() = Some("build two");
    command.refresh().unwrap();
    assert_eq!(fs::read_to_string(&command.copy).unwrap(), "build one");

    assert!(installed(&command.install()));
    assert_eq!(fs::read_to_string(&command.copy).unwrap(), "build two");
    assert_eq!(
        fs::read_to_string(command.record()).unwrap(),
        digest_hex(b"build two")
    );
    let bin = folder.path().join("data").join("bin");
    let value = memory.value.lock().unwrap().clone().unwrap();
    assert_eq!(
        String::from_utf16(&value.units).unwrap(),
        bin.to_str().unwrap()
    );
}

#[test]
fn a_foreign_file_with_its_folder_in_path_survives_install_refresh_and_remove() {
    let Setup {
        folder: _folder,
        command,
        memory,
        ..
    } = setup();
    fs::create_dir_all(command.copy.parent().unwrap()).unwrap();
    fs::write(&command.copy, "foreign").unwrap();
    command.shells.add(&command.copy).unwrap();
    let writes = *memory.writes.lock().unwrap();
    assert!(!installed(&command.view()));

    assert!(command.install().unwrap_err().contains("not Tauminus's"));
    assert_eq!(fs::read_to_string(&command.copy).unwrap(), "foreign");
    assert!(!command.record().exists());
    assert_eq!(*memory.writes.lock().unwrap(), writes);

    command.refresh().unwrap();
    assert_eq!(fs::read_to_string(&command.copy).unwrap(), "foreign");
    assert!(!command.record().exists());

    assert!(!installed(&command.remove()));
    assert_eq!(fs::read_to_string(&command.copy).unwrap(), "foreign");
    assert_eq!(
        memory.value.lock().unwrap().clone(),
        Some(Stored {
            expand: true,
            units: Vec::new()
        })
    );
}

#[test]
fn a_failed_record_write_or_path_update_leaves_state_as_it_was() {
    let Setup {
        folder: _folder,
        command,
        helper,
        memory,
    } = setup();
    // A directory at the record path makes writing the record fail.
    fs::create_dir_all(command.record()).unwrap();
    assert!(command.install().is_err());
    assert!(!command.copy.exists());
    assert!(command.record().is_dir());
    assert!(memory.value.lock().unwrap().is_none());
    assert_eq!(*memory.writes.lock().unwrap(), 0);

    fs::remove_dir(command.record()).unwrap();
    assert!(installed(&command.install()));
    command.shells.remove(&command.copy).unwrap();
    *helper.lock().unwrap() = Some("build two");
    *memory.unwritable.lock().unwrap() = true;
    assert!(command.install().is_err());
    assert_eq!(fs::read_to_string(&command.copy).unwrap(), "build one");
    assert_eq!(
        fs::read_to_string(command.record()).unwrap(),
        digest_hex(b"build one")
    );
}

#[cfg(windows)]
#[test]
fn remove_keeps_the_record_when_a_running_copy_stays_behind() {
    let folder = tempfile::tempdir().unwrap();
    let memory = Arc::new(Memory::default());
    let source = folder.path().join("helper.exe");
    fs::copy(std::env::var_os("ComSpec").unwrap(), &source).unwrap();
    let helper_path = source.clone();
    let command = CommandLine {
        copy: folder.path().join("data").join("bin").join(NAME),
        helper: Arc::new(move || Some(helper_path.clone())),
        shells: Box::new(UserPath(Arc::clone(&memory))),
        changing: Mutex::default(),
    };
    assert!(installed(&command.install()));
    let mut running = std::process::Command::new(&command.copy)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let removed = command.remove();
    let stayed = command.copy.exists() && command.record().exists() && command.is_ours();
    fs::write(&source, "build two").unwrap();
    let reinstalled = command.install();
    running.kill().unwrap();
    running.wait().unwrap();
    assert!(!installed(&removed));
    assert!(stayed);
    assert!(installed(&reinstalled));
    assert_eq!(fs::read_to_string(&command.copy).unwrap(), "build two");
}

#[cfg(windows)]
#[test]
fn a_running_command_is_moved_aside_for_the_new_one() {
    let folder = tempfile::tempdir().unwrap();
    let source = folder.path().join("source");
    let target = folder.path().join("bin").join(NAME);
    fs::create_dir_all(target.parent().unwrap()).unwrap();
    // Windows holds a running program's file: it can be moved, not overwritten.
    fs::copy(std::env::var_os("ComSpec").unwrap(), &target).unwrap();
    let mut running = std::process::Command::new(&target)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    fs::write(&source, "new").unwrap();
    let replaced = replace(&source, &target);
    running.kill().unwrap();
    running.wait().unwrap();
    replaced.unwrap();
    assert_eq!(fs::read_to_string(&target).unwrap(), "new");
    // What was moved aside goes with the next replacement.
    fs::write(&source, "newer").unwrap();
    replace(&source, &target).unwrap();
    assert_eq!(fs::read_dir(target.parent().unwrap()).unwrap().count(), 1);
}
