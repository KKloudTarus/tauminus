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

/// The record of a copy holding `content`, with nothing else in it.
fn record_of(content: &[u8]) -> String {
    format!("{}\ntauminus command", digest_hex(content))
}

/// And the `Path` entry Install added for `command`.
fn record_in_path(content: &[u8], command: &CommandLine) -> String {
    let bin = command.copy.parent().unwrap().to_str().unwrap();
    format!("{}\npath {bin}", record_of(content))
}

/// And that Install made the user's `Path` value, which had none.
fn record_made(content: &[u8], command: &CommandLine) -> String {
    format!("{}\nmade path", record_in_path(content, command))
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
        record_made(b"build one", &command)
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
    // There was no value before Install.
    assert_eq!(memory.value.lock().unwrap().clone(), None);
}

#[cfg(unix)]
#[test]
fn reinstall_restores_execute_permission_even_for_the_same_build() {
    use std::os::unix::fs::PermissionsExt as _;

    let setup = setup();
    let command = &setup.command;
    assert!(installed(&command.install()));
    fs::set_permissions(&command.copy, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(installed(&command.install()));
    assert_eq!(
        fs::metadata(&command.copy).unwrap().permissions().mode() & 0o777,
        0o700
    );
}

#[test]
fn a_rollback_never_writes_into_the_copy_that_is_there() {
    use std::io::Read as _;

    let setup = setup();
    let command = &setup.command;
    assert!(installed(&command.install()));
    let (_, record) = command.owned().unwrap();
    let mut current = fs::File::open(&command.copy).unwrap();
    command.restore_owned(b"the build before", &record);
    // Written in place, a failure halfway would leave a broken copy.
    let mut held = String::new();
    current.read_to_string(&mut held).unwrap();
    assert_eq!(held, "build one");
    drop(current);
    assert_eq!(fs::read(&command.copy).unwrap(), b"the build before");
    let (_, record) = command.owned().unwrap();
    assert_eq!(record.copy, digest_hex(b"the build before"));
    assert!(installed(&command.install()));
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
        record_made(b"build two", &command)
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
    let bin = command.copy.parent().unwrap().to_str().unwrap();
    command
        .shells
        .remove(&command.copy, Some(bin), false)
        .unwrap();
    assert!(!installed(&command.view()));
    assert!(command.is_ours());

    *helper.lock().unwrap() = Some("build two");
    command.refresh().unwrap();
    assert_eq!(fs::read_to_string(&command.copy).unwrap(), "build one");

    assert!(installed(&command.install()));
    assert_eq!(fs::read_to_string(&command.copy).unwrap(), "build two");
    assert_eq!(
        fs::read_to_string(command.record()).unwrap(),
        record_in_path(b"build two", &command)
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
    let bin = command.copy.parent().unwrap().to_str().unwrap();
    assert_eq!(path_text(&memory), bin);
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
    let bin = command.copy.parent().unwrap().to_str().unwrap();
    command
        .shells
        .remove(&command.copy, Some(bin), false)
        .unwrap();
    *helper.lock().unwrap() = Some("build two");
    *memory.unwritable.lock().unwrap() = true;
    assert!(command.install().is_err());
    assert_eq!(fs::read_to_string(&command.copy).unwrap(), "build one");
    assert_eq!(
        fs::read_to_string(command.record()).unwrap(),
        record_made(b"build one", &command)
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
fn a_running_command_is_moved_aside_and_that_file_alone_goes_later() {
    let folder = tempfile::tempdir().unwrap();
    let source = folder.path().join("helper.exe");
    fs::copy(std::env::var_os("ComSpec").unwrap(), &source).unwrap();
    let old = digest_hex(&fs::read(&source).unwrap());
    let helper_path = source.clone();
    let command = CommandLine {
        copy: folder.path().join("data").join("bin").join(NAME),
        helper: Arc::new(move || Some(helper_path.clone())),
        shells: Box::new(UserPath(Arc::new(Memory::default()))),
        changing: Mutex::default(),
    };
    command.install().unwrap();
    let bin = command.copy.parent().unwrap();
    fs::write(bin.join("tauminus.old-my-backup"), "mine").unwrap();
    // Windows holds a running program's file: it can be moved, not overwritten.
    let mut running = std::process::Command::new(&command.copy)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    fs::write(&source, "new").unwrap();
    let refreshed = command.refresh();
    let record = fs::read_to_string(command.record()).unwrap();
    let moved = record
        .lines()
        .find_map(|line| line.strip_prefix(&format!("old {old} ")))
        .map(|name| bin.join(name));
    let kept = moved.as_deref().is_some_and(Path::exists);
    running.kill().unwrap();
    running.wait().unwrap();
    refreshed.unwrap();
    assert!(kept, "{record}");
    assert_eq!(fs::read_to_string(&command.copy).unwrap(), "new");
    // What was moved aside goes with the next replacement, and only that.
    fs::write(&source, "newer").unwrap();
    command.refresh().unwrap();
    let mut names: Vec<_> = fs::read_dir(bin)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort_unstable();
    let ours = [NAME.to_owned(), format!("{NAME}.sha256")];
    assert_eq!(
        names,
        [&ours[..], &["tauminus.old-my-backup".into()]].concat()
    );
    assert_eq!(
        fs::read_to_string(command.record()).unwrap(),
        record_made(b"newer", &command)
    );
}

#[test]
fn a_moved_aside_copy_that_changed_since_stays() {
    let Setup {
        folder: _folder,
        command,
        ..
    } = setup();
    command.install().unwrap();
    let changed = command.copy.with_file_name("tauminus.old-changed");
    fs::write(&changed, "mine now").unwrap();
    let record = format!(
        "{}\nold {} tauminus.old-changed",
        record_of(b"build one"),
        digest_hex(b"what was moved")
    );
    fs::write(command.record(), record).unwrap();
    command.remove().unwrap();
    assert_eq!(fs::read_to_string(&changed).unwrap(), "mine now");
    assert!(!command.copy.exists() && !command.record().exists());
}

#[test]
fn a_bare_digest_of_an_earlier_build_counts_only_beside_its_copy() {
    let Setup {
        folder: _folder,
        command,
        helper,
        ..
    } = setup();
    command.install().unwrap();
    fs::write(command.record(), digest_hex(b"build one")).unwrap();
    *helper.lock().unwrap() = Some("build two");
    command.refresh().unwrap();
    assert_eq!(fs::read_to_string(&command.copy).unwrap(), "build two");
    fs::write(command.record(), digest_hex(b"build two")).unwrap();
    fs::remove_file(&command.copy).unwrap();
    assert!(command.install().unwrap_err().contains("not Tauminus's"));
    command.remove().unwrap();
    assert_eq!(
        fs::read_to_string(command.record()).unwrap(),
        digest_hex(b"build two")
    );
}

fn path_text(memory: &Memory) -> String {
    let value = memory.value.lock().unwrap().clone().unwrap();
    String::from_utf16(&value.units).unwrap()
}

fn set_path(memory: &Memory, text: &str) {
    *memory.value.lock().unwrap() = Some(Stored {
        expand: false,
        units: text.encode_utf16().collect(),
    });
}

#[test]
fn a_users_files_beside_the_command_survive_install_refresh_and_remove() {
    let Setup {
        folder: _folder,
        command,
        helper,
        ..
    } = setup();
    let bin = command.copy.parent().unwrap();
    fs::create_dir_all(bin).unwrap();
    let files = ["tauminus.old-my-backup", "tauminus.new"].map(|name| bin.join(name));
    for file in &files {
        fs::write(file, "mine").unwrap();
    }
    let kept = |after: &str| {
        for file in &files {
            let now = fs::read_to_string(file).ok();
            assert_eq!(now.as_deref(), Some("mine"), "{file:?} after {after}");
        }
    };
    assert!(installed(&command.install()));
    kept("install");
    *helper.lock().unwrap() = Some("build two");
    command.refresh().unwrap();
    assert_eq!(fs::read_to_string(&command.copy).unwrap(), "build two");
    kept("refresh");
    assert!(!installed(&command.remove()));
    kept("remove");
}

#[test]
fn a_record_tauminus_did_not_write_is_refused_and_stays() {
    // Words, and what looks like a digest of a copy that is not there.
    for theirs in ["someone's checksum", &digest_hex(b"other")] {
        let Setup {
            folder: _folder,
            command,
            memory,
            ..
        } = setup();
        fs::create_dir_all(command.copy.parent().unwrap()).unwrap();
        fs::write(command.record(), theirs).unwrap();
        let kept = || fs::read_to_string(command.record()).ok();
        let why = command.install().unwrap_err();
        assert!(
            why.contains(".sha256") && why.contains("not Tauminus's"),
            "{why}"
        );
        assert!(!command.copy.exists());
        assert_eq!(*memory.writes.lock().unwrap(), 0);
        assert_eq!(kept().as_deref(), Some(theirs));
        command.refresh().unwrap();
        command.remove().unwrap();
        assert_eq!(kept().as_deref(), Some(theirs));
    }
}

#[test]
fn remove_leaves_an_entry_install_did_not_add_and_says_so() {
    let Setup {
        folder: _folder,
        command,
        memory,
        ..
    } = setup();
    let bin = command.copy.parent().unwrap().to_str().unwrap().to_owned();
    let before = format!("A;{bin};B");
    set_path(&memory, &before);
    assert!(installed(&command.install()));
    let view = command.remove().unwrap();
    assert_eq!(path_text(&memory), before);
    assert_eq!(*memory.writes.lock().unwrap(), 0);
    assert!(!view.installed);
    assert!(view.warning.unwrap().contains(&bin));
}

#[test]
fn remove_takes_only_the_entry_install_added() {
    let Setup {
        folder: _folder,
        command,
        helper,
        memory,
    } = setup();
    let bin = command.copy.parent().unwrap().to_str().unwrap().to_owned();
    set_path(&memory, "A;B");
    command.install().unwrap();
    // Neither an update nor a second Install forgets which entry it was.
    *helper.lock().unwrap() = Some("build two");
    command.refresh().unwrap();
    command.install().unwrap();
    // The user names the folder too, spelled another way.
    let theirs = format!(r"{}\", bin.to_uppercase());
    set_path(&memory, &format!("{theirs};{}", path_text(&memory)));
    let view = command.remove().unwrap();
    assert_eq!(path_text(&memory), format!("{theirs};A;B"));
    assert!(view.warning.is_some());
}

#[test]
fn a_record_that_names_a_file_elsewhere_removes_nothing() {
    let Setup {
        folder, command, ..
    } = setup();
    command.install().unwrap();
    let theirs = folder.path().join("data").join("theirs");
    fs::write(&theirs, "mine").unwrap();
    let record = format!(
        "{}\nold {} tauminus.old-/../../theirs",
        record_of(b"build one"),
        digest_hex(b"mine")
    );
    fs::write(command.record(), &record).unwrap();
    command.remove().unwrap();
    assert_eq!(fs::read_to_string(&theirs).unwrap(), "mine");
    assert_eq!(fs::read_to_string(command.record()).unwrap(), record);
}

#[test]
fn a_path_value_install_made_goes_with_remove_and_an_empty_one_stays() {
    // None at first: Install makes the value, and Remove takes it away.
    let Setup {
        folder: _folder,
        command,
        helper,
        memory,
    } = setup();
    assert!(installed(&command.install()));
    *helper.lock().unwrap() = Some("build two");
    command.refresh().unwrap();
    assert!(installed(&command.install()));
    assert!(!installed(&command.remove()));
    assert_eq!(memory.value.lock().unwrap().clone(), None);
    // An empty value was the user's, and stays.
    let Setup {
        folder: _folder,
        command,
        memory,
        ..
    } = setup();
    set_path(&memory, "");
    command.install().unwrap();
    command.remove().unwrap();
    assert_eq!(
        memory.value.lock().unwrap().clone().map(|v| v.units),
        Some(Vec::new())
    );
    // What the user added to the value meanwhile keeps it.
    let Setup {
        folder: _folder,
        command,
        memory,
        ..
    } = setup();
    command.install().unwrap();
    set_path(&memory, &format!("{};C:\\mine", path_text(&memory)));
    command.remove().unwrap();
    assert_eq!(path_text(&memory), "C:\\mine");
}

#[test]
fn a_record_is_replaced_whole_and_never_written_in_place() {
    let Setup {
        folder: _folder,
        command,
        helper,
        ..
    } = setup();
    command.install().unwrap();
    let before = fs::read_to_string(command.record()).unwrap();
    // A second name of the record's file sees a write in place.
    let other = command.copy.with_file_name("record-link");
    fs::hard_link(command.record(), &other).unwrap();
    *helper.lock().unwrap() = Some("build two");
    command.refresh().unwrap();
    assert_eq!(fs::read_to_string(&other).unwrap(), before);
    assert_eq!(
        fs::read_to_string(command.record()).unwrap(),
        record_made(b"build two", &command)
    );
    let mut names: Vec<_> = fs::read_dir(command.copy.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["record-link", NAME, &format!("{NAME}.sha256")]);
}

#[test]
fn a_status_read_waits_for_a_change_in_progress() {
    let Setup {
        folder: _folder,
        command,
        ..
    } = setup();
    let command = Arc::new(command);
    let changing = command.changing.lock().unwrap();
    let (done, read) = std::sync::mpsc::channel();
    let reader = Arc::clone(&command);
    let thread = std::thread::spawn(move || {
        let _ = done.send(reader.status());
    });
    let wait = std::time::Duration::from_millis(300);
    assert!(read.recv_timeout(wait).is_err());
    drop(changing);
    let status = read.recv_timeout(std::time::Duration::from_secs(10));
    assert!(!status.unwrap().unwrap().installed);
    thread.join().unwrap();
}

/// The link in a home folder of the test's own.
#[cfg(unix)]
#[test]
fn remove_leaves_a_link_the_user_made_to_the_same_place() {
    let Setup {
        folder,
        mut command,
        ..
    } = setup();
    let home = folder.path().join("home");
    command.shells = Box::new(unix::LocalBin::new(&home, None));
    let link = home.join(".local/bin").join(NAME);
    // Install's own link goes, also after a second Install.
    assert!(installed(&command.install()));
    assert!(installed(&command.install()));
    assert_eq!(fs::read_link(&link).unwrap(), command.copy);
    assert_eq!(command.remove().unwrap().warning, None);
    assert!(fs::symlink_metadata(&link).is_err());
    // The user's, made before Install, stays, and Remove says so.
    std::os::unix::fs::symlink(&command.copy, &link).unwrap();
    assert!(installed(&command.install()));
    let warning = command.remove().unwrap().warning.unwrap();
    assert!(warning.contains(link.to_str().unwrap()), "{warning}");
    assert_eq!(fs::read_link(&link).unwrap(), command.copy);
    assert!(!command.copy.exists());
}

#[cfg(unix)]
#[test]
fn remove_leaves_a_link_the_user_made_in_place_of_installs() {
    let Setup {
        folder,
        mut command,
        ..
    } = setup();
    let home = folder.path().join("home");
    command.shells = Box::new(unix::LocalBin::new(&home, None));
    let link = home.join(".local/bin").join(NAME);
    command.install().unwrap();
    fs::remove_file(&link).unwrap();
    // File times move in ticks of some milliseconds.
    #[expect(clippy::disallowed_methods, reason = "a test with no async runtime")]
    std::thread::sleep(std::time::Duration::from_millis(50));
    std::os::unix::fs::symlink(&command.copy, &link).unwrap();
    assert!(command.remove().unwrap().warning.is_some());
    assert_eq!(fs::read_link(&link).unwrap(), command.copy);
}

#[cfg(unix)]
#[test]
fn a_home_folder_with_a_line_break_is_no_obstacle() {
    let Setup {
        folder,
        mut command,
        ..
    } = setup();
    let home = folder.path().join("alice\nprofile");
    command.shells = Box::new(unix::LocalBin::new(&home, None));
    assert!(installed(&command.install()));
    assert!(installed(&command.install()));
    assert_eq!(command.remove().unwrap().warning, None);
    assert!(fs::symlink_metadata(home.join(".local/bin").join(NAME)).is_err());
    assert!(!command.copy.exists() && !command.record().exists());
}
