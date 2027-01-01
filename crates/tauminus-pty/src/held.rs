// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Local shells that go on without the app (ADR 0053): each runs in a holder,
//! a process of the guard helper that owns its terminal. This starts holders,
//! reaches them over their sockets, and finds them again.
//!
//! Where a holder cannot be used, the shell runs on the app's own terminal
//! as before and ends with the app.

#[cfg(windows)]
mod windows;

use std::ffi::OsStr;
use std::io::{self, Read as _, Write as _};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use portable_pty::CommandBuilder;
use tauminus_app::held::{
    DialError, Dialled, HeldError, HeldSession, HeldTerminal, HistoryLimit, HolderDial, Looks,
    attach, profile,
};
use tauminus_app::held_host::{kept_session_listing, nothing_runs};
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use tauminus_app::ports::ProbeRoot;
use tauminus_app::ports::{
    BoxFuture, Foreground, HeldNote, KeptSession, KeptShells, KeptState, LaunchError, PtyLauncher,
    TerminalStream,
};
use tauminus_domain::hold::{
    FOLDER, HeldId, Launch, Launched, Nonce, Profile, Secret, StartFailure, TOLD, Upgrade,
};
use tauminus_domain::{LocalShell, SessionId, TerminalSize};
#[cfg(unix)]
use tokio::net::UnixStream;
use tokio::sync::watch;
use tracing::{debug, warn};

use crate::{IntegratedPtyLauncher, foreground};

/// A holder answers at once. One that takes longer than this never will.
const ANSWER: Duration = Duration::from_secs(10);
/// How long to try a socket again. A holder that is gone is known at once by
/// its lock, so one that only does not answer is stopped, or the computer is
/// busy.
const PATIENCE: Duration = Duration::from_hours(1);
/// How long the list of holders may take. The helper gives all of them
/// together less than this to answer.
const LISTING: Duration = Duration::from_secs(20);

/// Gives the helper this build carries, checked, or `None` without one.
pub type HelperPath = Arc<dyn Fn() -> Option<PathBuf> + Send + Sync>;
/// Gives this user's own key, from which every session's secret comes.
pub type OwnKey = Arc<dyn Fn() -> Result<Secret, String> + Send + Sync>;

#[cfg(test)]
trait TestHolder: Send + Sync {
    fn start(&self, launch: &Launch) -> Result<u32, String>;
    fn connect(&self, id: HeldId) -> BoxFuture<'_, Result<Dialled, DialError>>;
}

/// The folder of the holders, and the helper that keeps it.
#[derive(Clone)]
struct Holders {
    helper: HelperPath,
    folder: PathBuf,
    #[cfg(test)]
    fake: Option<Arc<dyn TestHolder>>,
}

impl Holders {
    fn command(&self, mode: &str, id: Option<HeldId>) -> Option<Command> {
        let mut command = Command::new((self.helper)()?);
        command
            .arg(mode)
            .arg("--folder")
            .arg(&self.folder)
            .args(id.map(|id| id.to_string()))
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::null())
            .stderr(Stdio::piped());
        no_window(&mut command);
        Some(command)
    }

    /// Removes what is left of `id`. The helper refuses while its holder may
    /// live, or its program, unless the user was `told` of that. Blocks.
    fn forget(&self, id: HeldId, told: bool) -> bool {
        if told
            && self
                .run("hold-forget", id, Some(TOLD))
                .is_some_and(|(done, _)| done)
        {
            return true;
        }
        // An older helper does not know the option.
        self.run("hold-forget", id, None)
            .is_some_and(|(done, _)| done)
    }

    /// Ends whatever holds `id`. True when nothing of it runs any more.
    /// Blocks, for some seconds when it does not react.
    fn end(&self, id: HeldId) -> bool {
        // Only the stop itself can say that nothing was left to end. A list may
        // leave the session out.
        let over = self
            .run("hold-stop", id, None)
            .is_some_and(|(done, said)| done || nothing_runs(&said));
        if over {
            self.forget(id, false);
        }
        over
    }

    fn list(&self, limit: Duration) -> Result<Vec<KeptSession>, String> {
        self.listing(limit).map(|(sessions, _)| sessions)
    }

    fn listing(&self, limit: Duration) -> Result<(Vec<KeptSession>, bool), String> {
        let command = self
            .command("hold-list", None)
            .ok_or("this build has no helper")?;
        let mut command = tokio::process::Command::from(command);
        command.kill_on_drop(true);
        // A system that starts no programs for now must not hold up the app.
        // The caller's runtime may be one that keeps no time while this blocks.
        let out = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?
            .block_on(async { tokio::time::timeout(limit, command.output()).await })
            .map_err(|_| "the helper does not answer")?
            .map_err(|error| error.to_string())?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_owned());
        }
        Ok(kept_session_listing(&String::from_utf8_lossy(&out.stdout)))
    }

    /// Whether the helper did it, and what it printed. `None` when it did not
    /// run.
    fn run(&self, mode: &str, id: HeldId, option: Option<&str>) -> Option<(bool, String)> {
        let mut command = self.command(mode, Some(id))?;
        command.args(option);
        #[expect(
            clippy::disallowed_methods,
            reason = "callers run this off the async workers"
        )]
        match command.output() {
            Ok(out) => {
                let done = out.status.success();
                if !done {
                    let why = String::from_utf8_lossy(&out.stderr);
                    debug!(%id, mode, why = why.trim(), "the helper refused");
                }
                Some((done, String::from_utf8_lossy(&out.stdout).into_owned()))
            }
            Err(error) => {
                warn!(%id, mode, %error, "the helper did not start");
                None
            }
        }
    }

    fn dial(&self, id: HeldId) -> Arc<SocketDial> {
        Arc::new(SocketDial {
            holders: self.clone(),
            id,
            observed: AtomicBool::new(false),
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            root: std::sync::OnceLock::new(),
        })
    }
}

/// Starts local shells in holders, and finds the ones that still run.
pub struct HeldPtyLauncher {
    plain: IntegratedPtyLauncher,
    holders: Holders,
    key: OwnKey,
    history: HistoryLimit,
    known: Mutex<Option<Secret>>,
    /// This run of the app, as holders know it.
    client: [u8; 16],
    /// `None` until the page said its colours.
    profile: watch::Sender<Option<Profile>>,
}

impl std::fmt::Debug for HeldPtyLauncher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeldPtyLauncher")
            .field("folder", &self.holders.folder)
            .finish_non_exhaustive()
    }
}

impl HeldPtyLauncher {
    /// `home` is where the holders' folder is made.
    ///
    /// # Errors
    /// When the system gives no random bytes.
    pub fn new(
        plain: IntegratedPtyLauncher,
        home: &Path,
        helper: HelperPath,
        key: OwnKey,
        history: HistoryLimit,
    ) -> io::Result<Self> {
        // The helper adds the machine's name except on macOS and Windows,
        // where a home folder is the machine's own.
        #[cfg(target_os = "macos")]
        let folder = home.join(FOLDER);
        // With the separators of the system, as the user sees the path.
        #[cfg(windows)]
        let folder: PathBuf = home.join(FOLDER).components().collect();
        #[cfg(not(any(target_os = "macos", windows)))]
        let folder = home.join(FOLDER).join(machine());
        Ok(Self {
            plain,
            holders: Holders {
                helper,
                folder,
                #[cfg(test)]
                fake: None,
            },
            key,
            history,
            known: Mutex::default(),
            client: random()?,
            profile: watch::Sender::new(None),
        })
    }

    /// The own key, read once: the system may ask the user each time.
    fn secret(&self, id: HeldId) -> Result<Secret, String> {
        let mut known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(key) = &*known {
            return Ok(key.of_session(id));
        }
        let key = (self.key)()?;
        let secret = key.of_session(id);
        *known = Some(key);
        Ok(secret)
    }

    fn session(&self, id: HeldId, size: Option<TerminalSize>) -> Result<HeldSession, String> {
        Ok(HeldSession {
            id,
            secret: self.secret(id)?,
            size,
            client: self.client,
            profile: Some(self.profile.subscribe()),
        })
    }

    fn try_held(
        &self,
        id: SessionId,
        command: &CommandBuilder,
        shell: &LocalShell,
        size: TerminalSize,
        note: &HeldNote,
    ) -> Result<TerminalStream, Unheld> {
        let not = |why: String| Unheld::Plain(why);
        let helper =
            (self.holders.helper)().ok_or_else(|| not("this build has no helper".into()))?;
        #[cfg(unix)]
        crate::leave_files_free().map_err(|error| Unheld::Failed(error.into()))?;
        let id = HeldId::from_bytes(id.get().to_be_bytes());
        let session = self.session(id, Some(size)).map_err(not)?;
        let argv = argv_of(command, shell)?;
        let given = folder_of(&argv.cwd);
        let folder = text_bytes(self.holders.folder.as_os_str())
            .ok_or_else(|| not("the folder of holders is not text".into()))?;
        let launch = Launch {
            session: id,
            secret: session.secret.clone(),
            argv: argv.argv,
            arg0: argv.arg0,
            cwd: argv.cwd,
            account: false,
            env: argv.env,
            size,
            folder,
            profile: (self.profile.borrow().clone()).unwrap_or_else(|| profile(&Looks::default())),
            full_access: note.full_access,
            history: (self.history)(None),
            note: serde_json::to_vec(note).map_err(|error| not(error.to_string()))?,
        };
        #[cfg(test)]
        let launch_started = match &self.holders.fake {
            Some(fake) => fake.start(&launch),
            None => start(&helper, &launch),
        };
        #[cfg(not(test))]
        let launch_started = start(&helper, &launch);
        let process = launch_started.map_err(not)?;
        debug!(%id, process, "a holder waits for this shell");
        let dial = self.holders.dial(id);
        dial.observed
            .store(crate::observable(shell), Ordering::Relaxed);
        match tokio::runtime::Handle::current().block_on(attach(dial, session)) {
            Ok(held) => Ok(held.stream),
            Err(HeldError::Start(failure)) => Err(started(failure, command, &given)),
            // It was not asked to start anything, and ends by itself.
            Err(error @ (HeldError::Refused | HeldError::Version | HeldError::Withheld)) => {
                Err(not(error.to_string()))
            }
            Err(error) => {
                // It may have started the program. A second one beside it
                // could do the same work twice.
                let over = self.holders.end(id);
                if over && note.agent.is_none() {
                    return Err(not(error.to_string()));
                }
                let state = if over { "" } else { " and may still run" };
                let why = format!("{error}{state}. Try again.");
                Err(Unheld::Failed(io::Error::other(why).into()))
            }
        }
    }
}

impl PtyLauncher for HeldPtyLauncher {
    fn launch(
        &self,
        shell: &LocalShell,
        size: TerminalSize,
    ) -> Result<TerminalStream, LaunchError> {
        self.plain.launch(shell, size)
    }

    fn launch_kept(
        &self,
        id: SessionId,
        shell: &LocalShell,
        size: TerminalSize,
        note: &HeldNote,
    ) -> Result<TerminalStream, LaunchError> {
        let command = self.plain.command(shell);
        let mut note = note.clone();
        note.reports_only = !crate::observable(shell);
        match self.try_held(id, &command, shell, size, &note) {
            Ok(stream) => Ok(stream),
            Err(Unheld::Failed(error)) => Err(error),
            Err(Unheld::Plain(why)) => {
                #[cfg(test)]
                if self.holders.fake.is_some() {
                    return Err(LaunchError::Io(io::Error::other(format!(
                        "fake holder failed: {why}"
                    ))));
                }
                // The user gets a terminal whatever is wrong with holders.
                warn!(%id, %why, "this shell ends with the app");
                self.plain.launch(shell, size)
            }
        }
    }
}

impl KeptShells for HeldPtyLauncher {
    fn forget_confirmed(&self, id: SessionId) -> Result<(), String> {
        if self
            .holders
            .forget(HeldId::from_bytes(id.get().to_be_bytes()), true)
        {
            Ok(())
        } else {
            Err("The session warning could not be dismissed; its record is still kept".into())
        }
    }

    fn listing(&self) -> Result<(Vec<KeptSession>, bool), String> {
        if !self.holders.folder.exists() {
            return Ok((Vec::new(), true));
        }
        self.holders.listing(LISTING)
    }

    fn set_looks(&self, looks: &Looks) {
        let new = Some(profile(looks));
        self.profile.send_if_modified(|now| {
            let changed = *now != new;
            *now = new;
            changed
        });
    }

    fn list(&self) -> Result<Vec<KeptSession>, String> {
        if !self.holders.folder.exists() {
            return Ok(Vec::new());
        }
        self.holders.list(LISTING)
    }

    fn attach(&self, id: SessionId) -> Result<(HeldNote, TerminalSize, TerminalStream), String> {
        let held = HeldId::from_bytes(id.get().to_be_bytes());
        let session = self.session(held, None)?;
        let dial = self.holders.dial(held);
        let HeldTerminal { stream, note, size } = tokio::runtime::Handle::current()
            .block_on(attach(dial.clone(), session))
            .map_err(|error| error.to_string())?;
        // Only what this app wrote is there. An older one may say less.
        let note: HeldNote = serde_json::from_slice(&note).unwrap_or_default();
        // The app knows of an agent it started itself. A shell that is a way
        // to another machine shows no agent here, so it needs no word.
        dial.observed
            .store(restored_observable(&note), Ordering::Relaxed);
        Ok((note, size, stream))
    }

    fn release(&self) -> Result<Upgrade, String> {
        use sha2::Digest as _;
        let helper = (self.holders.helper)().ok_or("this build has no helper")?;
        let program = std::fs::read(helper).map_err(|error| error.to_string())?;
        Ok(Upgrade {
            version: tauminus_domain::agent_helper::HELPER_VERSION.to_owned(),
            sha256: sha2::Sha256::digest(program).into(),
        })
    }

    fn forget(&self, id: SessionId) {
        self.holders
            .forget(HeldId::from_bytes(id.get().to_be_bytes()), false);
    }
}

/// A launch's folder as the holder is given it.
fn folder_of(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    let folder = PathBuf::from(OsStr::from_bytes(bytes));
    #[cfg(windows)]
    let folder = PathBuf::from(String::from_utf8_lossy(bytes).into_owned());
    folder
}

/// Why a shell did not get a holder.
enum Unheld {
    /// The program itself cannot start, with or without one.
    Failed(LaunchError),
    /// Something about holders. The program did not run.
    Plain(String),
}

#[cfg(windows)]
fn store_powershell(program: &str) -> bool {
    let Some(local) = std::env::var_os("LOCALAPPDATA") else {
        return false;
    };
    let aliases = Path::new(&local).join(r"Microsoft\WindowsApps");
    let path = program.replace('/', "\\");
    ["pwsh.exe", r"Microsoft.PowerShell_8wekyb3d8bbwe\pwsh.exe"]
        .iter()
        .any(|name| {
            aliases
                .join(name)
                .as_os_str()
                .eq_ignore_ascii_case(OsStr::new(&path))
        })
}

/// What the app says when the holder could not start `command` in
/// `folder`, the folder it was given.
fn started(failure: StartFailure, command: &CommandBuilder, folder: &Path) -> Unheld {
    let program = command.get_argv().first().map_or_else(
        || "default shell".to_owned(),
        |program| program.to_string_lossy().into_owned(),
    );
    let kind = match failure {
        StartFailure::NotFound => io::ErrorKind::NotFound,
        // Windows can deny the holder a Store PowerShell alias before the shell runs.
        #[cfg(windows)]
        StartFailure::PermissionDenied if store_powershell(&program) => {
            return Unheld::Plain("the holder could not start Store PowerShell".into());
        }
        StartFailure::PermissionDenied => io::ErrorKind::PermissionDenied,
        StartFailure::Folder => {
            // The same error the folder gives now, if it still does. One on
            // another machine is not reached for that.
            #[cfg(windows)]
            let remote = crate::on_another_machine(folder);
            #[cfg(unix)]
            let remote = false;
            let source = (!remote)
                .then(|| std::fs::read_dir(folder).err())
                .flatten()
                .unwrap_or_else(|| io::ErrorKind::NotFound.into());
            return Unheld::Failed(LaunchError::FolderUnavailable {
                path: folder.to_owned(),
                source,
            });
        }
        StartFailure::Storage | StartFailure::Other => {
            return Unheld::Plain(format!("the holder could not start it: {failure:?}"));
        }
    };
    Unheld::Failed(LaunchError::Spawn {
        program,
        source: kind.into(),
    })
}

struct Program {
    argv: Vec<Vec<u8>>,
    arg0: Option<Vec<u8>>,
    cwd: Vec<u8>,
    env: Vec<(Vec<u8>, Vec<u8>)>,
}

/// A word or a path as a holder reads it: its bytes on Unix, and UTF-8 on
/// Windows, where a name that is not text keeps the shell on the app's own
/// terminal.
#[cfg(windows)]
fn text_bytes(text: &OsStr) -> Option<Vec<u8>> {
    text.to_str().map(|text| text.as_bytes().to_vec())
}

#[cfg(unix)]
#[expect(
    clippy::unnecessary_wraps,
    reason = "the same call as on Windows, which can fail"
)]
fn text_bytes(text: &OsStr) -> Option<Vec<u8>> {
    Some(text.as_bytes().to_vec())
}

/// The folder a shell would start in, if it is there.
#[cfg(unix)]
fn folder_there(shell: &LocalShell) -> Result<(), LaunchError> {
    folder_there_in(shell, &|folder| std::fs::read_dir(folder).map(drop))
}

/// [`folder_there`], reading folders through `read`.
fn folder_there_in(
    shell: &LocalShell,
    read: &dyn Fn(&Path) -> io::Result<()>,
) -> Result<(), LaunchError> {
    if let Some(path) = &shell.cwd
        && let Err(source) = read(path)
    {
        return Err(LaunchError::FolderUnavailable {
            path: path.clone(),
            source,
        });
    }
    Ok(())
}

/// What `command` runs, as the app's own terminal would run it. The holder
/// finds the program on the `PATH` given, as the app's terminal does.
#[cfg(windows)]
fn argv_of(command: &CommandBuilder, shell: &LocalShell) -> Result<Program, Unheld> {
    argv_of_in(
        command,
        shell,
        &crate::Folders {
            is_dir: &|folder| folder.is_dir(),
            read: &|folder| std::fs::read_dir(folder).map(drop),
        },
    )
}

/// [`argv_of`], looking at folders through `folders`. Where it starts is
/// fixed once, the folder named, else the user's, else the app's, so what
/// is checked is where it starts. cmd.exe is refused a folder on another
/// machine by its name first, so that folder is not read for a launch
/// refused there.
#[cfg(windows)]
fn argv_of_in(
    command: &CommandBuilder,
    shell: &LocalShell,
    folders: &crate::Folders<'_>,
) -> Result<Program, Unheld> {
    let not_text = || Unheld::Plain("its command is not text".into());
    let text = |word: &OsStr| text_bytes(word).ok_or_else(not_text);
    let folder = start_folder_in(command, folders.is_dir).ok_or_else(not_text)?;
    let mut command = command.clone();
    command.cwd(&folder);
    let starts = crate::starts_as(&command);
    crate::check_cmd_working_directory(&command, starts.as_deref()).map_err(Unheld::Failed)?;
    folder_there_in(shell, folders.read).map_err(Unheld::Failed)?;
    let mut argv = command
        .get_argv()
        .iter()
        .map(|word| text(word))
        .collect::<Result<Vec<_>, _>>()?;
    // The program as this terminal found it, whole: a name such as
    // `C:tool.exe`, or one found in a `PATH` folder such as `C:bin`, is in
    // the folder this app has on that drive, which the holder does not
    // share. The default program is the one ComSpec names, which the holder
    // reads from the same environment.
    if let Some(found) = (!command.is_default_prog())
        .then(|| crate::resolved(&command))
        .flatten()
    {
        let whole = std::path::absolute(&found).map_or(found, PathBuf::into_os_string);
        argv[0] = text(&whole)?;
    }
    Ok(Program {
        argv,
        arg0: None,
        cwd: text(&folder)?,
        env: command
            .iter_full_env_as_os()
            // `=C:` and the like are the app's own folder on each drive, which
            // a new shell does not start from. A launch has no such names.
            .filter(|(name, _)| !name.as_encoded_bytes().starts_with(b"="))
            .map(|(name, value)| Ok((text(name)?, text(value)?)))
            .collect::<Result<_, _>>()?,
    })
}

/// The folder the app's own terminal would start `command` in: its own, the
/// user's, or the app's.
#[cfg(windows)]
pub(crate) fn start_folder(command: &CommandBuilder) -> Option<std::ffi::OsString> {
    start_folder_in(command, &|folder| folder.is_dir())
}

/// [`start_folder`], with `is_dir` telling which folders are there.
#[cfg(windows)]
pub(crate) fn start_folder_in(
    command: &CommandBuilder,
    is_dir: &dyn Fn(&Path) -> bool,
) -> Option<std::ffi::OsString> {
    // The user's folder is looked at only when no folder is named.
    let folder = command.get_cwd().map(OsStr::new).or_else(|| {
        command
            .get_env("USERPROFILE")
            .filter(|home| is_dir(Path::new(home)))
    });
    let folder = folder.map_or_else(std::env::current_dir, std::path::absolute);
    folder.ok().map(PathBuf::into_os_string)
}

/// What `command` runs, as the app's own terminal would run it.
#[cfg(unix)]
fn argv_of(command: &CommandBuilder, shell: &LocalShell) -> Result<Program, Unheld> {
    argv_of_unix(command, shell).map_err(Unheld::Failed)
}

#[cfg(unix)]
fn argv_of_unix(command: &CommandBuilder, shell: &LocalShell) -> Result<Program, LaunchError> {
    let bytes = |text: &OsStr| text.as_bytes().to_vec();
    let real = command.as_command().map_err(|error| LaunchError::Spawn {
        program: command
            .get_argv()
            .first()
            .map_or_else(String::new, |p| p.to_string_lossy().into_owned()),
        source: io::Error::new(io::ErrorKind::NotFound, error.to_string()),
    })?;
    let program = real.get_program();
    let arg0 = if command.is_default_prog() {
        let name = Path::new(program).file_name().unwrap_or(program);
        [b"-", name.as_bytes()].concat()
    } else {
        bytes(&command.get_argv()[0])
    };
    let cwd = real.get_current_dir().map_or(Path::new("/"), |dir| dir);
    folder_there(shell)?;
    Ok(Program {
        argv: std::iter::once(program)
            .chain(real.get_args())
            .map(bytes)
            .collect(),
        arg0: Some(arg0),
        cwd: bytes(cwd.as_os_str()),
        env: real
            .get_envs()
            .filter_map(|(name, value)| Some((bytes(name), bytes(value?))))
            .collect(),
    })
}

/// Starts the helper without a console window of its own.
fn no_window(command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    }
    #[cfg(unix)]
    let _ = command;
}

/// Starts a holder and gives its process once it listens.
fn start(helper: &Path, launch: &Launch) -> Result<u32, String> {
    let mut command = Command::new(helper);
    #[cfg(unix)]
    portable_pty::unix::restore_file_limit(&mut command);
    no_window(&mut command);
    let mut child = command
        .arg("hold")
        .env_clear()
        .current_dir("/")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("the helper did not start: {error}"))?;
    let (Some(mut to), Some(mut from)) = (child.stdin.take(), child.stdout.take()) else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("the helper has no pipes".into());
    };
    // The answer comes from another thread, so a helper that hangs costs a
    // while and not a terminal.
    let (send, answer) = std::sync::mpsc::channel();
    let bytes = zeroize::Zeroizing::new(launch.encode());
    let worker = std::thread::Builder::new().spawn(move || {
        let mut read = Vec::new();
        let told = to
            .write_all(&bytes)
            .and_then(|()| {
                drop(to);
                from.by_ref()
                    .take(Launched::MAX as u64 + 4)
                    .read_to_end(&mut read)
            })
            .map(|_| read);
        let _ = send.send(told);
    });
    if let Err(error) = worker {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("the helper thread did not start: {error}"));
    }
    let read = answer.recv_timeout(ANSWER);
    if read.is_err() {
        let _ = child.kill();
    }
    let _ = child.wait();
    let read = read
        .map_err(|_| "the helper did not answer".to_owned())?
        .map_err(|error| format!("the helper did not answer: {error}"))?;
    let fields = read.get(4..).ok_or("the helper gave no answer")?;
    match Launched::decode(fields) {
        Ok(Launched::Ready { pid, .. }) => Ok(pid),
        Ok(Launched::Refused(why)) => Err(why),
        Err(_) => Err("the helper gave an answer this version does not know".into()),
    }
}

/// A holder on this machine.
struct SocketDial {
    holders: Holders,
    id: HeldId,
    /// The passive observer may read what its program runs.
    observed: AtomicBool,
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    root: std::sync::OnceLock<Option<foreground::roots::RootLease>>,
}

impl SocketDial {
    fn file(&self, kind: &str) -> PathBuf {
        self.holders.folder.join(format!("{}.{kind}", self.id))
    }

    /// Whether the holder is dead for certain: it has its lock for as long as
    /// it lives. A refused connection alone may be a full queue.
    fn dead(&self) -> bool {
        // The program can write to this folder too: a link is not followed.
        let mut options = std::fs::File::options();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            options.custom_flags(
                windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT,
            );
        }
        let lock = options.open(self.file("lock"));
        lock.is_ok_and(|lock| {
            lock.metadata().is_ok_and(|meta| meta.is_file()) && lock.try_lock().is_ok()
        })
    }

    #[cfg(unix)]
    async fn connect(&self) -> Result<Dialled, DialError> {
        let stream = match UnixStream::connect(self.file("sock")).await {
            Ok(stream) => stream,
            Err(error) => return Err(self.failed(error)),
        };
        let peer = stream.peer_cred()?;
        let process = peer.pid().and_then(|pid| u32::try_from(pid).ok());
        // 0 would mean another machine, where nobody could check it.
        let process = process.filter(|&pid| pid > 0).ok_or_else(|| {
            io::Error::new(io::ErrorKind::PermissionDenied, "the holder has no process")
        })?;
        if peer.uid() != nix::unistd::geteuid().as_raw() {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied).into());
        }
        Ok(Dialled {
            stream: Box::new(stream),
            process,
        })
    }

    #[cfg(windows)]
    async fn connect(&self) -> Result<Dialled, DialError> {
        let path = self.file("sock");
        let connected = tokio::task::spawn_blocking(move || windows::connect(&path))
            .await
            .map_err(io::Error::other)?;
        let (stream, process) = connected.map_err(|error| self.failed(error))?;
        let stream = windows::bridge(stream)?;
        Ok(Dialled {
            stream: Box::new(stream),
            process,
        })
    }

    /// What a failed connection means.
    fn failed(&self, error: io::Error) -> DialError {
        match error.kind() {
            io::ErrorKind::NotFound => DialError::Gone,
            io::ErrorKind::ConnectionRefused if self.dead() => DialError::Gone,
            _ => error.into(),
        }
    }
}

impl HolderDial for SocketDial {
    fn dial(&self) -> BoxFuture<'_, Result<Dialled, DialError>> {
        #[cfg(test)]
        if let Some(fake) = &self.holders.fake {
            return fake.connect(self.id);
        }
        Box::pin(self.connect())
    }

    fn patience(&self) -> Duration {
        PATIENCE
    }

    fn nonce(&self) -> Result<Nonce, DialError> {
        Ok(random()?)
    }

    fn clear(&self, told: bool) -> BoxFuture<'_, ()> {
        let (holders, id) = (self.holders.clone(), self.id);
        Box::pin(async move {
            let _ = tokio::task::spawn_blocking(move || holders.forget(id, told)).await;
        })
    }

    fn clear_confirmed(&self) -> BoxFuture<'_, Result<(), String>> {
        let (holders, id) = (self.holders.clone(), self.id);
        Box::pin(async move {
            let removed = tokio::task::spawn_blocking(move || holders.forget(id, true))
                .await
                .map_err(|error| error.to_string())?;
            if removed {
                Ok(())
            } else {
                Err("The session warning could not be dismissed; its record is still kept".into())
            }
        })
    }

    fn orphan(&self) -> BoxFuture<'_, Result<Option<u32>, String>> {
        let (holders, id) = (self.holders.clone(), self.id);
        Box::pin(async move {
            let session = SessionId::new(u128::from_be_bytes(*id.as_bytes()));
            let (all, complete) = tokio::task::spawn_blocking(move || holders.listing(LISTING))
                .await
                .map_err(|error| error.to_string())??;
            let found = all.into_iter().find(|one| one.id == session);
            match found.map(|one| one.state) {
                Some(KeptState::Orphaned { pid: Some(pid) }) => Ok(Some(pid)),
                Some(KeptState::Ended { .. } | KeptState::Lost { .. }) => Ok(None),
                Some(_) => {
                    Err("The helper cannot confirm whether the previous program ended".into())
                }
                None if complete => Ok(None),
                None => Err(
                    "The holder list is incomplete; the previous program warning is kept".into(),
                ),
            }
        })
    }

    fn end_later(&self) -> BoxFuture<'_, bool> {
        let (holders, id) = (self.holders.clone(), self.id);
        Box::pin(async move {
            let ended = tokio::task::spawn_blocking(move || holders.end(id));
            ended.await.unwrap_or(false)
        })
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn probe_root(&self, pid: u32) -> Option<ProbeRoot> {
        let register = || {
            let observed = self.observed.load(Ordering::Relaxed);
            observed.then(|| crate::register_root(pid)).flatten()
        };
        let root = self.root.get_or_init(register).as_ref();
        root.map(foreground::roots::RootLease::root)
    }

    #[cfg(unix)]
    fn foreground(&self, pid: u32) -> Foreground {
        i32::try_from(pid)
            .ok()
            .map(foreground::of_shell)
            .unwrap_or_default()
    }

    #[cfg(windows)]
    fn foreground(&self, pid: u32) -> Foreground {
        foreground::below(pid)
    }
}

/// Tells machines that share a home folder apart, as the helper does.
#[cfg(not(any(target_os = "macos", windows)))]
pub(crate) fn machine() -> String {
    use tauminus_domain::hold::{MACHINE_IDS, machine_folder, machine_id};
    let ids = MACHINE_IDS
        .iter()
        .filter_map(|path| std::fs::read(path).ok());
    machine_folder(&machine_id(ids))
}

pub(crate) fn random<const N: usize>() -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    #[cfg(unix)]
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    #[cfg(windows)]
    getrandom::fill(&mut bytes).map_err(io::Error::other)?;
    Ok(bytes)
}

/// A new own key.
///
/// # Errors
/// When the system gives no random bytes.
pub fn new_key() -> io::Result<Secret> {
    random().map(Secret::from_bytes)
}

fn restored_observable(note: &HeldNote) -> bool {
    note.agent.is_none() && !note.reports_only
}

#[cfg(test)]
mod tracking_tests {
    use std::collections::HashMap;

    use tauminus_app::ports::HeldAgent;
    use tauminus_domain::hold::{
        Attached, Decoder, Details, Frame, Greeting, Hello, Info, Resume, Role, SessionState, Side,
        VERSIONS,
    };
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::*;

    const KEY: [u8; 32] = [7; 32];

    struct FakeHolder {
        notes: Mutex<HashMap<HeldId, Vec<u8>>>,
    }

    impl FakeHolder {
        fn new() -> Self {
            Self {
                notes: Mutex::new(HashMap::new()),
            }
        }
    }

    impl TestHolder for FakeHolder {
        fn start(&self, launch: &Launch) -> Result<u32, String> {
            self.notes
                .lock()
                .unwrap()
                .insert(launch.session, launch.note.clone());
            Ok(std::process::id())
        }

        fn connect(&self, id: HeldId) -> BoxFuture<'_, Result<Dialled, DialError>> {
            Box::pin(async move {
                let note = self
                    .notes
                    .lock()
                    .unwrap()
                    .get(&id)
                    .cloned()
                    .expect("the launch recorded a note");
                let (ours, theirs) = tokio::io::duplex(64 * 1024);
                std::thread::spawn(move || {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap();
                    runtime.block_on(serve_holder(theirs, id, note, std::process::id()));
                });
                Ok(Dialled {
                    stream: Box::new(ours),
                    process: std::process::id(),
                })
            })
        }
    }

    async fn read_frame(
        wire: &mut tokio::io::DuplexStream,
        frames: &mut Decoder,
        buffer: &mut [u8],
    ) -> Option<Frame> {
        loop {
            match frames.next_frame() {
                Ok(Some(frame)) => return Some(frame),
                Ok(None) => {}
                Err(_) => return None,
            }
            match wire.read(buffer).await {
                Ok(0) | Err(_) => return None,
                Ok(read) => frames.push(&buffer[..read]),
            }
        }
    }

    async fn send_frames(wire: &mut tokio::io::DuplexStream, frames: &[Frame]) {
        for frame in frames {
            if wire.write_all(&frame.encode()).await.is_err() {
                return;
            }
        }
    }

    async fn serve_holder(mut wire: tokio::io::DuplexStream, id: HeldId, note: Vec<u8>, pid: u32) {
        let mut frames = Decoder::default();
        let mut buffer = [0; 4096];
        let Some(Frame::Hello(hello)) = read_frame(&mut wire, &mut frames, &mut buffer).await
        else {
            return;
        };
        let holder = [5; 32];
        let greeting = Greeting {
            session: id,
            client: hello.nonce,
            holder,
            process: pid,
        };
        send_frames(
            &mut wire,
            &[Frame::Hello(Hello {
                versions: VERSIONS,
                features: Vec::new(),
                nonce: holder,
            })],
        )
        .await;
        let Some(Frame::Proof { .. }) = read_frame(&mut wire, &mut frames, &mut buffer).await
        else {
            return;
        };
        let key = Secret::from_bytes(KEY).of_session(id).key(Role::Control);
        send_frames(
            &mut wire,
            &[Frame::Proof {
                role: Role::Control,
                mac: key.proof(Side::Holder, Role::Control, &greeting),
            }],
        )
        .await;
        let Some(Frame::InfoRequest) = read_frame(&mut wire, &mut frames, &mut buffer).await else {
            return;
        };
        send_frames(
            &mut wire,
            &[Frame::Info(Info {
                session: id,
                state: SessionState::Running,
                holder: "0.0.7".into(),
                details: Some(Details {
                    pid,
                    size: TerminalSize::default(),
                    started: 0,
                    full_access: false,
                    offset: 0,
                    note,
                }),
            })],
        )
        .await;
        let Some(Frame::Attach(_)) = read_frame(&mut wire, &mut frames, &mut buffer).await else {
            return;
        };
        send_frames(
            &mut wire,
            &[Frame::Attached(Attached {
                resume: Resume::Fresh,
                control: true,
                size: TerminalSize::default(),
                pid,
                input: 0,
                failure: None,
            })],
        )
        .await;
        while read_frame(&mut wire, &mut frames, &mut buffer)
            .await
            .is_some()
        {}
    }

    #[derive(Clone, Copy, Debug)]
    enum Refusal {
        Start,
        Handshake,
    }

    struct RefusingHolder {
        refusal: Refusal,
    }

    impl TestHolder for RefusingHolder {
        fn start(&self, _launch: &Launch) -> Result<u32, String> {
            match self.refusal {
                Refusal::Start => Err("the fake holder refused to start".into()),
                Refusal::Handshake => Ok(std::process::id()),
            }
        }

        fn connect(&self, _id: HeldId) -> BoxFuture<'_, Result<Dialled, DialError>> {
            let refusal = self.refusal;
            Box::pin(async move {
                if matches!(refusal, Refusal::Start) {
                    return Err(DialError::Gone);
                }
                let (ours, mut theirs) = tokio::io::duplex(64 * 1024);
                std::thread::spawn(move || {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap();
                    runtime.block_on(async move {
                        // A valid greeting, then a second Hello where Proof is expected.
                        let hello = || {
                            Frame::Hello(Hello {
                                versions: VERSIONS,
                                features: Vec::new(),
                                nonce: [5; 32],
                            })
                        };
                        send_frames(&mut theirs, &[hello(), hello()]).await;
                        let mut buffer = [0; 1024];
                        while theirs.read(&mut buffer).await.unwrap_or(0) > 0 {}
                    });
                });
                Ok(Dialled {
                    stream: Box::new(ours),
                    process: std::process::id(),
                })
            })
        }
    }

    #[cfg(unix)]
    fn inert_executable(folder: &Path, name: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;

        let path = folder.join(name);
        std::fs::write(&path, b"").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        let metadata = std::fs::metadata(&path).unwrap();
        assert!(metadata.is_file());
        assert_eq!(metadata.len(), 0);
        assert_ne!(metadata.permissions().mode() & 0o111, 0);
        path
    }

    fn launcher(fake: Arc<dyn TestHolder>) -> HeldPtyLauncher {
        let mut launcher = HeldPtyLauncher::new(
            IntegratedPtyLauncher::new(crate::ShellIntegration::new(PathBuf::from("hold-test"))),
            Path::new("hold-test"),
            Arc::new(|| Some(PathBuf::from("hold-test-helper"))),
            Arc::new(|| Ok(Secret::from_bytes(KEY))),
            Arc::new(|_| Launch::HISTORY),
        )
        .unwrap();
        launcher.holders.fake = Some(fake);
        launcher
    }

    #[test]
    fn old_notes_keep_their_mode_and_report_only_notes_survive_serialization() {
        let old: HeldNote = serde_json::from_str(r#"{"full_access":false}"#).unwrap();
        assert!(restored_observable(&old));
        let note = HeldNote {
            reports_only: true,
            ..HeldNote::default()
        };
        let restored: HeldNote =
            serde_json::from_slice(&serde_json::to_vec(&note).unwrap()).unwrap();
        assert!(!restored_observable(&restored));
        assert!(restored_observable(&HeldNote::default()));
        let agent = HeldNote {
            agent: Some(HeldAgent::default()),
            ..HeldNote::default()
        };
        assert!(!restored_observable(&agent));
    }

    #[test]
    fn launch_derived_note_leaves_a_process_root_only_for_observable_shells() {
        let fake = Arc::new(FakeHolder::new());
        let launcher = Arc::new(launcher(Arc::clone(&fake) as Arc<dyn TestHolder>));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        #[cfg(unix)]
        let placeholders = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let wsl_program = inert_executable(placeholders.path(), "wsl.exe");
        #[cfg(unix)]
        let powershell_program = inert_executable(placeholders.path(), "powershell.exe");
        #[cfg(not(unix))]
        let wsl_program = PathBuf::from("wsl.exe");
        #[cfg(not(unix))]
        let powershell_program = PathBuf::from("powershell.exe");
        let cases = [
            (
                SessionId::new(1),
                LocalShell {
                    program: Some(wsl_program.to_string_lossy().into_owned()),
                    args: vec!["--distribution".into(), "Ubuntu Work 研究".into()],
                    integration: false,
                    typed: true,
                    ..LocalShell::default()
                },
                false,
            ),
            (
                SessionId::new(2),
                LocalShell {
                    program: Some(powershell_program.to_string_lossy().into_owned()),
                    integration: false,
                    typed: true,
                    ..LocalShell::default()
                },
                true,
            ),
        ];
        for (id, shell, restorable) in &cases {
            assert_eq!(crate::observable(shell), *restorable, "{id:?}");
            let (launcher, id, shell) = (Arc::clone(&launcher), *id, shell.clone());
            let stream = runtime
                .block_on(async {
                    tokio::task::spawn_blocking(move || {
                        launcher.launch_kept(
                            id,
                            &shell,
                            TerminalSize::default(),
                            &HeldNote::default(),
                        )
                    })
                    .await
                    .unwrap()
                })
                .expect("the fake holder starts the shell");
            drop(stream);
        }
        for (id, _, restorable) in &cases {
            let (launcher, id) = (Arc::clone(&launcher), *id);
            let (note, _, stream) = runtime
                .block_on(async {
                    tokio::task::spawn_blocking(move || launcher.attach(id))
                        .await
                        .unwrap()
                })
                .expect("the fake holder restores the shell");
            assert_eq!(note.reports_only, !*restorable, "{id:?}");
            assert_eq!(
                stream.terminator.probe_root().is_some(),
                *restorable,
                "{id:?}"
            );
            drop(stream);
        }
    }

    #[test]
    fn fake_holder_refusals_fail_closed_without_native_launch() {
        let folder = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let program = inert_executable(folder.path(), "missing-holder-program");
        #[cfg(not(unix))]
        let program =
            std::path::absolute(folder.path().join("missing-holder-program.exe")).unwrap();
        assert!(program.is_absolute());
        #[cfg(not(unix))]
        assert!(!program.exists());
        let shell = LocalShell {
            program: Some(program.to_string_lossy().into_owned()),
            integration: false,
            typed: true,
            ..LocalShell::default()
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        for refusal in [Refusal::Start, Refusal::Handshake] {
            let launcher = Arc::new(launcher(Arc::new(RefusingHolder { refusal })));
            let (launcher, shell) = (Arc::clone(&launcher), shell.clone());
            let result = runtime.block_on(async {
                tokio::task::spawn_blocking(move || {
                    launcher.launch_kept(
                        SessionId::new(3),
                        &shell,
                        TerminalSize::default(),
                        &HeldNote::default(),
                    )
                })
                .await
                .unwrap()
            });
            let error = result.expect_err("the fake holder refuses");
            let message = error.to_string();
            assert!(
                matches!(&error, LaunchError::Io(_)) && message.contains("fake holder"),
                "{refusal:?}: expected fake holder failure, got {error:?} ({message})"
            );
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use tauminus_domain::hold::NOTHING_RUNS;

    use super::*;
    use crate::ShellIntegration;

    /// A helper that is this script.
    fn helped(script: &str) -> (tempfile::TempDir, Holders) {
        use std::os::unix::fs::PermissionsExt as _;

        let folder = tempfile::tempdir().unwrap();
        let helper = folder.path().join("helper");
        std::fs::write(&helper, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
        let holders = Holders {
            helper: Arc::new(move || Some(helper.clone())),
            folder: folder.path().to_owned(),
            fake: None,
        };
        (folder, holders)
    }

    #[tokio::test]
    async fn a_partial_second_lookup_cannot_erase_a_known_orphan_pid() {
        use std::fmt::Write as _;
        use std::os::unix::fs::PermissionsExt as _;
        for earlier in [511, 512] {
            let folder = tempfile::tempdir().unwrap();
            let helper = folder.path().join("helper");
            let listing = folder.path().join("listing");
            std::fs::write(
                &helper,
                format!("#!/bin/sh\nexec cat \"{}\"\n", listing.display()),
            )
            .unwrap();
            std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
            let id = HeldId::from_bytes(999_u128.to_be_bytes());
            let mut rows = String::new();
            for number in 0_u128..earlier {
                writeln!(
                    rows,
                    "{{\"id\":\"{number:032x}\",\"state\":\"orphaned\",\"record\":{{\"pid\":1}}}}"
                )
                .unwrap();
            }
            let dial = SocketDial {
                holders: Holders {
                    helper: Arc::new(move || Some(helper.clone())),
                    folder: folder.path().to_owned(),
                    fake: None,
                },
                id,
                observed: AtomicBool::new(false),
                #[cfg(any(target_os = "linux", target_os = "macos", windows))]
                root: std::sync::OnceLock::new(),
            };
            std::fs::write(&listing, format!("{{\"id\":\"{id}\",\"state\":\"orphaned\",\"record\":{{\"pid\":4711}}}}\n{rows}{{\"more\":true}}\n")).unwrap();
            assert_eq!(dial.orphan().await.unwrap(), Some(4711));
            std::fs::write(&listing, format!("{rows}{{\"more\":true}}\n")).unwrap();
            assert!(
                dial.orphan().await.is_err(),
                "{earlier} earlier rows: an incomplete list cannot establish that PID 4711 is gone"
            );
            for state in ["lost", "orphaned", "unreachable", "running"] {
                std::fs::write(
                    &listing,
                    format!("{{\"id\":\"{id}\",\"state\":\"{state}\",\"restarted\":false}}\n"),
                )
                .unwrap();
                assert!(
                    dial.orphan().await.is_err(),
                    "{state} without evidence of an exit is inconclusive"
                );
            }
            for row in [
                format!(
                    "{{\"id\":\"{id}\",\"state\":\"ended\",\"record\":{{\"exit\":{{\"code\":0}}}}}}\n"
                ),
                format!("{{\"id\":\"{id}\",\"state\":\"lost\",\"restarted\":true}}\n"),
                format!(
                    "{{\"id\":\"{id}\",\"state\":\"lost\",\"restarted\":false,\"record\":{{\"pid\":4711}}}}\n"
                ),
            ] {
                std::fs::write(&listing, row).unwrap();
                assert_eq!(
                    dial.orphan().await.unwrap(),
                    None,
                    "a confirmed exit, reboot or loss is conclusive"
                );
            }
            std::fs::write(&listing, "").unwrap();
            assert_eq!(
                dial.orphan().await.unwrap(),
                None,
                "complete absence is still meaningful"
            );
        }
    }

    /// A list that calls the session lost, or leaves it out, is no proof that
    /// it is over: only the helper's stop can tell.
    #[test]
    fn a_shell_starts_beside_no_session_that_may_still_run() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let id = HeldId::from_bytes([7; 16]);
        let entry = |id: HeldId, state: &str| {
            format!(r#"echo '{{"id":"{id}","state":"{state}","restarted":false,"socket":"/s"}}'"#)
        };
        let lost = entry(id, "lost");
        let cut = format!(
            r#"{}; echo '{{"more":true}}'"#,
            entry(HeldId::from_bytes([8; 16]), "lost")
        );
        let nothing = format!("echo {NOTHING_RUNS}; exit 1");
        for (stop, list, over) in [
            ("exit 0", "exit 1", true),
            (nothing.as_str(), "exit 1", true),
            ("exit 1", lost.as_str(), false),
            ("exit 1", cut.as_str(), false),
            ("exit 1", "exit 1", false),
        ] {
            let what = format!("{stop}, {list}");
            // Its holder says that it listens, and nobody does.
            let ready = Launched::Ready {
                pid: 1,
                socket: b"/s".to_vec(),
            };
            let ready = ready.encode();
            let (folder, holders) = helped(&format!(
                r#"here=$(dirname "$0")
case "$1" in
hold) cat > /dev/null; cat "$here/ready" ;;
hold-stop) {stop} ;;
hold-list) {list} ;;
hold-forget) echo "$4 $5" > "$here/forgotten" ;;
esac"#
            ));
            std::fs::write(folder.path().join("ready"), ready).unwrap();
            let launcher = HeldPtyLauncher {
                plain: IntegratedPtyLauncher::new(ShellIntegration::new(
                    folder.path().join("integration"),
                )),
                holders,
                key: Arc::new(|| Ok(Secret::from_bytes([1; 32]))),
                history: Arc::new(|_| Launch::HISTORY),
                known: Mutex::default(),
                client: [2; 16],
                profile: watch::Sender::new(None),
            };
            let shell = LocalShell {
                program: Some("/bin/sh".into()),
                ..LocalShell::default()
            };
            let session = SessionId::new(u128::from_be_bytes(*id.as_bytes()));
            let size = TerminalSize::default();
            let note = HeldNote::default();
            let opened = std::thread::scope(|scope| {
                let open = || {
                    let _entered = runtime.enter();
                    launcher.launch_kept(session, &shell, size, &note)
                };
                scope.spawn(open).join().unwrap()
            });
            match &opened {
                Ok(stream) => stream.terminator.terminate(),
                Err(error) => assert!(error.to_string().contains("may still run"), "{error}"),
            }
            assert_eq!(opened.is_ok(), over, "{what}");
            let forgotten = std::fs::read_to_string(folder.path().join("forgotten")).ok();
            assert_eq!(forgotten, over.then(|| format!("{id} \n")), "{what}");
        }
    }

    #[test]
    fn a_holder_gets_the_agent_call_names_of_its_terminal() {
        let shell = LocalShell {
            program: Some("/bin/sh".into()),
            env: ["TAUMINUS_SESSION", "TAUMINUS_ENDPOINT", "TAUMINUS_HELPER"]
                .map(|name| (name.to_owned(), format!("{name} value")))
                .into(),
            ..LocalShell::default()
        };
        let command =
            IntegratedPtyLauncher::new(ShellIntegration::new("/nowhere".into())).command(&shell);
        let Ok(program) = argv_of(&command, &shell) else {
            panic!("the command of a plain shell has a program");
        };
        for (name, value) in &shell.env {
            let pair = (name.clone().into_bytes(), value.clone().into_bytes());
            assert!(program.env.contains(&pair), "{name}");
        }
    }

    #[test]
    fn a_helper_that_hangs_does_not_hold_up_the_app() {
        let (_folder, holders) = helped("exec /bin/sleep 60");
        let started = std::time::Instant::now();
        let listed = holders.list(Duration::from_millis(300));
        assert_eq!(listed, Err("the helper does not answer".to_owned()));
        assert!(started.elapsed() < Duration::from_secs(20));
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    #[test]
    fn only_a_denied_store_powershell_alias_retries_directly() {
        let cwd = Path::new(r"C:\work");
        let local = std::env::var("LOCALAPPDATA").unwrap();
        for (program, retry) in [
            (r"Microsoft\WindowsApps\pwsh.exe", true),
            (
                "Microsoft/WindowsApps/Microsoft.PowerShell_8wekyb3d8bbwe/PWSH.EXE",
                true,
            ),
            (r"PowerShell\7\pwsh.exe", false),
            (r"Microsoft\WindowsApps\other.exe", false),
            (r"Microsoft\WindowsApps\other\pwsh.exe", false),
        ] {
            let command = CommandBuilder::new(Path::new(&local).join(program));
            assert_eq!(
                matches!(
                    started(StartFailure::PermissionDenied, &command, cwd),
                    Unheld::Plain(_)
                ),
                retry,
                "{program}"
            );
            assert!(matches!(
                started(StartFailure::NotFound, &command, cwd),
                Unheld::Failed(LaunchError::Spawn { .. })
            ));
        }
    }

    /// The holder is given the program as this terminal found it, whole: a
    /// name relative to a drive, and a `PATH` folder named so, are in the
    /// folder this app has on that drive, which the holder does not share.
    #[test]
    fn a_held_launch_names_its_program_whole() {
        let here = std::env::current_dir().unwrap();
        let drive = &here.to_str().unwrap()[..2];
        let sub = tempfile::tempdir_in(&here).unwrap();
        let whole = sub.path().join("tool.exe");
        std::fs::copy(std::env::current_exe().unwrap(), &whole).unwrap();
        let name = sub.path().file_name().unwrap().to_str().unwrap();
        let plain = IntegratedPtyLauncher::new(crate::ShellIntegration::new(
            sub.path().join("integration"),
        ));
        let relative = format!(r"{drive}{name}");
        for (program, env) in [
            (format!(r"{relative}\tool.exe"), vec![]),
            (
                "tool".to_owned(),
                vec![
                    ("PATH".to_owned(), relative.clone()),
                    ("PATHEXT".to_owned(), ".EXE".to_owned()),
                ],
            ),
        ] {
            let shell = LocalShell {
                program: Some(program.clone()),
                cwd: Some(sub.path().to_owned()),
                env,
                ..LocalShell::default()
            };
            let command = plain.command(&shell);
            let Ok(launch) = argv_of(&command, &shell) else {
                panic!("{program} is held");
            };
            // The search spells the extension as `PATHEXT` does.
            let found = String::from_utf8_lossy(&launch.argv[0]).into_owned();
            assert!(
                found.eq_ignore_ascii_case(&whole.to_string_lossy()),
                "{program}: {found}"
            );
        }
    }

    /// A held launch of cmd.exe, also for a batch file however its name is
    /// spelled, is refused a folder on another machine before that folder
    /// is read. A local folder that is gone is still told as such.
    #[test]
    fn a_held_cmd_is_refused_a_share_without_reading_it() {
        use std::cell::Cell;
        let local = tempfile::tempdir().unwrap();
        let script = local.path().join("sample.cmd");
        std::fs::write(&script, "@echo off\r\n").unwrap();
        let script = script.to_str().unwrap().to_owned();
        let system = std::env::var("SystemRoot").unwrap();
        let cmd = format!(r"{system}\System32\cmd.exe");
        let plain = IntegratedPtyLauncher::new(crate::ShellIntegration::new(
            local.path().join("integration"),
        ));
        let shell_in = |program: &str, folder: &Path| LocalShell {
            program: Some(program.to_owned()),
            cwd: Some(folder.to_owned()),
            ..LocalShell::default()
        };
        for folder in [r"\\server\share\project", r"\\?\UNC\server\share\project"] {
            for program in [cmd.clone(), script.clone(), format!(r"{script}\.")] {
                let shell = shell_in(&program, Path::new(folder));
                let command = plain.command(&shell);
                let read = Cell::new(0);
                let folders = crate::Folders {
                    is_dir: &|_| true,
                    read: &|_| {
                        read.set(read.get() + 1);
                        Err(io::ErrorKind::NotFound.into())
                    },
                };
                let said = argv_of_in(&command, &shell, &folders);
                assert!(
                    matches!(&said, Err(Unheld::Failed(LaunchError::FolderUnavailable { source, .. }))
                        if source.kind() == io::ErrorKind::Unsupported),
                    "{program} in {folder}"
                );
                assert_eq!(read.get(), 0, "{program} in {folder}");
            }
        }
        let gone = local.path().join("gone");
        let shell = shell_in(&script, &gone);
        let command = plain.command(&shell);
        assert!(matches!(
            argv_of(&command, &shell),
            Err(Unheld::Failed(LaunchError::FolderUnavailable { path, .. })) if path == gone
        ));
    }

    /// With no folder named, a held launch of cmd.exe from a profile on a
    /// share is refused by the app, which names the profile; the profile is
    /// looked at once and never read. A launch the holder refuses for its
    /// folder names the folder it was given.
    #[test]
    fn a_held_cmd_from_a_profile_on_a_share_names_it() {
        use std::cell::Cell;
        let local = tempfile::tempdir().unwrap();
        let script = local.path().join("sample.cmd");
        std::fs::write(&script, "@echo off\r\n").unwrap();
        let script = script.to_str().unwrap().to_owned();
        let system = std::env::var("SystemRoot").unwrap();
        let cmd = format!(r"{system}\System32\cmd.exe");
        let plain = IntegratedPtyLauncher::new(crate::ShellIntegration::new(
            local.path().join("integration"),
        ));
        for profile in [r"\\server\share\home", r"\\?\UNC\server\share\home"] {
            for program in [cmd.clone(), script.clone(), format!(r"{script}\.")] {
                let shell = LocalShell {
                    program: Some(program.clone()),
                    ..LocalShell::default()
                };
                let mut command = plain.command(&shell);
                command.env("USERPROFILE", profile);
                let (looked, read) = (Cell::new(0), Cell::new(0));
                let folders = crate::Folders {
                    is_dir: &|folder| {
                        let remote = folder.to_string_lossy().starts_with(r"\\");
                        if remote {
                            looked.set(looked.get() + 1);
                        }
                        remote || folder.is_dir()
                    },
                    read: &|_| {
                        read.set(read.get() + 1);
                        Err(io::ErrorKind::NotFound.into())
                    },
                };
                let said = argv_of_in(&command, &shell, &folders);
                assert!(
                    matches!(&said, Err(Unheld::Failed(LaunchError::FolderUnavailable { path, source }))
                        if path == Path::new(profile) && source.kind() == io::ErrorKind::Unsupported),
                    "{program} from {profile}"
                );
                assert_eq!(
                    (looked.get(), read.get()),
                    (1, 0),
                    "{program} from {profile}"
                );
            }
        }
        let gone = local.path().join("gone");
        let command = plain.command(&LocalShell::default());
        assert!(matches!(
            started(StartFailure::Folder, &command, &gone),
            Unheld::Failed(LaunchError::FolderUnavailable { path, source })
                if path == gone && source.kind() == io::ErrorKind::NotFound
        ));
        let share = Path::new(r"\\server\share\project");
        assert!(matches!(
            started(StartFailure::Folder, &command, share),
            Unheld::Failed(LaunchError::FolderUnavailable { path, .. }) if path == share
        ));
    }

    #[test]
    fn a_launch_of_the_apps_own_terminal_can_be_read() {
        let folder = tempfile::tempdir().unwrap();
        let plain = IntegratedPtyLauncher::new(crate::ShellIntegration::new(
            folder.path().join("integration"),
        ));
        let shell = LocalShell::default();
        let mut command = plain.command(&shell);
        // Windows gives every process these, and a launch has no such names.
        command.env("=D:", r"D:\somewhere");
        let Ok(program) = argv_of(&command, &shell) else {
            panic!("the app's own command is held");
        };
        assert_ne!(program.cwd, Vec::<u8>::new());
        assert!(program.env.iter().all(|(name, _)| !name.starts_with(b"=")));
        let launch = Launch {
            session: HeldId::from_bytes([1; 16]),
            secret: Secret::from_bytes([2; 32]),
            argv: program.argv,
            arg0: program.arg0,
            cwd: program.cwd,
            account: false,
            env: program.env,
            size: TerminalSize::default(),
            folder: b"C:\\hold".to_vec(),
            profile: Profile::default(),
            full_access: false,
            history: Launch::HISTORY,
            note: Vec::new(),
        };
        let bytes = launch.encode();
        assert!(Launch::decode(&bytes[4..]).is_ok());
    }
}
