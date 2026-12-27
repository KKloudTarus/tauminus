// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! A shell that hangs before or after it said its `PATH` leaves nothing running,
//! also when the app quits meanwhile (ADR 0054). In a process of its own: the
//! `PATH` is read once for the whole process.

#![cfg(unix)]

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::time::{Duration, Instant};

use nix::sys::signal::kill;
use nix::unistd::Pid;
use tauminus_app::search_path;
use tauminus_pty::read_path_of;

/// Long enough for any machine. What the test waits for ends sooner.
const LONG: Duration = Duration::from_secs(60);
/// What the shell may take: far longer, so that nothing but quitting ends it.
const LIMITS: [Duration; 2] = [Duration::from_secs(3600); 2];

/// How each script begins: it names what is beside it without a path, which
/// would need quotes.
const IN_ITS_FOLDER: &str = "#!/bin/sh\ncd \"${0%/*}\" || exit\n";

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < LONG, "{what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn lines(at: &Path) -> Vec<String> {
    let text = std::fs::read_to_string(at).unwrap_or_default();
    text.lines().map(str::to_owned).collect()
}

fn runs(pid: &str) -> bool {
    kill(Pid::from_raw(pid.parse().unwrap()), None).is_ok()
}

/// One test: the second part gives this process its `PATH`.
#[tokio::test]
async fn a_shell_that_hangs_ends_with_what_it_started() {
    quitting_while_the_files_hang().await;
    hanging_after_the_answer().await;
}

/// The files for the end of a session start a child and wait for it.
async fn hanging_after_the_answer() {
    // An answer nobody can use, which is asked for again, comes first: a good
    // one stays for the rest of the process.
    let good = "/from/files:/bin:/usr/bin";
    for (path, quits) in [
        ("relative", false),
        ("relative", true),
        (good, false),
        (good, true),
    ] {
        let starts = if path == good { 1 } else { 2 };
        let dir = tempfile::tempdir().unwrap();
        let pids = dir.path().join("pids");
        let shell = dir.path().join("shell");
        // `eval` runs the question with the `PATH` the files have set.
        let text = format!(
            "{IN_ITS_FOLDER}for last; do :; done\n(PATH={path}; eval \"$last\")\n\
             /bin/sleep 600 &\necho $$ $! >> pids\nwait\n"
        );
        std::fs::write(&shell, text).unwrap();
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();

        let asked = read_path_of(shell, LIMITS);
        until("the shell answers and hangs", || !lines(&pids).is_empty()).await;
        let what = format!("PATH {path}, quits: {quits}");
        if quits {
            drop(asked);
            // On a slow machine this is the second one already.
            let last = lines(&pids).pop().unwrap();
            let shell = last.split_once(' ').unwrap().0;
            assert!(!runs(shell), "{what}: quitting waits for the shell's end");
        } else {
            until("the last shell started", || lines(&pids).len() == starts).await;
        }
        for line in lines(&pids) {
            for pid in line.split_whitespace() {
                until(&format!("{what}: {pid} ends"), || !runs(pid)).await;
            }
        }
        assert!(quits || lines(&pids).len() == starts, "{what}");
    }
}

async fn quitting_while_the_files_hang() {
    // The first try hangs, then the one without the files of an interactive
    // shell, after the first gave no answer.
    for (first, starts) in [("", 1), ("[ \"$2\" = -i ] && exit", 2)] {
        let dir = tempfile::tempdir().unwrap();
        let (started, pids) = (dir.path().join("started"), dir.path().join("pids"));
        let shell = dir.path().join("shell");
        let text = format!(
            "{IN_ITS_FOLDER}echo start >> started\n{first}\nsleep 600 &\n\
             echo $$ $! > pids\nwait\n"
        );
        std::fs::write(&shell, text).unwrap();
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();

        let asked = read_path_of(shell, LIMITS);
        until("the shell hangs", || {
            std::fs::read_to_string(&pids).is_ok_and(|text| text.ends_with('\n'))
        })
        .await;
        drop(asked);

        let left = lines(&pids).remove(0);
        let (shell, child) = left.split_once(' ').unwrap();
        // The app ends right after this, so it must be over by now.
        assert!(!runs(shell), "quitting waits for the shell's end");
        // This one goes to init, which reaps it soon.
        until("what the shell started ends", || !runs(child)).await;
        assert_eq!(lines(&started).len(), starts, "asked again");
        // Whoever waits for the answer goes on without one.
        assert_eq!(search_path::settled().await, None);
    }
}
