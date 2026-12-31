// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! A program that does not start leaves its command line, which can hold a
//! task and credentials, out of the error and the log (#1187), and the log
//! names the environment it starts from without its values. A test binary
//! of its own, since it takes the process's logger.

use std::fmt::Write as _;
use std::sync::{Mutex, PoisonError};

use tauminus_app::ports::PtyLauncher as _;
use tauminus_domain::{LocalShell, TerminalSize};
use tauminus_pty::NativePtyLauncher;

const PLACEHOLDERS: [&str; 3] = [
    "TASK-PLACEHOLDER",
    "ARGUMENT-PLACEHOLDER",
    "CREDENTIAL-PLACEHOLDER",
];

/// A variable with a value nothing else has.
const VARIABLE: (&str, &str) = ("TAUMINUS_TEST_TOKEN", "ENVIRONMENT-PLACEHOLDER");

static LOGGED: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Records;

impl log::Log for Records {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        let mut logged = LOGGED.lock().unwrap_or_else(PoisonError::into_inner);
        logged.push(record.args().to_string());
    }

    fn flush(&self) {}
}

/// The error of a start that fails, as it can be printed.
fn failed(args: Vec<String>) -> String {
    let folder = tempfile::tempdir().unwrap();
    let missing = folder.path().join("no-such-program");
    let shell = LocalShell {
        program: missing.to_str().map(str::to_owned),
        args,
        cwd: Some(folder.path().to_owned()),
        env: Vec::new(),
        integration: false,
        typed: false,
    };
    let Err(error) = NativePtyLauncher.launch(&shell, TerminalSize::default()) else {
        panic!("a program that is not there started");
    };
    let mut text = format!("{error}\n{error:?}");
    let mut cause = std::error::Error::source(&error);
    while let Some(source) = cause {
        let _ = write!(text, "\n{source}");
        cause = source.source();
    }
    text
}

#[test]
fn a_program_that_does_not_start_leaves_its_command_line_out() {
    // Only a process started with the variable has it from the beginning.
    if std::env::var_os(VARIABLE.0).is_none() {
        let mut again = std::process::Command::new(std::env::current_exe().unwrap());
        let status = again.env(VARIABLE.0, VARIABLE.1).status().unwrap();
        assert!(status.success());
        return;
    }
    log::set_logger(&Records).unwrap();
    log::set_max_level(log::LevelFilter::Trace);
    let missing = failed(PLACEHOLDERS.map(str::to_owned).to_vec());
    #[cfg(windows)]
    assert!(missing.contains("os error 2"), "{missing}");
    // An argument no command line can hold is refused before the start.
    let refused = failed(PLACEHOLDERS.map(|word| format!("{word}\0")).to_vec());
    let logged = LOGGED.lock().unwrap_or_else(PoisonError::into_inner);
    for text in [&missing, &refused].into_iter().chain(logged.iter()) {
        for word in PLACEHOLDERS {
            assert!(!text.contains(word), "{text}");
        }
    }
    // The environment it starts from, which on Windows comes from the
    // registry, is logged by name alone: a value can be a token. A failure
    // names the variable and never prints its value.
    assert!(logged.iter().all(|text| !text.contains(VARIABLE.1)));
    for (name, value) in std::env::vars_os() {
        let (name, value) = (name.to_string_lossy(), value.to_string_lossy());
        let long = value.chars().count() >= 8 && !name.eq_ignore_ascii_case(&value);
        let shown = long && logged.iter().any(|text| text.contains(&*value));
        assert!(!shown, "a log record holds the value of {name}");
    }
}
