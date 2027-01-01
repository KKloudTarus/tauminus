// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Local shell sessions over the platform pseudo-terminal: openpty on Unix,
//! `ConPTY` on Windows.
//!
//! PTY reads and writes block, so each session runs three OS threads:
//! - the reader moves output into a bounded channel and blocks when the
//!   session pump stops reading, which is how backpressure reaches the shell;
//! - the writer applies input and resizes in arrival order;
//! - the waiter blocks until the shell exits and reports the exit code.
//!
//! The session ends when the shell exits, as in a terminal emulator, not when
//! the PTY reaches EOF: a background job started with `nohup` can keep the PTY
//! open long after the shell is gone. The reader then lingers until that job
//! writes or closes the terminal, which is the same lifetime a terminal window
//! would give it.
//!
//! Termination bypasses the input queue. [`PtyTerminator`] signals the process
//! groups directly, so a writer stuck on a full PTY input buffer cannot delay
//! it. See [`process`] for why those signals can never hit a reused pid.

#[cfg(unix)]
mod bundled_helper;
#[cfg(windows)]
mod console_host;
pub mod endpoint;
mod file_stamp;
mod foreground;
pub mod held;
#[cfg(unix)]
pub use portable_pty::unix::child_file_limit;
mod integration;
mod local_fs;
#[cfg(unix)]
pub use bundled_helper::{installed_command, installed_helper, verified_bundled_helper};
#[cfg(windows)]
pub use console_host::use_shipped_console_host;
mod local_host;
#[cfg(unix)]
mod login_path;
#[cfg(unix)]
pub use login_path::{LoginShell, read_login_path, read_path_of};
mod process;
pub mod share_links;
mod shells;
pub mod wsl;

use std::io::{self, Read, Write};
use std::sync::{Arc, Mutex, PoisonError, mpsc as std_mpsc};
use std::task::Poll;
use std::thread;
use std::time::Duration;

use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
use tauminus_app::ports::{
    ExitCallback, ExitWatch, ExitWatchError, ForegroundRead, ObserverCapability, ProcessIdentity,
    Unavailable, UnsupportedReason,
};
use tauminus_app::ports::{
    Foreground, ForegroundProbe, InputDelivery, LaunchError, ProbeRoot, PtyLauncher, TerminalEvent,
    TerminalInput, TerminalStream, Terminator,
};
use tauminus_domain::agent_call_wire::{ENDPOINT_VARIABLE, HELPER_VARIABLE, SESSION_VARIABLE};
use tauminus_domain::{LocalShell, TerminalSize};
use tokio::sync::mpsc;
use tracing::{debug, warn};

/// Read buffer per session. Matches the default output batch so one read can
/// fill one IPC message.
const READ_BUFFER_BYTES: usize = 64 * 1024;
/// Queued output chunks per session: at most 4 x 64 KiB = 256 KiB buffered
/// before the reader blocks. A small queue keeps Ctrl-C responsive during a
/// flood, because less old output stands in front of the prompt.
const EVENT_QUEUE: usize = 4;
/// Queued input messages per session before writers wait.
const INPUT_QUEUE: usize = 64;
/// After the shell exits, how long the waiter lets the reader drain output
/// still in the PTY before reporting the exit.
const EXIT_DRAIN: Duration = Duration::from_millis(200);
/// Files the app must still be able to open for a new terminal to start. A
/// full tab of terminals can start at once, and each needs a few on the way.
#[cfg(unix)]
const FREE_FILES: u64 = 64;

pub use file_stamp::{HeldFile, hold_file};
pub use integration::ShellIntegration;
pub use local_fs::{
    LocalCopyStage, LocalProjectFs, TransferDirectory, create_download_stage,
    local_replacement_supported, move_local_exclusive, publish_download_replacement,
    publish_local_replacement, publish_new_local_file, publish_recorded_local_replacement,
    transfer_recovery,
};
#[cfg(windows)]
pub use local_host::hold_task_agent_directory;
pub use local_host::{
    LocalHost, open_pinned_file, open_regular_transfer_file, open_single_link_file_for_update,
};
pub use shells::NativeShellFinder;

/// Launches local shells with the operating system's PTY.
#[derive(Debug, Default, Clone, Copy)]
pub struct NativePtyLauncher;

impl PtyLauncher for NativePtyLauncher {
    fn launch(
        &self,
        shell: &LocalShell,
        size: TerminalSize,
    ) -> Result<TerminalStream, LaunchError> {
        spawn(command_for(shell), shell, size)
    }
}

/// Launches local shells as [`NativePtyLauncher`] does, and sets a shell
/// that asks for it up with [`ShellIntegration`]. A shell the integration
/// cannot set up starts as asked.
#[derive(Debug, Clone)]
pub struct IntegratedPtyLauncher {
    integration: Arc<ShellIntegration>,
}

impl IntegratedPtyLauncher {
    #[must_use]
    pub fn new(integration: ShellIntegration) -> Self {
        Self {
            integration: Arc::new(integration),
        }
    }

    /// What runs for `shell`, set up as it asks.
    fn command(&self, shell: &LocalShell) -> CommandBuilder {
        let integrated = shell
            .integration
            .then(|| self.integration.apply(shell))
            .flatten();
        command_for(integrated.as_ref().unwrap_or(shell))
    }
}

impl PtyLauncher for IntegratedPtyLauncher {
    fn launch(
        &self,
        shell: &LocalShell,
        size: TerminalSize,
    ) -> Result<TerminalStream, LaunchError> {
        spawn(self.command(shell), shell, size)
    }
}

/// Refuses a new terminal while the app can still open the files its window
/// needs to draw. At the limit itself the web view can end, and every open
/// terminal goes with it.
#[cfg(unix)]
fn leave_files_free() -> io::Result<()> {
    use nix::sys::resource::{Resource::RLIMIT_NOFILE, getrlimit};
    let (limit, _) = getrlimit(RLIMIT_NOFILE)?;
    // Without this folder the OS alone decides, when the terminal starts.
    let Ok(open) = std::fs::read_dir("/dev/fd") else {
        return Ok(());
    };
    if open.count() as u64 + FREE_FILES > limit {
        return Err(nix::errno::Errno::EMFILE.into());
    }
    Ok(())
}

/// Starts `command`, which runs `shell`, on a new PTY.
fn spawn(
    #[cfg_attr(not(windows), expect(unused_mut, reason = "only Windows rewrites it"))]
    mut command: CommandBuilder,
    shell: &LocalShell,
    size: TerminalSize,
) -> Result<TerminalStream, LaunchError> {
    // Every test that opens a terminal does so with the shipped host.
    #[cfg(all(test, windows))]
    console_host::tests::pick_for_tests();
    #[cfg(windows)]
    prepare(&mut command)?;
    #[cfg(windows)]
    let_programs_take_ctrl_c();
    #[cfg(unix)]
    leave_files_free()?;
    let program = command.get_argv().first().map_or_else(
        || "default shell".to_owned(),
        |p| p.to_string_lossy().into_owned(),
    );
    let launch_error = |source: io::Error| LaunchError::Spawn {
        program: program.clone(),
        source,
    };

    let pair = native_pty_system()
        .openpty(pty_size(size))
        .map_err(|e| launch_error(io::Error::other(e)))?;
    // Finish fallible descriptor and thread setup before starting a child.
    let reader = pair.master.try_clone_reader().map_err(io::Error::other)?;
    let readiness = PtyReadiness::new(&*pair.master);
    let writer = pair.master.take_writer().map_err(io::Error::other)?;
    let read_ready = readiness.clone();
    let master = Arc::new(Mutex::new(pair.master));
    let guard = Arc::new(process::ProcessGuard::default());
    #[cfg(unix)]
    let terminal = Arc::clone(&master);
    let (events_tx, events_rx) = mpsc::channel(EVENT_QUEUE);
    let (input_tx, input_rx) = mpsc::channel(INPUT_QUEUE);
    // Closed by the reader when it stops, so the waiter knows the PTY is
    // drained.
    let (reader_done_tx, reader_done_rx) = std_mpsc::channel::<()>();

    // A process can redraw as soon as the resize syscall succeeds. Keep its
    // bytes behind the geometry frame on the same display channel.
    let writer_events = Arc::new(Mutex::new(events_tx.clone()));
    let reader_events = Arc::clone(&writer_events);
    thread::Builder::new()
        .name("pty-reader".into())
        .spawn(move || read_loop(reader, &reader_events, reader_done_tx, &read_ready))?;
    thread::Builder::new()
        .name("pty-writer".into())
        .spawn(move || {
            write_loop(
                |size| {
                    master
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .resize(pty_size(size))
                },
                writer,
                input_rx,
                &readiness,
                &writer_events,
            );
        })?;
    let (started, waiting) = std_mpsc::channel();
    let waiting_guard = Arc::clone(&guard);
    thread::Builder::new()
        .name("pty-waiter".into())
        .spawn(move || {
            let Ok(child) = waiting.recv() else { return };
            let (code, signal) = process::wait_for_exit(child, &waiting_guard);
            let _ = reader_done_rx.recv_timeout(EXIT_DRAIN);
            let _ = events_tx.blocking_send(TerminalEvent::Exited { code, signal });
        })?;

    let child = pair.slave.spawn_command(command).map_err(|error| {
        // The OS rejects a vanished cwd at spawn. Distinguish it from
        // an unavailable executable so the pane can offer a new folder.
        if let Some(path) = &shell.cwd
            && let Err(source) = std::fs::read_dir(path)
        {
            return LaunchError::FolderUnavailable {
                path: path.clone(),
                source,
            };
        }
        launch_error(io::Error::other(error))
    })?;
    // The child holds its own copy of the slave side. Closing ours lets the
    // reader see EOF when the child exits.
    drop(pair.slave);

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    let root = observable(shell)
        .then(|| child.process_id())
        .flatten()
        .and_then(register_root);
    let terminator = PtyTerminator {
        guard,
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        root,
        killer: Mutex::new(child.clone_killer()),
        #[cfg(unix)]
        shell_pid: child.process_id().and_then(|pid| i32::try_from(pid).ok()),
        #[cfg(windows)]
        shell_pid: child.process_id(),
        #[cfg(unix)]
        master: terminal,
    };

    started
        .send(child)
        .expect("waiter is waiting for the child");
    Ok(TerminalStream {
        input: input_tx,
        events: events_rx,
        terminator: Box::new(terminator),
    })
}

/// Ends the shell the way closing a terminal window does.
///
/// `terminate` sends SIGHUP to the terminal's foreground process group and to
/// the shell's group, so a running `sleep` or `vim` ends with the shell.
/// `kill` sends SIGKILL to the same groups, for shells that ignore SIGHUP. On
/// Windows both terminate the shell process, and closing the pseudo console
/// ends its clients. Both do nothing once the shell has been reaped.
///
/// Dropping the terminator terminates the shell: once the session's owner is
/// gone, nothing can read its output.
struct PtyTerminator {
    guard: Arc<process::ProcessGuard>,
    killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
    #[cfg(unix)]
    shell_pid: Option<i32>,
    /// The shell's process, whose descendants are what runs in front of it.
    #[cfg(windows)]
    shell_pid: Option<u32>,
    /// The passive observer's root for this shell, forgotten with the session.
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    root: Option<foreground::roots::RootLease>,
    /// Read for the terminal's foreground process group, which only Unix has.
    #[cfg(unix)]
    master: Arc<Mutex<Box<dyn MasterPty + Send>>>,
}

impl PtyTerminator {
    fn end(&self, ending: process::Ending) {
        // Lock order: guard, then master. The writer takes only the master and
        // the waiter only the guard, so this cannot deadlock.
        self.guard.while_alive(|| {
            #[cfg(unix)]
            {
                let foreground = self
                    .master
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .process_group_leader();
                process::signal_groups(foreground, self.shell_pid, ending);
            }
            if cfg!(windows) || ending == process::Ending::HangUp {
                process::kill_with(&self.killer);
            }
        });
    }
}

impl Terminator for PtyTerminator {
    fn terminate(&self) {
        self.end(process::Ending::HangUp);
    }

    fn kill(&self) {
        self.end(process::Ending::Kill);
    }

    fn foreground(&self) -> Foreground {
        #[cfg(windows)]
        {
            self.shell_pid.map(foreground::below).unwrap_or_default()
        }
        #[cfg(target_os = "linux")]
        {
            let leader = self
                .master
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .process_group_leader();
            foreground::in_front(leader, self.shell_pid)
        }
        #[cfg(target_os = "macos")]
        {
            let (leader, tty) = {
                let master = self.master.lock().unwrap_or_else(PoisonError::into_inner);
                (master.process_group_leader(), master.tty_name())
            };
            foreground::macos::in_front(leader, self.shell_pid, tty.as_deref())
        }
        #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
        {
            Foreground::Idle
        }
    }

    fn probe_root(&self) -> Option<ProbeRoot> {
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        {
            self.root.as_ref().map(foreground::roots::RootLease::root)
        }
        #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
        {
            None
        }
    }
}

/// Whether a shell's processes are this machine's to observe: a terminal the
/// user types in, with Shell integration on or off, not an agent or a
/// transport client, and not WSL, whose processes live in another kernel's
/// tree (#1053).
///
/// WSL starts from `wsl.exe`, from the `bash.exe` Windows ships (in
/// `System32`, `SysWOW64` or `Sysnative`, or the bare name, as
/// [`integration::wsl_bash`] reads it), and from a distro's launcher such
/// as `ubuntu.exe`. Distro launchers and `bash.exe` are app execution
/// aliases in `WindowsApps`, so no alias there gets a root except
/// PowerShell's own. This machine sees only that launcher: a Linux run's
/// identity would need a reader inside the distro, which the observer never
/// starts, so a WSL pane has no root and stays on the legacy path with
/// [`UnsupportedReason::Remote`].
fn observable(shell: &LocalShell) -> bool {
    if !shell.typed {
        return false;
    }
    let Some(program) = shell.program.as_deref() else {
        return true;
    };
    let lower = program.to_ascii_lowercase().replace('/', "\\");
    let name = lower.rsplit('\\').next().unwrap_or_default();
    let stem = name.strip_suffix(".exe").unwrap_or(name);
    let transport = matches!(
        stem,
        "wsl" | "wslhost" | "ssh" | "mosh-client" | "plink" | "telnet"
    );
    // Elsewhere a bare `bash` is the system's own.
    let bare = !program.contains(['/', '\\']);
    let wsl_bash = stem == "bash" && integration::wsl_bash(&lower) && (cfg!(windows) || !bare);
    let alias = lower.contains("\\windowsapps\\") && !matches!(stem, "pwsh" | "powershell");
    !(transport || wsl_bash || alias)
}

/// The process adapter for This computer's shells (ADR 0051): the one the
/// observer reads the roots of [`Terminator::probe_root`] with. Windows,
/// Linux and macOS have one; elsewhere it reports
/// [`UnsupportedReason::Platform`].
#[must_use]
pub fn local_probe() -> Arc<dyn ForegroundProbe> {
    #[cfg(windows)]
    {
        windows_probe().clone()
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        group_probe().clone()
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        Arc::new(NoProbe)
    }
}

/// Mints the observer's root for a shell this machine started.
#[cfg(windows)]
fn register_root(pid: u32) -> Option<foreground::roots::RootLease> {
    windows_probe().register(pid)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn register_root(pid: u32) -> Option<foreground::roots::RootLease> {
    group_probe().register(pid)
}

#[cfg(target_os = "linux")]
type Processes = foreground::linux::Procfs;
#[cfg(target_os = "macos")]
type Processes = foreground::libproc::Libproc;

#[cfg(any(target_os = "linux", target_os = "macos"))]
type LocalGroupProbe = foreground::group::GroupProbe<Processes>;

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn group_probe() -> &'static Arc<LocalGroupProbe> {
    static PROBE: std::sync::OnceLock<Arc<LocalGroupProbe>> = std::sync::OnceLock::new();
    PROBE.get_or_init(|| Arc::new(foreground::group::GroupProbe::new(Processes::default())))
}

#[cfg(windows)]
type WindowsProbe = foreground::probe::Probe<foreground::windows::Win32>;

#[cfg(windows)]
fn windows_probe() -> &'static Arc<WindowsProbe> {
    static PROBE: std::sync::OnceLock<Arc<WindowsProbe>> = std::sync::OnceLock::new();
    PROBE.get_or_init(|| {
        Arc::new(foreground::probe::Probe::new(
            foreground::windows::Win32::default(),
        ))
    })
}

/// A platform with no native adapter yet: no root is ever minted.
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
struct NoProbe;

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
impl ForegroundProbe for NoProbe {
    fn capability(&self) -> ObserverCapability {
        ObserverCapability::Unsupported(UnsupportedReason::Platform)
    }

    fn read(&self, roots: &[ProbeRoot]) -> Vec<ForegroundRead> {
        vec![ForegroundRead::Unavailable(Unavailable::RootUnknown); roots.len()]
    }

    fn watch_exit(
        &self,
        _process: ProcessIdentity,
        _exited: ExitCallback,
    ) -> Result<Box<dyn ExitWatch>, ExitWatchError> {
        Err(ExitWatchError::Unavailable(Unavailable::RootUnknown))
    }
}

impl Drop for PtyTerminator {
    fn drop(&mut self) {
        self.terminate();
    }
}

/// Variables that the `AppImage` launcher sets for the app itself. A shell that
/// inherits them loads the app's bundled libraries instead of the system's.
const APPIMAGE_VARIABLES: &[&str] = &[
    "APPDIR",
    "APPIMAGE",
    "ARGV0",
    "OWD",
    "LD_LIBRARY_PATH",
    "GDK_PIXBUF_MODULE_FILE",
    "GIO_MODULE_DIR",
    "GSETTINGS_SCHEMA_DIR",
    "GST_PLUGIN_SYSTEM_PATH",
    "GST_PLUGIN_SYSTEM_PATH_1_0",
    "GTK_PATH",
    "GTK_IM_MODULE_FILE",
    "PYTHONHOME",
    "PYTHONPATH",
];

fn command_for(shell: &LocalShell) -> CommandBuilder {
    let mut command = match &shell.program {
        Some(program) => {
            let mut command = CommandBuilder::new(program);
            command.args(&shell.args);
            command
        }
        // Unix starts the login shell as portable-pty does (`-zsh`, so the
        // profile runs); Windows starts PowerShell (spec 4.5).
        None if cfg!(windows) => CommandBuilder::new(shells::default_program()),
        None => CommandBuilder::new_default_prog(),
    };
    if let Some(cwd) = &shell.cwd {
        command.cwd(cwd);
        // MSYS2's and Cygwin's /etc/profile change to HOME unless told the
        // shell starts where it was asked; Git for Windows' stays anyway.
        if cfg!(windows) && shell.program.as_deref().is_some_and(is_posix_port) {
            command.env("CHERE_INVOKING", "1");
        }
    }
    remove_launcher_environment(&mut command);
    command.env("TERM", "xterm-256color");
    command.env("COLORTERM", "truecolor");
    for (name, value) in &shell.env {
        command.env(name, value);
    }
    command
}

/// A Windows build of a POSIX shell (Git Bash, MSYS2, Cygwin), by its file
/// name.
fn is_posix_port(program: &str) -> bool {
    let name = program
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(program)
        .to_ascii_lowercase();
    matches!(name.as_str(), "bash.exe" | "zsh.exe" | "fish.exe")
}

/// A process inherits whether its parent ignores Ctrl+C. The app's own
/// parent may ignore it (a launcher started with `CREATE_NEW_PROCESS_GROUP`
/// does), and every shell and program in a terminal would then ignore the
/// Ctrl+C its `ConPTY` raises. The app handles no console Ctrl+C of its own,
/// so it stops ignoring it before each shell starts; the call is idempotent.
#[cfg(windows)]
#[expect(
    unsafe_code,
    reason = "SetConsoleCtrlHandler has no safe binding in the dependency tree"
)]
fn let_programs_take_ctrl_c() {
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
    // SAFETY: a null handler with FALSE only clears this process's
    // ignore-Ctrl+C flag; no callback is registered.
    if unsafe { SetConsoleCtrlHandler(None, 0) } == 0 {
        warn!(
            error = %io::Error::last_os_error(),
            "programs in a terminal may ignore Ctrl+C"
        );
    }
}

/// Resolves once where `command` starts and what it starts, and checks the
/// one for the other. The folder is fixed as the holder finds it: the one
/// named, else the user's, else the app's. A folder that cannot be read is
/// told as such, whatever else failed, so the pane can offer another.
#[cfg(windows)]
fn prepare(command: &mut CommandBuilder) -> Result<(), LaunchError> {
    prepare_in(
        command,
        &Folders {
            is_dir: &|folder| folder.is_dir(),
            read: &|folder| std::fs::read_dir(folder).map(drop),
        },
    )
}

/// How [`prepare`] looks at folders. A test answers for folders on other
/// machines without reaching them, and counts what is asked.
#[cfg(windows)]
struct Folders<'a> {
    is_dir: &'a dyn Fn(&std::path::Path) -> bool,
    read: &'a dyn Fn(&std::path::Path) -> io::Result<()>,
}

/// [`prepare`], looking at folders through `folders`.
#[cfg(windows)]
fn prepare_in(command: &mut CommandBuilder, folders: &Folders<'_>) -> Result<(), LaunchError> {
    if let Some(folder) = held::start_folder_in(command, folders.is_dir) {
        command.cwd(folder);
    }
    let starts = quote_for_batch(command)
        .map_err(|error| unreadable_folder(command, folders.read).unwrap_or(error))?;
    check_cmd_working_directory(command, starts.as_deref())
}

/// The folder `command` starts in, when it cannot be read. A folder on
/// another machine is not reached for this.
#[cfg(windows)]
fn unreadable_folder(
    command: &CommandBuilder,
    read: &dyn Fn(&std::path::Path) -> io::Result<()>,
) -> Option<LaunchError> {
    let path = std::path::Path::new(command.get_cwd()?);
    if on_another_machine(path) {
        return None;
    }
    let source = read(path).err()?;
    Some(LaunchError::FolderUnavailable {
        path: path.to_owned(),
        source,
    })
}

/// Whether `path` is a folder on another machine, as `\\server\share` or
/// `\\?\UNC\server\share`, by its name alone.
#[cfg(windows)]
fn on_another_machine(path: &std::path::Path) -> bool {
    use std::path::{Component, Prefix};
    matches!(path.components().next(), Some(Component::Prefix(prefix))
        if matches!(prefix.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..)))
}

/// What `command` starts, as [`quote_for_batch`] would choose it, without
/// changing it: cmd.exe for a batch file. Nothing for the app's own shell.
#[cfg(windows)]
pub(crate) fn starts_as(command: &CommandBuilder) -> Option<std::path::PathBuf> {
    use std::path::Path;
    if command.is_default_prog() {
        return None;
    }
    let program = resolved(command).unwrap_or_else(|| command.get_argv()[0].clone());
    let named = Path::new(&program)
        .is_absolute()
        .then(|| std::path::absolute(&program).ok())
        .flatten()
        .unwrap_or_else(|| program.into());
    if tauminus_domain::windows_command::is_batch(&named.to_string_lossy()) {
        return Some(system_cmd().unwrap_or_else(|_| "cmd.exe".into()));
    }
    Some(named)
}

/// The program `command` names, found as the holder finds it, so a held
/// terminal starts what this one would: see
/// [`tauminus_domain::windows_command::find_program`]. Nothing when it is
/// not found, or when its name, `PATH` or folder is not text and so cannot
/// be looked for that way.
#[cfg(windows)]
pub(crate) fn resolved(command: &CommandBuilder) -> Option<std::ffi::OsString> {
    use std::ffi::OsStr;
    let name = command.get_argv()[0].to_str()?;
    let cwd = held::start_folder(command)?.into_string().ok()?;
    let env = |key: &str| command.get_env(key).and_then(OsStr::to_str);
    tauminus_domain::windows_command::find_program(
        name,
        env("PATH"),
        env("PATHEXT"),
        &cwd,
        |file| std::path::Path::new(file).is_file(),
    )
    .map(Into::into)
}

/// Even when `CreateProcessW` accepts a UNC cwd, cmd.exe silently changes to
/// the Windows directory. Other shells, including PowerShell, can retain it.
/// `starts` is the program that starts, as [`quote_for_batch`] chose it:
/// cmd.exe for a batch file, however its name is spelled.
#[cfg(windows)]
fn check_cmd_working_directory(
    command: &CommandBuilder,
    starts: Option<&std::path::Path>,
) -> Result<(), LaunchError> {
    use std::ffi::OsStr;
    use std::path::Path;
    let Some(path) = command.get_cwd().map(Path::new) else {
        return Ok(());
    };
    if on_another_machine(path) {
        // The app's own shell when nothing was named.
        let program = starts
            .map(Path::as_os_str)
            .or_else(|| command.get_env("ComSpec"))
            .unwrap_or(OsStr::new("cmd.exe"));
        if tauminus_domain::windows_command::is_cmd(&Path::new(program).to_string_lossy()) {
            return Err(LaunchError::FolderUnavailable {
                path: path.to_owned(),
                source: io::Error::new(
                    io::ErrorKind::Unsupported,
                    "cmd.exe cannot start in a UNC folder",
                ),
            });
        }
    }
    Ok(())
}

/// Starts the program `command` names as resolved once, so what is checked
/// here is what starts. Windows runs a batch file through cmd.exe, which
/// reads the command line by rules of its own: `&` there would start a
/// second command and `%NAME%` would be replaced. A batch file starts through
/// the system's cmd.exe with a line that hands it each argument as it is.
///
/// Gives what starts, as Windows reads its name; nothing for the app's own
/// shell.
#[cfg(windows)]
fn quote_for_batch(
    command: &mut CommandBuilder,
) -> Result<Option<std::path::PathBuf>, LaunchError> {
    use std::path::Path;
    use tauminus_domain::windows_command;
    if command.is_default_prog() {
        return Ok(None);
    }
    let found = resolved(command);
    let program = found
        .clone()
        .unwrap_or_else(|| command.get_argv()[0].clone());
    // As Windows reads it: `x.cmd\.` and `x.cmd .` are `x.cmd`.
    let full = Path::new(&program)
        .is_absolute()
        .then(|| std::path::absolute(&program).ok())
        .flatten();
    let named = full
        .as_ref()
        .map_or(program.as_os_str(), |full| full.as_os_str());
    if !windows_command::is_batch(&named.to_string_lossy()) {
        let starts = std::path::PathBuf::from(named);
        // Not found that way, as with a `PATH` that is not text: the
        // system's own search, which takes any name, looks for it.
        if found.is_some() {
            command.launch_as(program, None);
        }
        return Ok(Some(starts));
    }
    let refused = |source: io::Error| LaunchError::Spawn {
        program: named.to_string_lossy().into_owned(),
        source,
    };
    let invalid = |why: &str| refused(io::Error::new(io::ErrorKind::InvalidInput, why));
    // cmd.exe would look for a name it is given in the folder first.
    let script = full
        .as_deref()
        .filter(|full| full.is_file())
        .ok_or_else(|| refused(io::ErrorKind::NotFound.into()))?
        .to_str()
        .ok_or_else(|| invalid("a batch file's path is not Unicode"))?;
    let args = command.get_argv()[1..]
        .iter()
        .map(|arg| {
            arg.to_str()
                .ok_or_else(|| invalid("an argument for a batch file is not Unicode"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let line = windows_command::batch_command_line(script, &args)
        .map_err(|why| refused(io::Error::new(io::ErrorKind::InvalidInput, why)))?;
    let cmd = system_cmd().map_err(refused)?;
    command.launch_as(cmd.clone().into_os_string(), Some(line.into()));
    Ok(Some(cmd))
}

/// The system's own cmd.exe. Not `ComSpec`, which names whatever the
/// environment says.
#[cfg(windows)]
#[expect(
    unsafe_code,
    reason = "GetSystemDirectoryW has no safe binding in the dependency tree"
)]
fn system_cmd() -> io::Result<std::path::PathBuf> {
    use std::os::windows::ffi::OsStringExt as _;
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
    let mut folder = [0_u16; 261];
    let length = u32::try_from(folder.len()).unwrap_or(u32::MAX);
    // SAFETY: the buffer is live and `length` units long.
    let written = unsafe { GetSystemDirectoryW(folder.as_mut_ptr(), length) };
    let folder = usize::try_from(written)
        .ok()
        .and_then(|n| folder.get(..n))
        .filter(|folder| !folder.is_empty())
        .ok_or_else(io::Error::last_os_error)?;
    Ok(std::path::PathBuf::from(std::ffi::OsString::from_wide(folder)).join("cmd.exe"))
}

fn remove_launcher_environment(command: &mut CommandBuilder) {
    // An app that was started in a terminal of Tauminus has that terminal's
    // names, which are not the new one's (#1187).
    for name in [SESSION_VARIABLE, ENDPOINT_VARIABLE, HELPER_VARIABLE] {
        command.env_remove(name);
    }
    if command.get_env("APPIMAGE").is_some() {
        for name in APPIMAGE_VARIABLES {
            command.env_remove(name);
        }
    }
}

fn pty_size(size: TerminalSize) -> PtySize {
    PtySize {
        rows: size.rows(),
        cols: size.cols(),
        pixel_width: 0,
        pixel_height: 0,
    }
}

/// Moves PTY output into the event queue until EOF. `_drained` is dropped
/// when the loop returns, which tells the waiter the PTY is drained.
fn read_loop(
    mut reader: Box<dyn Read + Send>,
    events: &Mutex<mpsc::Sender<TerminalEvent>>,
    _drained: std_mpsc::Sender<()>,
    readiness: &PtyReadiness,
) {
    // Linux faults in only the pages a PTY writes. Keep the full read size
    // so that a final burst can queue ahead of the child's exit in one event.
    #[cfg(target_os = "linux")]
    if let Ok(mut pages) = memmap2::MmapMut::map_anon(READ_BUFFER_BYTES) {
        return read_into(&mut *reader, events, readiness, &mut pages);
    }
    read_into(
        &mut *reader,
        events,
        readiness,
        &mut vec![0; READ_BUFFER_BYTES],
    );
}

fn read_into(
    reader: &mut dyn Read,
    events: &Mutex<mpsc::Sender<TerminalEvent>>,
    readiness: &PtyReadiness,
    buffer: &mut [u8],
) {
    loop {
        match reader.read(buffer) {
            Ok(0) => return,
            Ok(n) => {
                let bytes = buffer[..n].to_vec();
                if events
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .blocking_send(TerminalEvent::Output(bytes))
                    .is_err()
                {
                    // The session is gone; its terminator has ended the shell.
                    return;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock && readiness.wait(false).is_ok() => {}
            // Linux reports EIO on the master once the slave side closes.
            Err(e) => {
                debug!(error = %e, "pty read ended");
                return;
            }
        }
    }
}

fn write_loop<E: std::fmt::Display>(
    resize: impl Fn(TerminalSize) -> Result<(), E>,
    mut writer: Box<dyn Write + Send>,
    mut input: mpsc::Receiver<TerminalInput>,
    readiness: &PtyReadiness,
    events: &Mutex<mpsc::Sender<TerminalEvent>>,
) {
    while let Some(message) = input.blocking_recv() {
        let (message, delivery) = message.split_delivery();
        let written = match message {
            TerminalInput::Pending(..) => unreachable!("delivery unwrapped at writer"),
            TerminalInput::SecretBytes(bytes) => {
                write_input(&mut writer, &bytes, delivery.as_ref(), readiness)
            }
            TerminalInput::Data(bytes) => {
                write_input(&mut writer, &bytes, delivery.as_ref(), readiness)
            }
            // A local shell speaks the system's UTF-8.
            TerminalInput::Text(text) => {
                write_input(&mut writer, text.as_bytes(), delivery.as_ref(), readiness)
            }
            // Wiped when it drops, after the write.
            TerminalInput::Secret(secret) => {
                write_input(&mut writer, secret.as_bytes(), delivery.as_ref(), readiness)
            }
            TerminalInput::Resize(size) => {
                if delivery.as_ref().is_some_and(InputDelivery::is_conditional) {
                    continue;
                }
                let events = events.lock().unwrap_or_else(PoisonError::into_inner);
                let resized = if let Some(guard) = &delivery {
                    let Poll::Ready(Some(result)) =
                        guard.poll_start(|| Poll::Ready(resize(size)), Result::is_ok)
                    else {
                        continue;
                    };
                    result
                } else {
                    resize(size)
                };
                match resized {
                    Ok(()) => {
                        if events.blocking_send(TerminalEvent::Resized(size)).is_err() {
                            return;
                        }
                    }
                    Err(e) => warn!(error = %e, "pty resize failed"),
                }
                continue;
            }
        };
        if let Err(e) = written {
            // The agent that sent it hears that the terminal did not take it.
            if let Some(delivery) = &delivery {
                delivery.failed();
            }
            debug!(error = %e, "pty write failed; shell has exited");
            return;
        }
    }
}

/// Configure the input transport before the writer is taken. Unix shares
/// the open file description with the reader. `ConPTY` changes only the
/// input pipe's write end. Ordinary writes wait outside the gate.
#[derive(Clone, Default)]
struct PtyReadiness {
    #[cfg(unix)]
    descriptor: Option<Arc<std::os::fd::OwnedFd>>,
    #[cfg(windows)]
    immediate: bool,
}

impl PtyReadiness {
    #[cfg(unix)]
    fn new(master: &dyn MasterPty) -> Self {
        use nix::fcntl::{FcntlArg, OFlag, fcntl};
        use std::os::fd::AsRawFd as _;
        let descriptor = master.as_fd().and_then(|borrowed| {
            let file = borrowed.try_clone_to_owned().ok()?;
            let fd = file.as_raw_fd();
            let flags = OFlag::from_bits_retain(fcntl(fd, FcntlArg::F_GETFL).ok()?);
            fcntl(fd, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK)).ok()?;
            Some(Arc::new(file))
        });
        Self { descriptor }
    }

    #[cfg(windows)]
    fn new(master: &dyn MasterPty) -> Self {
        Self {
            immediate: master.set_input_nonblocking().is_ok(),
        }
    }

    #[cfg(not(any(unix, windows)))]
    fn new(_: &dyn MasterPty) -> Self {
        Self {}
    }

    fn nonblocking(&self) -> bool {
        #[cfg(unix)]
        {
            self.descriptor.is_some()
        }
        #[cfg(windows)]
        {
            self.immediate
        }
        #[cfg(not(any(unix, windows)))]
        {
            false
        }
    }

    #[cfg(unix)]
    fn wait(&self, writing: bool) -> io::Result<()> {
        use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
        use std::os::fd::AsFd as _;
        let file = self.descriptor.as_ref().ok_or(io::ErrorKind::WouldBlock)?;
        let mut fds = [PollFd::new(
            file.as_fd(),
            if writing {
                PollFlags::POLLOUT
            } else {
                PollFlags::POLLIN
            },
        )];
        loop {
            match poll(&mut fds, PollTimeout::NONE) {
                Err(nix::errno::Errno::EINTR) => {}
                result => return result.map(|_| ()).map_err(io::Error::from),
            }
        }
    }

    #[cfg(windows)]
    #[expect(
        clippy::disallowed_methods,
        reason = "only the pty-reader and pty-writer threads wait here, never an async worker"
    )]
    fn wait(&self, writing: bool) -> io::Result<()> {
        if writing && self.immediate {
            // A synchronous PIPE_NOWAIT write returns zero when its buffer is full.
            // Only a manual write or an already admitted tail may wait for room.
            thread::sleep(Duration::from_millis(4));
            return Ok(());
        }
        Err(io::ErrorKind::WouldBlock.into())
    }

    #[cfg(not(any(unix, windows)))]
    fn wait(&self, _writing: bool) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

fn write_input(
    writer: &mut dyn Write,
    mut bytes: &[u8],
    delivery: Option<&InputDelivery>,
    readiness: &PtyReadiness,
) -> io::Result<()> {
    if let Some(guard) = delivery.filter(|d| d.is_conditional() || d.is_controller()) {
        if !readiness.nonblocking() {
            if guard.is_conditional() {
                guard.skip_busy();
            } else {
                let _ = guard.poll_start(|| Poll::Ready(false), |sent| *sent);
            }
            return Ok(());
        }
        loop {
            match guard.poll_start(
                || match writer.write(bytes) {
                    #[cfg(windows)]
                    Ok(0) if !bytes.is_empty() => Poll::Pending,
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        ) =>
                    {
                        Poll::Pending
                    }
                    sent => Poll::Ready(sent),
                },
                |result| matches!(result, Ok(n) if *n > 0),
            ) {
                Poll::Ready(Some(Ok(0))) if !bytes.is_empty() => {
                    return Err(io::ErrorKind::WriteZero.into());
                }
                Poll::Ready(Some(Ok(n))) => {
                    bytes = &bytes[n..];
                    break;
                }
                Poll::Ready(Some(Err(e))) => return Err(e),
                Poll::Ready(None) => return Ok(()),
                Poll::Pending if guard.is_controller() => {
                    // A full pipe might never become writable after this view closes.
                    thread::park_timeout(Duration::from_millis(4));
                }
                Poll::Pending => break,
            }
        }
    }
    let written = (|| {
        while !bytes.is_empty() {
            match writer.write(bytes) {
                #[cfg(windows)]
                Ok(0) if readiness.nonblocking() => readiness.wait(true)?,
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => bytes = &bytes[n..],
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => readiness.wait(true)?,
                Err(e) => return Err(e),
            }
        }
        writer.flush()
    })();
    if let Some(delivery) = delivery {
        if written.is_ok() {
            delivery.finished();
        } else {
            delivery.failed_tail();
        }
    }
    written
}

#[cfg(test)]
mod tests;

/// Whether a test fixture whose name is not UTF-8 was made. APFS and HFS+
/// refuse such a name with `EILSEQ`, so no local file on macOS has one and
/// the test checks the rest without it. Any other failure fails the test.
#[cfg(all(test, unix))]
fn made_non_utf8(result: io::Result<()>) -> bool {
    match result {
        Ok(()) => true,
        Err(error) if error.raw_os_error() == Some(nix::libc::EILSEQ) => false,
        Err(error) => panic!("{error}"),
    }
}
