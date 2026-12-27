// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Against this machine's own processes and kqueues.

use std::io::Write as _;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use super::*;

fn sleeper() -> Child {
    Command::new("/bin/sleep")
        .arg("30")
        .stdin(Stdio::null())
        .spawn()
        .expect("sleep runs")
}

/// A copy of bash at `program`, once it runs its script: macOS ends a
/// program whose file is deleted while it is still starting. It ends when
/// its input does.
fn started(program: &Path, script: &str) -> Child {
    let mut child = Command::new(program)
        .args(["-c", script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    told(&mut child);
    child
}

/// Waits for a line from `child`.
fn told(child: &mut Child) {
    let mut byte = [0];
    let output = child.stdout.as_mut().unwrap();
    std::io::Read::read_exact(output, &mut byte).unwrap();
}

/// Says that it runs, then waits.
const WAITING: &str = "echo; read -r x";

fn identity_of(child: &Child) -> ProcessIdentity {
    let stat = read_stat(child.id()).expect("the child is readable");
    ProcessIdentity::new(child.id(), stat.start)
}

/// Waits up to two seconds for `done` to hold.
fn eventually(done: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if done() {
            return true;
        }
        pause(Duration::from_millis(5));
    }
    done()
}

#[expect(clippy::disallowed_methods, reason = "a test thread waits")]
fn pause(time: Duration) {
    std::thread::sleep(time);
}

fn counted(fired: &Arc<AtomicUsize>) -> ExitCallback {
    let count = Arc::clone(fired);
    Box::new(move |end| {
        assert_eq!(end, WaitEnd::Exited);
        count.fetch_add(1, Ordering::SeqCst);
    })
}

fn end(child: &mut Child) {
    child.kill().unwrap();
    child.wait().unwrap();
}

#[test]
fn a_process_reads_its_stat_executable_and_arguments() {
    let system = Libproc::default();
    let mut child = sleeper();
    let stat = system.stat(child.id()).unwrap();
    assert_eq!(stat.pid, child.id());
    assert_eq!(stat.parent, std::process::id());
    let record = read_record(child.id()).unwrap();
    assert!(short_name(&record).unwrap().starts_with(b"sleep\0"));
    assert_eq!(system.executable(child.id()).unwrap(), "/bin/sleep");
    assert_eq!(system.arguments(child.id()).unwrap(), ["/bin/sleep", "30"]);
    assert!(!system.starts_in_order(), "the clock can be set back");
    let listed = system.processes().unwrap();
    assert!(listed.contains(&stat), "{stat:?}");
    end(&mut child);
    assert_eq!(system.stat(child.id()), Err(Refused::Gone));
    assert_eq!(system.executable(child.id()), Err(Refused::Gone));
    assert_eq!(system.arguments(child.id()), Err(Refused::Gone));
}

/// The record's offsets, against what libproc says of the same processes.
#[test]
fn a_record_has_the_fields_libproc_reports() {
    use portable_pty::{CommandBuilder, PtySize, native_pty_system};

    let mut child = sleeper();
    // One in front of a terminal of its own: this test may have none.
    let pair = native_pty_system().openpty(PtySize::default()).unwrap();
    let mut command = CommandBuilder::new("/bin/sleep");
    command.arg("30");
    let mut shown = pair.slave.spawn_command(command).unwrap();
    let front = shown.process_id().unwrap();
    let stat = read_stat(front).unwrap();
    assert_ne!(stat.tty, 0);
    assert_eq!(stat.foreground.cast_unsigned(), front);
    for pid in [std::process::id(), child.id(), front] {
        let stat = read_stat(pid).unwrap();
        let (group, foreground, tty, started) = macos::facts(pid.cast_signed()).unwrap();
        assert_eq!(stat.group.cast_unsigned(), group);
        assert_eq!(stat.start, started.0 * 1_000_000 + started.1);
        if stat.tty == 0 {
            assert_eq!(tty, u32::MAX);
        } else {
            assert_eq!(stat.tty.cast_unsigned(), tty);
            assert_eq!(stat.foreground.cast_unsigned(), foreground);
        }
    }
    end(&mut child);
    shown.kill().unwrap();
    // It ends only once nobody holds its terminal.
    drop(pair);
    shown.wait().unwrap();
}

#[test]
fn malformed_records_and_zombies_are_no_process() {
    let good =
        macos::process_records(&[libc::KERN_PROC_PID, std::process::id().cast_signed()]).unwrap();
    assert_eq!(good.len(), RECORD);
    assert!(parse(&good).is_ok());
    // Cut short it says nothing; no record or a zombie's is an end.
    assert_eq!(parse(&good[..RECORD - 1]), Err(Refused::Failed));
    assert_eq!(parse(&[]), Err(Refused::Gone));
    let mut zombie = good.clone();
    zombie[STATE] = u8::try_from(libc::SZOMB).unwrap();
    assert_eq!(parse(&zombie), Err(Refused::Gone));
    let mut stopped = good;
    stopped[STATE] = u8::try_from(libc::SSTOP).unwrap();
    assert!(parse(&stopped).unwrap().stopped);
}

/// The system may refuse a live process's session. That is no exit: only its
/// record can say so.
#[test]
fn a_refused_session_is_not_an_end() {
    use portable_pty::{CommandBuilder, PtySize, native_pty_system};

    let pair = native_pty_system().openpty(PtySize::default()).unwrap();
    let mut command = CommandBuilder::new("/bin/sleep");
    command.arg("30");
    let mut shown = pair.slave.spawn_command(command).unwrap();
    let pid = shown.process_id().unwrap();
    let stat = read_stat(pid).unwrap();
    assert_eq!(stat.session, pid.cast_signed(), "it leads its own");
    for error in [Errno::ESRCH, Errno::EINVAL, Errno::EPERM] {
        assert_eq!(read_stat_with(pid, |_| Err(error)), Err(Refused::Failed));
        // In a pass it stays, with no session told.
        let listed = with_session(stat, |_| Err(error));
        assert_eq!(listed.session, NO_SESSION);
        assert_eq!((listed.pid, listed.start), (stat.pid, stat.start));
    }
    // It ends while its session is asked for.
    let mut pair = Some(pair);
    let ended = read_stat_with(pid, |_| {
        shown.kill().unwrap();
        pair.take();
        shown.wait().unwrap();
        Err(Errno::ESRCH)
    });
    assert_eq!(ended, Err(Refused::Gone));
}

/// launchd is root's: listed, as a `sudo` in a job must be, and its
/// arguments refused rather than missing.
#[test]
fn another_users_process_is_listed_and_its_arguments_are_denied() {
    let system = Libproc::default();
    assert!(system.processes().unwrap().iter().any(|p| p.pid == 1));
    assert_eq!(system.executable(1).unwrap(), "/sbin/launchd");
    if macos::readable(1) == Err(Errno::EPERM) {
        assert_eq!(system.arguments(1), Err(Refused::Denied));
    }
}

#[test]
fn a_program_whose_file_is_gone_keeps_the_path_it_had() {
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("agent");
    crate::foreground::native_tests::copy_program("/bin/bash", &program);
    let mut child = started(&program, WAITING);
    let system = Libproc::default();
    let path = system.executable(child.id()).unwrap();
    assert!(path.ends_with("/agent"), "{path}");
    fs::remove_file(&program).unwrap();
    assert_eq!(system.executable(child.id()).unwrap(), path);
    // Never read before its file went: unknown, and not taken for an exit.
    assert_eq!(
        Libproc::default().executable(child.id()),
        Err(Refused::Failed)
    );
    end(&mut child);
    system.processes().unwrap();
    assert!(system.paths.lock().unwrap().is_empty());
}

/// A program started between the reads of the old one's name and path: its own
/// path is not taken for the old program's, nor the other way round.
#[test]
fn an_exec_between_the_two_reads_is_no_answer() {
    let mut child = started(
        Path::new("/bin/bash"),
        "echo up; read line; exec /bin/sleep 30",
    );
    let pid = child.id();
    let system = Libproc::default();
    let raced = system.executable_with(pid, |raw| {
        let before = macos::executable(raw);
        std::io::Write::write_all(child.stdin.as_mut().unwrap(), b"go\n").unwrap();
        assert!(eventually(
            || macos::executable(raw).as_deref() == Ok("/bin/sleep")
        ));
        before
    });
    assert_eq!(raced, Err(Refused::Failed));
    assert!(system.paths.lock().unwrap().is_empty());
    assert_eq!(system.executable(pid).unwrap(), "/bin/sleep");
    end(&mut child);
}

/// npm renames a package's folder, then deletes it or, when the update
/// fails, puts it back, while its program runs.
#[test]
fn a_program_npm_retires_keeps_the_path_it_had() {
    let dir = tempfile::tempdir().unwrap();
    let (package, retired) = (dir.path().join("agent"), dir.path().join(".agent-Ab3dE9xY"));
    fs::create_dir(&package).unwrap();
    crate::foreground::native_tests::copy_program("/bin/bash", &package.join("run"));
    let mut child = started(&package.join("run"), WAITING);
    let system = Libproc::default();
    let path = system.executable(child.id()).unwrap();
    assert!(path.ends_with("/agent/run"), "{path}");
    fs::rename(&package, &retired).unwrap();
    assert_eq!(system.executable(child.id()).unwrap(), path);
    // First read while renamed: the restored name replaces that one.
    let late = Libproc::default();
    assert_ne!(late.executable(child.id()).unwrap(), path);
    fs::rename(&retired, &package).unwrap();
    assert_eq!(late.executable(child.id()).unwrap(), path);
    fs::rename(&package, &retired).unwrap();
    assert_eq!(system.executable(child.id()).unwrap(), path);
    fs::remove_dir_all(&retired).unwrap();
    assert_eq!(system.executable(child.id()).unwrap(), path);
    end(&mut child);
}

/// The file at the program's path was replaced, and the program ran it: a
/// later rename is of the new file.
#[test]
fn a_program_that_runs_its_own_update_is_still_known_when_retired() {
    let dir = tempfile::tempdir().unwrap();
    let (package, retired) = (dir.path().join("agent"), dir.path().join(".agent-Ab3dE9xY"));
    let (program, update) = (package.join("run"), package.join("update"));
    fs::create_dir(&package).unwrap();
    crate::foreground::native_tests::copy_program("/bin/bash", &program);
    crate::foreground::native_tests::copy_program("/bin/bash", &update);
    let then = format!(
        "echo; read -r go; exec '{}' -c '{WAITING}'",
        program.display()
    );
    let mut child = started(&program, &then);
    let system = Libproc::default();
    let path = system.executable(child.id()).unwrap();
    fs::rename(&update, &program).unwrap();
    std::io::Write::write_all(child.stdin.as_mut().unwrap(), b"\n").unwrap();
    told(&mut child);
    assert_eq!(system.executable(child.id()).unwrap(), path);
    fs::rename(&package, &retired).unwrap();
    assert_eq!(system.executable(child.id()).unwrap(), path);
    end(&mut child);
}

#[test]
fn an_image_is_the_same_only_with_a_known_and_equal_start() {
    let image = |name: u8, started_by: Option<&str>| Image {
        name: [name; NAME_LEN],
        started_by: started_by.map(|path| path.as_bytes().to_vec()),
    };
    let had = image(1, Some("/a/codex"));
    assert!(image(1, Some("/a/codex")).is_still(&had));
    assert!(!image(1, Some("/b/codex")).is_still(&had));
    assert!(!image(2, Some("/a/codex")).is_still(&had));
    assert!(!image(1, None).is_still(&had));
    assert!(!image(1, None).is_still(&image(1, None)));
}

#[test]
fn only_npms_name_for_a_retired_folder_is_one() {
    assert!(retired(
        "/lib/node_modules/@a/.claude-code-Ab3dE9xY/bin/claude.exe"
    ));
    for path in [
        "/Users/me/.local/share/claude/versions/2.1.358",
        "/Users/me/.oh-my-zsh/run",
        "/lib/claude-code-Ab3dE9xY/run",
        "/lib/.-Ab3dE9xY/run",
        "",
    ] {
        assert!(!retired(path), "{path}");
    }
}

/// After `exec` a process is what it runs now, never what it ran before,
/// also when the new program's file is already gone and has the same name.
#[test]
fn a_program_run_by_exec_replaces_the_path() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("agent");
    crate::foreground::native_tests::copy_program("/bin/bash", &first);
    fs::create_dir(dir.path().join("other")).unwrap();
    for (name, gone) in [("second", false), ("second", true), ("other/agent", true)] {
        let second = dir.path().join(name);
        crate::foreground::native_tests::copy_program("/bin/bash", &second);
        let then = format!(
            "echo; read -r go; exec '{}' -c '{WAITING}'",
            second.display()
        );
        let system = Libproc::default();
        let mut child = started(&first, &then);
        let path = system.executable(child.id()).unwrap();
        assert!(path.ends_with("/agent"), "{path}");
        std::io::Write::write_all(child.stdin.as_mut().unwrap(), b"\n").unwrap();
        told(&mut child);
        if gone {
            fs::remove_file(&second).unwrap();
            assert_eq!(
                system.executable(child.id()),
                Err(Refused::Failed),
                "{name}"
            );
        } else {
            assert!(system.executable(child.id()).unwrap().ends_with(name));
        }
        end(&mut child);
    }
}

#[test]
fn the_open_files_of_a_process_are_listed_by_path() {
    let dir = tempfile::tempdir().unwrap();
    let real = fs::canonicalize(dir.path()).unwrap();
    let store = real.join("agent.db");
    // Through a link, as `/tmp` is one.
    std::os::unix::fs::symlink(&real, real.join("link")).unwrap();
    let script = format!(
        "exec 7>'{}' 8</dev/null; {WAITING}; exec 7>&-; {WAITING}",
        real.join("link/agent.db").display()
    );
    let mut child = started(Path::new("/bin/bash"), &script);
    let system = Libproc::default();
    let store = store.display().to_string();
    let open = system.open_files(child.id()).unwrap();
    assert!(open.contains(&store), "{open:?}");
    // The pipes have no path.
    assert_eq!(open.iter().filter(|p| !p.starts_with('/')).count(), 0);
    writeln!(child.stdin.as_mut().unwrap()).unwrap();
    told(&mut child);
    let open = system.open_files(child.id()).unwrap();
    assert!(!open.contains(&store), "closed again: {open:?}");
    let pid = child.id();
    end(&mut child);
    assert_eq!(system.open_files(pid), Err(Refused::Gone));
    // Another user's process.
    assert_eq!(system.open_files(1), Err(Refused::Denied));
}

/// Of a process with very many files open, the first ones are listed.
#[test]
fn only_the_lowest_descriptors_are_listed() {
    let dir = tempfile::tempdir().unwrap();
    let dir = fs::canonicalize(dir.path()).unwrap();
    let script = format!(
        "ulimit -n 1024; exec 9>'{0}/first'; i=20; \
         while [ $i -lt 320 ]; do eval \"exec $i</dev/null\"; i=$((i+1)); done; \
         exec 330>'{0}/last'; {WAITING}",
        dir.display()
    );
    let mut child = started(Path::new("/bin/bash"), &script);
    let open = Libproc::default().open_files(child.id()).unwrap();
    let listed = |name: &str| open.contains(&dir.join(name).display().to_string());
    assert!(listed("first"), "{open:?}");
    assert!(!listed("last"), "{} files", open.len());
    end(&mut child);
}

#[test]
fn a_relative_script_resolves_from_the_process_folder() {
    let dir = tempfile::tempdir().unwrap();
    let real = fs::canonicalize(dir.path()).unwrap();
    fs::write(real.join("cli.js"), "").unwrap();
    std::os::unix::fs::symlink("cli.js", real.join("agent")).unwrap();
    let mut child = Command::new("sleep")
        .arg("30")
        .current_dir(&real)
        .spawn()
        .unwrap();
    let system = Libproc::default();
    let script = real.join("cli.js").display().to_string();
    assert_eq!(
        system.resolve(child.id(), "agent").as_deref(),
        Some(script.as_str())
    );
    assert_eq!(system.resolve(child.id(), "missing"), None);
    end(&mut child);
    assert_eq!(system.resolve(child.id(), "agent"), None);
}

#[test]
fn arguments_split_on_nul_and_keep_empty_ones() {
    assert_eq!(split(b"claude\0--resume\0"), ["claude", "--resume"]);
    assert_eq!(split(b"a\0\0b\0"), ["a", "", "b"]);
    assert_eq!(split(b""), Vec::<String>::new());
}

#[test]
fn the_exit_wait_fires_once_when_the_process_ends() {
    let mut child = sleeper();
    let fired = Arc::new(AtomicUsize::new(0));
    let watch = Libproc::default()
        .watch(identity_of(&child), counted(&fired))
        .unwrap();
    assert_eq!(fired.load(Ordering::SeqCst), 0);
    // Not reaped yet: the exit counts, not the reaping.
    child.kill().unwrap();
    assert!(eventually(|| fired.load(Ordering::SeqCst) == 1));
    child.wait().unwrap();
    drop(watch);
    assert_eq!(fired.load(Ordering::SeqCst), 1);
}

#[test]
fn a_wait_dropped_before_the_exit_never_fires() {
    let mut child = sleeper();
    let fired = Arc::new(AtomicUsize::new(0));
    let watch = Libproc::default()
        .watch(identity_of(&child), counted(&fired))
        .unwrap();
    drop(watch);
    end(&mut child);
    assert!(!eventually(|| fired.load(Ordering::SeqCst) != 0));
}

/// The callback takes a while, so a drop that did not wait for it would
/// return with it still running.
#[test]
fn no_callback_runs_once_a_racing_drop_returns() {
    let running = Arc::new(AtomicUsize::new(0));
    let fired = Arc::new(AtomicUsize::new(0));
    for turn in 0..40 {
        let mut child = sleeper();
        let (now, count) = (Arc::clone(&running), Arc::clone(&fired));
        let slow = Box::new(move |_| {
            now.fetch_add(1, Ordering::SeqCst);
            count.fetch_add(1, Ordering::SeqCst);
            pause(Duration::from_millis(5));
            now.fetch_sub(1, Ordering::SeqCst);
        });
        let watch = Libproc::default().watch(identity_of(&child), slow).unwrap();
        let before = fired.load(Ordering::SeqCst);
        child.kill().unwrap();
        // Some drops come before the exit is told, some during the callback.
        pause(Duration::from_micros(100 * (turn % 10)));
        drop(watch);
        assert_eq!(running.load(Ordering::SeqCst), 0);
        let after = fired.load(Ordering::SeqCst);
        assert!(after - before <= 1);
        child.wait().unwrap();
        assert_eq!(fired.load(Ordering::SeqCst), after);
    }
}

/// A drop whose cancel fails cannot join the thread, and still silences it.
#[test]
fn a_drop_that_cannot_cancel_leaves_nothing_to_call() {
    let mut child = sleeper();
    let fired = Arc::new(AtomicUsize::new(0));
    let watch = KqueueWatch::start(identity_of(&child), counted(&fired)).unwrap();
    let remove = KEvent::new(
        CANCEL,
        EventFilter::EVFILT_USER,
        EventFlag::EV_DELETE,
        FilterFlag::empty(),
        0,
        0,
    );
    watch.queue.kevent(&[remove], &mut [], None).unwrap();
    drop(watch);
    end(&mut child);
    assert!(!eventually(|| fired.load(Ordering::SeqCst) != 0));
}

/// A wait whose events are lost says so: the process may live on.
#[test]
fn a_wait_that_breaks_is_told_apart_from_an_exit() {
    use std::os::fd::{AsFd as _, AsRawFd as _};

    let queue = Kqueue::new().unwrap();
    let null = fs::File::open("/dev/null").unwrap();
    // Its descriptor no longer names a kqueue.
    nix::unistd::dup2(null.as_raw_fd(), queue.as_fd().as_raw_fd()).unwrap();
    let ends = Arc::new(Mutex::new(Vec::new()));
    let told = Arc::clone(&ends);
    let exited: Callback = Arc::new(Mutex::new(Some(Box::new(move |end| {
        told.lock().unwrap().push(end);
    }))));
    wait(&queue, &exited);
    assert_eq!(*ends.lock().unwrap(), [WaitEnd::Lost]);
    // Dropped first, it says nothing.
    *exited.lock().unwrap() = None;
    wait(&queue, &exited);
    assert_eq!(ends.lock().unwrap().len(), 1);
}

#[test]
fn a_gone_reused_or_zombie_process_cannot_be_watched() {
    let system = Libproc::default();
    let mut child = sleeper();
    let identity = identity_of(&child);
    let gone = |identity| {
        matches!(
            system.watch(identity, Box::new(|_| {})),
            Err(ExitWatchError::Gone)
        )
    };
    assert!(gone(ProcessIdentity::new(
        identity.pid(),
        identity.started() + 1
    )));
    child.kill().unwrap();
    assert!(eventually(|| read_stat(child.id()) == Err(Refused::Gone)));
    assert!(gone(identity), "a zombie");
    child.wait().unwrap();
    assert!(gone(identity), "reaped");
}
