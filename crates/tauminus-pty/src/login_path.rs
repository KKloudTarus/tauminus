// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Reads the `PATH` a new terminal has from the user's login shell, for an
//! app that macOS started with the system's own folders only (ADR 0054).

use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::os::unix::ffi::OsStringExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, PoisonError, mpsc};
use std::time::Duration;

use nix::sys::signal::{Signal, kill, killpg};
use nix::unistd::Pid;
use tauminus_app::search_path;
use tokio::io::AsyncReadExt as _;
use tokio::process::{Child, Command};
use tokio::sync::watch;
use tracing::{debug, warn};

/// What macOS gives an app opened from Finder, the Dock or Launchpad.
const FINDER: &str = "/usr/bin:/bin:/usr/sbin:/sbin";

/// How long the shell may take with the files of an interactive shell, and
/// then without them.
const LIMITS: [Duration; 2] = [Duration::from_secs(8), Duration::from_secs(4)];

/// Bytes read of what the shell's files print.
const LONGEST: u64 = 256 * 1024;

/// How long a shell that is done or was told to end may take for it.
const ENDING: Duration = Duration::from_secs(1);

/// The login shell while it is asked for its `PATH`. The app keeps this as long
/// as it runs. Dropping it ends a shell that still runs, with its process
/// group, and returns once that is over.
#[derive(Debug)]
#[must_use = "dropping it ends the shell"]
pub struct LoginShell {
    stop: watch::Sender<bool>,
    /// Closed when nothing is left to end.
    over: Mutex<mpsc::Receiver<()>>,
}

impl Drop for LoginShell {
    fn drop(&mut self) {
        self.stop.send_replace(true);
        let over = self.over.get_mut().unwrap_or_else(PoisonError::into_inner);
        // Longer than ending it takes, for a shell that does not even start.
        let _ = over.recv_timeout(2 * ENDING);
    }
}

/// Reads the login shell's `PATH` in the background when the app was opened
/// from Finder. Call it once, before anything runs a command.
pub fn read_login_path() -> Option<LoginShell> {
    (cfg!(target_os = "macos") && from_finder(std::env::var_os("PATH").as_deref()))
        .then(|| read_path_of(crate::shells::default_program(), LIMITS))
}

/// Reads the `PATH` of `shell` in the background, with a time limit for each
/// of the two ways to ask it. Commands on This computer wait for the result.
pub fn read_path_of(shell: PathBuf, limits: [Duration; 2]) -> LoginShell {
    let reading = search_path::begin(limits.iter().sum::<Duration>() + ENDING);
    let (stop, mut stopping) = watch::channel(false);
    let (running, over) = mpsc::channel::<()>();
    let read = move || {
        let _running = running;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        let runtime = match runtime {
            Ok(runtime) => runtime,
            Err(error) => return warn!(%error, "could not read the login shell's PATH"),
        };
        runtime.block_on(async {
            for (interactive, limit) in [true, false].into_iter().zip(limits) {
                let asked = {
                    let limit = tokio::time::timeout(limit, stopped(&mut stopping));
                    ask(command(&shell, interactive), async { _ = limit.await }).await
                };
                // One that answered as the app quits still has to be ended.
                let Some((path, mut shell)) = asked else {
                    if *stopping.borrow() {
                        return;
                    }
                    debug!(interactive, "the login shell gave no PATH");
                    continue;
                };
                let Some(path) = usable(&path, std::env::var_os("PATH").as_deref()) else {
                    leave(&mut shell, &mut stopping).await;
                    if *stopping.borrow() {
                        return;
                    }
                    continue;
                };
                reading.found(path);
                return leave(&mut shell, &mut stopping).await;
            }
            warn!("no PATH from the login shell: programs only it knows are not found");
        });
    };
    let thread = std::thread::Builder::new().name("login-path".into());
    if let Err(error) = thread.spawn(read) {
        warn!(%error, "could not read the login shell's PATH");
    }
    LoginShell {
        stop,
        over: Mutex::new(over),
    }
}

/// Ends when the app wants the shell to.
async fn stopped(stopping: &mut watch::Receiver<bool>) {
    let _ = stopping.wait_for(|stop| *stop).await;
}

fn from_finder(path: Option<&OsStr>) -> bool {
    path.is_none_or(|path| path == FINDER)
}

/// `shell` as a terminal starts it, up to the command it is to run. An
/// interactive one reads every file of the shell. Without `interactive` it is
/// for a user whose files for that wait for a terminal, or start another
/// program in the shell's place.
#[allow(
    unsafe_code,
    reason = "std has no setsid for a child; see the SAFETY note on pre_exec"
)]
fn command(shell: &Path, interactive: bool) -> Command {
    let mut command = Command::new(shell);
    match shell.file_name().and_then(OsStr::to_str) {
        // csh and tcsh refuse `-l` beside another option, and go by the dash
        // before their name.
        Some(name) if name.ends_with("csh") => command.arg0(format!("-{name}")),
        _ => command.arg("-l"),
    };
    if interactive {
        command.arg("-i");
    }
    if let Some(home) = std::env::var_os("HOME") {
        command.current_dir(home);
    }
    command
        // As in a terminal here: some files stop early in a "dumb" one.
        .env("TERM", "xterm-256color")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    // SAFETY: the closure only calls setsid, which is async-signal-safe,
    // between fork and exec.
    unsafe {
        // Away from the terminal the app itself may have, which would stop an
        // interactive shell in the background. Also a process group of its own.
        command.pre_exec(|| {
            nix::unistd::setsid()
                .map(drop)
                .map_err(std::io::Error::from)
        });
    }
    command
}

/// The `PATH` that `shell` has once it has read its files, and the shell,
/// which may still run its files for the end of a session. `None` when it does
/// not say so before `limit`; its process group is ended then.
///
/// The files may print anything, also text of others such as a message of the
/// day, and in between two commands. So one program prints the answer in one
/// write, between two marks that no text can know.
async fn ask(mut shell: Command, limit: impl Future<Output = ()>) -> Option<(OsString, Child)> {
    let mut mark = String::from("tauminus-path-");
    for byte in crate::held::random::<16>().ok()? {
        write!(mark, "{byte:02x}").expect("String");
    }
    // Every shell reads this the same. `sh` would make up a `PATH` that the
    // files removed, so `printenv` tells.
    let print = "/bin/sh -c 'exec /usr/bin/printf \"\\n%s\\n%s\\n%s\\n\" \"$0\" \"$(/usr/bin/printenv PATH)\" \"$0\"'";
    shell.arg("-c").arg(format!("{print} {mark}"));
    let mut child = shell
        .spawn()
        .inspect_err(|error| debug!(%error, "the login shell did not start"))
        .ok()?;
    let mut out = child.stdout.take()?.take(LONGEST);
    let read = async {
        let mut said = Vec::new();
        while out.read_buf(&mut said).await.ok()? > 0 {
            if let Some(path) = answer(&said, &mark) {
                return Some(path);
            }
        }
        None
    };
    let path = tokio::select! {
        path = read => path,
        () = limit => None,
    };
    if let Some(path) = path {
        return Some((path, child));
    }
    end(&mut child).await;
    None
}

/// Gives a shell that said its `PATH` a moment for its files for the end of a
/// session, and then ends it.
async fn leave(shell: &mut Child, stopping: &mut watch::Receiver<bool>) {
    let over = tokio::select! {
        over = tokio::time::timeout(ENDING, shell.wait()) => over.is_ok(),
        () = stopped(stopping) => false,
    };
    if !over {
        end(shell).await;
    }
}

/// Ends a shell that still runs, with its process group.
async fn end(shell: &mut Child) {
    let Some(group) = shell.id().and_then(|pid| i32::try_from(pid).ok()) else {
        return;
    };
    let group = Pid::from_raw(group);
    // What the files run may clean up, as Git does with its locks. The shell
    // stands still for it, or it would go on with the next line. It also
    // keeps its number, which is the group's, until the last signal.
    let _ = kill(group, Signal::SIGSTOP);
    let _ = killpg(group, Signal::SIGTERM);
    tokio::time::sleep(ENDING / 2).await;
    let _ = killpg(group, Signal::SIGKILL);
    let _ = tokio::time::timeout(ENDING, shell.wait()).await;
}

/// The line between the two lines `mark`, or `None` before the second is
/// complete. O(n) in `said`.
fn answer(said: &[u8], mark: &str) -> Option<OsString> {
    let line = format!("\n{mark}\n");
    let find = |text: &[u8]| {
        text.windows(line.len())
            .position(|part| part == line.as_bytes())
    };
    let rest = &said[find(said)? + line.len()..];
    let path = &rest[..find(rest)?];
    (!path.is_empty() && !path.contains(&b'\n')).then(|| OsString::from_vec(path.to_vec()))
}

/// The folders of `login`, then those of `own` it does not name, so nothing
/// the app finds without it is lost. Entries that are not absolute are left
/// out: they would name a program in whatever folder a command runs in. So are
/// those that are not UTF-8, which a command's environment here cannot hold.
/// `None` when the shell names no folder.
fn usable(login: &OsStr, own: Option<&OsStr>) -> Option<OsString> {
    let folders = |path: &OsStr| {
        std::env::split_paths(path)
            .filter(|folder| folder.is_absolute() && folder.to_str().is_some())
            .collect()
    };
    let mut all: Vec<PathBuf> = folders(login);
    if all.is_empty() {
        return None;
    }
    for folder in own.map(folders).unwrap_or_default() {
        if !all.contains(&folder) {
            all.push(folder);
        }
    }
    std::env::join_paths(all).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    /// Long enough for any machine. What a test waits for ends sooner.
    const LONG: Duration = Duration::from_secs(120);

    #[test]
    fn only_the_path_macos_gives_an_app_makes_it_ask() {
        assert!(from_finder(None));
        assert!(from_finder(Some(FINDER.as_ref())));
        for own in ["/opt/homebrew/bin:/usr/bin:/bin", "/usr/bin:/bin", ""] {
            assert!(!from_finder(Some(own.as_ref())), "{own}");
        }
    }

    #[test]
    fn the_answer_is_the_line_between_the_two_marks() {
        let said = "Welcome to mark\n\nmark\n/a b:/c\nmark\nbye\n";
        assert_eq!(answer(said.as_bytes(), "mark"), Some("/a b:/c".into()));
        // Not complete yet, and one that something else printed into.
        for part in ["", "\nmark\n", "\nmark\n/a:/b\n", "\nmark\n/a:/b\nmar"] {
            assert_eq!(answer(part.as_bytes(), "mark"), None, "{part}");
        }
        assert_eq!(answer(b"\nmark\n/x\n/a:/b\nmark\n", "mark"), None);
        assert_eq!(answer(b"\nmark\n\nmark\n", "mark"), None);
    }

    #[test]
    fn the_own_folders_stay_and_entries_no_command_can_use_go() {
        let own = Some(FINDER.as_ref());
        let path = usable("/opt/homebrew/bin:.::bin:/bin".as_ref(), own).unwrap();
        assert_eq!(path, "/opt/homebrew/bin:/bin:/usr/bin:/usr/sbin:/sbin");
        let odd = OsString::from_vec(b"/a:/caf\xe9:/b".to_vec());
        assert_eq!(usable(&odd, None).unwrap(), "/a:/b");
        for none in ["", ".", "bin::"] {
            assert_eq!(usable(none.as_ref(), own), None, "{none}");
        }
    }

    /// A shell whose files are `files`. They run in `dir`, so they can name
    /// what is in it without its path, which would need quotes in a script.
    fn shell(dir: &Path, files: &str) -> PathBuf {
        let at = dir.join("shell");
        let text = format!(
            "#!/bin/sh\ncd \"${{0%/*}}\" || exit\nfor last; do :; done\n{files}\neval \"$last\"\n"
        );
        std::fs::write(&at, text).unwrap();
        std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o755)).unwrap();
        at
    }

    async fn asked(shell: &Path) -> Option<OsString> {
        let (path, _shell) = ask(command(shell, true), tokio::time::sleep(LONG)).await?;
        Some(path)
    }

    #[tokio::test]
    async fn files_that_print_do_not_change_the_answer() {
        let dir = tempfile::tempdir().unwrap();
        let shell = shell(
            dir.path(),
            // The second is the answer of a shell with this process's number.
            "printf '\\ntauminus-path-%s\\n/forged\\ntauminus-path-%s\\n' $$ $$\n\
             echo hello; printf 'no line end'; echo oops >&2; PATH=/from/files:$PATH",
        );
        let path = asked(&shell).await.unwrap();
        assert!(path.to_str().unwrap().starts_with("/from/files:"));
    }

    #[tokio::test]
    async fn files_that_hang_are_ended_and_leave_nothing_running() {
        let mut dir = tempfile::Builder::new();
        let dir = dir.prefix("a user's \"$1\" ").tempdir().unwrap();
        let pids = dir.path().join("pids");
        // One child does not mind the first signal. The other cleans up, and the
        // shell, which survives the signal as an interactive one does, must not
        // go on to the next line then.
        let (cleaned, next) = (dir.path().join("cleaned"), dir.path().join("next"));
        let files = "trap : TERM\n(trap '' TERM; exec sleep 600) & one=$!\n\
             sh -c 'trap \": > cleaned; exit\" TERM; echo $1 $2 $$ > pids; while :; do sleep 0.05; done' \
             sh $one $$\n: > next";
        let shell = shell(dir.path(), files);
        let read = || std::fs::read_to_string(&pids).unwrap_or_default();
        let hangs = async {
            while !read().ends_with('\n') {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        // When the numbers never come, the shell is ended all the same.
        let hangs = async { drop(tokio::time::timeout(LONG, hangs).await) };
        assert!(ask(command(&shell, true), hangs).await.is_none());
        assert!(cleaned.exists());
        assert!(!next.exists());
        for pid in read().split_whitespace() {
            let pid = Pid::from_raw(pid.parse().unwrap());
            // The one the shell left goes to init, which reaps it soon.
            let gone = async {
                while kill(pid, None).is_ok() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            };
            let gone = tokio::time::timeout(LONG, gone).await;
            assert!(gone.is_ok(), "{pid} runs");
        }
    }

    #[tokio::test]
    async fn files_that_end_the_shell_or_never_stop_printing_give_no_answer() {
        let dir = tempfile::tempdir().unwrap();
        for files in ["exit 0", "exec true", "yes", "unset PATH"] {
            let shell = shell(dir.path(), files);
            assert_eq!(asked(&shell).await, None, "{files}");
        }
        assert_eq!(asked(&dir.path().join("missing")).await, None);
    }

    /// The real shells of this machine read their own files, from a home
    /// folder of this test.
    #[tokio::test]
    async fn real_shells_answer_with_what_their_files_set() {
        for (name, file, text) in [
            ("zsh", ".zshrc", "export PATH=/from/rc:$PATH"),
            ("bash", ".bash_profile", "export PATH=/from/rc:$PATH"),
            // Prints before each command, as those do that set a window title.
            (
                "bash",
                ".bash_profile",
                "export PATH=/from/rc:$PATH; trap 'echo now' DEBUG",
            ),
            (
                "fish",
                ".config/fish/config.fish",
                "set -gx PATH /from/rc $PATH",
            ),
            ("tcsh", ".tcshrc", "setenv PATH /from/rc:$PATH"),
            ("tcsh", ".login", "setenv PATH /from/rc:$PATH"),
        ] {
            let folders = ["/bin", "/usr/bin", "/opt/homebrew/bin", "/usr/local/bin"];
            let at = folders.iter().map(|folder| Path::new(folder).join(name));
            let Some(shell) = at.into_iter().find(|at| at.is_file()) else {
                continue;
            };
            let home = tempfile::tempdir().unwrap();
            let rc = home.path().join(file);
            std::fs::create_dir_all(rc.parent().unwrap()).unwrap();
            std::fs::write(&rc, format!("{text}\n")).unwrap();
            let mut command = command(&shell, true);
            command
                .env("HOME", home.path())
                .env_remove("ZDOTDIR")
                .env_remove("XDG_CONFIG_HOME")
                .current_dir(home.path());
            let asked = ask(command, tokio::time::sleep(LONG)).await;
            let (path, _shell) = asked.unwrap_or_else(|| panic!("{name} said nothing"));
            let path = path.to_str().unwrap();
            assert!(path.starts_with("/from/rc:"), "{name}, {file}: {path}");
        }
    }
}
