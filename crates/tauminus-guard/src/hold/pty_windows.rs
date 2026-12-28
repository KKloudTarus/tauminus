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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};

use tauminus_domain::hold::{Launch, StartFailure};
use tauminus_domain::{TerminalSize, console_host, windows_command};

use super::account;
use super::os::{self, Act, AsSource as _, Source, Stream};
use super::signals;
use crate::windows_image::PinnedImage;
use crate::winsys::{self, Job, Process, PseudoConsole, Start};

/// Not a mode on Windows: the holder starts the program itself.
pub(super) const CHILD: &str = "hold-child";

/// Tells the program which session it is in.
const SESSION: &str = "TAUMINUS_SESSION";

/// What Ctrl+C types.
pub(super) const INTERRUPT: u8 = 0x03;

/// The checked files of the shipped console host, held for the life of the
/// holder: `OpenConsole.exe` starts only with the terminal, and until then an
/// update or a cleanup must neither change nor remove them.
static CONSOLE_HOST: OnceLock<Vec<PinnedImage>> = OnceLock::new();

/// Makes this holder's terminal run in the console host shipped with the app
/// (#1181), if its pinned files lie beside this program, where the app puts
/// them. Otherwise it stays with the one built into Windows. A holder has no
/// log; the app says why it could not put them there.
pub(super) fn pick_console_host() {
    let _ = use_console_host_beside_this_program();
}

fn use_console_host_beside_this_program() -> io::Result<()> {
    /// More than either file.
    const LIMIT: u64 = 16 << 20;
    let program = std::env::current_exe()?;
    let folder = program.parent().ok_or(io::ErrorKind::NotFound)?;
    // No link leads to what is opened so, so its path is the one asked for.
    let (library, held) = console_host::hold_pinned(
        |name| console_host::beside_program(folder, name),
        |path| Ok((PinnedImage::open(path, LIMIT)?, path.to_owned())),
    )?;
    winsys::use_console_library(&library)?;
    // Picked once, so nothing is held yet.
    let _ = CONSOLE_HOST.set(held);
    Ok(())
}

#[derive(Debug)]
pub(super) struct Pty {
    /// Taken when the session is hung up.
    console: Mutex<Option<PseudoConsole>>,
    process: Process,
    /// Ends with this, and with it every process of the session.
    job: Job,
    /// The holder's end of the console.
    near: Stream,
    /// The console said that nothing more comes. Its end is readable for ever
    /// then, so it is not waited on.
    silent: AtomicBool,
    pid: u32,
}

/// How the program ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Ended {
    pub(super) code: Option<i32>,
    pub(super) signal: Option<i32>,
}

/// The program to start for `argv` and its command line. Windows runs a
/// batch file through cmd.exe, which reads the line by rules of its own, so
/// one starts through the system's cmd.exe with a line quoted for it.
fn launch_line(argv: &[String]) -> Result<(OsString, String), StartFailure> {
    use std::path::Path;
    let program = Path::new(&argv[0]);
    // As Windows reads it: `x.cmd\.` and `x.cmd .` are `x.cmd`.
    let full = program
        .is_absolute()
        .then(|| std::path::absolute(program).ok())
        .flatten();
    let named = full.as_deref().and_then(Path::to_str).unwrap_or(&argv[0]);
    if !windows_command::is_batch(named) {
        return Ok((OsString::from(&argv[0]), command_line(argv)));
    }
    // cmd.exe would look for a name it is given in the folder first.
    let script = full
        .as_deref()
        .filter(|full| full.is_file())
        .and_then(Path::to_str)
        .ok_or(StartFailure::NotFound)?;
    let line =
        windows_command::batch_command_line(script, &argv[1..]).map_err(|_| StartFailure::Other)?;
    Ok((
        winsys::system_cmd()
            .map_err(|_| StartFailure::Other)?
            .into_os_string(),
        line,
    ))
}

/// The command line of `argv`, as the app's own terminal builds it.
pub(super) fn command_line(argv: &[String]) -> String {
    windows_command::command_line(argv)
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

/// Whether `program` is cmd.exe, as it is for a batch file, and `cwd` a
/// folder on another machine. cmd.exe would silently start in the Windows
/// folder instead, and what it does to files there would happen elsewhere.
fn cmd_in_unc(program: &std::ffi::OsStr, cwd: &std::path::Path) -> bool {
    on_another_machine(cwd) && windows_command::is_cmd(&program.to_string_lossy())
}

/// Whether `path` is a folder on another machine, by its name alone.
fn on_another_machine(path: &std::path::Path) -> bool {
    use std::path::{Component, Prefix};
    matches!(path.components().next(), Some(Component::Prefix(prefix))
        if matches!(prefix.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..)))
}

/// How a launch of what `found` names fails for its folder `cwd`, if it
/// does, with `is_dir` telling which folders are there. cmd.exe is refused a
/// folder on another machine by its name alone, so such a folder is never
/// reached for a launch refused there. A folder that is gone is told as
/// such, whatever else failed, except one on another machine.
fn folder_failure(
    found: &Result<OsString, StartFailure>,
    cwd: &std::path::Path,
    is_dir: impl Fn(&std::path::Path) -> bool,
) -> Option<StartFailure> {
    match found {
        Ok(program) if cmd_in_unc(program, cwd) => Some(StartFailure::Folder),
        Ok(_) => (!is_dir(cwd)).then_some(StartFailure::Folder),
        Err(failure) if on_another_machine(cwd) || is_dir(cwd) => Some(*failure),
        Err(_) => Some(StartFailure::Folder),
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
        let cwd = std::path::Path::new(&ready.cwd);
        let found = launch_line(&ready.argv);
        let program = found
            .as_ref()
            .map(|(program, _)| program.clone())
            .map_err(|failure| *failure);
        if let Some(failure) = folder_failure(&program, cwd, std::path::Path::is_dir) {
            return Err(failure);
        }
        let (program, line) = found?;
        let (console_in, input) = winsys::pipe().map_err(other)?;
        let (output, console_out) = winsys::pipe().map_err(other)?;
        let console = PseudoConsole::new(size.cols(), size.rows(), &console_in, &console_out)
            .map_err(other)?;
        // The console has its own copies.
        drop((console_in, console_out));
        let mut env = ready.env;
        env.retain(|(name, _)| !name.eq_ignore_ascii_case(SESSION));
        env.push((SESSION.into(), launch.session.to_string().into()));
        let line = OsString::from(line);
        let job = Job::new().map_err(other)?;
        // Ctrl+C would do nothing in the terminal if the app ignored it.
        winsys::hear_ctrl_c().map_err(other)?;
        let started = winsys::start_in_console(
            &console,
            &job,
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
            silent: AtomicBool::new(false),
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
                Ok(0) => {
                    self.silent.store(true, Ordering::Relaxed);
                    break;
                }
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
    /// tells its programs to close. Windows has no way to end only what runs
    /// in front: the holder types Ctrl+C for that, before other input.
    pub(super) fn signal(&self, act: Act) {
        match act {
            Act::HangUp => self.hang_up(),
            Act::Kill => {
                let _ = self.job.terminate(1);
            }
            Act::Continue => {}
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

    /// Whether what the program writes is still to be waited for.
    pub(super) fn waits_for_output(&self) -> bool {
        !self.silent.load(Ordering::Relaxed)
    }

    /// Whether something the program wrote may still come. The console
    /// passes it on in its own time, so that is until it says it has no more.
    pub(super) fn has_output(&self) -> bool {
        self.waits_for_output()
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
/// has to say is read, which the loop that calls this may be the one to
/// pass on. With no thread to close it on, it stays open until the holder
/// ends, which closes it.
fn close(console: Option<PseudoConsole>) {
    if let Some(console) = console {
        // A closure that never runs is dropped here, and must not close it.
        let console = std::mem::ManuallyDrop::new(console);
        let _ = std::thread::Builder::new()
            .name("hold-close".into())
            .spawn(move || drop(std::mem::ManuallyDrop::into_inner(console)));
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

    /// cmd.exe is refused a folder on another machine without that folder
    /// being looked at; another program there is checked as anywhere. A
    /// folder that is gone is told before what else failed, but a folder on
    /// another machine is not looked at for that.
    #[test]
    fn a_folder_on_another_machine_is_refused_without_reaching_it() {
        use std::cell::Cell;
        use std::path::Path;
        let system = std::env::var("SystemRoot").unwrap();
        let cmd = OsString::from(format!(r"{system}\System32\CMD.EXE"));
        let pwsh = OsString::from(r"C:\Program Files\PowerShell\7\pwsh.exe");
        let looked = Cell::new(0);
        let there = |is: bool| {
            let looked = &looked;
            move |_: &Path| {
                looked.set(looked.get() + 1);
                is
            }
        };
        for unc in [r"\\server\share\project", r"\\?\UNC\server\share\project"] {
            let unc = Path::new(unc);
            looked.set(0);
            assert_eq!(
                folder_failure(&Ok(cmd.clone()), unc, there(true)),
                Some(StartFailure::Folder)
            );
            assert_eq!(
                folder_failure(&Err(StartFailure::NotFound), unc, there(false)),
                Some(StartFailure::NotFound)
            );
            assert_eq!(looked.get(), 0, "{unc:?}");
            assert_eq!(folder_failure(&Ok(pwsh.clone()), unc, there(true)), None);
            assert_eq!(looked.get(), 1);
        }
        let local = Path::new(r"C:\project");
        assert_eq!(folder_failure(&Ok(cmd.clone()), local, there(true)), None);
        assert_eq!(
            folder_failure(&Ok(cmd), local, there(false)),
            Some(StartFailure::Folder)
        );
        assert_eq!(
            folder_failure(&Err(StartFailure::NotFound), local, there(false)),
            Some(StartFailure::Folder)
        );
        assert_eq!(
            folder_failure(&Err(StartFailure::NotFound), local, there(true)),
            Some(StartFailure::NotFound)
        );
    }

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
