// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Against this machine's `/proc` and pidfds.

use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use super::*;

fn sleeper() -> Child {
    Command::new("sleep")
        .arg("30")
        .stdin(Stdio::null())
        .spawn()
        .expect("sleep runs")
}

fn identity_of(child: &Child) -> ProcessIdentity {
    let stat = Procfs.stat(child.id()).expect("the child is readable");
    ProcessIdentity::new(child.id(), stat.start)
}

/// Waits up to two seconds for `done` to hold.
fn eventually(done: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if done() {
            return true;
        }
        #[expect(clippy::disallowed_methods, reason = "a test thread polls a counter")]
        std::thread::sleep(Duration::from_millis(5));
    }
    done()
}

#[test]
fn a_process_reads_its_stat_executable_and_arguments() {
    let mut child = sleeper();
    // `spawn` returns once exec closes the parent's pipe, which is before
    // the new image's command line is in place.
    assert!(eventually(|| Procfs
        .arguments(child.id())
        .is_ok_and(|a| a == ["sleep", "30"])));
    let stat = Procfs.stat(child.id()).unwrap();
    assert_eq!(stat.pid, child.id());
    assert_eq!(stat.parent, std::process::id());
    assert!(stat.start > 0);
    let executable = Procfs.executable(child.id()).unwrap();
    assert!(executable.ends_with("/sleep"), "{executable}");
    assert_eq!(Procfs.arguments(child.id()).unwrap(), ["sleep", "30"]);
    let listed = Procfs.processes().unwrap();
    assert!(
        listed
            .iter()
            .any(|p| p.pid == child.id() && p.start == stat.start)
    );
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(Procfs.stat(child.id()), Err(Refused::Gone));
    assert_eq!(Procfs.executable(child.id()), Err(Refused::Gone));
}

#[test]
fn command_lines_split_on_nul_and_keep_empty_arguments() {
    assert_eq!(
        split_arguments(b"claude\0--resume\0"),
        ["claude", "--resume"]
    );
    assert_eq!(split_arguments(b"a\0\0b\0"), ["a", "", "b"]);
    assert_eq!(split_arguments(b"rewritten title"), ["rewritten title"]);
    assert_eq!(split_arguments(b""), Vec::<String>::new());
}

#[test]
fn the_exit_wait_fires_once_when_the_process_ends() {
    let mut child = sleeper();
    let fired = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&fired);
    let watch = Procfs
        .watch(
            identity_of(&child),
            Box::new(move |end| {
                assert_eq!(end, WaitEnd::Exited);
                count.fetch_add(1, Ordering::SeqCst);
            }),
        )
        .unwrap();
    assert_eq!(fired.load(Ordering::SeqCst), 0);
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(eventually(|| fired.load(Ordering::SeqCst) == 1));
    drop(watch);
    assert_eq!(fired.load(Ordering::SeqCst), 1);
}

#[test]
fn a_wait_dropped_before_the_exit_never_fires() {
    let mut child = sleeper();
    let fired = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&fired);
    let watch = Procfs
        .watch(
            identity_of(&child),
            Box::new(move |end| {
                assert_eq!(end, WaitEnd::Exited);
                count.fetch_add(1, Ordering::SeqCst);
            }),
        )
        .unwrap();
    drop(watch);
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(!eventually(|| fired.load(Ordering::SeqCst) != 0));
}

#[test]
fn waits_dropped_while_their_processes_exit_fire_at_most_once() {
    let fired = Arc::new(AtomicUsize::new(0));
    for _ in 0..40 {
        let mut child = sleeper();
        let count = Arc::clone(&fired);
        let watch = Procfs
            .watch(
                identity_of(&child),
                Box::new(move |end| {
                    assert_eq!(end, WaitEnd::Exited);
                    count.fetch_add(1, Ordering::SeqCst);
                }),
            )
            .unwrap();
        let before = fired.load(Ordering::SeqCst);
        child.kill().unwrap();
        drop(watch);
        // Once the drop returns, no callback can run any more.
        let after = fired.load(Ordering::SeqCst);
        assert!(after - before <= 1);
        child.wait().unwrap();
        assert_eq!(fired.load(Ordering::SeqCst), after);
    }
}

/// A wait without a pidfd, as on Linux before 5.3 (#1125).
fn fallback(child: &Child, fired: &Arc<AtomicUsize>) -> Box<dyn ExitWatch> {
    let count = Arc::clone(fired);
    watch_with(
        identity_of(child),
        None,
        Box::new(move |end| {
            assert_eq!(end, WaitEnd::Exited);
            count.fetch_add(1, Ordering::SeqCst);
        }),
    )
    .unwrap()
}

#[test]
fn without_a_pidfd_the_wait_fires_once_for_an_exit_and_a_zombie() {
    // Reaped: the entry is gone.
    let mut child = sleeper();
    let fired = Arc::new(AtomicUsize::new(0));
    let watch = fallback(&child, &fired);
    assert_eq!(fired.load(Ordering::SeqCst), 0);
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(eventually(|| fired.load(Ordering::SeqCst) == 1));
    drop(watch);
    assert_eq!(fired.load(Ordering::SeqCst), 1);

    // Not reaped yet: a zombie has ended too.
    let mut child = sleeper();
    let fired = Arc::new(AtomicUsize::new(0));
    let watch = fallback(&child, &fired);
    child.kill().unwrap();
    assert!(eventually(|| fired.load(Ordering::SeqCst) == 1));
    drop(watch);
    child.wait().unwrap();
    assert_eq!(fired.load(Ordering::SeqCst), 1);
}

#[test]
fn without_a_pidfd_a_dropped_wait_never_fires_and_a_live_one_waits() {
    let mut child = sleeper();
    let fired = Arc::new(AtomicUsize::new(0));
    let watch = fallback(&child, &fired);
    // Several looks while it runs fire nothing.
    assert!(!eventually(|| fired.load(Ordering::SeqCst) != 0));
    drop(watch);
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(!eventually(|| fired.load(Ordering::SeqCst) != 0));
}

/// A zombie has ended, whatever its record still says. A name that is not
/// text hides no process.
#[test]
fn a_zombie_is_gone_and_a_name_of_any_bytes_is_read() {
    use std::os::unix::ffi::OsStrExt as _;

    let mut child = sleeper();
    child.kill().unwrap();
    assert!(eventually(|| read_stat(child.id()) == Err(Refused::Gone)));
    let passed = Procfs.processes().unwrap();
    assert!(passed.iter().all(|stat| stat.pid != child.id()));
    child.wait().unwrap();

    let home = tempfile::tempdir().unwrap();
    let program = home.path().join(std::ffi::OsStr::from_bytes(b"agent\xff"));
    // Not `fs::copy`: a child another test forks meanwhile would hold the file
    // open for writing, and then it cannot run (`ETXTBSY`). Only the mode is
    // kept: in a user namespace the owner of `/bin/sleep` may not be kept.
    let source = "/bin/sleep";
    let copied = Command::new("cp").arg(source).arg(&program).status();
    assert!(copied.unwrap().success());
    fs::set_permissions(&program, fs::metadata(source).unwrap().permissions()).unwrap();
    let mut child = Command::new(&program).arg("30").spawn().unwrap();
    assert!(eventually(|| {
        fs::read_link(format!("/proc/{}/exe", child.id())).is_ok_and(|path| path == program)
    }));
    let stat = read_stat(child.id()).unwrap();
    assert_eq!((stat.pid, stat.parent), (child.id(), std::process::id()));
    child.kill().unwrap();
    child.wait().unwrap();
}

/// What a look without a pidfd reads as an end: another start time on the
/// pid, or no entry. The process itself, running, is no end.
#[test]
fn a_look_ends_on_another_start_time_or_no_entry() {
    let mut child = sleeper();
    let identity = identity_of(&child);
    assert!(!ended(identity));
    let reused = ProcessIdentity::new(identity.pid(), identity.started() + 1);
    assert!(ended(reused));
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(ended(identity));
}

#[test]
fn a_gone_or_reused_process_cannot_be_watched() {
    let mut child = sleeper();
    let identity = identity_of(&child);
    let wrong = ProcessIdentity::new(identity.pid(), identity.started() + 1);
    assert!(matches!(
        Procfs.watch(wrong, Box::new(|_| {})),
        Err(ExitWatchError::Gone)
    ));
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(matches!(
        Procfs.watch(identity, Box::new(|_| {})),
        Err(ExitWatchError::Gone)
    ));
}
