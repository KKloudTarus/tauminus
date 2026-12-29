// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Spec: the grid for a 50 x 200 pane stays under 200 KiB and holds no
//! scrollback. A counting allocator measures the peak heap the screen holds
//! while it reads output that would grow a scrollback or a buffer.
//!
//! Run the ignored measurement separately. The counter is process-wide.

#![allow(
    unsafe_code,
    reason = "a counting global allocator wraps System to measure the grid"
)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use tauminus_agents::Screen;
use tauminus_domain::TerminalSize;

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn grew(size: usize) {
    let live = LIVE.fetch_add(size, Ordering::Relaxed) + size;
    PEAK.fetch_max(live, Ordering::Relaxed);
}

// SAFETY: every call goes straight to `System` with the caller's arguments;
// the counters are atomics and do not allocate.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller upholds `alloc`'s contract, passed on as is.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            grew(layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from `System` through `alloc` or `realloc`.
        unsafe { System.dealloc(ptr, layout) };
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: the caller upholds `realloc`'s contract, passed on as is.
        let new = unsafe { System.realloc(ptr, layout, new_size) };
        if !new.is_null() {
            LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
            grew(new_size);
        }
        new
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const LIMIT: usize = 200 * 1024;

/// The peak heap while `run` works, above what was live before it.
fn peak_of(run: impl FnOnce()) -> usize {
    let before = LIVE.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    run();
    PEAK.load(Ordering::Relaxed) - before
}

#[test]
#[expect(clippy::print_stderr, reason = "a measure to read")]
fn a_50_by_200_grid_stays_under_200_kib_and_keeps_no_scrollback() {
    let size = TerminalSize::new(200, 50).unwrap();
    // Built outside the measure: the output and the screen both live on.
    let mut output = Vec::new();
    for n in 0..10_000 {
        output.extend_from_slice(format!("line {n} {}\r\n", "x".repeat(150)).as_bytes());
    }
    let wide = "界".repeat(100);
    let mut alternate = Vec::new();
    alternate.extend_from_slice(b"\x1b[?1049h");
    for _ in 0..50 {
        alternate.extend_from_slice(wide.as_bytes());
    }
    alternate.extend_from_slice(b"\x1b[?1049l");
    let mut long_osc = b"\x1b]2;".to_vec();
    long_osc.extend(std::iter::repeat_n(b't', 1 << 20));
    long_osc.push(0x07);

    let mut held = 0;
    let mut screen = None;
    let peak = peak_of(|| {
        let mut s = Screen::new(size);
        s.feed(&output);
        // Both screens at once: the alternate is allocated on entry.
        s.feed(b"\x1b[?1049h");
        s.feed(wide.as_bytes());
        s.feed(&alternate);
        s.feed(&long_osc);
        held = s.heap_bytes();
        screen = Some(s);
    });
    let screen = screen.unwrap();
    let total = peak + size_of::<Screen>();
    eprintln!(
        "peak heap {peak} B, held {held} B, inline {} B",
        size_of::<Screen>()
    );
    assert!(total < LIMIT, "{total} bytes");
    // No scrollback: only the last 50 lines are left, and the title was cut.
    assert_eq!(screen.row_text(0).split(' ').nth(1), Some("9951"));
    assert!(!screen.text().contains("line 9950 "));
    assert!(screen.title().len() <= 256);
}

#[tokio::test(start_paused = true)]
#[ignore = "measures the full observer path with a process-wide allocator"]
#[expect(clippy::print_stderr, reason = "a measure to read")]
async fn twenty_readers_from_terminal_output_to_published_rows() {
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use tauminus_agents::{AgentScreens, RuleBook};
    use tauminus_app::observer::driver::Driver;
    use tauminus_app::observer::fake::{FakeProbe, identity};
    use tauminus_app::observer::feed::Feed;
    use tauminus_app::observer::{ObservationHub, Observations, ObserverMode};
    use tauminus_app::ports::{
        Candidate, CliId, ForegroundProbe, ForegroundRead, ObserverCapability, ProbeRoot,
        TerminalEvent, TerminalStream, Terminator,
    };
    use tauminus_app::{SessionConfig, SessionManager};
    use tauminus_domain::agent_status::Activity;
    use tauminus_domain::{HostRef, SessionMeta};
    use tokio::sync::mpsc;
    use tokio::time::sleep;

    struct Shell(ProbeRoot);
    impl Terminator for Shell {
        fn terminate(&self) {}

        fn probe_root(&self) -> Option<ProbeRoot> {
            Some(self.0)
        }
    }

    let before = LIVE.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let start = Instant::now();
    let hub = Arc::new(ObservationHub::new(ObserverMode::Passive));
    let probe = Arc::new(FakeProbe::new(ObserverCapability::Supported));
    hub.register_backend(HostRef::Local, probe.capability());
    let sessions = SessionManager::new(SessionConfig::default());
    let (feed, queues) = Feed::new(Arc::clone(&hub));
    sessions.set_observer_feed(Arc::new(feed));
    let screens = AgentScreens::new(RuleBook::built_in(), tokio::runtime::Handle::current());
    let driver = Driver::new(
        Arc::clone(&hub),
        Arc::clone(&probe) as Arc<dyn ForegroundProbe>,
        queues,
    )
    .with_screens(Arc::new(screens));
    tokio::spawn(driver.run());
    let size = TerminalSize::new(200, 50).unwrap();
    let mut panes = Vec::new();
    for pid in 1..=20_u32 {
        let root = ProbeRoot::new(u64::from(pid));
        probe.set(root, ForegroundRead::NoForeground);
        let slot = sessions.reserve().unwrap().with_size(size);
        let (send, events) = mpsc::channel(64);
        let (input, receive) = mpsc::channel(64);
        let stream = TerminalStream {
            input,
            events,
            terminator: Box::new(Shell(root)),
        };
        let id = sessions.attach_kept(slot, stream, SessionMeta::local(), None);
        panes.push((pid, root, id, send, receive));
    }
    sleep(Duration::from_secs(3)).await;
    for (pid, root, id, _, _) in &panes {
        sessions.write(*id, b"\r".to_vec()).await.unwrap();
        let agent = Candidate {
            cli: CliId::new("gemini-cli").unwrap(),
            process: identity(*pid),
        };
        probe.set(*root, ForegroundRead::Candidate(agent));
    }
    let work = "\x1b[?1049h⠋ Thinking (esc to cancel, 3s)";
    let ask = "│ Allow execution of: ping?\r\n│ 1. Yes, allow once";
    let mut redraw = Instant::now();
    for (text, expected) in [(work, Activity::Working), (ask, Activity::NeedsInput)] {
        redraw = Instant::now();
        for (_, _, _, send, _) in &panes {
            let bytes = format!("\x1b[2J\x1b[H{text}").into_bytes();
            send.send(TerminalEvent::Output(bytes)).await.unwrap();
        }
        sleep(Duration::from_millis(1500)).await;
        let rows = hub.snapshot().rows;
        assert_eq!(rows.len(), 20);
        for row in rows {
            assert_eq!(row.status.activity, expected);
        }
    }
    eprintln!(
        "20 readers: total {} us, last redraw {} us, live heap {} B, peak heap {} B",
        start.elapsed().as_micros(),
        redraw.elapsed().as_micros(),
        LIVE.load(Ordering::Relaxed).saturating_sub(before),
        PEAK.load(Ordering::Relaxed) - before,
    );
}
