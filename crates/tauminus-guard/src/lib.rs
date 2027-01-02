// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! `tauminus-guard`: the helper the desktop starts on this computer and
//! installs on a host (ADR 0045). It keeps terminals running without the app
//! (ADR 0053). Installed as `tauminus`, it is also the command agents call the
//! app with.
//!
//! - `ls`, `start`, `wait`, `read`, `send`, `stop`, `guide` and `hook`: the
//!   agent calls of a terminal (#1187, see `call`). Exit codes 0, 1, 64 and 69;
//!   `hook` always exits 0 and prints nothing but the app's reply.
//! - `hold` and the other `hold-*` modes: see [`hold`].
//! - `version`: prints the helper version and the protocol number.
//!
//! No mode prints a caller's command, working directory or frame.

#[cfg(any(unix, windows))]
mod call;
#[cfg(windows)]
pub mod console_host;
#[cfg(any(unix, windows))]
mod hold;
#[cfg(unix)]
mod sys;
#[cfg(windows)]
#[path = "sys_windows.rs"]
mod sys;
#[cfg(all(test, any(unix, windows)))]
mod testdir;
#[cfg(windows)]
pub mod windows_image;
#[cfg(windows)]
mod winsys;

use std::ffi::OsString;
use std::fmt;
use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;

use tauminus_domain::agent_helper::HELPER_PROTOCOL;

/// Exit code of a usage error.
const USAGE: u8 = 64;

#[derive(Debug, PartialEq, Eq)]
enum Mode {
    #[cfg(any(unix, windows))]
    Hold(hold::Task),
    /// A command of the agent calls.
    #[cfg(any(unix, windows))]
    Call(call::Command),
    Version,
}

/// Parses the arguments after the program name. Anything unknown is an error.
fn parse(args: impl IntoIterator<Item = OsString>) -> Option<Mode> {
    let mut args = args.into_iter();
    let mode = args.next()?;
    #[cfg(any(unix, windows))]
    if let Some(name) = mode.to_str().filter(|name| call::knows(name)) {
        return Some(Mode::Call(call::parse(name, args)));
    }
    #[cfg(any(unix, windows))]
    if hold::Task::knows(mode.to_str()?) {
        return hold::Task::parse(mode.to_str()?, args).map(Mode::Hold);
    }
    (mode == "version" && args.next().is_none()).then_some(Mode::Version)
}

/// What this system's helper can be started with.
const MODES: &str = if cfg!(any(unix, windows)) {
    "<hold | hold-list [--folder P] | hold-forget [--folder P] [--told] ID | hold-stop [--folder P] ID | hold-connect [--folder P] ID | version>"
} else {
    "version"
};

/// Writes one line and ignores a failed write: `eprintln!` panics on a closed
/// stderr, and a second panic inside the panic hook aborts.
fn say(mut out: impl Write, line: fmt::Arguments<'_>) {
    let _ = writeln!(out, "{line}");
}

/// Binary entry point for `tauminus-guard`.
pub fn main_entry() -> ExitCode {
    // A panic message may quote a value; print a fixed line instead.
    std::panic::set_hook(Box::new(|_| {
        say(
            io::stderr(),
            format_args!("check-failed: the guard helper stopped on an internal error"),
        );
    }));
    let Some(mode) = parse(std::env::args_os().skip(1)) else {
        #[cfg(any(unix, windows))]
        if std::env::args_os().next().is_some_and(|name| {
            Path::new(&name)
                .file_stem()
                .is_some_and(|n| n == "tauminus")
        }) {
            say(io::stderr(), format_args!("{}", call::USAGE_ALL));
            return ExitCode::from(USAGE);
        }
        say(io::stderr(), format_args!("usage: tauminus-guard {MODES}"));
        return ExitCode::from(USAGE);
    };
    run(mode)
}

fn run(mode: Mode) -> ExitCode {
    match mode {
        #[cfg(any(unix, windows))]
        Mode::Hold(task) => task.run(),
        #[cfg(any(unix, windows))]
        Mode::Call(command) => call::run(command),
        Mode::Version => {
            say(
                io::stdout(),
                format_args!(
                    "tauminus-guard {} protocol {HELPER_PROTOCOL}",
                    env!("CARGO_PKG_VERSION"),
                ),
            );
            ExitCode::SUCCESS
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Option<Mode> {
        parse(list.iter().map(OsString::from))
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test runs its own binary as a child process and waits on it"
    )]
    fn a_guard_panic_keeps_its_payload_out_of_the_process_output() {
        const CHILD: &str = "TAUMINUS_TEST_PANIC_RECEIVER";
        const MARKER: &str = "fixture-228-guard-panic";
        if std::env::var_os(CHILD).is_some() {
            // The test arguments select usage. main_entry still installs the real hook.
            assert_eq!(main_entry(), ExitCode::from(USAGE));
            assert!(std::panic::catch_unwind(|| panic!("{MARKER}")).is_err());
            return;
        }
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::a_guard_panic_keeps_its_payload_out_of_the_process_output",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(child.status.success());
        let stderr = std::str::from_utf8(&child.stderr).unwrap();
        assert!(
            stderr
                .lines()
                .any(|l| l == "check-failed: the guard helper stopped on an internal error")
        );
        for output in [&child.stdout, &child.stderr] {
            assert!(
                !output
                    .windows(MARKER.len())
                    .any(|part| part == MARKER.as_bytes())
            );
        }
    }

    #[test]
    fn modes_parse_with_their_flags_only() {
        assert_eq!(args(&["version"]), Some(Mode::Version));
        for bad in [
            &[][..],
            &["version", "--socket", "/s"],
            &["version", "--probe"],
            // The guard modes left the helper with the prod guard (#815), and
            // these with what used them (#1169).
            &["broker", "--socket", "/s"],
            &["check", "--socket", "/s", "--spool", "/p"],
            &["codex", "--codex", "/bin/codex"],
            &["codex-supervised", "--codex", "/bin/codex"],
            &["status"],
            &["journal"],
            &["run-parent", "c", "--", "/bin/true"],
            &["run-receiver"],
            &["worker", "codex"],
            &["worktree", "fix", "setup"],
            &["other"],
        ] {
            assert_eq!(args(bad), None, "{bad:?}");
        }
        assert_eq!(MODES.contains("hold"), cfg!(any(unix, windows)));
    }
}
