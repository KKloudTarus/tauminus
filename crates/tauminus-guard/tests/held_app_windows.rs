// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The app's own side of a held session on Windows against the real helper:
//! an app starts shells, goes away without a word, and the next one finds
//! them.
#![cfg(windows)]
#![expect(
    clippy::disallowed_methods,
    reason = "the tests wait for other processes on their own threads"
)]

use std::hash::{BuildHasher as _, RandomState};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tauminus_app::agents::AgentSessions;
use tauminus_app::ports::{
    HeldAgent, HeldNote, KeptShells, KeptState, LaunchError, OutputSink, PtyLauncher, SinkClosed,
};
use tauminus_app::{FIRST_VIEW, LocalShells, ScreenSnapshot, SessionConfig, SessionManager};
use tauminus_domain::agent_launch::{AgentCli, LaunchToken};
use tauminus_domain::agent_status::HostTime;
use tauminus_domain::hold::{Launch, Secret};
use tauminus_domain::{HostRef, LocalShell, SessionId, TerminalSize};
use tauminus_pty::held::HeldPtyLauncher;
use tauminus_pty::{IntegratedPtyLauncher, ShellIntegration};

mod windows_fixture;

use windows_fixture::alive;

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
        // Short: a socket path has at most 100 bytes.
        let name = RandomState::new().hash_one(Instant::now()) % (1 << 32);
        let extra = r"\ta-01234567\.tauminus\hold\0123456789abcdef0123456789abcdef.sock".len();
        let root = windows_fixture::short_base(extra).join(format!("ta-{name:08x}"));
        std::fs::create_dir(&root).unwrap();
        Self(root)
    }

    /// The folder with the holders' files.
    fn folder(&self) -> PathBuf {
        self.0.join(".tauminus").join("hold")
    }

    fn record(&self, id: SessionId) -> serde_json::Value {
        let record = std::fs::read(self.folder().join(format!("{}.json", id.hex()))).unwrap();
        serde_json::from_slice(&record).unwrap()
    }

    fn holder(&self, id: SessionId) -> u32 {
        u32::try_from(self.record(id)["holder"].as_u64().unwrap()).unwrap()
    }

    fn program(&self, id: SessionId) -> u32 {
        u32::try_from(self.record(id)["pid"].as_u64().unwrap()).unwrap()
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        if let Ok(files) = std::fs::read_dir(self.folder()) {
            for file in files.flatten().map(|file| file.path()) {
                if let Some(id) = file.file_stem().and_then(|name| name.to_str())
                    && file.extension().is_some_and(|end| end == "json")
                {
                    let _ = Command::new(GUARD)
                        .args(["hold-stop", "--folder"])
                        .arg(self.folder())
                        .arg(id)
                        .output();
                }
            }
        }
        let until = Instant::now() + Duration::from_secs(5);
        while std::fs::remove_dir_all(&self.0).is_err() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Exit(Option<u32>);

#[derive(Default)]
struct Seen {
    text: String,
    /// All bytes that came, also those a new screen replaced.
    came: usize,
    exit: Option<Exit>,
    lost: bool,
}

impl Seen {
    fn push(&mut self, text: &str) {
        self.text.push_str(text);
        self.came += text.len();
    }
}

#[derive(Clone, Default)]
struct View(Arc<Mutex<Seen>>);

impl View {
    fn wait(&self, words: &str) {
        eventually(words, || {
            self.0.lock().unwrap().text.contains(words).then_some(())
        });
    }

    fn exit(&self) -> Exit {
        eventually("the exit", || self.0.lock().unwrap().exit)
    }
}

impl OutputSink for View {
    fn send_output(&self, _at: u64, batch: Vec<u8>) -> Result<(), SinkClosed> {
        let text = String::from_utf8_lossy(&batch).into_owned();
        self.0.lock().unwrap().push(&text);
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
            seen.push(&above.rows);
        }
        seen.push(&snapshot.contents);
        true
    }

    fn send_answered(&self) {}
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
        self.try_open(cmd(script)).unwrap()
    }

    fn restore(&self) -> Vec<SessionId> {
        let (shells, launcher) = (self.shells.clone(), Arc::clone(&self.launcher));
        let kept: Arc<dyn KeptShells> = launcher;
        self.blocking(move || shells.restore(&kept, None));
        let all = self.sessions.list().into_iter();
        all.filter(|one| one.end.is_none())
            .map(|one| one.id)
            .collect()
    }

    fn show(&self, id: SessionId) -> View {
        self.show_numbered(id).0
    }

    /// Also gives the number that the view acknowledges with.
    fn show_numbered(&self, id: SessionId) -> (View, u32) {
        let view = View::default();
        let attached = self
            .runtime
            .block_on(self.sessions.attach_view(id, view.clone()))
            .unwrap();
        (view, attached.view)
    }

    /// Waits for `words` in a view that says what it showed and answers what
    /// `ConPTY` asks, as the page does: the program waits for a view that
    /// does neither.
    fn read_until(&self, id: SessionId, view: &View, number: u32, words: &str) -> String {
        let (mut shown, mut answered) = (0, 0);
        eventually(words, || {
            let (text, came) = {
                let seen = view.0.lock().unwrap();
                (seen.text.clone(), seen.came)
            };
            if came > shown {
                self.sessions.acknowledge(id, number, came - shown).unwrap();
                shown = came;
            }
            let asks = text.matches("\x1b[6n").count();
            for _ in answered..asks {
                self.write(id, "\x1b[1;1R");
            }
            answered = asks;
            text.contains(words).then_some(text)
        })
    }

    fn write(&self, id: SessionId, words: &str) {
        self.runtime
            .block_on(self.sessions.write(id, words.as_bytes().to_vec()))
            .unwrap();
    }

    /// Waits for `words` and answers what the app's own terminal asks, as
    /// the page does: `ConPTY` asks where the cursor is, and waits.
    fn answer_until(&self, id: SessionId, view: &View, words: &str) {
        let mut answered = 0;
        eventually(words, || {
            let text = view.0.lock().unwrap().text.clone();
            let asks = text.matches("\x1b[6n").count();
            for _ in answered..asks {
                self.write(id, "\x1b[1;1R");
            }
            answered = asks;
            text.contains(words).then_some(())
        });
    }

    fn kept(&self) -> Vec<(SessionId, KeptState)> {
        let launcher = Arc::clone(&self.launcher);
        let list = self.blocking(move || launcher.list()).unwrap();
        list.into_iter().map(|one| (one.id, one.state)).collect()
    }
}

fn cmd(script: &str) -> LocalShell {
    LocalShell {
        program: Some("cmd.exe".into()),
        args: vec!["/d".into(), "/s".into(), "/c".into(), script.into()],
        ..LocalShell::default()
    }
}

/// A `PowerShell` script, given encoded so that no quoting of the command
/// line changes it.
fn powershell(script: &str) -> LocalShell {
    let encoded = windows_fixture::encoded_command(script);
    LocalShell {
        program: Some("powershell.exe".into()),
        args: vec![
            "-NoLogo".into(),
            "-NoProfile".into(),
            "-EncodedCommand".into(),
            encoded,
        ],
        ..LocalShell::default()
    }
}

/// Waits without the shell's own time running on, for long enough that a
/// program would notice.
const AWHILE: &str = "ping -n 1000 127.0.0.1 > nul";

#[test]
fn the_next_app_goes_on_with_a_shell() {
    let home = Home::new();
    let first = App::start(&home);
    let (id, view) =
        first.open("set /p a= & call echo got=%a% & set /p b= & call echo both=%a%%b% & exit 3");
    first.write(id, "one\r");
    view.wait("got=one");
    let program = home.program(id);
    drop(first);
    // The app is gone, its shell is not.
    assert!(alive(program));

    let second = App::start(&home);
    assert_eq!(second.restore(), [id]);
    let listed = second.sessions.list();
    assert!(listed.len() == 1 && listed[0].outlives && listed[0].end.is_none());
    let view = second.show(id);
    view.wait("got=one");
    second.write(id, "two\r");
    view.wait("both=onetwo");
    assert_eq!(view.exit(), Exit(Some(3)));
    eventually("nothing left", || second.kept().is_empty().then_some(()));
}

/// What the app notes for an agent's terminal: the agent it runs.
fn agent_note() -> HeldNote {
    HeldNote {
        reports_only: false,
        agent: Some(HeldAgent::new(
            &LaunchToken::from_bytes([7; 16]),
            AgentCli::Codex,
            None,
            None,
            None,
        )),
        full_access: false,
    }
}

/// The next app puts an agent's terminal back in the agent list under its
/// own id, and a shell's not: an agent restored as a shell would be missing
/// there. The agent still answers, and leaves the list when it ends.
#[test]
fn an_agent_is_in_the_list_again_and_a_shell_is_not() {
    let home = Home::new();
    let first = App::start(&home);
    let (shell, view) = first.open("echo up & set /p a=");
    view.wait("up");
    let agent = SessionId::new(77);
    let note = agent_note();
    let launcher = Arc::clone(&first.launcher);
    let script = cmd("echo ready & set /p a= & call echo heard %a% & set /p b= & exit 6");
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
    let kept: Arc<dyn KeptShells> = launcher;
    next.blocking(move || shells.restore(&kept, Some((&list, &screens))));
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
    next.write(agent, "go\r");
    view.wait("heard go");
    next.write(agent, "\r");
    assert_eq!(view.exit(), Exit(Some(6)));
    eventually("leaving the list", || {
        let there = agents.rows().iter().any(|row| row.attached.is_some());
        (!there).then_some(())
    });
}

#[test]
fn a_shell_that_ended_meanwhile_says_how() {
    let home = Home::new();
    let first = App::start(&home);
    let (id, view) = first.open("echo up & ping -n 2 127.0.0.1 > nul & echo last words & exit 7");
    view.wait("up");
    drop((first, view));
    std::thread::sleep(Duration::from_millis(2500));

    let second = App::start(&home);
    second.restore();
    assert_eq!(second.sessions.list().len(), 1);
    let view = second.show(id);
    view.wait("last words");
    assert_eq!(view.exit(), Exit(Some(7)));
    eventually("nothing left", || second.kept().is_empty().then_some(()));
    drop(second);
    assert_eq!(App::start(&home).restore(), []);
}

#[test]
fn closing_a_tab_ends_its_program() {
    let home = Home::new();
    let app = App::start(&home);
    let (id, view) = app.open(&format!("echo up & {AWHILE}"));
    view.wait("up");
    let program = windows_fixture::Opened::open(home.program(id), None).expect("the program runs");
    app.sessions.close(id).unwrap();
    eventually("nothing left", || app.kept().is_empty().then_some(()));
    assert!(
        program.ends_within(SOON),
        "the program outlived its session"
    );
}

#[test]
fn quitting_for_good_ends_everything_that_was_kept() {
    let home = Home::new();
    let app = App::start(&home);
    let views: Vec<_> = (0..2)
        .map(|_| app.open(&format!("echo up & {AWHILE}")))
        .collect();
    for (_, view) in &views {
        view.wait("up");
    }
    drop((views, app));
    let app = App::start(&home);
    let all = app.restore();
    assert_eq!(all.len(), 2);
    let (other, view) = app.open("echo up & set /p a=");
    view.wait("up");
    app.runtime.block_on(app.sessions.close_outliving(&all));
    drop((view, app));
    let app = App::start(&home);
    eventually("one left", || (app.kept().len() == 1).then_some(()));
    assert_eq!(app.restore(), [other]);
}

#[test]
fn a_lost_holder_is_told() {
    let home = Home::new();
    let app = App::start(&home);
    let (id, view) = app.open(&format!("echo up & {AWHILE}"));
    view.wait("up");
    let (holder, program) = (home.holder(id), home.program(id));
    // Only the holder that wrote the record: a process that got its number
    // since started at another time, and is left alone.
    let start = home.record(id)["holder_start"].as_u64();
    let holder = windows_fixture::Opened::open(holder, start).expect("the holder runs");
    holder.end();
    eventually("the loss", || view.0.lock().unwrap().lost.then_some(()));
    // The session's job ends with its holder: nothing runs unseen.
    eventually("the end of the program", || (!alive(program)).then_some(()));
}

#[test]
fn a_program_that_cannot_start_says_why() {
    let home = Home::new();
    let app = App::start(&home);
    let missing = home.0.join("no-such-program.exe");
    let shell = LocalShell {
        program: Some(missing.to_str().unwrap().into()),
        ..LocalShell::default()
    };
    assert!(matches!(
        app.try_open(shell),
        Err(LaunchError::Spawn { .. })
    ));
    let nowhere = LocalShell {
        cwd: Some(home.0.join("no-such-folder")),
        ..cmd("exit 0")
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
    for helper in [None, Some(r"C:\no\such\helper.exe")] {
        let app = App::with(launcher(&home.0, helper, KEY));
        let (id, view) = app.open("echo here & exit 4");
        app.answer_until(id, &view, "here");
        assert_eq!(view.exit(), Exit(Some(4)));
    }
}

#[test]
fn another_key_reaches_nothing_and_ends_nothing() {
    let home = Home::new();
    let first = App::start(&home);
    let (id, view) = first.open("echo up & set /p a= & call echo got=%a% & set /p b=");
    view.wait("up");
    drop(first);
    let stranger = App::with(launcher(&home.0, Some(GUARD), [8; 32]));
    assert_eq!(stranger.restore(), []);
    stranger.show(id).wait("may still run");
    drop(stranger);
    let app = App::start(&home);
    assert_eq!(app.restore().len(), 1);
    app.write(id, "me\r");
    app.show(id).wait("got=me");
}

#[test]
fn the_program_gets_the_apps_terminal_and_environment() {
    let home = Home::new();
    let app = App::start(&home);
    let shell = LocalShell {
        env: vec![("OWN_WORD".into(), "a b".into())],
        cwd: Some(home.0.clone()),
        ..cmd("echo [%OWN_WORD%^|%TERM%^|%CD%] & set /p a=")
    };
    let (_, view) = app.try_open(shell).unwrap();
    let want = format!("[a b|xterm-256color|{}]", home.0.display());
    view.wait(&want);
}

/// Where the app that is killed keeps its home, in [`an_app_that_is_killed`].
const KILLED_HOME: &str = "TAUMINUS_TEST_KILLED_HOME";

/// A process that a failed test does not leave behind.
struct Killed(std::process::Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The last tick a ticker wrote in `home`.
fn last_tick(home: &Path) -> Option<u32> {
    let text = std::fs::read_to_string(home.join("ticks.txt")).ok()?;
    text.lines()
        .filter_map(|line| line.trim().parse().ok())
        .next_back()
}

#[test]
fn a_shell_goes_on_when_the_app_is_killed() {
    let home = Home::new();
    // An app in a process of its own, ended as the system ends one.
    let app = Command::new(std::env::current_exe().unwrap())
        .args([
            "an_app_that_is_killed",
            "--exact",
            "--ignored",
            "--nocapture",
        ])
        .env(KILLED_HOME, &home.0)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut app = Killed(app);
    eventually("ticks", || last_tick(&home.0).filter(|&tick| tick >= 3));
    app.0.kill().unwrap();
    app.0.wait().unwrap();
    let then = last_tick(&home.0).unwrap();
    // Its shell goes on printing with nobody there, for longer than the
    // holder waits for the app that controls it.
    eventually("ticks without the app", || {
        last_tick(&home.0).filter(|&tick| tick >= then + 8)
    });

    let next = App::start(&home);
    let [id] = next.restore()[..] else {
        panic!("one session");
    };
    let view = next.show(id);
    let now = last_tick(&home.0).unwrap();
    view.wait(&format!("tick {}", now + 2));
}

/// The app of [`a_shell_goes_on_when_the_app_is_killed`], which shows a
/// ticker until it is killed.
#[test]
#[ignore = "runs as the app that a_shell_goes_on_when_the_app_is_killed kills"]
fn an_app_that_is_killed() {
    let Some(home) = std::env::var_os(KILLED_HOME) else {
        return;
    };
    let home = PathBuf::from(home);
    let app = App::with(launcher(&home, Some(GUARD), KEY));
    // From `home`, so the file needs no quotes, which cmd would not read
    // through the C runtime's.
    let script = "for /l %i in (1,1,100000) do @(echo tick %i & (echo %i)>>ticks.txt & ping -n 2 127.0.0.1 > nul)";
    let shell = LocalShell {
        cwd: Some(home.clone()),
        ..cmd(script)
    };
    let (_id, view) = app.try_open(shell).unwrap();
    view.wait("tick 1");
    loop {
        std::thread::sleep(Duration::from_secs(60));
    }
}

/// The numbered lines of `view` go up to `last` without a gap or a double.
/// `whole`: from the first one. It may get more than its holder keeps, as the
/// holder can still be reading what the program wrote.
fn shows_the_last(last: usize, whole: bool, app: &App, id: SessionId) {
    let (view, number) = app.show_numbered(id);
    // The screen comes first, the lines above it after.
    eventually("the scrollback", || {
        let text = view.0.lock().unwrap().text.clone();
        (text.matches("-abcdefghij").count() > 100).then_some(())
    });
    let text = app.read_until(id, &view, number, "all out");
    // What paints the screen is left out; a line may end in it.
    let mut parts = text.split("\x1b[");
    let mut plain = parts.next().unwrap().to_owned();
    for part in parts {
        let end = part.find(|c: char| ('@'..='~').contains(&c)).unwrap();
        plain.push_str(&part[end + 1..]);
    }
    let text = plain;
    let numbers: Vec<usize> = text
        .match_indices("-abcdefghij")
        .filter_map(|(at, _)| text.get(at - 5..at)?.parse().ok())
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
        "$row = 'abcdefghij' * 7; 1..{LINES} | ForEach-Object {{ 'n{{0:d5}}-{{1}}' -f $_, $row }}; \
         'all out'; Start-Sleep 1000"
    );
    for (history, whole) in [(Launch::HISTORY, false), (Launch::MAX_HISTORY, true)] {
        let home = Home::new();
        let app = App::with(launcher_with(&home.0, Some(GUARD), KEY, history));
        let size = TerminalSize::new(100, 30).unwrap();
        let (id, view) = app.try_open_at(powershell(&script), size).unwrap();
        app.read_until(id, &view, FIRST_VIEW, "all out");
        drop((app, view));
        let app = App::start(&home);
        app.restore();
        // The screen comes first, then all of it.
        shows_the_last(LINES, whole, &app, id);
        // A page that loads again has nothing, and gets all of it once more.
        shows_the_last(LINES, whole, &app, id);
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
    let script = "$e = [char]27; $size = $Host.UI.RawUI.WindowSize; \
        [Console]::Write(\"$e[?1049h$e[H$e[2JTOP-ROW$e[37;1Hrow-37$e[38;1HLAST-ROW$e[5;5H\"); \
        while ($true) { Start-Sleep -Milliseconds 50; \
        if (-not $Host.UI.RawUI.WindowSize.Equals($size)) { [Console]::Write('RESIZED') } }";
    let (id, view) = app.try_open_at(powershell(script), size).unwrap();
    app.read_until(id, &view, FIRST_VIEW, "LAST-ROW");
    drop(app);
    let app = App::start(&home);
    app.restore();
    let (view, number) = app.show_numbered(id);
    app.read_until(id, &view, number, "TOP-ROW");
    std::thread::sleep(Duration::from_millis(300));
    let text = view.0.lock().unwrap().text.clone();
    assert!(
        text.contains("row-37") && text.contains("LAST-ROW"),
        "{text:?}"
    );
    assert!(!text.contains("RESIZED"), "{text:?}");
    app.sessions.close(id).unwrap();
    eventually("nothing left", || app.kept().is_empty().then_some(()));
}
