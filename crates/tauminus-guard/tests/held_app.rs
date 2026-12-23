// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The app's own side of a held session against the real helper: an app
//! starts shells, goes away without a word, and the next one finds them.
#![cfg(unix)]
#![expect(
    clippy::disallowed_methods,
    reason = "the tests wait for other processes on their own threads"
)]

use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use tauminus_app::agents::AgentSessions;
use tauminus_app::held::{DialError, Dialled, HeldSession, HolderDial, attach};
use tauminus_app::ports::{
    BoxFuture, Foreground, HeldAgent, HeldNote, KeptShells, KeptState, LaunchError, OutputSink,
    PtyLauncher, SinkClosed, TerminalEvent, TerminalInput,
};
use tauminus_app::{FIRST_VIEW, LocalShells, ScreenSnapshot, SessionConfig, SessionManager};
use tauminus_domain::agent_launch::{AgentCli, LaunchToken};
use tauminus_domain::agent_status::HostTime;
use tauminus_domain::hold::{HeldId, Launch, Nonce, Secret};
use tauminus_domain::{HostRef, LocalShell, SessionId, TerminalSize};
use tauminus_pty::held::HeldPtyLauncher;
use tauminus_pty::{IntegratedPtyLauncher, ShellIntegration};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::UnixStream;

const GUARD: &str = env!("CARGO_BIN_EXE_tauminus-guard");
const SOON: Duration = Duration::from_secs(30);

fn eventually<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let until = Instant::now() + SOON;
    loop {
        if let Some(found) = check() {
            return found;
        }
        assert!(Instant::now() < until, "{what} did not happen");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A home folder. What a failed test left running ends with it.
struct Home(PathBuf);

impl Home {
    fn new() -> Self {
        let mut name = [0_u8; 6];
        io::Read::read_exact(&mut std::fs::File::open("/dev/urandom").unwrap(), &mut name).unwrap();
        let name = name
            .iter()
            .fold(String::new(), |all, b| format!("{all}{b:02x}"));
        let root = PathBuf::from("/tmp").join(format!("ta-{name}"));
        std::fs::create_dir(&root).unwrap();
        Self(root.canonicalize().unwrap())
    }

    /// The folder with the holders' files.
    fn folder(&self) -> PathBuf {
        let top = self.0.join(".tauminus/hold");
        if cfg!(target_os = "macos") {
            return top;
        }
        // Below it is one for this machine, once there was a holder.
        let mut below = std::fs::read_dir(&top).into_iter().flatten().flatten();
        below.next().map_or(top, |machine| machine.path())
    }

    fn holder(&self, id: SessionId) -> i32 {
        let record = std::fs::read(self.folder().join(format!("{}.json", id.hex()))).unwrap();
        let record: serde_json::Value = serde_json::from_slice(&record).unwrap();
        i32::try_from(record["holder"].as_i64().unwrap()).unwrap()
    }

    fn signal(&self, id: SessionId, signal: nix::sys::signal::Signal) {
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(self.holder(id)), signal).unwrap();
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let Ok(files) = std::fs::read_dir(self.folder()) else {
            return;
        };
        for file in files.flatten().map(|file| file.path()) {
            if let Some(id) = file.file_stem().and_then(|name| name.to_str())
                && file.extension().is_some_and(|end| end == "json")
            {
                let _ = std::process::Command::new(GUARD)
                    .args(["hold-stop", "--folder"])
                    .arg(self.folder())
                    .arg(id)
                    .output();
            }
        }
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Exit(Option<u32>);

/// What one view got.
#[derive(Default)]
struct Seen {
    text: String,
    answered: bool,
    exit: Option<Exit>,
    lost: bool,
}

#[derive(Clone, Default)]
struct View(Arc<Mutex<Seen>>);

impl View {
    fn wait(&self, words: &str) {
        eventually(words, || {
            self.0.lock().unwrap().text.contains(words).then_some(())
        });
    }
}

impl OutputSink for View {
    fn send_output(&self, _at: u64, batch: Vec<u8>) -> Result<(), SinkClosed> {
        let text = String::from_utf8_lossy(&batch).into_owned();
        self.0.lock().unwrap().text.push_str(&text);
        Ok(())
    }

    fn send_exit(&self, code: Option<u32>) {
        self.0.lock().unwrap().exit = Some(Exit(code));
    }

    fn send_lost(&self) {
        self.0.lock().unwrap().lost = true;
    }

    fn send_screen(&self, _at: u64, snapshot: ScreenSnapshot) -> bool {
        let mut seen = self.0.lock().unwrap();
        if let Some(above) = snapshot.above {
            if above.fresh {
                seen.text.clear();
            }
            seen.text.push_str(&above.rows);
        }
        seen.text.push_str(&snapshot.contents);
        true
    }

    fn send_answered(&self) {
        self.0.lock().unwrap().answered = true;
    }
}

/// One run of the app. Dropping it ends its tasks as a killed app's end.
struct App {
    runtime: tokio::runtime::Runtime,
    launcher: Arc<HeldPtyLauncher>,
    sessions: Arc<SessionManager>,
    shells: LocalShells,
}

const KEY: [u8; 32] = [7; 32];

fn launcher(home: &Path, helper: Option<&'static str>, key: [u8; 32]) -> HeldPtyLauncher {
    launcher_with(home, helper, key, Launch::HISTORY)
}

fn launcher_with(
    home: &Path,
    helper: Option<&'static str>,
    key: [u8; 32],
    history: u32,
) -> HeldPtyLauncher {
    HeldPtyLauncher::new(
        IntegratedPtyLauncher::new(ShellIntegration::new(home.join("integration"))),
        home,
        Arc::new(move || helper.map(PathBuf::from)),
        Arc::new(move || Ok(Secret::from_bytes(key))),
        Arc::new(move |_| history),
    )
    .unwrap()
}

impl App {
    fn start(home: &Home) -> Self {
        Self::with(launcher(&home.0, Some(GUARD), KEY))
    }

    fn with(launcher: HeldPtyLauncher) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let launcher = Arc::new(launcher);
        let sessions = Arc::new(SessionManager::new(SessionConfig::default()));
        let shells = LocalShells::new(launcher.clone(), Arc::clone(&sessions));
        Self {
            runtime,
            launcher,
            sessions,
            shells,
        }
    }

    /// Runs on a blocking thread, as the desktop's commands do.
    fn blocking<T: Send + 'static>(&self, job: impl FnOnce() -> T + Send + 'static) -> T {
        self.runtime
            .block_on(async { tokio::task::spawn_blocking(job).await.unwrap() })
    }

    fn try_open(&self, shell: LocalShell) -> Result<(SessionId, View), LaunchError> {
        self.try_open_at(shell, TerminalSize::default())
    }

    fn try_open_at(
        &self,
        shell: LocalShell,
        size: TerminalSize,
    ) -> Result<(SessionId, View), LaunchError> {
        let slot = self.sessions.reserve().unwrap().with_size(size);
        let id = slot.id();
        let launcher = Arc::clone(&self.launcher);
        let stream =
            self.blocking(move || launcher.launch_kept(id, &shell, size, &HeldNote::default()))?;
        let view = View::default();
        let _in_runtime = self.runtime.enter();
        let opened = self.sessions.attach(
            slot,
            stream,
            view.clone(),
            tauminus_domain::SessionMeta::local(),
        );
        assert_eq!(opened, id);
        Ok((id, view))
    }

    fn open(&self, script: &str) -> (SessionId, View) {
        self.try_open(sh(script)).unwrap()
    }

    /// Gives the ids of those that still run.
    fn restore(&self) -> Vec<SessionId> {
        let (shells, launcher) = (self.shells.clone(), Arc::clone(&self.launcher));
        self.blocking(move || shells.restore(&*launcher, None));
        let all = self.sessions.list().into_iter();
        all.filter(|one| one.end.is_none())
            .map(|one| one.id)
            .collect()
    }

    fn show(&self, id: SessionId) -> View {
        let view = View::default();
        self.runtime
            .block_on(self.sessions.attach_view(id, view.clone()))
            .unwrap();
        view
    }

    /// Waits for `words` in a view that says what it showed, as the page does:
    /// the program waits for a view that does not.
    fn read_until(&self, id: SessionId, view: &View, number: u32, words: &str) -> String {
        let mut shown = 0;
        eventually(words, || {
            let text = view.0.lock().unwrap().text.clone();
            let new = text.len() - shown;
            if new > 0 {
                self.sessions.acknowledge(id, number, new).unwrap();
                shown = text.len();
            }
            text.contains(words).then_some(text)
        })
    }

    fn write(&self, id: SessionId, words: &str) {
        self.runtime
            .block_on(self.sessions.write(id, words.as_bytes().to_vec()))
            .unwrap();
    }

    fn kept(&self) -> Vec<(SessionId, KeptState)> {
        let launcher = Arc::clone(&self.launcher);
        let list = self.blocking(move || launcher.list()).unwrap();
        list.into_iter().map(|one| (one.id, one.state)).collect()
    }
}

fn sh(script: &str) -> LocalShell {
    LocalShell {
        program: Some("/bin/sh".into()),
        args: vec!["-c".into(), script.into()],
        ..LocalShell::default()
    }
}

#[test]
fn the_next_app_goes_on_with_a_shell() {
    let home = Home::new();
    let first = App::start(&home);
    let (id, view) = first.open("read a; echo got=$a; read b; echo both=$a$b; exit 3");
    first.write(id, "one\n");
    view.wait("got=one");
    assert!(view.0.lock().unwrap().answered);
    drop(first);

    let second = App::start(&home);
    assert_eq!(second.restore(), [id]);
    let listed = second.sessions.list();
    assert!(listed.len() == 1 && listed[0].outlives && listed[0].end.is_none());
    let view = second.show(id);
    view.wait("got=one");
    assert!(view.0.lock().unwrap().answered);
    second.write(id, "two\n");
    view.wait("both=onetwo");
    let code = eventually("the exit", || view.0.lock().unwrap().exit);
    assert_eq!(code, Exit(Some(3)));
    eventually("nothing left", || second.kept().is_empty().then_some(()));
}

/// The numbered lines of `view` go up to `last` without a gap or a double.
/// `whole`: from the first one. It may get more than its holder keeps, as the
/// holder can still be reading what the program wrote.
fn shows_the_last(last: usize, whole: bool, view: &View) {
    let text = eventually("the scrollback", || {
        let text = view.0.lock().unwrap().text.clone();
        let lines = text.matches("-abcdefghij").count();
        (lines > 100 && text.contains("all out")).then_some(text)
    });
    let numbers: Vec<usize> = text
        .match_indices("-abcdefghij")
        .map(|(at, _)| text[at - 5..at].parse().unwrap())
        .collect();
    let first = numbers[0];
    assert!(
        numbers.iter().copied().eq(first..=last),
        "{} lines from {first}",
        numbers.len()
    );
    assert_eq!(first == 1, whole);
    assert!(numbers.len() > 9_000, "{} lines", numbers.len());
    assert_eq!(text.contains("earlier lines were not kept"), !whole);
}

/// 40,000 lines and 3 MiB: more than the default keeps, in lines and in bytes.
#[test]
fn the_next_app_shows_as_much_history_as_was_set() {
    const LINES: usize = 40_000;
    let script = format!(
        "awk 'BEGIN {{ for (n = 1; n <= {LINES}; n++) \
         printf \"n%05d-{}\\n\", n }}'; echo all out; exec sleep 1000",
        "abcdefghij".repeat(7)
    );
    for (history, whole) in [(Launch::HISTORY, false), (Launch::MAX_HISTORY, true)] {
        let home = Home::new();
        let app = App::with(launcher_with(&home.0, Some(GUARD), KEY, history));
        let size = TerminalSize::new(100, 30).unwrap();
        let (id, view) = app.try_open_at(sh(&script), size).unwrap();
        app.read_until(id, &view, FIRST_VIEW, "all out");
        drop((app, view));
        let app = App::start(&home);
        app.restore();
        let view = app.show(id);
        // The screen comes first, then all of it.
        shows_the_last(LINES, whole, &view);
        // A page that loads again has nothing, and gets all of it once more.
        shows_the_last(LINES, whole, &app.show(id));
        app.sessions.close(id).unwrap();
        eventually("nothing left", || app.kept().is_empty().then_some(()));
    }
}

#[test]
fn a_full_screen_program_comes_back_whole() {
    let home = Home::new();
    let app = App::start(&home);
    // Not the size a session has before its window says one.
    let size = TerminalSize::new(90, 38).unwrap();
    let script = concat!(
        "trap 'echo RESIZED' WINCH; printf '\\033[?1049h\\033[H\\033[2JTOP-ROW",
        "\\033[37;1Hrow-37\\033[38;1HLAST-ROW\\033[5;5H'; while :; do sleep 0.05; done",
    );
    let (id, view) = app.try_open_at(sh(script), size).unwrap();
    view.wait("LAST-ROW");
    drop(app);
    let app = App::start(&home);
    app.restore();
    let view = app.show(id);
    view.wait("TOP-ROW");
    std::thread::sleep(Duration::from_millis(300));
    let text = view.0.lock().unwrap().text.clone();
    assert!(
        text.contains("row-37") && text.contains("LAST-ROW"),
        "{text:?}"
    );
    assert!(!text.contains("RESIZED"), "{text:?}");
}

#[test]
fn a_shell_that_ended_meanwhile_says_how() {
    let home = Home::new();
    let first = App::start(&home);
    let (id, view) = first.open("echo up; sleep 1; echo last words; exit 7");
    view.wait("up");
    drop((first, view));
    std::thread::sleep(Duration::from_millis(1500));

    let second = App::start(&home);
    assert_eq!(second.restore().len(), 1);
    let view = second.show(id);
    view.wait("last words");
    let code = eventually("the exit", || view.0.lock().unwrap().exit);
    assert_eq!(code, Exit(Some(7)));
    eventually("nothing left", || second.kept().is_empty().then_some(()));
    drop(second);
    assert_eq!(App::start(&home).restore(), []);
}

#[test]
fn closing_a_tab_ends_its_program() {
    let home = Home::new();
    let app = App::start(&home);
    let (id, view) = app.open("echo up; exec sleep 1000");
    view.wait("up");
    app.sessions.close(id).unwrap();
    eventually("nothing left", || app.kept().is_empty().then_some(()));
}

#[test]
fn quitting_for_good_ends_everything_that_was_kept() {
    let home = Home::new();
    let app = App::start(&home);
    let views: Vec<_> = [
        "echo up; exec sleep 1000",
        "trap '' HUP TERM; echo up; while :; do sleep 0.1; done",
        "echo up; read a",
    ]
    .into_iter()
    .map(|script| app.open(script))
    .collect();
    for (_, view) in &views {
        view.wait("up");
    }
    // One nobody looks at, from the app before.
    drop((views, app));
    let app = App::start(&home);
    assert_eq!(app.restore().len(), 3);
    let began = Instant::now();
    app.runtime.block_on(app.sessions.close_outliving());
    // The app exits right after this.
    assert!(began.elapsed() < Duration::from_secs(4));
    drop(app);
    let app = App::start(&home);
    eventually("nothing left", || app.kept().is_empty().then_some(()));
    assert_eq!(app.restore(), []);
}

#[test]
fn an_agent_is_in_the_list_again_and_a_shell_is_not() {
    let home = Home::new();
    let first = App::start(&home);
    let (shell, view) = first.open("echo up; read a");
    view.wait("up");
    let agent = SessionId::new(77);
    let note = HeldNote {
        agent: Some(HeldAgent::new(
            &LaunchToken::from_bytes([7; 16]),
            AgentCli::Codex,
            None,
            None,
            None,
        )),
        full_access: false,
    };
    let launcher = Arc::clone(&first.launcher);
    let script = sh("echo ready; read a; echo heard $a; read b; exit 6");
    let size = TerminalSize::default();
    let mut stream = first
        .blocking(move || launcher.launch_kept(agent, &script, size, &note))
        .unwrap();
    // Its program runs from here on.
    let come = first.runtime.block_on(stream.events.recv());
    assert!(come.is_some());
    drop((stream, view, first));

    let next = App::start(&home);
    let agents = Arc::new(AgentSessions::new(Arc::clone(&next.sessions), || {
        HostTime(7)
    }));
    let screens = tauminus_agents::AgentScreens::new(
        tauminus_agents::RuleBook::built_in(),
        next.runtime.handle().clone(),
    );
    let (shells, launcher) = (next.shells.clone(), Arc::clone(&next.launcher));
    let list = Arc::clone(&agents);
    next.blocking(move || shells.restore(&*launcher, Some((&list, &screens))));
    let rows = agents.rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].attached, Some(agent));
    assert_eq!(
        (&rows[0].key.host, rows[0].cli),
        (&HostRef::Local, Some(AgentCli::Codex))
    );
    let marked = |id| {
        let all = next.sessions.list();
        all.iter().find(|one| one.id == id).unwrap().meta.agent
    };
    assert!(marked(agent) && !marked(shell));
    let view = next.show(agent);
    view.wait("ready");
    next.write(agent, "go\n");
    view.wait("heard go");
    next.write(agent, "\n");
    let end = eventually("the exit", || view.0.lock().unwrap().exit);
    assert_eq!(end, Exit(Some(6)));
    eventually("leaving the list", || {
        let there = agents.rows().iter().any(|row| row.attached.is_some());
        (!there).then_some(())
    });
}

#[test]
fn a_lost_holder_is_told_once() {
    use nix::sys::signal::Signal::SIGKILL;
    let home = Home::new();
    let app = App::start(&home);
    let (seen, view) = app.open("echo up; exec sleep 1000");
    view.wait("up");
    let killed = Instant::now();
    home.signal(seen, SIGKILL);
    eventually("the loss", || view.0.lock().unwrap().lost.then_some(()));
    // Not only when the app has tried for as long as it waits for an answer.
    assert!(killed.elapsed() < Duration::from_secs(4));
    // It was told, so the next start has nothing to tell.
    eventually("nothing left", || app.kept().is_empty().then_some(()));
    let (unseen, view) = app.open("echo up; exec sleep 1000");
    view.wait("up");
    drop(app);
    home.signal(unseen, SIGKILL);
    eventually("the end of the holder", || {
        let app = App::start(&home);
        let states = app.kept();
        let lost = KeptState::Lost { restarted: false };
        states.iter().all(|(_, state)| *state == lost).then_some(())
    });

    let app = App::start(&home);
    assert_eq!(app.restore(), []);
    let view = app.show(unseen);
    view.wait("was lost");
    assert!(view.0.lock().unwrap().lost);
    drop(app);
    let app = App::start(&home);
    app.restore();
    assert_eq!(app.sessions.list(), []);
}

#[test]
fn a_program_that_cannot_start_says_why() {
    let home = Home::new();
    let app = App::start(&home);
    let missing = LocalShell {
        program: Some("/no/such/program".into()),
        ..LocalShell::default()
    };
    assert!(matches!(
        app.try_open(missing),
        Err(LaunchError::Spawn { program, .. }) if program == "/no/such/program"
    ));
    let nowhere = LocalShell {
        cwd: Some("/no/such/folder".into()),
        ..sh("true")
    };
    assert!(matches!(
        app.try_open(nowhere),
        Err(LaunchError::FolderUnavailable { .. })
    ));
    assert_eq!(app.kept(), []);
}

#[test]
fn a_shell_starts_even_without_a_holder() {
    let home = Home::new();
    // A helper that is not there, one that is no helper, and one that hangs
    // up at once.
    for helper in [None, Some("/no/such/helper"), Some("/usr/bin/true")] {
        let app = App::with(launcher(&home.0, helper, KEY));
        let (_, view) = app.open("echo here; exit 4");
        view.wait("here");
        let code = eventually("the exit", || view.0.lock().unwrap().exit);
        assert_eq!(code, Exit(Some(4)));
        assert!(!view.0.lock().unwrap().answered);
    }
}

#[test]
fn another_key_reaches_nothing_and_ends_nothing() {
    let home = Home::new();
    let first = App::start(&home);
    let (id, view) = first.open("echo up; read a; echo got=$a");
    view.wait("up");
    drop(first);
    let stranger = App::with(launcher(&home.0, Some(GUARD), [8; 32]));
    assert_eq!(stranger.restore(), []);
    stranger.show(id).wait("may still run");
    drop(stranger);
    let app = App::start(&home);
    assert_eq!(app.restore().len(), 1);
    app.write(id, "me\n");
    app.show(id).wait("got=me");
}

#[test]
fn the_program_gets_the_apps_terminal_and_environment() {
    let home = Home::new();
    let app = App::start(&home);
    let shell = LocalShell {
        env: vec![("OWN_WORD".into(), "a b".into())],
        cwd: Some(home.0.clone()),
        ..sh("echo \"[$OWN_WORD|$TERM|$(pwd)|$(stty size)]\"; ulimit -n")
    };
    let (_, view) = app.try_open(shell).unwrap();
    let want = format!("[a b|xterm-256color|{}|24 80]", home.0.display());
    view.wait(&want);
}

/// Reaches a holder over connections that break again and again.
struct Breaking {
    socket: PathBuf,
    /// Bytes each connection carries before it breaks.
    after: usize,
    dials: AtomicU32,
}

struct Thin {
    stream: UnixStream,
    left: Arc<AtomicUsize>,
}

impl Thin {
    fn take(&self, n: usize) -> io::Result<()> {
        let left = self.left.load(Ordering::Relaxed);
        if left < n {
            return Err(io::ErrorKind::ConnectionReset.into());
        }
        self.left.store(left - n, Ordering::Relaxed);
        Ok(())
    }
}

impl AsyncRead for Thin {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        std::task::ready!(Pin::new(&mut self.stream).poll_read(cx, buf))?;
        let n = buf.filled().len() - before;
        Poll::Ready(self.take(n))
    }
}

impl AsyncWrite for Thin {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.take(buf.len())?;
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

impl HolderDial for Breaking {
    fn dial(&self) -> BoxFuture<'_, Result<Dialled, DialError>> {
        Box::pin(async move {
            self.dials.fetch_add(1, Ordering::Relaxed);
            let stream = match UnixStream::connect(&self.socket).await {
                Ok(stream) => stream,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Err(DialError::Gone);
                }
                Err(error) => return Err(error.into()),
            };
            let process = stream.peer_cred()?.pid().unwrap().cast_unsigned();
            Ok(Dialled {
                stream: Box::new(Thin {
                    stream,
                    left: Arc::new(AtomicUsize::new(self.after)),
                }),
                process,
            })
        })
    }

    fn patience(&self) -> Duration {
        SOON
    }

    fn nonce(&self) -> Result<Nonce, DialError> {
        let mut nonce = Nonce::default();
        io::Read::read_exact(&mut std::fs::File::open("/dev/urandom")?, &mut nonce)?;
        Ok(nonce)
    }

    fn foreground(&self, _pid: u32) -> Foreground {
        Foreground::Idle
    }
}

/// Every byte once, both ways, over connections that keep breaking.
#[test]
fn nothing_is_lost_or_doubled_over_broken_connections() {
    let home = Home::new();
    let app = App::start(&home);
    // Echo off, so what comes back is what the program read.
    let (id, view) = app.open(
        "stty -echo; echo ready; i=0; while [ $i -lt 400 ]; do read a; echo \"<$a>\"; i=$((i+1)); done; echo flood; seq 1 60000; echo end",
    );
    view.wait("ready");
    drop(app);

    let dial = Arc::new(Breaking {
        socket: home.folder().join(format!("{}.sock", id.hex())),
        // Enough for the largest frame, or no connection brings anything.
        after: 100_000,
        dials: AtomicU32::new(0),
    });
    let held = HeldId::from_bytes(id.get().to_be_bytes());
    let session = HeldSession {
        id: held,
        secret: Secret::from_bytes(KEY).of_session(held),
        size: Some(TerminalSize::default()),
        client: [9; 16],
        profile: None,
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let text = runtime.block_on(async {
        let held = attach(dial.clone(), session).await.unwrap();
        let (input, mut events) = (held.stream.input, held.stream.events);
        tokio::spawn(async move {
            for i in 0..400 {
                let line = format!("k{i}\n").into_bytes();
                if input.send(TerminalInput::Data(line)).await.is_err() {
                    return;
                }
            }
            // Dropping the queue would only say that nobody types any more.
            std::future::pending::<()>().await;
        });
        let mut text = Vec::new();
        loop {
            match tokio::time::timeout(SOON, events.recv()).await.unwrap() {
                Some(TerminalEvent::Output(bytes)) => text.extend_from_slice(&bytes),
                Some(TerminalEvent::Exited { code }) => {
                    assert_eq!(code, Some(0));
                    return text;
                }
                Some(_) => {}
                None => panic!("the stream ended without an exit"),
            }
        }
    });
    let text = String::from_utf8(text).unwrap();
    // A macOS terminal repeats the CR of a line end when its queue is full
    // just then, with a holder or without one.
    let typed: Vec<&str> = text
        .lines()
        .map(|line| line.trim_end_matches('\r'))
        .filter(|line| line.starts_with('<'))
        .collect();
    let want: Vec<String> = (0..400).map(|i| format!("<k{i}>")).collect();
    assert_eq!(typed, want);
    let flood = text.split_once("flood").unwrap().1;
    let numbers: Vec<u32> = flood
        .lines()
        .filter_map(|line| line.trim().parse().ok())
        .collect();
    assert_eq!(numbers.len(), 60_000);
    assert!(numbers.iter().zip(1..).all(|(&got, want)| got == want));
    assert!(
        dial.dials.load(Ordering::Relaxed) > 3,
        "no connection broke"
    );
}

/// Two copies of the helper, each in a folder of its own as an install makes
/// them. The holders start from the first.
fn installed(home: &Home) -> (HeldPtyLauncher, HeldPtyLauncher) {
    let program = std::fs::read(GUARD).unwrap();
    let digest = tauminus_app::project_files::sha256_hex(&program);
    let [old, new] = ["old", &digest[..16]].map(|name| {
        let folder = home.0.join("holder").join(name);
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("tauminus-guard");
        std::fs::copy(GUARD, &file).unwrap();
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o700);
        std::fs::set_permissions(&file, mode).unwrap();
        let file: &'static str = Box::leak(file.to_str().unwrap().into());
        launcher(&home.0, Some(file), KEY)
    });
    (old, new)
}

#[test]
fn a_session_goes_on_with_a_new_release_and_the_view_sees_nothing_of_it() {
    let home = Home::new();
    let (old, new) = installed(&home);
    let app = App::with(old);
    let (id, view) =
        app.open("stty -echo; echo ready; seq 1 30000; while read a; do echo \"<$a>\"; done");
    view.wait("ready");
    let holder = home.holder(id);
    let kept = app.sessions.list().remove(0).keeper;
    assert_eq!(kept.as_deref(), Some(env!("CARGO_PKG_VERSION")));

    let release = new.release().unwrap();
    let other = tauminus_domain::hold::Upgrade {
        sha256: [1; 32],
        ..release.clone()
    };
    let renew = |to| app.runtime.block_on(app.sessions.renew(id, to));
    assert_eq!(renew(vec![]), Err("no release is known".to_owned()));
    let missing = renew(vec![other.clone()]).unwrap_err();
    assert_eq!(missing, "the new version is not installed");
    // Built for several machines, and only one of them is this one.
    assert_eq!(renew(vec![other, release.clone()]), Ok(()));
    assert_eq!(renew(vec![release]), Ok(()));

    app.write(id, "still here\n");
    view.wait("<still here>");
    assert_eq!(home.holder(id), holder);
    let seen = view.0.lock().unwrap();
    assert!(!seen.lost && seen.exit.is_none());
    let numbers = seen
        .text
        .lines()
        .filter_map(|line| line.trim().parse::<u32>().ok());
    assert!(numbers.eq(1..=30_000));
}

#[test]
fn an_older_release_is_told_by_its_numbers() {
    use tauminus_app::held::is_older;
    assert!(is_older("0.0.6", "0.0.7") && is_older("0.9.9", "0.10.0"));
    assert!(!is_older("0.0.7", "0.0.7") && !is_older("0.1.0", "0.0.9"));
    assert!(!is_older("", "0.0.7") && !is_older("0.0.6.1", "0.0.7"));
}

/// A program may ask while nobody looks, so the holder must know.
#[test]
fn a_program_asks_for_the_colours_the_app_has_now() {
    use tauminus_app::held::Looks;
    use tauminus_domain::hold::Rgb;
    let looks = |shade| Looks {
        background: Some(Rgb(shade, shade, shade)),
        ..Looks::default()
    };
    let home = Home::new();
    let app = App::start(&home);
    app.launcher.set_looks(&looks(0x12));
    // Shows the reply without its escape characters.
    let ask = r"printf '\033]11;?\033\\'; dd bs=1 count=24 2>/dev/null | tr -d '\033\\'; echo";
    let (id, view) = app.open(&format!(
        "stty raw -echo; echo in $TAUMINUS_SESSION; {ask}; n=0; while :; do {ask}; echo \"#$((n+=1))#\"; sleep 0.02; done"
    ));
    view.wait(&format!("in {}", id.hex()));
    view.wait("rgb:1212/1212/1212");
    app.launcher.set_looks(&looks(0xfa));
    view.wait("rgb:fafa/fafa/fafa");

    // The next app does not know its colours yet, and takes none away.
    drop(app);
    let next = App::start(&home);
    assert_eq!(next.restore(), [id]);
    let view = next.show(id);
    view.wait("#100#");
}

/// The link breaks before it carried the screen, each time.
#[test]
fn a_link_that_carries_nothing_whole_is_not_tried_without_a_pause() {
    let home = Home::new();
    let app = App::start(&home);
    let (id, view) = app.open("seq 1 20000; echo up; read a");
    view.wait("up");
    drop(app);
    let dial = Arc::new(Breaking {
        socket: home.folder().join(format!("{}.sock", id.hex())),
        after: 20_000,
        dials: AtomicU32::new(0),
    });
    let held = HeldId::from_bytes(id.get().to_be_bytes());
    let session = HeldSession {
        id: held,
        secret: Secret::from_bytes(KEY).of_session(held),
        size: None,
        client: [9; 16],
        profile: None,
    };
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let held = attach(dial.clone(), session).await.unwrap();
        let mut events = held.stream.events;
        let watch = async { while events.recv().await.is_some() {} };
        let ended = tokio::time::timeout(Duration::from_secs(3), watch).await;
        assert!(ended.is_err(), "it goes on trying");
    });
    // At 50, 100, 200, 400, 800 and 1600 ms.
    let dials = dial.dials.load(Ordering::Relaxed);
    assert!((3..=8).contains(&dials), "{dials} connections");
}
