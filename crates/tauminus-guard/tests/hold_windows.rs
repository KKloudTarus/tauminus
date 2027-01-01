// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Real holders on Windows, started as the app starts them, with real
//! programs in a real pseudoconsole.
#![cfg(windows)]
#![expect(
    clippy::disallowed_methods,
    reason = "the tests wait for other processes on their own threads"
)]

use std::hash::{BuildHasher as _, RandomState};
use std::io::{ErrorKind, Read, Write};
use std::os::windows::process::CommandExt as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use tauminus_domain::TerminalSize;
use tauminus_domain::hold::{
    Attach, Attached, Control, Decoder, Exit, Frame, Greeting, HeldId, Hello, Launch, Launched,
    NOTHING_RUNS, Profile, Resume, Role, Secret, SessionState, Side, Signal, StartFailure,
    VERSIONS,
};
use uds_windows::UnixStream;

mod windows_fixture;

use windows_fixture::alive;

const GUARD: &str = env!("CARGO_BIN_EXE_tauminus-guard");
const SOON: Duration = Duration::from_secs(20);

fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    for chunk in bytes.chunks_mut(8) {
        let word = RandomState::new().hash_one(Instant::now()).to_ne_bytes();
        chunk.copy_from_slice(&word[..chunk.len()]);
    }
    bytes
}

fn size(cols: u16, rows: u16) -> TerminalSize {
    TerminalSize::new(cols, rows).unwrap()
}

/// Waits until `check` gives something.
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

/// A folder of holders. What a failed test left running ends with it.
struct Place {
    root: PathBuf,
    started: std::cell::RefCell<Vec<(u32, windows_fixture::Opened)>>,
    /// The helper that holds, as the app installs it: a copy of this build's,
    /// or of the one `TAUMINUS_HOLDER` names, as a measurement of a release
    /// build does, with the shipped console host beside it.
    program: PathBuf,
}

impl Place {
    fn new() -> Self {
        let name = u64::from_ne_bytes(random());
        let extra = r"\th-0123456789abcdef\hold\0123456789abcdef0123456789abcdef.sock".len();
        let root = windows_fixture::short_base(extra).join(format!("th-{name:016x}"));
        std::fs::create_dir(&root).unwrap();
        let mut place = Self {
            root,
            started: std::cell::RefCell::default(),
            program: std::env::var_os("TAUMINUS_HOLDER")
                .map_or_else(|| GUARD.into(), PathBuf::from),
        };
        place.install();
        place
    }

    /// The folder the helper runs from.
    fn build(&self) -> &std::path::Path {
        self.program.parent().unwrap()
    }

    /// Copies the helper and the shipped console host into one folder.
    fn install(&mut self) {
        let build = self.root.join("build");
        std::fs::create_dir(&build).unwrap();
        let (shipped, names) = shipped_console_host();
        for name in names {
            let file = std::path::Path::new(&name).file_name().unwrap();
            std::fs::copy(shipped.join(&name), build.join(file)).unwrap();
        }
        let copy = build.join("tauminus-guard.exe");
        std::fs::copy(&self.program, &copy).unwrap();
        self.program = copy;
    }

    fn folder(&self) -> PathBuf {
        self.root.join("hold")
    }

    fn launch(&self, argv: &[&str]) -> Launch {
        let env = |name: &str, value: String| (name.as_bytes().to_vec(), value.into_bytes());
        let system = std::env::var("SystemRoot").unwrap();
        Launch {
            session: HeldId::from_bytes(random()),
            secret: Secret::from_bytes(random()),
            argv: argv.iter().map(|arg| arg.as_bytes().to_vec()).collect(),
            arg0: None,
            cwd: self.root.to_str().unwrap().as_bytes().to_vec(),
            account: false,
            env: vec![
                env("SystemRoot", system.clone()),
                env("PATH", format!(r"{system}\System32")),
                env("PATHEXT", ".COM;.EXE;.BAT;.CMD".into()),
            ],
            size: size(80, 24),
            folder: self.folder().to_str().unwrap().as_bytes().to_vec(),
            profile: Profile::default(),
            full_access: false,
            history: Launch::HISTORY,
            note: b"a note".to_vec(),
        }
    }

    fn powershell(&self, script: &str) -> Launch {
        let system = std::env::var("SystemRoot").unwrap();
        let program = format!(r"{system}\System32\WindowsPowerShell\v1.0\powershell.exe");
        let encoded = windows_fixture::encoded_command(script);
        self.launch(&[
            &program,
            "-NoLogo",
            "-NoProfile",
            "-EncodedCommand",
            &encoded,
        ])
    }

    fn cmd(&self, script: &str) -> Launch {
        let cmd = format!(r"{}\System32\cmd.exe", std::env::var("SystemRoot").unwrap());
        self.launch(&[&cmd, "/d", "/s", "/c", script])
    }

    fn start(&self, launch: &Launch) -> Result<Held, String> {
        // As the app starts it: with nothing of its environment, from the
        // root, and without a window.
        let mut child = Command::new(&self.program)
            .arg("hold")
            .env_clear()
            .current_dir("/")
            .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(&launch.encode())
            .unwrap();
        let mut answer = Vec::new();
        // Ends only when the holder has left its streams.
        child
            .stdout
            .take()
            .unwrap()
            .read_to_end(&mut answer)
            .unwrap();
        let status = child.wait().unwrap();
        let answer = Launched::decode(&answer[4..]).unwrap();
        assert!(status.success(), "{answer:?}");
        match answer {
            Launched::Ready { pid, socket } => {
                let opened = windows_fixture::Opened::open(pid, None).unwrap();
                self.started.borrow_mut().push((pid, opened));
                Ok(Held {
                    pid,
                    socket: PathBuf::from(String::from_utf8(socket).unwrap()),
                    session: launch.session,
                    secret: launch.secret.clone(),
                })
            }
            Launched::Refused(reason) => Err(reason),
        }
    }

    fn list(&self) -> Vec<(String, String)> {
        let out = Command::new(GUARD)
            .args(["hold-list", "--folder"])
            .arg(self.folder())
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .filter_map(|line| {
                let entry: serde_json::Value = serde_json::from_str(line).unwrap();
                let text = |name: &str| Some(entry[name].as_str()?.to_owned());
                Some((text("id")?, text("state")?))
            })
            .collect()
    }

    fn state(&self, held: &Held) -> Option<String> {
        let id = held.session.to_string();
        let found = self.list().into_iter().find(|(other, _)| *other == id);
        found.map(|(_, state)| state)
    }

    fn files(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.folder())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// Ends a holder it started, through its handle.
    fn end(&self, held: &Held) {
        let started = self.started.borrow();
        started
            .iter()
            .find(|(pid, _)| *pid == held.pid)
            .unwrap()
            .1
            .end();
    }

    fn stop(&self, held: &Held) -> std::process::Output {
        Command::new(GUARD)
            .args(["hold-stop", "--folder"])
            .arg(self.folder())
            .arg(held.session.to_string())
            .output()
            .unwrap()
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        for (_, started) in self.started.borrow().iter() {
            started.end();
        }
        let until = Instant::now() + Duration::from_secs(5);
        while std::fs::remove_dir_all(&self.root).is_err() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

struct Held {
    pid: u32,
    socket: PathBuf,
    session: HeldId,
    secret: Secret,
}

impl Held {
    fn connect(&self) -> Client {
        Client::on(UnixStream::connect(&self.socket).unwrap(), self.pid)
    }

    fn proven(&self, role: Role) -> Client {
        let mut client = self.connect();
        client.prove(self.session, &self.secret.key(role), role);
        client
    }

    /// Connects as the app does.
    fn attach(&self) -> (Client, Attached) {
        let mut client = self.proven(Role::Control);
        client.send(&Frame::Attach(asks(1)));
        let attached = client.attached();
        (client, attached)
    }

    fn gone(&self) {
        eventually("the end of the holder", || (!alive(self.pid)).then_some(()));
        assert!(!self.socket.exists());
    }
}

fn asks(device: u8) -> Attach {
    Attach {
        client: [device; 16],
        control: true,
        size: Some(size(80, 24)),
        resume: None,
        window: 256 * 1024,
        all: false,
        screen_first: false,
        shared: false,
        profile: None,
    }
}

struct Client {
    stream: UnixStream,
    holder: u32,
    frames: Decoder,
    seen: Vec<u8>,
    offset: u64,
    bulk: u64,
    seq: u64,
}

impl Client {
    fn on(stream: UnixStream, holder: u32) -> Self {
        stream.set_read_timeout(Some(SOON)).unwrap();
        stream.set_write_timeout(Some(SOON)).unwrap();
        Self {
            stream,
            holder,
            frames: Decoder::default(),
            seen: Vec::new(),
            offset: 0,
            bulk: 0,
            seq: 0,
        }
    }

    fn send(&mut self, frame: &Frame) {
        self.stream.write_all(&frame.encode()).unwrap();
    }

    /// The next frame, `None` when the holder closed.
    fn next(&mut self) -> Option<Frame> {
        let mut buffer = vec![0; 64 * 1024];
        loop {
            if let Some(frame) = self.frames.next_frame().unwrap() {
                self.note(&frame);
                return Some(frame);
            }
            match self.stream.read(&mut buffer) {
                Ok(0) => return None,
                Ok(n) => self.frames.push(&buffer[..n]),
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted
                    ) =>
                {
                    return None;
                }
                Err(error) => panic!(
                    "nothing came: {error}, last {:?}",
                    String::from_utf8_lossy(&self.seen[self.seen.len().saturating_sub(200)..])
                ),
            }
        }
    }

    fn note(&mut self, frame: &Frame) {
        match frame {
            Frame::Data { offset, bytes } => {
                self.offset = offset + u64::try_from(bytes.len()).unwrap();
                self.seen.extend_from_slice(bytes);
            }
            Frame::History { bytes, .. } => {
                self.bulk += u64::try_from(bytes.len()).unwrap();
                self.seen.extend_from_slice(bytes);
            }
            Frame::Snapshot { bytes, offset, .. } => {
                self.bulk += u64::try_from(bytes.len()).unwrap();
                self.offset = *offset;
                self.seen.extend_from_slice(bytes);
            }
            _ => return,
        }
        let ack = Frame::Ack {
            offset: self.offset,
            bulk: self.bulk,
        };
        // The holder may be gone already, with its last frames still here.
        let _ = self.stream.write_all(&ack.encode());
    }

    fn prove(&mut self, session: HeldId, key: &Secret, role: Role) {
        let nonce = random();
        self.send(&Frame::Hello(Hello {
            versions: VERSIONS,
            features: Vec::new(),
            nonce,
        }));
        let Some(Frame::Hello(hello)) = self.next() else {
            panic!("no hello");
        };
        let greeting = Greeting {
            session,
            client: nonce,
            holder: hello.nonce,
            process: self.holder,
        };
        let mac = key.proof(Side::Client, role, &greeting);
        self.send(&Frame::Proof { role, mac });
        let Some(Frame::Proof { mac, .. }) = self.next() else {
            panic!("refused");
        };
        assert!(key.verify(&mac, Side::Holder, role, &greeting));
    }

    fn attached(&mut self) -> Attached {
        loop {
            if let Frame::Attached(attached) = self.next().expect("attached") {
                self.seq = attached.input;
                return attached;
            }
        }
    }

    fn type_in(&mut self, text: &str) {
        self.seq += 1;
        let (seq, bytes) = (self.seq, text.as_bytes().to_vec());
        self.send(&Frame::Input { seq, bytes });
    }

    fn sees(&self, text: &str) -> bool {
        String::from_utf8_lossy(&self.seen).contains(text)
    }

    fn until(&mut self, text: &str) {
        while !self.sees(text) {
            let frame = self.next();
            assert!(
                frame.is_some(),
                "closed before {text:?}: {:?}",
                String::from_utf8_lossy(&self.seen)
            );
        }
    }

    fn exit(&mut self) -> Exit {
        loop {
            if let Frame::Exit(exit) = self.next().expect("the end of the program") {
                return exit;
            }
        }
    }

    fn closed(&mut self) {
        while self.next().is_some() {}
    }

    fn wait_for(&mut self, wanted: &Frame) {
        while self.next().expect("still connected") != *wanted {}
    }
}

fn clean(place: &Place, held: &Held) {
    held.gone();
    assert_eq!(place.files(), Vec::<String>::new());
}

#[test]
fn a_program_runs_once_someone_is_there_and_its_end_is_told() {
    let place = Place::new();
    let mark = place.root.join("ran");
    let held = place
        .start(
            &place
                .cmd("type nul > ran & echo hello & set /p line= & call echo got %line% & exit 7"),
        )
        .unwrap();
    assert_eq!(place.state(&held).unwrap(), "waiting");
    let _watcher = held.proven(Role::Watch);
    std::thread::sleep(Duration::from_millis(200));
    assert!(!mark.exists(), "it ran before anyone could see it");
    let (mut client, attached) = held.attach();
    assert_eq!(attached.failure, None);
    assert!(attached.control);
    client.until("hello");
    assert!(mark.exists());
    assert_eq!(place.state(&held).unwrap(), "running");
    client.type_in("yes\r");
    client.until("got yes");
    let exit = client.exit();
    assert_eq!((exit.code, exit.signal), (Some(7), None));
    assert_eq!(place.state(&held).unwrap(), "exited");
    client.send(&Frame::ExitAck);
    client.closed();
    clean(&place, &held);
}

#[test]
fn the_program_keeps_running_while_nobody_is_there() {
    let place = Place::new();
    let held = place
        .start(&place.cmd(
            "echo first & set /p a= & call echo second %a% & set /p b= & call echo third %b% & exit 5",
        ))
        .unwrap();
    let (mut client, _) = held.attach();
    client.until("first");
    client.type_in("one\r");
    client.until("second one");
    // The app is gone; the program is not.
    drop(client);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(place.state(&held).unwrap(), "running");
    let (mut client, attached) = held.attach();
    assert_eq!(attached.failure, None);
    // The screen comes back with what was on it.
    client.until("second one");
    client.type_in("two\r");
    client.until("third two");
    assert_eq!(client.exit().code, Some(5));
    client.send(&Frame::ExitAck);
    client.closed();
    clean(&place, &held);
}

#[test]
fn ctrl_c_reaches_the_program() {
    let place = Place::new();
    let held = place
        .start(&place.cmd("echo up & ping -n 1000 127.0.0.1 > nul & echo after & exit 2"))
        .unwrap();
    let (mut client, _) = held.attach();
    client.until("up");
    std::thread::sleep(Duration::from_millis(500));
    client.send(&Frame::Signal(Signal::Interrupt));
    client.until("after");
    assert_eq!(client.exit().code, Some(2));
}

#[test]
fn an_end_asked_for_closes_the_console() {
    let place = Place::new();
    let held = place
        .start(&place.cmd("echo up & ping -n 1000 127.0.0.1 > nul"))
        .unwrap();
    let (mut client, attached) = held.attach();
    let program = windows_fixture::Opened::open(attached.pid, None).expect("the program runs");
    client.until("up");
    client.send(&Frame::Kill);
    client.exit();
    client.closed();
    clean(&place, &held);
    assert!(
        program.ends_within(SOON),
        "the program outlived its console"
    );
}

#[test]
fn a_session_can_be_stopped_without_its_secret() {
    let place = Place::new();
    let held = place
        .start(&place.cmd("echo up & ping -n 1000 127.0.0.1 > nul"))
        .unwrap();
    let (mut client, attached) = held.attach();
    client.until("up");
    drop(client);
    // Holds the holder's handle, to read how it ended.
    let mut watch = Command::new("powershell.exe")
        .args(["-NoLogo", "-NoProfile", "-Command"])
        .arg(format!(
            "$p = Get-Process -Id {}; $null = $p.Handle; 'watching'; $p.WaitForExit(); $p.ExitCode",
            held.pid
        ))
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = std::io::BufRead::lines(std::io::BufReader::new(watch.stdout.take().unwrap()));
    assert_eq!(lines.next().unwrap().unwrap(), "watching");
    let out = place.stop(&held);
    assert!(out.status.success(), "{out:?}");
    // It was asked, and ended by itself: one made to end exits with 1.
    assert_eq!(lines.next().unwrap().unwrap().trim(), "0");
    watch.wait().unwrap();
    held.gone();
    // The session's job ends with its holder.
    eventually("the end of the program", || {
        (!alive(attached.pid)).then_some(())
    });
    let again = place.stop(&held);
    assert!(!again.status.success());
    assert!(String::from_utf8_lossy(&again.stderr).contains("hold-failed"));
    // The app forgets a session only after a stop that worked, or that says so.
    assert_eq!(
        String::from_utf8_lossy(&again.stdout).trim_end(),
        NOTHING_RUNS
    );
}

#[test]
fn a_holder_that_dies_takes_its_program_along() {
    let place = Place::new();
    let held = place
        .start(&place.cmd("echo up & ping -n 1000 127.0.0.1 > nul"))
        .unwrap();
    let (mut client, attached) = held.attach();
    client.until("up");
    place.end(&held);
    eventually("the end of the program", || {
        (!alive(attached.pid)).then_some(())
    });
    eventually("a lost session", || {
        (place.state(&held)? == "lost").then_some(())
    });
}

#[test]
fn a_program_that_cannot_start_leaves_nothing() {
    let place = Place::new();
    let missing = place.root.join("missing.exe");
    let mut not_text = place.launch(&["cmd.exe"]);
    not_text.argv = vec![vec![0xff, 0xfe]];
    let mut no_folder = place.launch(&["cmd.exe"]);
    no_folder.cwd = place
        .root
        .join("nowhere")
        .to_str()
        .unwrap()
        .as_bytes()
        .to_vec();
    let cases = [
        (
            place.launch(&[missing.to_str().unwrap()]),
            StartFailure::NotFound,
        ),
        (not_text, StartFailure::Other),
        (no_folder, StartFailure::Folder),
    ];
    for (launch, failure) in cases {
        let held = place.start(&launch).unwrap();
        let (mut client, attached) = held.attach();
        assert_eq!(attached.failure, Some(failure));
        client.send(&Frame::ExitAck);
        client.closed();
        clean(&place, &held);
    }
}

#[test]
fn only_this_account_may_use_the_folder() {
    let place = Place::new();
    let held = place.start(&place.cmd("exit 0")).unwrap();
    // The folder is this account's alone, and nobody else's may connect.
    let acl = Command::new("icacls").arg(place.folder()).output().unwrap();
    let text = String::from_utf8_lossy(&acl.stdout);
    let lines: Vec<&str> = text.lines().filter(|line| line.contains(":(")).collect();
    assert_eq!(lines.len(), 1, "{text}");
    let (mut client, _) = held.attach();
    client.exit();
    client.send(&Frame::ExitAck);
    client.closed();
    clean(&place, &held);
}

#[test]
fn a_launch_from_a_path_needs_no_extension() {
    let place = Place::new();
    let launch = place.launch(&["cmd", "/d", "/c", "exit 9"]);
    let held = place.start(&launch).unwrap();
    let (mut client, attached) = held.attach();
    assert_eq!(attached.failure, None);
    assert_eq!(client.exit().code, Some(9));
    client.send(&Frame::ExitAck);
    client.closed();
    clean(&place, &held);
}

#[test]
fn the_launcher_is_gone_before_the_holder() {
    let place = Place::new();
    let held = place.start(&place.cmd("exit 0")).unwrap();
    // `start` saw the launcher end; the holder still answers.
    let (mut client, _) = held.attach();
    assert_eq!(client.exit().code, Some(0));
    client.send(&Frame::ExitAck);
    client.closed();
    clean(&place, &held);
}

/// The processor time `pid` has used.
fn processor_time(pid: u32) -> Duration {
    let out = Command::new("powershell")
        .args(["-NoProfile", "-Command"])
        .arg(format!(
            "[long](Get-Process -Id {pid}).TotalProcessorTime.TotalMilliseconds"
        ))
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let ms: u64 = text.trim().parse().unwrap_or_else(|_| panic!("{out:?}"));
    Duration::from_millis(ms)
}

#[test]
fn a_program_that_outlives_its_console_costs_the_holder_nothing() {
    let place = Place::new();
    let system = std::env::var("SystemRoot").unwrap();
    // Has no console, so it is still there when the console is gone, as a
    // program that takes its time to end is.
    let script = place.root.join("wait.vbs");
    std::fs::write(&script, "WScript.Sleep 100000\r\n").unwrap();
    let wscript = format!(r"{system}\System32\wscript.exe");
    let held = place
        .start(&place.launch(&[&wscript, "//B", "//Nologo", script.to_str().unwrap()]))
        .unwrap();
    let (mut client, attached) = held.attach();
    let program = eventually("the program", || {
        windows_fixture::Opened::open(attached.pid, None)
    });
    let before = processor_time(held.pid);
    client.send(&Frame::Kill);
    // The console closes at once, and the program is ended a second later.
    std::thread::sleep(Duration::from_millis(700));
    assert!(program.runs());
    let after = processor_time(held.pid);
    assert!(
        after.saturating_sub(before) < Duration::from_millis(150),
        "{before:?} then {after:?}"
    );
    client.exit();
    client.closed();
    clean(&place, &held);
    assert!(program.ends_within(SOON), "the program was never ended");
}

#[test]
fn ctrl_c_goes_before_what_was_typed() {
    let place = Place::new();
    let held = place
        .start(&place.cmd("echo up & ping -n 1000 127.0.0.1 > nul & echo after & exit 2"))
        .unwrap();
    let (mut client, _) = held.attach();
    client.until("up");
    // More than the sockets on the way hold, for a program that reads none.
    for _ in 0..32 {
        client.type_in(&"x".repeat(4096));
    }
    client.send(&Frame::Signal(Signal::Interrupt));
    client.until("after");
}

/// What a batch file is given, and what it sees.
const BATCH_ARGS: &[&str] = &[
    "plain",
    "a b",
    r#"x" & echo pwned>pwned.txt & ""#,
    "100%",
    "%PATH%",
    "a&b|c<d>e^f",
    "bang!",
    "",
    "--flag=1",
];
const BATCH_SEEN: &str = r#"[plain "a b" "x"" & echo pwned>pwned.txt & """ "100%" "%PATH%" "a&b|c<d>e^f" "bang!" "" "--flag=1"]"#;

#[test]
fn a_batch_file_gets_its_arguments_as_they_are() {
    let place = Place::new();
    // cmd.exe would read `%TEMP%` in the script's own path too.
    let script = place.root.join("show %TEMP% args.cmd");
    std::fs::write(&script, "@echo off\r\n>\"%~dp0seen.txt\" echo [%*]\r\n").unwrap();
    let script = script.to_str().unwrap();
    let seen = place.root.join("seen.txt");
    // Windows reads `x.cmd\.` as `x.cmd`, and runs it as one.
    for program in [script.to_owned(), format!(r"{script}\.")] {
        let mut argv = vec![program.as_str()];
        argv.extend(BATCH_ARGS);
        let held = place.start(&place.launch(&argv)).unwrap();
        let (mut client, attached) = held.attach();
        assert_eq!(attached.failure, None);
        assert_eq!(client.exit().code, Some(0));
        client.send(&Frame::ExitAck);
        client.closed();
        clean(&place, &held);
        assert_eq!(
            std::fs::read_to_string(&seen).unwrap().trim_end(),
            BATCH_SEEN
        );
        std::fs::remove_file(&seen).unwrap();
        assert!(
            !place.root.join("pwned.txt").exists(),
            "a second command ran"
        );
    }

    // A bare name found on the `PATH` by `PATHEXT` is a batch file too, and
    // a variable's name in an argument stays a name.
    // The script for other shells beside it, as npm writes, is not what
    // runs, and an empty extension in an earlier folder ends nothing.
    let (first, bin) = (place.root.join("first"), place.root.join("bin"));
    std::fs::create_dir(&first).unwrap();
    std::fs::create_dir(&bin).unwrap();
    std::fs::write(bin.join("sample"), "#!/bin/sh\necho wrong\n").unwrap();
    std::fs::write(
        bin.join("sample.cmd"),
        "@echo off\r\n>\"%~dp0seen.txt\" echo [%*]\r\n",
    )
    .unwrap();
    let mut launch = place.launch(&["sample", "%TAUMINUS_SAMPLE%", BATCH_ARGS[2]]);
    let system = std::env::var("SystemRoot").unwrap();
    let path = format!(
        r"{};{};{system}\System32",
        first.to_str().unwrap(),
        bin.to_str().unwrap()
    );
    launch.env.retain(|(name, _)| {
        !name.eq_ignore_ascii_case(b"PATH") && !name.eq_ignore_ascii_case(b"PATHEXT")
    });
    launch.env.push((b"PATH".to_vec(), path.into_bytes()));
    launch
        .env
        .push((b"PATHEXT".to_vec(), b".COM;.EXE;.CMD;".to_vec()));
    launch
        .env
        .push((b"TAUMINUS_SAMPLE".to_vec(), b"blue".to_vec()));
    let held = place.start(&launch).unwrap();
    let (mut client, attached) = held.attach();
    assert_eq!(attached.failure, None);
    assert_eq!(client.exit().code, Some(0));
    client.send(&Frame::ExitAck);
    client.closed();
    clean(&place, &held);
    assert_eq!(
        std::fs::read_to_string(bin.join("seen.txt"))
            .unwrap()
            .trim_end(),
        r#"["%TAUMINUS_SAMPLE%" "x"" & echo pwned>pwned.txt & """]"#
    );
    assert!(!bin.join("pwned.txt").exists() && !place.root.join("pwned.txt").exists());

    // cmd.exe would end the command at a line break, and would find a bare
    // name in the launch's folder first.
    std::fs::write(place.root.join("here.cmd"), "@echo pwned>pwned.txt\r\n").unwrap();
    let cases = [
        (vec![script, "one\ntwo"], StartFailure::Other),
        (vec!["here.cmd"], StartFailure::NotFound),
    ];
    for (argv, failure) in cases {
        let held = place.start(&place.launch(&argv)).unwrap();
        let (mut client, attached) = held.attach();
        assert_eq!(attached.failure, Some(failure));
        client.send(&Frame::ExitAck);
        client.closed();
        clean(&place, &held);
    }
    assert!(!place.root.join("pwned.txt").exists());
}

/// A batch file named from the root of the drive, or found in a `PATH`
/// folder named so, is on the drive of the launch's folder.
#[test]
fn a_batch_file_from_the_root_of_the_drive_runs() {
    let place = Place::new();
    let tools = place.root.join("tools");
    std::fs::create_dir(&tools).unwrap();
    std::fs::write(
        tools.join("sample.bat"),
        "@echo off\r\n>\"%~dp0seen.txt\" echo [%*]\r\n",
    )
    .unwrap();
    let full = tools.to_str().unwrap();
    // The same folder without its drive: `\Users\...\tools`.
    let rooted = &full[2..];
    let system = std::env::var("SystemRoot").unwrap();
    let named = format!(r"{rooted}\sample.bat");
    let mut by_path = place.launch(&["sample", "plain"]);
    by_path.env.retain(|(name, _)| {
        !name.eq_ignore_ascii_case(b"PATH") && !name.eq_ignore_ascii_case(b"PATHEXT")
    });
    by_path.env.push((
        b"PATH".to_vec(),
        format!(r"{rooted};{system}\System32").into_bytes(),
    ));
    by_path.env.push((b"PATHEXT".to_vec(), b".BAT".to_vec()));
    for launch in [place.launch(&[&named, "plain"]), by_path] {
        let held = place.start(&launch).unwrap();
        let (mut client, attached) = held.attach();
        assert_eq!(attached.failure, None);
        assert_eq!(client.exit().code, Some(0));
        client.send(&Frame::ExitAck);
        client.closed();
        clean(&place, &held);
        let seen = std::fs::read_to_string(tools.join("seen.txt")).unwrap();
        assert_eq!(seen.trim_end(), "[plain]");
        std::fs::remove_file(tools.join("seen.txt")).unwrap();
    }
}

/// Forty connections that never prove anything do not keep the app out:
/// the one attached is still answered, and once they close another can
/// attach.
#[test]
fn many_connections_do_not_shut_the_app_out_for_long() {
    let place = Place::new();
    let held = place.start(&place.cmd("set /p a=")).unwrap();
    let (mut client, _) = held.attach();
    let idle: Vec<UnixStream> = (0..40)
        .filter_map(|_| UnixStream::connect(&held.socket).ok())
        .collect();
    assert!(!idle.is_empty());
    client.send(&Frame::InfoRequest);
    // A holder that closes the connection fails it here, not by a wait.
    while !matches!(client.next().expect("the info"), Frame::Info(_)) {}
    drop(idle);
    let (_again, attached) = eventually("room again", || {
        std::panic::catch_unwind(|| held.attach()).ok()
    });
    assert!(attached.control);
}

/// A holder nobody attaches to ends by itself after a while, without
/// running its program and without leaving the files of its session.
#[test]
fn a_holder_nobody_uses_ends_without_running_anything() {
    let place = Place::new();
    let held = place.start(&place.cmd("type nul > ran")).unwrap();
    let start = Instant::now();
    clean(&place, &held);
    assert!(start.elapsed() > Duration::from_secs(5));
    assert!(!place.root.join("ran").exists());
}

/// What one held shell costs, with its console host: run by hand with a
/// release build, `TAUMINUS_HOLDER` naming its `tauminus-guard.exe`.
#[test]
#[ignore = "a measurement"]
#[expect(clippy::print_stderr, reason = "a measure to read")]
fn what_a_held_shell_costs() {
    let place = Place::new();
    let held =
        place
            .start(&place.cmd(
                "(for /l %i in (1,1,2000) do @echo line %i of the output of a shell) & set /p a=",
            ))
            .unwrap();
    let (mut client, _) = held.attach();
    client.until("line 2000 of");
    // The app is gone, as while it is closed.
    drop(client);
    std::thread::sleep(Duration::from_secs(3));
    let pid = held.pid;
    let out = Command::new("powershell")
        .args(["-NoProfile", "-Command"])
        .arg(format!(
            "$all = @(Get-Process -Id {pid}) + @(Get-CimInstance Win32_Process -Filter 'ParentProcessId={pid}' \
             | Where-Object Name -match '^(conhost|OpenConsole)' | ForEach-Object {{ Get-Process -Id $_.ProcessId }}); \
             foreach ($p in $all) {{ '{{0}} {{1:N2}} {{2:N2}}' -f $p.ProcessName, ($p.WorkingSet64 / 1MB), ($p.PrivateMemorySize64 / 1MB) }}"
        ))
        .output()
        .unwrap();
    eprintln!(
        "process, working set MiB, private MiB\n{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// A watcher sees what the program writes, and nothing it sends reaches the
/// program: the controller's shell goes on as if it were not there.
#[test]
fn a_watcher_changes_nothing() {
    let place = Place::new();
    let held = place
        .start(&place.powershell(
            "function size { $s = $Host.UI.RawUI.WindowSize; 'size {0}x{1}' -f $s.Width, $s.Height }; \
             size; $a = Read-Host; \"got <$a>\"; size; Read-Host",
        ))
        .unwrap();
    let (mut owner, _) = held.attach();
    owner.until("size 80x24");
    let mut watcher = held.proven(Role::Watch);
    watcher.send(&Frame::Attach(Attach {
        size: Some(size(10, 5)),
        ..asks(2)
    }));
    assert!(!watcher.attached().control);
    watcher.send(&Frame::Control(Control::Take));
    watcher.type_in("evil\r");
    watcher.send(&Frame::Resize(size(10, 5)));
    watcher.send(&Frame::Signal(Signal::Interrupt));
    watcher.send(&Frame::Signal(Signal::Kill));
    watcher.send(&Frame::Kill);
    watcher.send(&Frame::ExitAck);
    watcher.send(&Frame::InfoRequest);
    while !matches!(watcher.next().expect("the info"), Frame::Info(_)) {}
    owner.type_in("good\r");
    owner.until("got <good>");
    watcher.until("got <good>");
    while String::from_utf8_lossy(&owner.seen)
        .matches("size 80x24")
        .count()
        < 2
    {
        owner.next().unwrap();
    }
    assert!(!owner.sees("evil"));
    assert_eq!(place.state(&held).unwrap(), "running");
}

/// cmd.exe, which runs a batch file however its name is spelled, does not
/// start in a folder on another machine: it would start in the Windows
/// folder instead. From the same folder by its local name it runs. The
/// folder is this machine's own, through its administrative share; the
/// rule itself is tested in `pty_windows` without one.
#[test]
#[ignore = "needs this machine's administrative share; CI runs it on Windows"]
fn cmd_does_not_start_in_a_folder_on_another_machine() {
    let place = Place::new();
    let script = place.root.join("sample.cmd");
    std::fs::write(&script, "@echo here>\"%~dp0here.txt\"\r\n").unwrap();
    let script = script.to_str().unwrap().to_owned();
    let system = std::env::var("SystemRoot").unwrap();
    let cmd = format!(r"{system}\System32\cmd.exe");
    let root = place.root.to_str().unwrap();
    let (drive, rest) = root.split_once(":\\").unwrap();
    let shares = [
        format!(r"\\localhost\{drive}$\{rest}"),
        format!(r"\\?\UNC\localhost\{drive}$\{rest}"),
    ];
    for folder in &shares {
        assert!(std::path::Path::new(folder).is_dir(), "{folder}");
        for program in [&script, &format!(r"{script}\."), &cmd] {
            let mut launch = place.launch(&[program.as_str(), "/d", "/c", "echo x"]);
            launch.cwd = folder.as_bytes().to_vec();
            let held = place.start(&launch).unwrap();
            let (mut client, attached) = held.attach();
            assert_eq!(
                attached.failure,
                Some(StartFailure::Folder),
                "{program} in {folder}"
            );
            client.send(&Frame::ExitAck);
            client.closed();
            clean(&place, &held);
        }
    }
    assert!(!place.root.join("here.txt").exists());
    let held = place
        .start(&place.launch(&[&format!(r"{script}\.")]))
        .unwrap();
    let (mut client, attached) = held.attach();
    assert_eq!(attached.failure, None);
    assert_eq!(client.exit().code, Some(0));
    client.send(&Frame::ExitAck);
    client.closed();
    clean(&place, &held);
    assert!(place.root.join("here.txt").exists());
}

/// A launch given twice starts its program once, also after its holder died.
#[test]
fn a_session_starts_once() {
    let place = Place::new();
    let launch = place.cmd("echo run>>runs & set /p a= & exit 1");
    let held = place.start(&launch).unwrap();
    assert!(place.start(&launch).is_err_and(|r| r.contains("before")));
    let (mut client, _) = held.attach();
    eventually("the program", || {
        place.root.join("runs").exists().then_some(())
    });
    assert!(place.start(&launch).is_err());
    // Its holder dies, and nobody knows how the program ended.
    place.end(&held);
    client.closed();
    eventually("the loss", || (place.state(&held)? == "lost").then_some(()));
    assert!(place.start(&launch).is_err());
    let runs = std::fs::read_to_string(place.root.join("runs")).unwrap();
    assert_eq!(runs.trim_end(), "run");
    // The app takes note, and the name is free.
    let forget = Command::new(GUARD)
        .args(["hold-forget", &held.session.to_string(), "--folder"])
        .arg(place.folder())
        .status()
        .unwrap();
    assert!(forget.success());
    assert_eq!(place.files(), Vec::<String>::new());
}

/// Only the controller types and sizes; another device takes control when
/// it asks, and the same device again replaces its own old connection.
/// Every device numbers its own keys: another starts at zero, and the first,
/// back again, goes on from the number it reached, so what it types next
/// comes once and nothing it typed before comes again.
#[test]
fn every_device_numbers_its_own_keys() {
    let place = Place::new();
    let held = place
        .start(&place.powershell("'ready'; while ($true) { $a = Read-Host; \"<$a>\" }"))
        .unwrap();
    let (mut first, _) = held.attach();
    first.until("ready");
    for text in ["one\r", "two\r", "three\r"] {
        first.type_in(text);
    }
    first.until("<three>");
    let mut second = held.proven(Role::Control);
    second.send(&Frame::Attach(asks(2)));
    assert_eq!(second.attached().input, 0);
    second.type_in("four\r");
    second.until("<four>");
    // The first comes back and goes on where it was, whatever the other did.
    drop(first);
    let (mut first, attached) = held.attach();
    assert_eq!(attached.input, 3);
    first.type_in("five\r");
    first.type_in("six\r");
    first.until("<six>");
    let seen = String::from_utf8_lossy(&first.seen).into_owned();
    assert_eq!(seen.matches("<five>").count(), 1, "{seen:?}");
    first.send(&Frame::Kill);
    held.gone();
}

#[test]
fn control_moves_to_whoever_takes_it() {
    let place = Place::new();
    let held = place
        .start(&place.powershell(
            "$a = Read-Host; \"<$a>\"; $a = Read-Host; \"<$a>\"; \
             $s = $Host.UI.RawUI.WindowSize; 'size {0}x{1}' -f $s.Width, $s.Height; Read-Host",
        ))
        .unwrap();
    let (mut first, _) = held.attach();
    let mut second = held.proven(Role::Control);
    second.send(&Frame::Attach(Attach {
        size: Some(size(100, 30)),
        ..asks(2)
    }));
    assert!(second.attached().control);
    first.wait_for(&Frame::Control(Control::NotYours));
    first.type_in("lost\r");
    second.type_in("two\r");
    second.until("<two>");
    first.until("<two>");
    first.send(&Frame::Control(Control::Take));
    first.wait_for(&Frame::Control(Control::Yours));
    second.wait_for(&Frame::Control(Control::NotYours));
    first.send(&Frame::Resize(size(70, 20)));
    first.type_in("one\r");
    first.until("<one>");
    first.until("size 70x20");
    assert!(!first.sees("lost"));
    // The same app again takes the place of its own old connection.
    let mut again = held.proven(Role::Control);
    again.send(&Frame::Attach(asks(1)));
    assert!(again.attached().control);
    first.closed();
}

/// A connection lost right after a key costs nothing: the key still arrives,
/// the app resumes where it was, and a key it repeats is not typed twice.
#[test]
fn a_lost_connection_costs_nothing() {
    let place = Place::new();
    let held = place
        .start(&place.cmd(
            "echo first & set /p a= & call echo second %a% & set /p b= & call echo third %b% & set /p c=",
        ))
        .unwrap();
    let (mut client, _) = held.attach();
    client.until("first");
    let (offset, pid) = (client.offset, held.pid);
    client.type_in("one\r");
    // Taken before the connection goes (see `the_end_waits_for_the_app`).
    client.wait_for(&Frame::InputAck { seq: 1 });
    drop(client);
    // The key it sent just before reaches the program.
    eventually("more output", || {
        let mut probe = held.proven(Role::Watch);
        probe.send(&Frame::InfoRequest);
        // A holder that closes fails here, not in an endless loop.
        loop {
            if let Frame::Info(info) = probe.next().expect("the info") {
                assert_eq!(info.state, SessionState::Running);
                return (info.details.unwrap().offset > offset + 10).then_some(());
            }
        }
    });
    let mut client = held.proven(Role::Control);
    client.send(&Frame::Attach(Attach {
        resume: Some(offset),
        ..asks(1)
    }));
    let attached = client.attached();
    assert_eq!((attached.resume, attached.input), (Resume::Exact, 1));
    client.until("second one");
    assert!(!client.sees("first"), "sent twice");
    // An input it repeats is not typed again.
    client.send(&Frame::Input {
        seq: 1,
        bytes: b"one\r".to_vec(),
    });
    client.type_in("two\r");
    client.until("third two");
    assert!(!client.sees("third one"), "typed twice");
    assert_eq!(held.pid, pid);

    // One that never saw it gets the screen.
    let mut other = held.proven(Role::Watch);
    other.send(&Frame::Attach(Attach {
        control: false,
        ..asks(2)
    }));
    assert_eq!(other.attached().resume, Resume::Fresh);
    other.until("third two");
    assert!(other.sees("first"));
}

/// An end nobody was there to hear waits for the app, and is told again
/// until the app says it knows.
#[test]
fn the_end_waits_for_the_app() {
    let place = Place::new();
    let held = place
        .start(&place.cmd("set /p a= & echo bye & exit 4"))
        .unwrap();
    let (mut client, _) = held.attach();
    client.type_in("\r");
    // Taken before the app goes: on Windows, a socket closed with output
    // still unread is reset, and the reset loses input the holder had not
    // read yet. The app sends such input again when it comes back.
    client.wait_for(&Frame::InputAck { seq: 1 });
    drop(client);
    eventually("the end", || {
        (place.state(&held)? == "exited").then_some(())
    });
    let (mut client, attached) = held.attach();
    assert_eq!(attached.failure, None);
    client.until("bye");
    assert_eq!(client.exit().code, Some(4));
    // Leaving again is not the same as knowing.
    drop(client);
    let (mut client, _) = held.attach();
    assert_eq!(client.exit().code, Some(4));
    client.send(&Frame::ExitAck);
    client.closed();
    clean(&place, &held);
}

/// An app that reads late gets all of a large output, past the window the
/// holder sends without acknowledgement, and the end after its last byte.
#[test]
fn the_end_of_the_output_waits_for_a_slow_app() {
    let place = Place::new();
    for _ in 0..5 {
        let held = place
            .start(&place.powershell(
                "[Console]::Out.Write('x' * 500000); [Console]::Out.WriteLine(); 'the last line'",
            ))
            .unwrap();
        let (mut client, _) = held.attach();
        // Longer than a holder waits for a terminal nobody writes to.
        std::thread::sleep(Duration::from_millis(400));
        client.until("the last line");
        let exit = client.exit();
        assert_eq!((exit.code, exit.offset), (Some(0), client.offset));
        assert!(client.offset > 256 * 1024, "only {} bytes", client.offset);
        client.send(&Frame::ExitAck);
        client.closed();
        clean(&place, &held);
    }
}

/// Set in the launch of [`a_program_that_reports`], which does nothing in an
/// ordinary run.
const REPORTER: &str = "TAUMINUS_HOLD_REPORTER";
/// What a holder answers to the status query.
const ANSWER: &[u8] =
    b"\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth\x1b\\";
/// A listed product's: a holder keeps no other program's records (#1184).
const RECORD: &str = "\x1b]7501;state=working:app=codex\x1b\\";

/// The console host files the app ships, as their pins name them.
fn shipped_console_host() -> (PathBuf, Vec<String>) {
    let folder = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../apps/desktop/src-tauri/console-host");
    let pins = std::fs::read_to_string(folder.join("SHA256SUMS")).unwrap();
    let names = pins
        .lines()
        .filter_map(|line| Some(line.split_once(" *")?.1.to_owned()))
        .collect();
    (folder, names)
}

impl Place {
    /// A launch of this binary as [`a_program_that_reports`].
    fn reporter(&self) -> Launch {
        let own = std::env::current_exe().unwrap();
        let mut launch = self.launch(&[
            own.to_str().unwrap(),
            "a_program_that_reports",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ]);
        launch.env.push((REPORTER.into(), b"1".to_vec()));
        launch
    }
}

/// Asks for the status protocol as an agent does, reports only once the
/// answer came whole, as Claude Code does, and waits for a `q`.
#[test]
#[expect(unsafe_code, reason = "console modes have no safe binding")]
fn a_program_that_reports() {
    use windows_sys::Win32::System::Console::{
        ENABLE_PROCESSED_OUTPUT, ENABLE_VIRTUAL_TERMINAL_INPUT, ENABLE_VIRTUAL_TERMINAL_PROCESSING,
        GetStdHandle, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleMode,
    };
    if std::env::var_os(REPORTER).is_none() {
        return;
    }
    // SAFETY: the standard handles of this process, and live modes.
    unsafe {
        let mode = ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
        assert_ne!(SetConsoleMode(GetStdHandle(STD_OUTPUT_HANDLE), mode), 0);
        // No line input and no echo.
        let input = GetStdHandle(STD_INPUT_HANDLE);
        assert_ne!(SetConsoleMode(input, ENABLE_VIRTUAL_TERMINAL_INPUT), 0);
    }
    let (sender, typed) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut chunk = [0; 256];
        while let Ok(count @ 1..) = std::io::stdin().read(&mut chunk) {
            if sender.send(chunk[..count].to_vec()).is_err() {
                return;
            }
        }
    });
    let mut out = std::io::stdout();
    out.write_all(b"\x1b]7501;?\x1b\\").unwrap();
    out.flush().unwrap();
    let mut got = Vec::new();
    while !got.ends_with(b"\x1b\\") {
        // A host that drops the answer, or part of it, sends no end.
        let Ok(chunk) = typed.recv_timeout(Duration::from_secs(5)) else {
            break;
        };
        got.extend(chunk);
    }
    if got.windows(ANSWER.len()).any(|part| part == ANSWER) {
        out.write_all(RECORD.as_bytes()).unwrap();
    }
    out.write_all(b"ASKED;").unwrap();
    out.flush().unwrap();
    while let Ok(chunk) = typed.recv_timeout(SOON) {
        if chunk.contains(&b'q') {
            break;
        }
    }
}

/// The console host built into Windows drops the answer to the status query,
/// so a program that asks first reports nothing. A holder installed as the
/// app installs it passes the answer and the report (#1181).
#[test]
fn a_status_report_reaches_the_app_from_a_terminal_in_a_holder() {
    let place = Place::new();
    let held = place.start(&place.reporter()).unwrap();
    let (mut client, attached) = held.attach();
    assert_eq!(attached.failure, None);
    client.until("ASKED;");
    let seen = String::from_utf8_lossy(&client.seen).into_owned();
    assert!(
        client.sees(RECORD),
        "the record did not reach the app: {seen:?}"
    );
    // A later app gets it from what the holder keeps.
    drop(client);
    let (mut client, _) = held.attach();
    client.until("\x1b]7501;state=working");
    client.type_in("q");
    assert_eq!(client.exit().code, Some(0));
    client.send(&Frame::ExitAck);
    client.closed();
    clean(&place, &held);
}

/// The console hosts that the process `pid` started, by their images.
fn console_hosts(pid: u32) -> Vec<PathBuf> {
    let out = Command::new("powershell")
        .args(["-NoProfile", "-Command"])
        .arg(format!(
            "Get-CimInstance Win32_Process -Filter 'ParentProcessId={pid}' \
             | Where-Object Name -match '^(conhost|OpenConsole)' \
             | ForEach-Object ExecutablePath"
        ))
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|line| PathBuf::from(line.trim()))
        .collect()
}

/// The terminal is made only when an app attaches, maybe long after an update
/// of the app or a cleanup by a newer one: the holder holds the files of its
/// console host from before it says it is ready. The host ends with it.
#[test]
fn a_holder_keeps_its_console_host_from_its_start_to_its_end() {
    let place = Place::new();
    let held = place
        .start(&place.cmd("echo up & ping -n 1000 127.0.0.1 > nul"))
        .unwrap();
    let files = ["conpty.dll", "OpenConsole.exe"].map(|name| place.build().join(name));
    for file in &files {
        assert!(std::fs::remove_file(file).is_err(), "{file:?} was removed");
        let written = std::fs::OpenOptions::new().write(true).open(file);
        assert!(written.is_err(), "{file:?} can be written");
    }
    let (mut client, _) = held.attach();
    client.until("up");
    let hosts = console_hosts(held.pid);
    let [host] = &hosts[..] else {
        panic!("one console host: {hosts:?}");
    };
    assert_eq!(
        std::fs::canonicalize(host).unwrap(),
        std::fs::canonicalize(&files[1]).unwrap()
    );
    place.end(&held);
    // Nothing of it stays to keep its folder from being cleaned up.
    for file in &files {
        eventually("the removal of a console host file", || {
            std::fs::remove_file(file).ok()
        });
    }
}

/// Missing or changed files leave the terminal in the console host built into
/// Windows, as the app's own terminals are then.
#[test]
fn a_holder_without_the_pinned_console_host_uses_the_built_in_one() {
    for name in ["conpty.dll", "OpenConsole.exe"] {
        for missing in [true, false] {
            let place = Place::new();
            let file = place.build().join(name);
            if missing {
                std::fs::remove_file(&file).unwrap();
            } else {
                let mut bytes = std::fs::read(&file).unwrap();
                *bytes.last_mut().unwrap() ^= 1;
                std::fs::write(&file, bytes).unwrap();
            }
            let held = place
                .start(&place.cmd("echo up & set /p line= & exit 0"))
                .unwrap();
            let (mut client, attached) = held.attach();
            assert_eq!(attached.failure, None);
            client.until("up");
            let hosts = console_hosts(held.pid);
            assert!(
                matches!(&hosts[..], [host] if host.ends_with("conhost.exe")),
                "{name}, missing {missing}: {hosts:?}"
            );
            client.type_in("\r");
            assert_eq!(client.exit().code, Some(0));
            client.send(&Frame::ExitAck);
            client.closed();
            clean(&place, &held);
        }
    }
}

/// Run explicitly with a Microsoft Store PowerShell execution alias.
fn store_shell(place: &Place, script: &str) -> Launch {
    let alias = std::env::var("TAUMINUS_TEST_PWSH_ALIAS").expect("absolute Store pwsh.exe alias");
    assert!(std::path::Path::new(&alias).is_absolute());
    let mut launch = place.powershell(script);
    launch.argv[0] = alias.into_bytes();
    for key in [
        "LOCALAPPDATA",
        "USERPROFILE",
        "APPDATA",
        "TEMP",
        "TMP",
        "ProgramFiles",
    ] {
        let value = std::env::var(key).unwrap();
        launch
            .env
            .push((key.as_bytes().to_vec(), value.into_bytes()));
    }
    launch
}

#[test]
#[ignore = "requires TAUMINUS_TEST_PWSH_ALIAS pointing to Store PowerShell"]
fn a_store_shell_survives_reattach_and_returns_its_exit_code() {
    let place = Place::new();
    let launch = store_shell(
        &place,
        r"
        [IO.File]::AppendAllText((Join-Path $PWD runs), 'x')
        Write-Output 'before-detach'
        $answer = [Console]::ReadLine()
        Write-Output ('after-attach-' + $answer)
        exit 513",
    );
    let held = place.start(&launch).unwrap();
    let (mut first, started) = held.attach();
    assert_eq!(started.failure, None);
    first.until("before-detach");
    drop(first);
    let (mut second, resumed) = held.attach();
    assert_eq!(resumed.pid, started.pid);
    second.until("before-detach");
    second.type_in("ok\r");
    second.until("after-attach-ok");
    assert_eq!(second.exit().code, Some(513));
    assert_eq!(
        std::fs::read_to_string(place.root.join("runs")).unwrap(),
        "x"
    );
    second.send(&Frame::ExitAck);
    second.closed();
    clean(&place, &held);
}

#[test]
#[ignore = "requires TAUMINUS_TEST_PWSH_ALIAS pointing to Store PowerShell"]
fn a_store_shell_dies_with_its_holder() {
    let place = Place::new();
    let launch = store_shell(
        &place,
        r"
        [IO.File]::WriteAllText((Join-Path $PWD shellpid), [string]$PID)
        Write-Output 'shell-running'
        Start-Sleep -Seconds 60",
    );
    let held = place.start(&launch).unwrap();
    let (mut client, attached) = held.attach();
    assert_eq!(attached.failure, None);
    client.until("shell-running");
    let pid = std::fs::read_to_string(place.root.join("shellpid"))
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(
        attached.pid, pid,
        "the observer root must be the actual shell"
    );
    let shell = windows_fixture::Opened::open(pid, None).expect("the shell runs");
    place.end(&held);
    assert!(shell.ends_within(SOON), "the shell outlived its holder");
    eventually("the session root to exit", || {
        (!alive(attached.pid)).then_some(())
    });
}

#[test]
#[ignore = "requires TAUMINUS_TEST_PWSH_ALIAS pointing to Store PowerShell"]
fn a_store_shell_receives_ctrl_c() {
    let place = Place::new();
    let launch = store_shell(
        &place,
        r"
        [Console]::TreatControlCAsInput = $true
        Write-Output 'reading-interrupt'
        if ([int][Console]::ReadKey($true).KeyChar -eq 3) { exit 42 }
        exit 1",
    );
    let held = place.start(&launch).unwrap();
    let (mut client, attached) = held.attach();
    assert_eq!(attached.failure, None);
    client.until("reading-interrupt");
    client.send(&Frame::Signal(Signal::Interrupt));
    assert_eq!(client.exit().code, Some(42));
    client.send(&Frame::ExitAck);
    client.closed();
    clean(&place, &held);
}
