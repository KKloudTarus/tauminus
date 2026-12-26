// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! `tauminus-guard`: the helper the desktop installs on a host (ADR 0045).
//! It writes and streams the hook journal of agent status (ADR 0037),
//! supervises Codex sessions and keeps terminals (ADR 0053). Installed as
//! `tauminus`, it is also the command agents call the app with.
//!
//! - `ls`, `start`, `wait`, `read`, `send`, `stop`, `guide` and `hook`: the
//!   agent calls of a terminal (#1187, see `call`). Exit codes 0, 1, 64 and 69;
//!   `hook` always exits 0 and prints nothing but the app's reply.
//! - `codex-supervised --codex P [-- ARGS]`: runs Codex behind a private app
//!   server that releases only human approvals on a verified read-only thread.
//! - `status`: what the status hook runs on each agent event. It appends one
//!   line to the journal, always exits 0 and prints nothing.
//! - `journal [--generation <n> --offset <n>]`: started by the desktop over
//!   SSH, streams the journal from the stored position and follows it.
//! - `version`: prints the helper version and the protocol number.
//!
//! No mode prints a caller's command, working directory or frame.

#[cfg(any(unix, windows))]
mod call;
#[cfg(any(unix, windows))]
mod codex;
#[cfg(unix)]
mod hold;
#[cfg(unix)]
mod journal;
#[cfg(unix)]
mod status;
#[cfg(unix)]
mod sys;
#[cfg(unix)]
mod tail;
#[cfg(all(test, unix))]
mod testdir;
#[cfg(windows)]
pub mod windows_image;

use std::ffi::OsString;
use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use tauminus_domain::agent_journal::{HELPER_PROTOCOL, Position};

/// Exit code of a refused supervised start.
const DENY: u8 = 2;
/// Exit code of a usage error.
const USAGE: u8 = 64;

#[derive(Debug, PartialEq, Eq)]
enum Mode {
    SupervisedCodex {
        executable: PathBuf,
        args: Vec<OsString>,
    },
    #[cfg(unix)]
    Hold(hold::Task),
    /// A command of the agent calls.
    #[cfg(any(unix, windows))]
    Call(call::Command),
    Status,
    /// `from` is the reader's stored position, `None` to read from the start.
    Journal {
        from: Option<Position>,
    },
    Version,
}

/// Parses the arguments after the program name. Every flag is required at
/// most once; anything unknown is an error.
fn parse(args: impl IntoIterator<Item = OsString>) -> Option<Mode> {
    let mut args = args.into_iter();
    let mode = args.next()?;
    #[cfg(any(unix, windows))]
    if let Some(name) = mode.to_str().filter(|name| call::knows(name)) {
        return Some(Mode::Call(call::parse(name, args)));
    }
    #[cfg(unix)]
    if hold::Task::knows(mode.to_str()?) {
        return hold::Task::parse(mode.to_str()?, args).map(Mode::Hold);
    }
    let codex = mode == "codex-supervised";
    let mut executable = None;
    let mut codex_args = Vec::new();
    let mut generation = None;
    let mut offset = None;
    while let Some(flag) = args.next() {
        match flag.to_str()? {
            "--codex" if codex && executable.is_none() => {
                executable = Some(PathBuf::from(args.next()?));
            }
            "--" if codex => {
                codex_args.extend(args);
                break;
            }
            "--generation" if generation.is_none() => generation = Some(number(&args.next()?)?),
            "--offset" if offset.is_none() => offset = Some(number(&args.next()?)?),
            _ => return None,
        }
    }
    let position = generation.is_some() || offset.is_some();
    match mode.to_str()? {
        "codex-supervised" if !position => Some(Mode::SupervisedCodex {
            executable: executable?,
            args: codex_args,
        }),
        "status" if !position => Some(Mode::Status),
        "journal" => Some(Mode::Journal {
            from: match (generation, offset) {
                (Some(generation), Some(offset)) => Some(Position { generation, offset }),
                (None, None) => None,
                _ => return None,
            },
        }),
        "version" if !position => Some(Mode::Version),
        _ => None,
    }
}

/// A decimal `u64` with no sign or space.
fn number(text: &std::ffi::OsStr) -> Option<u64> {
    let text = text.to_str()?;
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// Writes one line and ignores a failed write. A hook runner that closed
/// stderr or stdout must not turn a deny into a panic: `eprintln!` panics
/// on a failed write, and a second panic in the hook aborts.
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
        say(
            io::stderr(),
            format_args!(
                "usage: tauminus-guard <codex-supervised --codex P [-- ARGS] | status | journal [--generation N --offset N] | hold | hold-list [--folder P] | hold-forget [--folder P] ID | hold-stop [--folder P] ID | hold-connect [--folder P] ID | version>"
            ),
        );
        return ExitCode::from(USAGE);
    };
    run(mode)
}

#[cfg(any(unix, windows))]
fn run_supervised(executable: &Path, args: &[OsString]) -> ExitCode {
    codex::supervised(executable, args).unwrap_or_else(|reason| {
        say(io::stderr(), format_args!("{reason}"));
        ExitCode::from(DENY)
    })
}

#[cfg(unix)]
fn run(mode: Mode) -> ExitCode {
    match mode {
        Mode::Hold(task) => task.run(),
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
        Mode::SupervisedCodex { executable, args } => run_supervised(&executable, &args),
        Mode::Status => {
            let env = status::Env {
                agent: std::env::var_os("TAUMINUS_AGENT").and_then(|v| v.into_string().ok()),
                session: std::env::var_os("TAUMINUS_SESSION").and_then(|v| v.into_string().ok()),
                home: std::env::var_os("HOME").map(PathBuf::from),
            };
            // The hook never blocks or decides anything: exit 0, silent.
            let _ = status::run(&env, io::stdin().lock(), sys::euid(), journal::now_ms);
            ExitCode::SUCCESS
        }
        Mode::Journal { from } => run_journal(from),
    }
}

/// Streams the journal until the desktop closes the channel: stdin reaches
/// its end, or stdout fails.
#[cfg(unix)]
fn run_journal(from: Option<Position>) -> ExitCode {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        say(
            io::stderr(),
            format_args!("journal-refused: HOME is not set"),
        );
        return ExitCode::from(1);
    };
    let stop = Arc::new(AtomicBool::new(false));
    let watcher = Arc::clone(&stop);
    std::thread::spawn(move || {
        // The desktop sends nothing; the end of stdin is the channel closing.
        let _ = io::copy(&mut io::stdin().lock(), &mut io::sink());
        watcher.store(true, Ordering::Relaxed);
    });
    let journal = journal::Journal::new(&home, sys::euid());
    let mut out = io::BufWriter::new(io::stdout().lock());
    match tail::run(&journal, from, &mut out, &stop) {
        Ok(()) | Err(tail::Ended::Closed) => ExitCode::SUCCESS,
        Err(tail::Ended::Busy) => {
            say(
                io::stderr(),
                format_args!("journal-busy: the journal lock stayed held; try again"),
            );
            ExitCode::from(1)
        }
        Err(tail::Ended::Refused(refused)) => {
            say(io::stderr(), format_args!("journal-refused: {refused}"));
            ExitCode::from(1)
        }
    }
}

/// Windows also supports local supervised Codex.
#[cfg(not(unix))]
#[cfg_attr(
    not(windows),
    expect(
        clippy::needless_pass_by_value,
        reason = "platform implementations share this signature"
    )
)]
fn run(mode: Mode) -> ExitCode {
    match mode {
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
        #[cfg(windows)]
        Mode::SupervisedCodex { executable, args } => run_supervised(&executable, &args),
        #[cfg(not(windows))]
        Mode::SupervisedCodex { .. } => {
            say(
                io::stderr(),
                format_args!(
                    "platform-unsupported: supervised Codex requires Linux, macOS or Windows"
                ),
            );
            ExitCode::from(1)
        }
        Mode::Journal { .. } => {
            say(
                io::stderr(),
                format_args!("platform-unsupported: the journal requires Linux or macOS"),
            );
            ExitCode::from(1)
        }
        #[cfg(windows)]
        Mode::Call(command) => call::run(command),
        // The status hook never fails a CLI, also where it cannot write.
        Mode::Status => ExitCode::SUCCESS,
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
        assert_eq!(
            args(&[
                "codex-supervised",
                "--codex",
                "/bin/codex",
                "--",
                "resume",
                "fixture"
            ]),
            Some(Mode::SupervisedCodex {
                executable: "/bin/codex".into(),
                args: vec!["resume".into(), "fixture".into()],
            })
        );
        assert!(
            args(&[
                "codex-supervised",
                "--socket",
                "/broker",
                "--codex",
                "/bin/codex"
            ])
            .is_none()
        );
        assert!(args(&["codex-supervised", "--probe", "--codex", "/bin/codex"]).is_none());
        assert!(args(&["codex-supervised"]).is_none());
        assert_eq!(args(&["status"]), Some(Mode::Status));
        assert_eq!(args(&["journal"]), Some(Mode::Journal { from: None }));
        assert_eq!(
            args(&["journal", "--offset", "120", "--generation", "3"]),
            Some(Mode::Journal {
                from: Some(Position {
                    generation: 3,
                    offset: 120
                })
            })
        );
        for bad in [
            &[][..],
            &["status", "--socket", "/s"],
            &["status", "--generation", "1", "--offset", "0"],
            &["journal", "--generation", "1"],
            &["journal", "--offset", "1"],
            &["journal", "--generation", "-1", "--offset", "0"],
            &["journal", "--generation", "+1", "--offset", "0"],
            &["journal", "--generation", "1", "--offset", "x"],
            &["journal", "--socket", "/s"],
            &["journal", "--codex", "/bin/codex"],
            &["status", "--", "x"],
            &["version", "--socket", "/s"],
            &["version", "--probe"],
            // The guard modes left the helper with the prod guard (#815).
            // The Linux run modes left with the agent grants.
            &["run-parent", "c", "--", "/bin/true"],
            &["run-receiver"],
            &["worker", "codex"],
            &["worktree", "cart", "setup"],
            &["broker", "--socket", "/s"],
            &["check", "--socket", "/s", "--spool", "/p"],
            &["codex", "--codex", "/bin/codex"],
            &["other"],
        ] {
            assert_eq!(args(bad), None, "{bad:?}");
        }
    }
}
