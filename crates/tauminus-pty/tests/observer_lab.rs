// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Real panes through the whole passive observer (#1050 on Windows, #1051
//! and #1125 on Linux): the native PTY, the session manager's feed, the
//! observer task and this machine's probe, as the desktop composes them
//! with the switch on. Agent CLIs are started by typing their command at
//! the shell, and exited with Ctrl+C; no prompt is ever sent, so nothing is
//! paid for.
//!
//! Ignored: it needs the CLIs installed. Run it with
//!
//! ```text
//! TAUMINUS_OBSERVER_LAB=1 cargo test -p tauminus-pty --test observer_lab -- --ignored --nocapture
//! ```
//!
//! - `TAUMINUS_OBSERVER_CLIS`: `id=command` pairs separated by commas
//!   (default `claude-code=claude,codex=codex`; on Windows `codex.cmd`).
//! - `TAUMINUS_OBSERVER_RUNS`: normal and delayed starts per CLI (10).
//! - `TAUMINUS_OBSERVER_INTEGRATION`: `on`, `off` or `both` (`both`).
//! - `TAUMINUS_OBSERVER_CYCLES`: open and close cycles (100).
//!
//! It prints one line per measurement and asserts the release targets: at
//! least 95% of starts found, no row for a negative, none in the wrong pane
//! or in a managed pane, no read at idle prompts, and nothing left after
//! the cycles. Latencies are reported against the 2 s and 3 s targets.

#![cfg(any(windows, target_os = "linux"))]
#![expect(
    clippy::print_stdout,
    reason = "the measurements are the output, read with --nocapture"
)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicIsize, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use tauminus_app::observer::driver::Driver;
use tauminus_app::observer::feed::Feed;
use tauminus_app::observer::{DetectorClaim, ObservationHub, Observations, ObserverMode};
use tauminus_app::ports::{
    ExitCallback, ExitWatch, ExitWatchError, ForegroundProbe, ForegroundRead, ObserverCapability,
    OutputSink, ProbeRoot, ProcessIdentity, PtyLauncher, SinkClosed, TerminalSize,
};
use tauminus_app::{SessionConfig, SessionManager};
use tauminus_domain::agent_status::Activity;
use tauminus_domain::{HostRef, LocalShell, SessionId, SessionMeta};
use tauminus_pty::{IntegratedPtyLauncher, NativePtyLauncher, ShellIntegration};
use tokio::sync::mpsc;

/// How long a start may take to show before it counts as missed.
const FIND: Duration = Duration::from_secs(15);
/// How long a negative is watched for a row.
const WATCH: Duration = Duration::from_secs(6);
/// How long a CLI is given to leave after Ctrl+C.
const LEAVE: Duration = Duration::from_secs(20);
/// The delay of a delayed start, after the shell accepted the line.
const DELAY: Duration = Duration::from_millis(2500);

/// The probe, counting its passes and the waits alive.
struct Counting {
    inner: Arc<dyn ForegroundProbe>,
    batches: AtomicUsize,
    waits: Arc<AtomicIsize>,
}

struct CountedWait {
    _inner: Box<dyn ExitWatch>,
    waits: Arc<AtomicIsize>,
}

impl ExitWatch for CountedWait {}

impl Drop for CountedWait {
    fn drop(&mut self) {
        self.waits.fetch_sub(1, Ordering::Relaxed);
    }
}

impl ForegroundProbe for Counting {
    fn capability(&self) -> ObserverCapability {
        self.inner.capability()
    }

    fn read(&self, roots: &[ProbeRoot]) -> Vec<ForegroundRead> {
        self.batches.fetch_add(1, Ordering::Relaxed);
        self.inner.read(roots)
    }

    fn watch_exit(
        &self,
        process: ProcessIdentity,
        exited: ExitCallback,
    ) -> Result<Box<dyn ExitWatch>, ExitWatchError> {
        let inner = self.inner.watch_exit(process, exited)?;
        self.waits.fetch_add(1, Ordering::Relaxed);
        Ok(Box::new(CountedWait {
            _inner: inner,
            waits: Arc::clone(&self.waits),
        }))
    }
}

/// What a pane's sink tells its helper task: bytes shown, to acknowledge,
/// and cursor position requests to answer, as a terminal does (`ConPTY`
/// waits for one before the shell starts, and TUIs ask too).
struct Shown {
    bytes: usize,
    asks: usize,
}

struct Sink {
    output: Arc<Mutex<Vec<u8>>>,
    shown: mpsc::UnboundedSender<Shown>,
}

impl OutputSink for Sink {
    fn send_output(&self, batch: Vec<u8>) -> Result<(), SinkClosed> {
        let asks = batch.windows(4).filter(|w| *w == b"\x1b[6n").count();
        let bytes = batch.len();
        let mut output = self.output.lock().unwrap_or_else(PoisonError::into_inner);
        output.extend_from_slice(&batch);
        // Only the end is looked at.
        let excess = output.len().saturating_sub(64 * 1024);
        output.drain(..excess);
        drop(output);
        let _ = self.shown.send(Shown { bytes, asks });
        Ok(())
    }

    fn send_exit(&self, _code: Option<u32>) {}
}

struct Lab {
    sessions: Arc<SessionManager>,
    hub: Arc<ObservationHub>,
    probe: Arc<Counting>,
    raw: Arc<dyn ForegroundProbe>,
    native: NativePtyLauncher,
    integrated: IntegratedPtyLauncher,
    dir: PathBuf,
}

struct Pane {
    id: SessionId,
    root: ProbeRoot,
    output: Arc<Mutex<Vec<u8>>>,
}

impl Lab {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("tauminus-observer-lab-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("integration")).unwrap();
        let sessions = Arc::new(SessionManager::new(SessionConfig::default()));
        let hub = Arc::new(ObservationHub::new(ObserverMode::Passive));
        let raw = tauminus_pty::local_probe();
        let probe = Arc::new(Counting {
            inner: Arc::clone(&raw),
            batches: AtomicUsize::new(0),
            waits: Arc::new(AtomicIsize::new(0)),
        });
        assert_eq!(probe.capability(), ObserverCapability::Supported);
        hub.register_backend(HostRef::Local, probe.capability());
        let (feed, queues) = Feed::new(Arc::clone(&hub));
        sessions.set_observer_feed(Arc::new(feed));
        tokio::spawn(
            Driver::new(
                Arc::clone(&hub),
                Arc::clone(&probe) as Arc<dyn ForegroundProbe>,
                queues,
            )
            .run(),
        );
        Self {
            sessions,
            hub,
            probe,
            raw,
            native: NativePtyLauncher,
            integrated: IntegratedPtyLauncher::new(ShellIntegration::new(dir.join("integration"))),
            dir,
        }
    }

    fn shell(&self, integration: bool) -> LocalShell {
        #[cfg(windows)]
        let (program, args) = ("powershell.exe", vec!["-NoLogo".to_owned(), "-NoProfile".to_owned()]);
        #[cfg(target_os = "linux")]
        let (program, args) = ("bash", vec!["--noprofile".to_owned(), "--norc".to_owned(), "-i".to_owned()]);
        LocalShell {
            program: Some(program.into()),
            args,
            cwd: Some(self.dir.clone()),
            env: Vec::new(),
            integration,
            typed: true,
        }
    }

    async fn open(&self, integration: bool, managed: bool) -> Pane {
        let shell = self.shell(integration);
        let launcher: &dyn PtyLauncher = if integration {
            &self.integrated
        } else {
            &self.native
        };
        let stream = launcher.launch(&shell, TerminalSize::default()).unwrap();
        let root = stream
            .terminator
            .probe_root()
            .expect("a local shell has a root");
        let output = Arc::new(Mutex::new(Vec::new()));
        let (shown, mut seen) = mpsc::unbounded_channel();
        let meta = SessionMeta {
            agent: managed,
            ..SessionMeta::local()
        };
        let id = self.sessions.attach(
            self.sessions.reserve().unwrap(),
            stream,
            Sink {
                output: Arc::clone(&output),
                shown,
            },
            meta,
        );
        if managed {
            // The managed path holds output until its screen tap is in.
            let _ = self.sessions.set_tap(id, tauminus_app::TapKind::Agent, None);
        }
        let sessions = Arc::clone(&self.sessions);
        tokio::spawn(async move {
            while let Some(Shown { bytes, asks }) = seen.recv().await {
                let _ = sessions.acknowledge(id, bytes);
                for _ in 0..asks {
                    let _ = sessions.write(id, b"\x1b[1;1R".to_vec()).await;
                }
            }
        });
        let pane = Pane { id, root, output };
        // The shell's prompt, and nothing in front of it.
        let start = Instant::now();
        loop {
            let ready = !pane.output.lock().unwrap().is_empty()
                && self.read(&pane) == ForegroundRead::NoForeground;
            if ready {
                break;
            }
            assert!(start.elapsed() < FIND, "the shell did not start");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        tokio::time::sleep(Duration::from_millis(700)).await;
        pane
    }

    /// The probe read directly, outside the observer: the lab's own view.
    fn read(&self, pane: &Pane) -> ForegroundRead {
        self.raw.read(&[pane.root]).remove(0)
    }

    async fn type_line(&self, pane: &Pane, line: &str) {
        self.sessions
            .write_text(pane.id, format!("{line}\r"))
            .await
            .unwrap();
    }

    fn rows(&self) -> Vec<(SessionId, String, Activity)> {
        self.hub
            .snapshot()
            .rows
            .into_iter()
            .map(|row| {
                (
                    row.session,
                    row.status.cli.as_str().to_owned(),
                    row.status.activity,
                )
            })
            .collect()
    }

    fn row(&self, pane: &Pane) -> Option<(String, Activity)> {
        self.rows()
            .into_iter()
            .find(|(session, _, _)| *session == pane.id)
            .map(|(_, cli, activity)| (cli, activity))
    }

    /// Waits up to `limit` for `done`; how long it took.
    async fn until(&self, limit: Duration, done: impl Fn() -> bool) -> Option<Duration> {
        let start = Instant::now();
        while start.elapsed() < limit {
            if done() {
                return Some(start.elapsed());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        None
    }

    /// Ctrl+C until nothing runs in front of the shell; when it left.
    async fn leave(&self, pane: &Pane) -> Instant {
        let start = Instant::now();
        loop {
            if self.read(pane) == ForegroundRead::NoForeground {
                return Instant::now();
            }
            assert!(
                start.elapsed() < LEAVE,
                "the CLI did not leave; screen {:?}",
                String::from_utf8_lossy(&pane.output.lock().unwrap())
            );
            let _ = self.sessions.write(pane.id, b"\x03".to_vec()).await;
            for _ in 0..14 {
                tokio::time::sleep(Duration::from_millis(50)).await;
                if self.read(pane) == ForegroundRead::NoForeground {
                    return Instant::now();
                }
            }
        }
    }

    async fn close(&self, pane: Pane) {
        let _ = self.sessions.close(pane.id);
        let id = pane.id;
        let gone = self
            .until(Duration::from_secs(10), || {
                self.hub.detector(id).is_none() && self.row(&pane).is_none()
            })
            .await;
        assert!(gone.is_some(), "the session's claim stayed");
    }
}

fn clis() -> Vec<(String, String)> {
    let default = if cfg!(windows) {
        "claude-code=claude,codex=codex.cmd"
    } else {
        "claude-code=claude,codex=codex"
    };
    std::env::var("TAUMINUS_OBSERVER_CLIS")
        .unwrap_or_else(|_| default.to_owned())
        .split(',')
        .filter_map(|pair| pair.split_once('='))
        .map(|(id, command)| (id.trim().to_owned(), command.trim().to_owned()))
        .collect()
}

fn number(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(default)
}

fn delayed(command: &str) -> String {
    let ms = DELAY.as_millis();
    if cfg!(windows) {
        format!("Start-Sleep -Milliseconds {ms}; {command}")
    } else {
        format!("sleep {}; {command}", DELAY.as_secs_f64())
    }
}

/// p50 and p95 in milliseconds.
fn percentiles(samples: &[Duration]) -> String {
    if samples.is_empty() {
        return "none".to_owned();
    }
    let mut ms: Vec<u128> = samples.iter().map(Duration::as_millis).collect();
    ms.sort_unstable();
    let at = |p: usize| ms[(ms.len() * p).div_ceil(100).saturating_sub(1)];
    format!("p50 {} ms, p95 {} ms, max {} ms", at(50), at(95), ms[ms.len() - 1])
}

#[derive(Default)]
struct Tally {
    found: usize,
    missed: usize,
    detect: Vec<Duration>,
    removal: Vec<Duration>,
    kept: usize,
    wrong: usize,
    activity: Vec<Activity>,
}

impl Tally {
    fn report(&self, what: &str) {
        let total = self.found + self.missed;
        println!(
            "{what}: found {}/{total}; detection {}; removal {}; not removed {}; wrong pane {}; activity {:?}",
            self.found,
            percentiles(&self.detect),
            percentiles(&self.removal),
            self.kept,
            self.wrong,
            self.activity,
        );
    }
}

/// One start: type, find, leave, see it removed.
async fn start(lab: &Lab, integration: bool, cli: &str, line: &str, late: bool, tally: &mut Tally) {
    let pane = lab.open(integration, false).await;
    lab.type_line(&pane, line).await;
    let found = lab
        .until(FIND, || lab.row(&pane).is_some_and(|(id, _)| id == cli))
        .await;
    // No row anywhere but this pane.
    tally.wrong += lab
        .rows()
        .iter()
        .filter(|(session, _, _)| *session != pane.id)
        .count();
    match found {
        Some(took) => {
            tally.found += 1;
            tally.detect.push(if late {
                took.saturating_sub(DELAY)
            } else {
                took
            });
            if let Some((_, activity)) = lab.row(&pane) {
                tally.activity.push(activity);
            }
        }
        None => {
            tally.missed += 1;
            println!(
                "MISSED {cli} (late {late}, integration {integration}); read {:?}",
                lab.read(&pane)
            );
        }
    }
    let left = lab.leave(&pane).await;
    let removed = lab
        .until(Duration::from_secs(10), || lab.row(&pane).is_none())
        .await;
    match removed {
        // From the moment the lab saw the shell at its prompt again.
        Some(_) => tally.removal.push(left.elapsed()),
        None => tally.kept += 1,
    }
    lab.close(pane).await;
}

/// Lines that must never give a row.
async fn negatives(lab: &Lab, integration: bool, cli: &str, command: &str) -> usize {
    let mut false_rows = 0;
    for line in [
        format!("{command} --help"),
        format!("{command} --version"),
        format!("echo {command}"),
    ] {
        let pane = lab.open(integration, false).await;
        lab.type_line(&pane, &line).await;
        if lab.until(WATCH, || lab.row(&pane).is_some()).await.is_some() {
            false_rows += 1;
            println!("FALSE ROW {cli}: {line:?}");
        }
        let _ = lab.leave(&pane).await;
        lab.close(pane).await;
    }
    false_rows
}

#[tokio::test]
#[ignore = "needs the agent CLIs installed; set TAUMINUS_OBSERVER_LAB=1 and run with --ignored"]
async fn the_observer_on_real_panes() {
    if std::env::var_os("TAUMINUS_OBSERVER_LAB").is_none() {
        return;
    }
    let runs = number("TAUMINUS_OBSERVER_RUNS", 10);
    let cycles = number("TAUMINUS_OBSERVER_CYCLES", 100);
    let integrations: &[bool] = match std::env::var("TAUMINUS_OBSERVER_INTEGRATION").as_deref() {
        Ok("on") => &[true],
        Ok("off") => &[false],
        _ => &[true, false],
    };
    let lab = Lab::new();
    println!("OS {}; runs {runs}; cycles {cycles}", std::env::consts::OS);
    let mut false_rows = 0;
    let mut wrong = 0;
    let mut missed = 0;
    let mut total = 0;
    for &integration in integrations {
        for (cli, command) in clis() {
            let mut normal = Tally::default();
            let mut late = Tally::default();
            for _ in 0..runs {
                start(&lab, integration, &cli, &command, false, &mut normal).await;
                start(&lab, integration, &cli, &delayed(&command), true, &mut late).await;
            }
            normal.report(&format!("{cli} normal, integration {integration}"));
            late.report(&format!("{cli} delayed, integration {integration}"));
            let negative = negatives(&lab, integration, &cli, &command).await;
            println!("{cli} negatives, integration {integration}: false rows {negative}");
            false_rows += negative;
            wrong += normal.wrong + late.wrong;
            missed += normal.missed + late.missed;
            total += normal.found + normal.missed + late.found + late.missed;
        }
    }

    // Two panes running the same CLI: two runs, each in its own pane.
    let (cli, command) = clis().remove(0);
    let first = lab.open(true, false).await;
    let second = lab.open(true, false).await;
    lab.type_line(&first, &command).await;
    lab.type_line(&second, &command).await;
    let both = lab
        .until(FIND, || {
            lab.row(&first).is_some_and(|(id, _)| id == cli)
                && lab.row(&second).is_some_and(|(id, _)| id == cli)
        })
        .await;
    println!("two panes, {cli}: {both:?}; rows {}", lab.rows().len());
    assert!(both.is_some(), "two panes of one CLI");
    assert_eq!(lab.rows().len(), 2);
    lab.leave(&first).await;
    lab.leave(&second).await;
    lab.close(first).await;
    lab.close(second).await;

    // A managed pane running the CLI is the managed path's: no row.
    let managed = lab.open(true, true).await;
    assert_eq!(lab.hub.detector(managed.id), Some(DetectorClaim::Managed));
    lab.type_line(&managed, &command).await;
    let shown = lab.until(WATCH, || lab.row(&managed).is_some()).await;
    println!("managed pane, {cli}: row {shown:?}");
    assert!(shown.is_none(), "a managed pane got an observed row");
    lab.leave(&managed).await;
    lab.close(managed).await;

    // Idle prompts are never read once their attach windows close.
    let idle: Vec<Pane> = {
        let mut panes = Vec::new();
        for _ in 0..3 {
            panes.push(lab.open(true, false).await);
        }
        panes
    };
    tokio::time::sleep(Duration::from_secs(3)).await;
    let before = lab.probe.batches.load(Ordering::Relaxed);
    tokio::time::sleep(Duration::from_secs(30)).await;
    let idle_reads = lab.probe.batches.load(Ordering::Relaxed) - before;
    println!("idle: 3 panes, 30 s, reads {idle_reads}");
    for pane in idle {
        lab.close(pane).await;
    }

    // Open and close cycles leave nothing behind.
    let start = Instant::now();
    for _ in 0..cycles {
        let pane = lab.open(false, false).await;
        lab.close(pane).await;
    }
    let left = (
        lab.sessions.open_count(),
        lab.rows().len(),
        lab.probe.waits.load(Ordering::Relaxed),
    );
    println!(
        "cycles: {cycles} in {:?}; sessions, rows and waits left {left:?}",
        start.elapsed()
    );

    println!(
        "TOTAL: found {}/{total}; false rows {false_rows}; wrong pane {wrong}; idle reads {idle_reads}",
        total - missed
    );
    assert_eq!(false_rows, 0, "a negative gave a row");
    assert_eq!(wrong, 0, "a row in another pane");
    assert_eq!(idle_reads, 0, "an idle prompt was read");
    assert_eq!(left, (0, 0, 0), "the cycles left something");
    assert!(
        (total - missed) * 100 >= total * 95,
        "found {} of {total}",
        total - missed
    );
}
