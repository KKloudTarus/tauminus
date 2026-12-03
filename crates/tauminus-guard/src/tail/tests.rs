// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use super::*;
use crate::status::{self, Env, Written};
use crate::sys;
use crate::testdir::TestDir;

const AGENT: &str = "0123456789abcdef0123456789abcdef";
const SESSION: &str = "fedcba9876543210fedcba9876543210";

/// What the stream printed so far.
#[derive(Clone, Default)]
struct Out(Arc<Mutex<Vec<u8>>>);

impl Write for Out {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Out {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }

    /// Waits until the output holds `needle`, for at most 5 s.
    fn wait_for(&self, needle: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let text = self.text();
            if text.contains(needle) || Instant::now() > deadline {
                return text;
            }
            #[expect(clippy::disallowed_methods, reason = "a test thread waits")]
            thread::sleep(Duration::from_millis(10));
        }
    }
}

struct Stream {
    out: Out,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<Result<(), Ended>>>,
}

impl Stream {
    fn start(dir: &TestDir, from: Option<Position>) -> Self {
        let out = Out::default();
        let stop = Arc::new(AtomicBool::new(false));
        let journal = Journal::new(dir.path(), sys::euid());
        let (mut writer, flag) = (out.clone(), Arc::clone(&stop));
        let thread = thread::spawn(move || run(&journal, from, &mut writer, &flag));
        Self {
            out,
            stop,
            thread: Some(thread),
        }
    }

    fn end(mut self) -> String {
        self.stop.store(true, Ordering::Relaxed);
        let ended = self.thread.take().unwrap().join().unwrap();
        assert!(matches!(ended, Err(Ended::Closed)), "{ended:?}");
        self.out.text()
    }
}

fn journal(dir: &TestDir) -> Journal {
    Journal::new(dir.path(), sys::euid())
}

fn hook(dir: &TestDir, event: &str) {
    let env = Env {
        agent: Some(AGENT.into()),
        session: Some(SESSION.into()),
        home: Some(dir.path().to_path_buf()),
    };
    let input = format!(r#"{{"hook_event_name":"{event}"}}"#);
    let written = status::run(&env, input.as_bytes(), sys::euid(), || 5);
    assert!(matches!(written, Written::Line { .. }), "{written:?}");
}

fn line(seq: u64, event: &str) -> String {
    format!("{{\"agent\":\"{AGENT}\",\"seq\":{seq},\"ms\":5,\"event\":\"{event}\"}}\n")
}

fn size(path: &std::path::Path) -> u64 {
    std::fs::metadata(path).unwrap().len()
}

#[test]
fn a_first_start_creates_the_journal_and_streams_it_from_its_header() {
    let dir = TestDir::new();
    let stream = Stream::start(&dir, None);
    stream.out.wait_for("caught_up");
    hook(&dir, "SessionStart");
    stream.out.wait_for("SessionStart");
    let text = stream.end();
    let header = std::fs::read_to_string(journal(&dir).current()).unwrap();
    let header = header.lines().next().unwrap();
    assert_eq!(
        text,
        format!(
            "{{\"start\":\"restart\"}}\n{header}\n{{\"caught_up\":true}}\n{}",
            line(1, "SessionStart")
        )
    );
}

#[test]
fn a_stored_position_of_the_same_generation_continues_at_its_offset() {
    let dir = TestDir::new();
    hook(&dir, "SessionStart");
    let offset = size(&journal(&dir).current());
    hook(&dir, "UserPromptSubmit");
    hook(&dir, "Stop");
    let stream = Stream::start(
        &dir,
        Some(Position {
            generation: 1,
            offset,
        }),
    );
    stream.out.wait_for("caught_up");
    assert_eq!(
        stream.end(),
        format!(
            "{{\"start\":\"continue\"}}\n{}{}{{\"caught_up\":true}}\n",
            line(2, "UserPromptSubmit"),
            line(3, "Stop")
        )
    );
}

#[test]
fn one_rotation_behind_prints_the_rest_of_the_previous_file_then_the_current_one() {
    let dir = TestDir::new();
    hook(&dir, "SessionStart");
    let offset = size(&journal(&dir).current());
    hook(&dir, "UserPromptSubmit");
    let journal = journal(&dir);
    let lock = journal.lock_exclusive(Instant::now()).unwrap();
    journal.rotate(9).unwrap();
    drop(lock);
    hook(&dir, "Stop");
    let stream = Stream::start(
        &dir,
        Some(Position {
            generation: 1,
            offset,
        }),
    );
    stream.out.wait_for("caught_up");
    assert_eq!(
        stream.end(),
        format!(
            "{{\"start\":\"continue\"}}\n{}{{\"generation\":2,\"created_ms\":9}}\n{}{{\"caught_up\":true}}\n",
            line(2, "UserPromptSubmit"),
            line(3, "Stop")
        )
    );
}

#[test]
fn a_position_that_does_not_fit_restarts_from_both_files() {
    let dir = TestDir::new();
    hook(&dir, "SessionStart");
    let past_end = size(&journal(&dir).current()) + 1;
    for from in [
        Position {
            generation: 1,
            offset: past_end,
        },
        // Inside the header.
        Position {
            generation: 1,
            offset: 3,
        },
        // Two rotations ahead of the journal.
        Position {
            generation: 3,
            offset: 40,
        },
    ] {
        let stream = Stream::start(&dir, Some(from));
        stream.out.wait_for("SessionStart");
        let text = stream.end();
        assert!(
            text.starts_with("{\"start\":\"restart\"}\n{\"generation\":1"),
            "{from:?}: {text}"
        );
    }
}

#[test]
fn a_journal_over_8_mib_rotates_on_connect() {
    let dir = TestDir::new();
    hook(&dir, "SessionStart");
    let journal = journal(&dir);
    let filler = format!("{}\n", "x".repeat(4000));
    {
        let mut file = journal.open_append().unwrap().unwrap();
        while file.metadata().unwrap().len() <= ROTATE_AT {
            file.write_all(filler.as_bytes()).unwrap();
        }
    }
    let stored = Position {
        generation: 1,
        offset: size(&journal.current()),
    };
    let stream = Stream::start(&dir, Some(stored));
    stream.out.wait_for("\"generation\":2");
    let text = stream.end();
    // The stored position is one generation behind now: the rest of the old
    // file (nothing), then the new file from its header.
    assert!(
        text.starts_with("{\"start\":\"continue\"}\n{\"generation\":2,"),
        "{text}"
    );
    assert!(size(&journal.previous()) > ROTATE_AT);
    assert_eq!(
        journal
            .header_of(&journal.current())
            .unwrap()
            .unwrap()
            .generation,
        2
    );
}

#[test]
fn a_rotation_while_following_prints_the_old_rest_then_the_new_file() {
    let dir = TestDir::new();
    hook(&dir, "SessionStart");
    let stream = Stream::start(&dir, None);
    stream.out.wait_for("caught_up");
    let journal = journal(&dir);
    // Another device rotates; a torn line was left at the end of the old file.
    {
        let mut file = journal.open_append().unwrap().unwrap();
        file.write_all(b"{\"agent\":\"torn").unwrap();
    }
    let lock = journal.lock_exclusive(Instant::now()).unwrap();
    journal.rotate(11).unwrap();
    drop(lock);
    hook(&dir, "Stop");
    stream.out.wait_for("Stop");
    let text = stream.end();
    let expected_tail = format!(
        "{}{{\"caught_up\":true}}\n{{\"agent\":\"torn\n{{\"generation\":2,\"created_ms\":11}}\n{}",
        line(1, "SessionStart"),
        line(2, "Stop")
    );
    assert!(text.ends_with(&expected_tail), "{text}");
}

#[test]
fn a_held_lock_on_start_ends_as_busy() {
    let dir = TestDir::new();
    let journal = journal(&dir);
    journal.prepare().unwrap();
    let _held = journal.lock_exclusive(Instant::now()).unwrap();
    let ended = run(&journal, None, &mut Out::default(), &AtomicBool::new(false));
    assert!(matches!(ended, Err(Ended::Busy)), "{ended:?}");
}
