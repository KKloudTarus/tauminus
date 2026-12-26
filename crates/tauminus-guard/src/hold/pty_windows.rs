// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The pseudoconsole of one session and the program in it, on Windows.
//!
//! The holder is the program's parent. It starts it suspended in a job of its
//! own, writes its number down, and only then lets it run, so a holder that
//! ends before that leaves nothing running. The job ends every process of the
//! session with the holder.
//!
//! The holder's loop waits on sockets only. One thread reads the console and
//! another writes to it, each through a pair of sockets, so the loop sees the
//! console as one more socket.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::process::ExitCode;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use tauminus_domain::TerminalSize;
use tauminus_domain::hold::{Launch, StartFailure};

use super::account;
use super::os::{self, Act, AsSource as _, Entry, Source, Stream};
use super::signals;
use crate::winsys::{self, Job, Process, PseudoConsole, Start};

/// Not a mode on Windows: the holder starts the program itself.
pub(super) const CHILD: &str = "hold-child";

/// Tells the program which session it is in.
const SESSION: &str = "TAUMINUS_SESSION";

/// What Ctrl+C types.
const INTERRUPT: u8 = 0x03;

#[derive(Debug)]
pub(super) struct Pty {
    /// Taken when the session is hung up.
    console: Mutex<Option<PseudoConsole>>,
    process: Process,
    /// Ends with this, and with it every process of the session.
    job: Job,
    /// The holder's end of the console.
    near: Stream,
    pid: u32,
}

/// How the program ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Ended {
    pub(super) code: Option<i32>,
    pub(super) signal: Option<i32>,
}

/// Quotes `arg` as the C runtime and most programs split a command line.
fn quote(arg: &str, line: &mut String) {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\x0b', '"']) {
        line.push_str(arg);
        return;
    }
    line.push('"');
    let mut backslashes = 0;
    for c in arg.chars() {
        if c == '\\' {
            backslashes += 1;
            continue;
        }
        let doubled = if c == '"' {
            2 * backslashes + 1
        } else {
            backslashes
        };
        line.extend(std::iter::repeat_n('\\', doubled));
        line.push(c);
        backslashes = 0;
    }
    line.extend(std::iter::repeat_n('\\', 2 * backslashes));
    line.push('"');
}

/// The command line of `argv`, as the app's own terminal builds it.
pub(super) fn command_line(argv: &[String]) -> String {
    let mut line = String::new();
    for (index, arg) in argv.iter().enumerate() {
        if index > 0 {
            line.push(' ');
        }
        quote(arg, &mut line);
    }
    line
}

fn failure(error: &io::Error) -> StartFailure {
    // ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_BAD_EXE_FORMAT and
    // ERROR_ACCESS_DENIED, ERROR_DIRECTORY.
    match error.raw_os_error() {
        Some(2 | 3 | 193) => StartFailure::NotFound,
        Some(5) => StartFailure::PermissionDenied,
        Some(267) => StartFailure::Folder,
        _ => StartFailure::Other,
    }
}

impl Pty {
    /// Starts the program once `known` has written its number down. If this
    /// process ends before that, the program never runs.
    pub(super) fn start(
        launch: &Launch,
        size: TerminalSize,
        _core: u64,
        known: impl FnOnce(u32) -> io::Result<()>,
    ) -> Result<Self, StartFailure> {
        let other = |_| StartFailure::Other;
        let ready = account::ready(launch, std::env::vars_os()).ok_or(StartFailure::Other)?;
        if !std::path::Path::new(&ready.cwd).is_dir() {
            return Err(StartFailure::Folder);
        }
        let (console_in, input) = winsys::pipe().map_err(other)?;
        let (output, console_out) = winsys::pipe().map_err(other)?;
        let console = PseudoConsole::new(size.cols(), size.rows(), &console_in, &console_out)
            .map_err(other)?;
        // The console has its own copies.
        drop((console_in, console_out));
        let mut env = ready.env;
        env.retain(|(name, _)| !name.eq_ignore_ascii_case(SESSION));
        env.push((SESSION.into(), launch.session.to_string().into()));
        let line = OsString::from(command_line(&ready.argv));
        let program = OsString::from(&ready.argv[0]);
        let job = Job::new().map_err(other)?;
        // Ctrl+C would do nothing in the terminal if the app ignored it.
        winsys::hear_ctrl_c().map_err(other)?;
        let started = winsys::start_in_console(
            &console,
            &Start {
                application: Some(&program),
                command_line: &line,
                env: Some(&env),
                cwd: Some(std::path::Path::new(&ready.cwd)),
                flags: 0,
            },
        )
        .map_err(|error| failure(&error))?;
        let process = Process::from_handle(started.process.try_clone().map_err(other)?);
        let fail = |why| {
            let _ = process.terminate(1);
            why
        };
        job.assign(&started.process)
            .map_err(|_| fail(StartFailure::Other))?;
        let (near, far) = os::pair().map_err(|_| fail(StartFailure::Other))?;
        near.set_nonblocking(true)
            .map_err(|_| fail(StartFailure::Other))?;
        bridge(far, File::from(output), File::from(input))
            .map_err(|_| fail(StartFailure::Other))?;
        let waited = Process::from_handle(
            started
                .process
                .try_clone()
                .map_err(|_| fail(StartFailure::Other))?,
        );
        std::thread::Builder::new()
            .name("hold-exit".into())
            .spawn(move || {
                waited.wait();
                signals::notify();
            })
            .map_err(|_| fail(StartFailure::Other))?;
        // Whoever finds the number written down must find this process.
        known(started.pid).map_err(|_| fail(StartFailure::Storage))?;
        started.resume().map_err(|_| fail(StartFailure::Other))?;
        Ok(Self {
            console: Mutex::new(Some(console)),
            process,
            job,
            near,
            pid: started.pid,
        })
    }

    pub(super) fn pid(&self) -> u32 {
        self.pid
    }

    pub(super) fn fd(&self) -> Source<'_> {
        self.near.source()
    }

    pub(super) fn set_size(&self, size: TerminalSize) {
        let console = self.console.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(console) = &*console {
            // The program keeps its size if this fails.
            let _ = console.resize(size.cols(), size.rows());
        }
    }

    /// Reads what the program wrote. `WouldBlock` when there is nothing, zero
    /// once the console is gone.
    pub(super) fn read(&self, buffer: &mut [u8]) -> io::Result<usize> {
        let mut total = 0;
        while total < buffer.len() {
            match (&self.near).read(&mut buffer[total..]) {
                Ok(0) => break,
                Ok(n) => total += n,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) if total > 0 => break,
                Err(error) => return Err(error),
            }
        }
        Ok(total)
    }

    /// Writes some of `bytes` to the program. Zero when it does not read.
    pub(super) fn write(&self, bytes: &[u8]) -> io::Result<usize> {
        loop {
            match (&self.near).write(bytes) {
                Ok(n) => return Ok(n),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(0),
                Err(error) => return Err(error),
            }
        }
    }

    /// Ends the session as `act` asks. A hang-up closes the console, which
    /// tells its programs to close.
    pub(super) fn signal(&self, act: Act) {
        match act {
            Act::HangUp => self.hang_up(),
            Act::Interrupt | Act::Terminate => self.signal_foreground(act),
            Act::Kill => {
                let _ = self.job.terminate(1);
            }
            Act::Continue => {}
        }
    }

    /// What a key would do. Windows has no way to end only what runs in front,
    /// so both are Ctrl+C.
    pub(super) fn signal_foreground(&self, act: Act) {
        match act {
            Act::Interrupt | Act::Terminate => {
                let _ = (&self.near).write(&[INTERRUPT]);
            }
            other => self.signal(other),
        }
    }

    fn hang_up(&self) {
        let console = self
            .console
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        close(console);
    }

    /// Whether something the program wrote is still to be read.
    pub(super) fn has_output(&self) -> bool {
        let mut one = [Entry::new(self.near.source(), true, false)];
        os::wait(&mut one, Some(Duration::ZERO)).is_ok_and(|ready| ready > 0) && one[0].ready()
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        let console = self
            .console
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        close(console);
        // The job goes with this, and every process of the session with it.
    }
}

/// Closes a console without waiting: closing it waits until what it still
/// has to say is read.
fn close(console: Option<PseudoConsole>) {
    if let Some(console) = console {
        // Without a thread it is closed here, with the closure.
        let _ = std::thread::Builder::new()
            .name("hold-close".into())
            .spawn(move || drop(console));
    }
}

/// Starts the two threads between the console's pipes and `far`.
fn bridge(far: Stream, mut output: File, mut input: File) -> io::Result<()> {
    let mut to_holder = far.try_clone()?;
    let mut from_holder = far;
    std::thread::Builder::new()
        .name("hold-read".into())
        .spawn(move || {
            let mut buffer = vec![0; 64 * 1024];
            let mut passing = true;
            // Reads to the end even when nobody takes it any more: the console
            // closes only once all it wrote is read.
            while let Ok(n @ 1..) = output.read(&mut buffer) {
                if passing && to_holder.write_all(&buffer[..n]).is_err() {
                    passing = false;
                }
            }
            let _ = to_holder.shutdown(std::net::Shutdown::Write);
        })?;
    std::thread::Builder::new()
        .name("hold-write".into())
        .spawn(move || {
            let mut buffer = vec![0; 16 * 1024];
            while let Ok(n @ 1..) = from_holder.read(&mut buffer) {
                if input.write_all(&buffer[..n]).is_err() {
                    break;
                }
            }
        })?;
    Ok(())
}

/// How the program ended, once it did.
pub(super) fn reap(program: Option<&Pty>) -> Option<Ended> {
    let code = program?.process.exit_code()?;
    Some(Ended {
        code: Some(i32::from_ne_bytes(code.to_ne_bytes())),
        signal: None,
    })
}

/// Not a mode on Windows.
pub(super) fn child(_args: &[OsString]) -> ExitCode {
    ExitCode::FAILURE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_line_splits_back_into_its_arguments() {
        let argv: Vec<String> = [
            r"C:\Program Files\PowerShell\7\pwsh.exe",
            "-NoLogo",
            "",
            "a b",
            r#"say "hi""#,
            r"C:\path with space\",
            r"back\\slash",
        ]
        .map(String::from)
        .to_vec();
        assert_eq!(
            command_line(&argv),
            r#""C:\Program Files\PowerShell\7\pwsh.exe" -NoLogo "" "a b" "say \"hi\"" "C:\path with space\\" back\\slash"#
        );
    }
}
