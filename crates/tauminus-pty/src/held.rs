// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Local shells that go on without the app (ADR 0053): each runs in a holder,
//! a process of the guard helper that owns its terminal. This starts holders,
//! reaches them over their sockets, and finds them again.
//!
//! Where a holder cannot be used, the shell runs on the app's own terminal
//! as before and ends with the app.

use std::ffi::OsStr;
use std::io::{self, Read as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use portable_pty::CommandBuilder;
use serde::Deserialize;
use tauminus_app::held::{
    DialError, Dialled, HeldError, HeldSession, HeldTerminal, HolderDial, attach,
};
use tauminus_app::ports::{
    BoxFuture, Foreground, HeldNote, KeptSession, KeptShells, KeptState, LaunchError, PtyLauncher,
    TerminalStream,
};
use tauminus_domain::hold::{
    FOLDER, HeldId, Launch, Launched, Nonce, Profile, Rgb, Secret, StartFailure,
};
use tauminus_domain::{LocalShell, SessionId, TerminalSize};
use tokio::net::UnixStream;
use tracing::{debug, warn};

use crate::{IntegratedPtyLauncher, foreground};

/// A holder answers at once. One that takes longer than this never will.
const ANSWER: Duration = Duration::from_secs(10);
/// How long to try a socket again. A holder on this machine is there or not.
const PATIENCE: Duration = Duration::from_secs(5);

/// Gives the helper this build carries, checked, or `None` without one.
pub type HelperPath = Arc<dyn Fn() -> Option<PathBuf> + Send + Sync>;
/// Gives this user's own key, from which every session's secret comes.
pub type OwnKey = Arc<dyn Fn() -> Result<Secret, String> + Send + Sync>;

/// What the terminals of this app say about themselves: what xterm.js
/// answers, so that a program sees the same terminal with and without a
/// holder.
#[must_use]
pub fn terminal_profile(looks: &Looks) -> Profile {
    Profile {
        primary: vec![1, 2],
        secondary: vec![0, 276, 0],
        version: String::new(),
        foreground: looks.foreground,
        background: looks.background,
        cursor: looks.cursor,
        palette: looks.palette.clone(),
        modes: vec![
            1, 6, 7, 8, 9, 12, 25, 45, 47, 66, 67, 1000, 1002, 1003, 1004, 1005, 1006, 1015, 1016,
            1047, 1048, 1049, 2004, 2026,
        ],
        cell: None,
        keyboard: false,
    }
}

/// The colours a program may ask for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Looks {
    pub foreground: Option<Rgb>,
    pub background: Option<Rgb>,
    pub cursor: Option<Rgb>,
    pub palette: Vec<Rgb>,
}

/// The folder of the holders, and the helper that keeps it.
#[derive(Clone)]
struct Holders {
    helper: HelperPath,
    folder: PathBuf,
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
        Some(command)
    }

    /// Removes what is left of `id`. The helper refuses while its holder may
    /// live. Blocks.
    fn forget(&self, id: HeldId) {
        let Some(mut command) = self.command("hold-forget", Some(id)) else {
            return;
        };
        #[expect(
            clippy::disallowed_methods,
            reason = "callers run this off the async workers"
        )]
        match command.output() {
            Ok(out) if out.status.success() => {}
            Ok(out) => {
                let why = String::from_utf8_lossy(&out.stderr);
                debug!(%id, why = why.trim(), "a session's record stays");
            }
            Err(error) => warn!(%id, %error, "a session's record stays"),
        }
    }

    fn dial(&self, id: HeldId) -> Arc<SocketDial> {
        Arc::new(SocketDial {
            holders: self.clone(),
            id,
        })
    }
}

/// Starts local shells in holders, and finds the ones that still run.
pub struct HeldPtyLauncher {
    plain: IntegratedPtyLauncher,
    holders: Holders,
    key: OwnKey,
    known: Mutex<Option<Secret>>,
    /// This run of the app, as holders know it.
    client: [u8; 16],
    looks: Mutex<Looks>,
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
    ) -> io::Result<Self> {
        // The helper adds the machine's name except on macOS.
        #[cfg(target_os = "macos")]
        let folder = home.join(FOLDER);
        #[cfg(not(target_os = "macos"))]
        let folder = home.join(FOLDER).join(machine());
        Ok(Self {
            plain,
            holders: Holders { helper, folder },
            key,
            known: Mutex::default(),
            client: random()?,
            looks: Mutex::default(),
        })
    }

    /// The colours of the terminals from now on.
    pub fn set_looks(&self, looks: Looks) {
        *self.looks.lock().unwrap_or_else(PoisonError::into_inner) = looks;
    }

    fn profile(&self) -> Profile {
        terminal_profile(&self.looks.lock().unwrap_or_else(PoisonError::into_inner))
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

    fn session(&self, id: HeldId, size: TerminalSize) -> Result<HeldSession, String> {
        Ok(HeldSession {
            id,
            secret: self.secret(id)?,
            size,
            client: self.client,
            profile: Some(self.profile()),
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
        let id = HeldId::from_bytes(id.get().to_be_bytes());
        let session = self.session(id, size).map_err(not)?;
        let argv = argv_of(command, shell).map_err(Unheld::Failed)?;
        let launch = Launch {
            session: id,
            secret: session.secret.clone(),
            argv: argv.argv,
            arg0: argv.arg0,
            cwd: argv.cwd,
            env: argv.env,
            size,
            folder: self.holders.folder.as_os_str().as_bytes().to_vec(),
            profile: self.profile(),
            full_access: note.full_access,
            history: Launch::HISTORY,
            note: serde_json::to_vec(note).map_err(|error| not(error.to_string()))?,
        };
        let process = start(&helper, &launch).map_err(not)?;
        debug!(%id, process, "a holder waits for this shell");
        let dial = self.holders.dial(id);
        match tokio::runtime::Handle::current().block_on(attach(dial, session)) {
            Ok(held) => Ok(held.stream),
            Err(HeldError::Start(failure)) => Err(started(failure, command, shell)),
            Err(error) => Err(not(error.to_string())),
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
        match self.try_held(id, &command, shell, size, note) {
            Ok(stream) => Ok(stream),
            Err(Unheld::Failed(error)) => Err(error),
            Err(Unheld::Plain(why)) => {
                // The user gets a terminal whatever is wrong with holders.
                warn!(%id, %why, "this shell ends with the app");
                self.plain.launch(shell, size)
            }
        }
    }
}

impl KeptShells for HeldPtyLauncher {
    fn list(&self) -> Result<Vec<KeptSession>, String> {
        if !self.holders.folder.exists() {
            return Ok(Vec::new());
        }
        let mut command = self
            .holders
            .command("hold-list", None)
            .ok_or("this build has no helper")?;
        #[expect(
            clippy::disallowed_methods,
            reason = "callers run this off the async workers"
        )]
        let out = command.output().map_err(|error| error.to_string())?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_owned());
        }
        Ok(listed(&String::from_utf8_lossy(&out.stdout)))
    }

    fn attach(
        &self,
        id: SessionId,
        size: TerminalSize,
    ) -> Result<(HeldNote, TerminalSize, TerminalStream), String> {
        let held = HeldId::from_bytes(id.get().to_be_bytes());
        let session = self.session(held, size)?;
        let dial = self.holders.dial(held);
        let HeldTerminal { stream, note, size } = tokio::runtime::Handle::current()
            .block_on(attach(dial, session))
            .map_err(|error| error.to_string())?;
        // Only what this app wrote is there. An older one may say less.
        let note = serde_json::from_slice(&note).unwrap_or_default();
        Ok((note, size, stream))
    }

    fn forget(&self, id: SessionId) {
        self.holders
            .forget(HeldId::from_bytes(id.get().to_be_bytes()));
    }
}

/// Why a shell did not get a holder.
enum Unheld {
    /// The program itself cannot start, with or without one.
    Failed(LaunchError),
    /// Something about holders. The program did not run.
    Plain(String),
}

fn started(failure: StartFailure, command: &CommandBuilder, shell: &LocalShell) -> Unheld {
    let program = command.get_argv().first().map_or_else(
        || "default shell".to_owned(),
        |program| program.to_string_lossy().into_owned(),
    );
    let kind = match failure {
        StartFailure::NotFound => io::ErrorKind::NotFound,
        StartFailure::PermissionDenied => io::ErrorKind::PermissionDenied,
        StartFailure::Folder => {
            let path = shell.cwd.clone().unwrap_or_default();
            // The same error the folder gives now, if it still does.
            let source = std::fs::read_dir(&path)
                .err()
                .unwrap_or_else(|| io::ErrorKind::NotFound.into());
            return Unheld::Failed(LaunchError::FolderUnavailable { path, source });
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

/// What `command` runs, as the app's own terminal would run it.
fn argv_of(command: &CommandBuilder, shell: &LocalShell) -> Result<Program, LaunchError> {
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
    if let Some(path) = &shell.cwd
        && let Err(source) = std::fs::read_dir(path)
    {
        return Err(LaunchError::FolderUnavailable {
            path: path.clone(),
            source,
        });
    }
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

/// Starts a holder and gives its process once it listens.
fn start(helper: &Path, launch: &Launch) -> Result<u32, String> {
    let mut child = Command::new(helper)
        .arg("hold")
        .env_clear()
        .current_dir("/")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("the helper did not start: {error}"))?;
    let (Some(mut to), Some(mut from)) = (child.stdin.take(), child.stdout.take()) else {
        return Err("the helper has no pipes".into());
    };
    // The answer comes from another thread, so a helper that hangs costs a
    // while and not a terminal.
    let (send, answer) = std::sync::mpsc::channel();
    let bytes = zeroize::Zeroizing::new(launch.encode());
    std::thread::spawn(move || {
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

#[derive(Deserialize)]
struct Line {
    id: Option<String>,
    state: Option<String>,
    #[serde(default)]
    restarted: bool,
    record: Option<Record>,
}

#[derive(Deserialize)]
struct Record {
    exit: Option<Ending>,
}

#[derive(Deserialize)]
struct Ending {
    code: Option<i32>,
}

/// Reads what `hold-list` prints. A line this version does not know is left
/// out.
fn listed(text: &str) -> Vec<KeptSession> {
    text.lines()
        .filter_map(|line| serde_json::from_str::<Line>(line).ok())
        .filter_map(|line| {
            let id: HeldId = line.id?.parse().ok()?;
            let exit = line.record.and_then(|record| record.exit);
            let code = exit.and_then(|exit| exit.code).map(i32::cast_unsigned);
            Some(KeptSession {
                id: SessionId::new(u128::from_be_bytes(*id.as_bytes())),
                state: match line.state?.as_str() {
                    // The app that started it died before the program ran.
                    "waiting" => return None,
                    "running" | "exited" => KeptState::Here,
                    "ended" => KeptState::Ended { code },
                    "lost" | "orphaned" => KeptState::Lost {
                        restarted: line.restarted,
                    },
                    _ => KeptState::Unreachable,
                },
            })
        })
        .collect()
}

/// A holder on this machine.
struct SocketDial {
    holders: Holders,
    id: HeldId,
}

impl SocketDial {
    fn file(&self, kind: &str) -> PathBuf {
        self.holders.folder.join(format!("{}.{kind}", self.id))
    }

    /// Whether the holder is dead for certain: it has its lock for as long as
    /// it lives. A refused connection alone may be a full queue.
    fn dead(&self) -> bool {
        std::fs::File::open(self.file("lock")).is_ok_and(|lock| lock.try_lock().is_ok())
    }
}

impl HolderDial for SocketDial {
    fn dial(&self) -> BoxFuture<'_, Result<Dialled, DialError>> {
        Box::pin(async move {
            let stream = match UnixStream::connect(self.file("sock")).await {
                Ok(stream) => stream,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Err(DialError::Gone);
                }
                Err(error) if error.kind() == io::ErrorKind::ConnectionRefused && self.dead() => {
                    return Err(DialError::Gone);
                }
                Err(error) => return Err(error.into()),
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
        })
    }

    fn patience(&self) -> Duration {
        PATIENCE
    }

    fn nonce(&self) -> Result<Nonce, DialError> {
        Ok(random()?)
    }

    fn clear(&self) -> BoxFuture<'_, ()> {
        let (holders, id) = (self.holders.clone(), self.id);
        Box::pin(async move {
            let _ = tokio::task::spawn_blocking(move || holders.forget(id)).await;
        })
    }

    fn foreground(&self, pid: u32) -> Foreground {
        i32::try_from(pid)
            .ok()
            .map(foreground::of_shell)
            .unwrap_or_default()
    }
}

/// Tells machines that share a home folder apart, as the helper does.
#[cfg(not(target_os = "macos"))]
fn machine() -> String {
    let id = std::fs::read("/etc/machine-id")
        .or_else(|_| std::fs::read("/var/lib/dbus/machine-id"))
        .or_else(|_| std::fs::read("/proc/sys/kernel/hostname"))
        .unwrap_or_default();
    tauminus_domain::hold::machine_folder(&id)
}

fn random<const N: usize>() -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// A new own key.
///
/// # Errors
/// When the system gives no random bytes.
pub fn new_key() -> io::Result<Secret> {
    random().map(Secret::from_bytes)
}
