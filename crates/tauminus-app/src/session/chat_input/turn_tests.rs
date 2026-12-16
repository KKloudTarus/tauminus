// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Send notes follows the CLI's start and Stop reports, the keystrokes and
//! the CLI's screen, with no timer. These tests drive `ChatInput` with them.
use super::prompt_digest::blank;
use super::*;
use std::collections::VecDeque;

fn pane() -> ChatInput {
    let input = ChatInput::new(TerminalSize::new(120, 38).unwrap());
    // Begin after one completed turn, as a user would.
    record(&input, "verified\r");
    input.turn();
    assert!(input.raw_turn().is_some());
    input
}

fn record(input: &ChatInput, keys: &str) {
    assert!(input.record(&TerminalInput::Text(keys.into())));
}

const RULE: &str = "────────────────────────────────────────────────────────────";

// Claude Code below its latest output, redrawing its frame in place: its
// input box shows the start of the draft, or a faint placeholder, and its
// footer offers to interrupt a running turn or shows the shortcuts hint.
fn draw(input: &ChatInput, busy: bool, draft: &[char]) {
    static FRAME: AtomicUsize = AtomicUsize::new(0);
    let output = FRAME.fetch_add(1, Ordering::Relaxed);
    let shown: String = draft.iter().filter(|&&ch| !blank(ch)).take(20).collect();
    let text = if shown.is_empty() {
        "\x1b[2mTry a prompt\x1b[22m".to_owned()
    } else {
        shown
    };
    let footer = if busy {
        "esc to interrupt"
    } else {
        "? for shortcuts"
    };
    let frame =
        format!("\x1b[H\x1b[2Joutput {output}\r\n{RULE}\r\n❯\u{a0}{text}\r\n{RULE}\r\n  {footer}");
    input.output(frame.as_bytes());
}

// Claude Code at its idle prompt, with a faint placeholder.
fn draw_idle(input: &ChatInput) {
    draw(input, false, &[]);
}

// Claude Code running or finishing a turn, with an empty input box.
fn draw_busy(input: &ChatInput) {
    draw(input, true, &[]);
}

#[test]
fn the_reviewed_long_draft_leaves_no_submission() {
    for erase in ["\x7f", "\x08"] {
        let input = pane();
        let idle = input.raw_turn().unwrap();
        record(&input, &"é".repeat(400));
        for _ in 0..6 {
            record(&input, "\x15");
        }
        record(&input, "界");
        record(&input, erase);
        record(&input, "\x15");
        record(&input, "\r");
        assert_eq!(input.state().unconfirmed(), 0, "{erase:?}");
        assert_eq!(input.with_raw_turn(idle, || ()), Some(()));
    }
}

fn digest(text: &str) -> PromptDigest {
    PromptDigester::digest(text.chars())
}

// The CLI starts a turn for this prompt text, reporting the text as its id.
fn start(input: &ChatInput, text: &str) {
    input.prompt_started(Some(text), Some(digest(text)));
}

// Six deletions clear 400 narrow glyphs, so this Enter submits nothing if
// they take one cell, and 57 wide glyphs if they take two.
fn guess() -> String {
    format!("{}{}\x7f\r", "é".repeat(400), "\x15".repeat(6))
}

#[test]
fn a_guessed_enter_holds_notes_until_the_screen_shows_the_cli_idle() {
    let input = pane();
    record(&input, &guess());
    assert_eq!(input.state().turn.waiting(Waiting::Speculative), 1);
    assert!(input.raw_turn().is_none());
    draw_busy(&input);
    assert!(input.raw_turn().is_none());
    draw_idle(&input);
    assert!(input.raw_turn().is_some());

    // Without the CLI's empty input box after it, the guessed Enter may have
    // left its text in the draft, so the next draft's text is unknown.
    let input = pane();
    record(&input, &guess());
    record(&input, "next\r");
    assert_eq!(input.state().turn.waiting(Waiting::Definite), 0);

    // A start of "next" may be the guessed prompt's, if it sent the same
    // text, so the next prompt is left to the screen too.
    let input = pane();
    record(&input, &guess());
    draw_busy(&input);
    record(&input, "next\r");
    assert_eq!(input.state().turn.waiting(Waiting::Definite), 1);
    start(&input, "next");
    assert_eq!(input.state().turn.waiting(Waiting::Definite), 0);
    assert_eq!(input.state().unconfirmed(), 1);
    input.prompt_stopped("next");
    assert!(input.raw_turn().is_none(), "the turn is still on screen");
    draw_idle(&input);
    assert!(input.raw_turn().is_some());

    // A start whose text matches no draft may be the guessed prompt's, so
    // the next prompt still waits for its own.
    let input = pane();
    record(&input, &guess());
    draw_busy(&input);
    record(&input, "next\r");
    start(&input, &"界".repeat(57));
    input.prompt_stopped(&"界".repeat(57));
    draw_idle(&input);
    assert!(input.raw_turn().is_none(), "next has not started");
    start(&input, "next");
    input.prompt_stopped("next");
    assert!(input.raw_turn().is_some());

    // An idle screen drawn before the latest input proves nothing.
    let input = pane();
    draw_idle(&input);
    record(&input, &guess());
    assert!(input.raw_turn().is_none());
}

// Seed 187 of the first random test: a guessed Enter that did submit, its
// prompt finished and the screen idle, then a definite Enter, then the
// guessed prompt's late start and Stop.
// The reviewed partial redraw: output that rewrites only the first row
// leaves the old idle box unproven, so a pasted Enter waits for the turn.
#[test]
fn only_the_input_box_drawn_again_after_an_enter_clears_it() {
    let input = pane();
    draw_idle(&input);
    let idle = input.raw_turn().unwrap();
    record(&input, "\x1b[200~hello\x1b[201~\r");
    assert_eq!(input.state().turn.waiting(Waiting::Speculative), 1);
    input.output(b"\x1b[Hupdated output");
    assert!(input.raw_turn().is_none());
    assert!(input.with_raw_turn(idle, || ()).is_none());
    draw_busy(&input);
    start(&input, "hello");
    input.output(b"\x1b[Hmore output");
    input.prompt_stopped("hello");
    assert!(
        input.raw_turn().is_none(),
        "the turn footer is still on screen"
    );
    input.output(b"\x1b[Hfinal output");
    assert!(input.raw_turn().is_none());
    assert!(input.with_raw_turn(idle, || ()).is_none());
    draw_idle(&input);
    let lease = input.raw_turn().unwrap();
    assert_ne!(lease, idle);
    assert_eq!(input.with_raw_turn(lease, || ()), Some(()));
}

// The reviewed quote: a finished reply that quotes the turn footer's hint
// above the idle box leaves notes open; the real turn footer does not.
#[test]
fn a_reply_quoting_the_turn_footer_leaves_an_idle_pane_open() {
    let input = pane();
    record(&input, "hello\r");
    start(&input, "hello");
    input.prompt_stopped("hello");
    let frame = |footer: &str| {
        format!(
            "\x1b[H\x1b[2JPress esc to interrupt a turn.\r\none\r\ntwo\r\nthree\r\nfour\r\n\
             {RULE}\r\n❯\u{a0}\r\n{RULE}\r\n  {footer}"
        )
    };
    input.output(frame("? for shortcuts").as_bytes());
    assert!(input.raw_turn().is_some());
    input.output(frame("esc to interrupt").as_bytes());
    assert!(input.raw_turn().is_none());
    input.output(frame("? for shortcuts").as_bytes());
    assert!(input.raw_turn().is_some());
}

#[test]
fn a_late_start_for_a_cleared_guess_never_settles_a_later_prompt() {
    let input = pane();
    record(&input, &guess());
    draw_idle(&input);
    assert!(input.raw_turn().is_some());
    record(&input, "next\r");
    start(&input, &"界".repeat(57));
    input.prompt_stopped(&"界".repeat(57));
    assert!(input.raw_turn().is_none(), "next has not started");
    start(&input, "next");
    input.prompt_stopped("next");
    assert!(input.raw_turn().is_some());

    // The same start without a readable text.
    let input = pane();
    record(&input, &guess());
    draw_idle(&input);
    record(&input, "next\r");
    input.prompt_started(Some("guessed"), None);
    input.prompt_stopped("guessed");
    assert!(input.raw_turn().is_none(), "next has not started");
    // Its start may be the guessed prompt's, so next is left to the screen.
    start(&input, "next");
    input.prompt_stopped("next");
    assert!(input.raw_turn().is_none());
    draw_idle(&input);
    assert!(input.raw_turn().is_some());
}

#[test]
fn a_definite_enter_waits_for_its_own_start_and_stop() {
    let input = pane();
    record(&input, "hello\r");
    assert_eq!(input.state().turn.waiting(Waiting::Definite), 1);
    draw_idle(&input);
    assert!(input.raw_turn().is_none(), "the screen never clears it");
    start(&input, "hello");
    draw_idle(&input);
    assert!(input.raw_turn().is_none());
    input.prompt_stopped("hello");
    assert!(input.raw_turn().is_some());
    // A command may run without a turn, and a mention may pick a completion,
    // so they are only speculative.
    for command in ["/help\r", "!ls\r", "#note\r", "  /clear\r", "see @src\r"] {
        record(&input, command);
        assert_eq!(
            input.state().turn.waiting(Waiting::Definite),
            0,
            "{command:?}"
        );
        assert!(input.raw_turn().is_none(), "{command:?}");
        draw_idle(&input);
        assert!(input.raw_turn().is_some(), "{command:?}");
    }
}

#[test]
fn a_prompt_behind_a_command_waits_for_its_own_start() {
    let input = pane();
    record(&input, "/review\r");
    record(&input, "next\r");
    start(&input, "/review");
    input.prompt_stopped("/review");
    draw_idle(&input);
    assert!(input.raw_turn().is_none(), "next has not started");
    start(&input, "next");
    input.prompt_stopped("next");
    assert!(input.raw_turn().is_some());
}

#[test]
fn a_draft_the_cli_read_differently_never_holds_notes_for_good() {
    // A dialog took the "1", so the CLI's prompt is "hello". The mismatched
    // start leaves the Enter to the screen.
    let input = pane();
    record(&input, "1hello\r");
    assert_eq!(input.state().turn.waiting(Waiting::Definite), 1);
    start(&input, "hello");
    input.prompt_stopped("hello");
    assert!(input.raw_turn().is_none());
    draw_idle(&input);
    assert!(input.raw_turn().is_some());

    // A later prompt's start may be the misread prompt's, so the later
    // prompt is left to the screen too.
    let input = pane();
    record(&input, "1hello\r");
    start(&input, "hello");
    input.prompt_stopped("hello");
    record(&input, "again\r");
    start(&input, "again");
    input.prompt_stopped("again");
    assert!(input.raw_turn().is_none());
    draw_idle(&input);
    assert!(input.raw_turn().is_some());
}

#[test]
fn a_repeated_draft_never_settles_a_later_prompt() {
    // A dialog took the "1", so the CLI runs "hello" twice. The first start
    // is the first Enter's, though its text matches the second draft.
    let input = pane();
    record(&input, "1hello\r");
    record(&input, "hello\r");
    input.prompt_started(Some("first"), Some(digest("hello")));
    input.prompt_stopped("first");
    assert!(
        input.raw_turn().is_none(),
        "the second may not have started"
    );
    draw_busy(&input);
    input.prompt_started(Some("second"), Some(digest("hello")));
    input.prompt_stopped("second");
    assert!(input.raw_turn().is_none(), "the turn is still on screen");
    draw_idle(&input);
    assert!(input.raw_turn().is_some());

    // A cleared guess that sent "next", then a definite "next": the guess's
    // late start is not the definite Enter's.
    let input = pane();
    record(&input, &guess());
    draw_idle(&input);
    assert!(input.raw_turn().is_some());
    record(&input, "next\r");
    input.prompt_started(Some("guessed"), Some(digest("next")));
    input.prompt_stopped("guessed");
    assert!(input.raw_turn().is_none(), "next may not have started");
    draw_busy(&input);
    input.prompt_started(Some("next"), Some(digest("next")));
    input.prompt_stopped("next");
    draw_idle(&input);
    assert!(input.raw_turn().is_some());

    // The oldest Enter whose draft matches is the one that started.
    let input = pane();
    record(&input, "same\r");
    record(&input, "same\r");
    input.prompt_started(Some("first"), Some(digest("same")));
    assert_eq!(input.state().turn.waiting(Waiting::Definite), 1);
    input.prompt_stopped("first");
    assert!(input.raw_turn().is_none(), "the second has not started");
    input.prompt_started(Some("second"), Some(digest("same")));
    input.prompt_stopped("second");
    assert!(input.raw_turn().is_some());
}

#[test]
fn an_enter_in_the_file_menu_leaves_the_draft_unknown() {
    // Enter may pick a file and keep the draft, so the next Enter may submit
    // it, and the text typed after it is not the whole draft.
    let input = pane();
    record(&input, "see @src\r");
    record(&input, "\r");
    // So may a line that looks blank whatever its glyphs' widths.
    record(&input, &format!("{}é\x15\r", " ".repeat(115)));
    assert_eq!(input.state().turn.waiting(Waiting::Speculative), 3);
    record(&input, "next\r");
    assert_eq!(input.state().turn.waiting(Waiting::Definite), 0);
    assert!(input.raw_turn().is_none());
    // The CLI's empty input box shows the draft empty again.
    draw_idle(&input);
    assert!(input.raw_turn().is_some());
    record(&input, "hello\r");
    assert_eq!(input.state().turn.waiting(Waiting::Definite), 1);
}

#[test]
fn prompts_the_cli_merged_hold_notes_until_a_later_prompt_starts() {
    // Two prompts queued during a turn start as one. The start may be the
    // first's alone, so the second still waits for a start.
    let input = pane();
    record(&input, "first\r");
    start(&input, "first");
    record(&input, "a\r");
    record(&input, "b\r");
    input.prompt_stopped("first");
    input.prompt_started(Some("merged"), Some(digest("a\nb")));
    input.prompt_stopped("merged");
    draw_idle(&input);
    assert!(input.raw_turn().is_none());
    // A later prompt's start may be the second's, so both wait for the
    // screen.
    record(&input, "later\r");
    start(&input, "later");
    input.prompt_stopped("later");
    draw_idle(&input);
    assert!(input.raw_turn().is_some());
}

#[test]
fn more_enters_than_the_queue_keeps_hold_notes_until_the_screen_shows_the_cli_idle() {
    let input = pane();
    for _ in 0..=ENTER_LIMIT {
        record(&input, "/x\r");
    }
    assert!(input.state().turn.saturated);
    assert!(input.raw_turn().is_none());
    draw_idle(&input);
    assert!(input.raw_turn().is_some());
}

#[test]
fn a_late_stop_for_a_start_without_an_id_never_settles_a_later_prompt() {
    // A starts without an id, B with one, B stops, C is submitted, then A's
    // late Stop arrives before C's start.
    let input = pane();
    record(&input, "a\r");
    input.prompt_started(None, Some(digest("a")));
    record(&input, "b\r");
    start(&input, "b");
    input.prompt_stopped("b");
    assert!(input.raw_turn().is_some());
    record(&input, "c\r");
    input.prompt_stopped("a");
    assert!(input.raw_turn().is_none(), "C has not started");
    start(&input, "c");
    assert!(input.raw_turn().is_none());
    input.prompt_stopped("c");
    assert!(input.raw_turn().is_some());

    // Two starts without ids: A's late Stop leaves B running.
    let input = pane();
    record(&input, "a\r");
    input.prompt_started(None, Some(digest("a")));
    record(&input, "b\r");
    input.prompt_started(None, Some(digest("b")));
    input.prompt_stopped("a");
    assert!(input.raw_turn().is_none());
    input.prompt_stopped("a");
    assert!(input.raw_turn().is_none(), "a duplicate settles nothing");
    input.prompt_stopped("b");
    assert!(input.raw_turn().is_some());
}

#[test]
fn an_interrupted_turn_ends_at_a_later_identified_turn() {
    // An interrupted turn sends no Stop.
    let input = pane();
    record(&input, "interrupted\r");
    start(&input, "interrupted");
    record(&input, "next\r");
    start(&input, "next");
    assert!(input.raw_turn().is_none());
    input.prompt_stopped("next");
    assert!(input.raw_turn().is_some());

    // Without an id, its missing Stop holds notes until an identified turn.
    let input = pane();
    record(&input, "interrupted\r");
    input.prompt_started(None, Some(digest("interrupted")));
    record(&input, "next\r");
    input.prompt_started(None, Some(digest("next")));
    input.prompt_stopped("next");
    assert!(input.raw_turn().is_none());
    record(&input, "last\r");
    start(&input, "last");
    input.prompt_stopped("last");
    assert!(input.raw_turn().is_some());
}

#[test]
fn a_prompt_queued_during_a_turn_keeps_notes_closed_until_its_own_stop() {
    let input = pane();
    record(&input, "first\r");
    start(&input, "first");
    record(&input, "queued\r");
    // A late Stop for an earlier turn says nothing about either prompt.
    input.prompt_stopped("verified-earlier");
    assert!(input.raw_turn().is_none());
    input.prompt_stopped("first");
    assert!(input.raw_turn().is_none(), "the queued prompt still waits");
    draw_idle(&input);
    assert!(
        input.raw_turn().is_none(),
        "a definite Enter needs its start"
    );
    start(&input, "queued");
    assert!(input.raw_turn().is_none());
    input.prompt_stopped("queued");
    assert!(input.raw_turn().is_some());
}

#[test]
fn a_turn_on_screen_holds_notes_whatever_the_reports_say() {
    // Another Stop hook can keep the turn going after this Stop.
    let input = pane();
    record(&input, "first\r");
    start(&input, "first");
    input.prompt_stopped("first");
    assert!(input.raw_turn().is_some());
    draw_busy(&input);
    assert!(input.raw_turn().is_none());
    draw_idle(&input);
    assert!(input.raw_turn().is_some());
}

// The CLI's editor at a 120-column pane, as the PTY fixture implements it:
// Backspace erases one glyph, Ctrl+U the cursor's last row, and Enter after
// a backslash continues the draft. The cursor stays at the end.
struct Editor {
    draft: Vec<char>,
    wide_accent: bool,
    // The text of the latest submission.
    submitted: String,
}

impl Editor {
    const WIDTH: usize = 116;

    fn cells(&self, glyph: char) -> usize {
        match glyph {
            '界' => 2,
            'é' if self.wide_accent => 2,
            _ => 1,
        }
    }

    // Returns whether the key submitted the draft.
    fn key(&mut self, key: char) -> bool {
        match key {
            '\x7f' | '\x08' => {
                self.draft.pop();
            }
            '\x15' => {
                let line = self
                    .draft
                    .iter()
                    .rposition(|&glyph| glyph == '\n')
                    .map_or(0, |at| at + 1);
                let (mut row, mut columns) = (line, 0);
                for at in line..self.draft.len() {
                    let cells = self.cells(self.draft[at]);
                    if columns + cells > Self::WIDTH {
                        row = at;
                        columns = 0;
                    }
                    columns += cells;
                }
                self.draft.truncate(row);
            }
            '\r' if self.draft.iter().all(|&glyph| glyph == '\n') => self.draft.clear(),
            '\r' if self.draft.last() == Some(&'\\') => *self.draft.last_mut().unwrap() = '\n',
            '\r' => {
                self.submitted = std::mem::take(&mut self.draft).into_iter().collect();
                return true;
            }
            glyph => self.draft.push(glyph),
        }
        false
    }
}

struct Random(u64);

impl Random {
    fn below(&mut self, bound: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % bound
    }
}

fn edit(random: &mut Random) -> String {
    match random.below(10) {
        0..=2 => {
            let glyphs = ['x', 'y', 'é', '界'];
            let mixed = random.below(2) == 0;
            let first = glyphs[usize::try_from(random.below(4)).unwrap()];
            let longest = if random.below(3) == 0 { 420 } else { 12 };
            let length = 1 + random.below(longest);
            (0..length)
                .map(|_| {
                    if mixed {
                        glyphs[usize::try_from(random.below(4)).unwrap()]
                    } else {
                        first
                    }
                })
                .collect()
        }
        3 if random.below(4) == 0 => "/".into(),
        3 => "\\".into(),
        4 | 5 => "\x15".into(),
        6 => "\x7f".into(),
        7 => "\x08".into(),
        _ => "\r".into(),
    }
}

// Keys as runs of one glyph, so a failing seed's log stays short.
fn runs(keys: &str) -> String {
    let mut runs: Vec<(char, usize)> = Vec::new();
    for key in keys.chars() {
        match runs.last_mut() {
            Some((last, count)) if *last == key => *count += 1,
            _ => runs.push((key, 1)),
        }
    }
    runs.iter()
        .map(|&(key, count)| {
            if count == 1 {
                format!("{key:?}")
            } else {
                format!("{key:?}x{count}")
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// A prompt the CLI read. Its start report may carry no id, or a text that
// could not be read; its Stop carries the id.
struct Prompt {
    order: usize,
    id: String,
    reports_id: bool,
    text: Option<PromptDigest>,
    // `ChatInput` kept its draft's digest, and the CLI read the same text.
    exact: bool,
}

// The CLI reads input in order and runs one turn at a time. A command may
// run without a turn, and a dialog may take a prompt's first key. Its start
// and Stop hooks launch before and after each turn, and the receiver takes
// reports in launch order, except that a Stop can arrive late. A start can
// arrive after any later keys, turns and screens. A queued prompt may begin
// a while after the turn before it ends.
#[derive(Default)]
struct Cli {
    running: Option<Prompt>,
    queue: VecDeque<Prompt>,
    submitted: usize,
    // Prompts `ChatInput` counted as definite, with their texts, until
    // their starts arrive.
    definite: Vec<(usize, PromptDigest)>,
    starts: VecDeque<(usize, Option<String>, Option<PromptDigest>, bool)>,
    started: Vec<usize>,
    stops: Vec<(usize, String)>,
}

impl Cli {
    fn submit(
        &mut self,
        text: &str,
        (definite, known): (bool, bool),
        unread: bool,
        random: &mut Random,
    ) {
        self.submitted += 1;
        if definite {
            self.definite.push((self.submitted, digest(text)));
        }
        let command = text.trim_start().starts_with('/');
        if command && random.below(2) == 0 {
            return;
        }
        let mut read: Vec<char> = text.chars().collect();
        let misread = read.len() > 1 && !blank(read[1]) && random.below(12) == 0;
        if misread {
            read.remove(0);
        }
        let prompt = Prompt {
            order: self.submitted,
            id: format!("prompt-{}", self.submitted),
            reports_id: random.below(4) != 0,
            text: (!unread || random.below(6) != 0)
                .then(|| PromptDigester::digest(read.iter().copied())),
            exact: known && !misread,
        };
        if self.running.is_some() || !self.queue.is_empty() {
            self.queue.push_back(prompt);
        } else {
            self.run(prompt);
        }
    }

    fn run(&mut self, prompt: Prompt) {
        let id = prompt.reports_id.then(|| prompt.id.clone());
        self.starts
            .push_back((prompt.order, id, prompt.text, prompt.exact));
        self.running = Some(prompt);
    }

    // The turn ends with a Stop, or with none after Esc. The next queued
    // prompt begins now or later.
    fn finish(&mut self, interrupted: bool, next: bool) {
        if let Some(prompt) = self.running.take()
            && !interrupted
        {
            self.stops.push((prompt.order, prompt.id));
        }
        if next {
            self.next();
        }
    }

    fn next(&mut self) {
        if self.running.is_none()
            && let Some(next) = self.queue.pop_front()
        {
            self.run(next);
        }
    }

    fn deliver_start(&mut self, input: &ChatInput) {
        if let Some((order, id, text, exact)) = self.starts.pop_front() {
            self.started.push(order);
            self.definite.retain(|&(definite, _)| definite > order);
            // A start that is not its own draft's may be a later definite
            // prompt's with the same text, so that prompt, and any definite
            // one before it, may have started.
            if !exact
                && let Some(text) = text
                && let Some(at) = self.definite.iter().position(|&(_, other)| other == text)
            {
                self.definite.drain(..=at);
            }
            input.prompt_started(id.as_deref(), text);
        }
    }

    // Any Stop whose start has arrived, possibly again later.
    fn deliver_stop(&mut self, input: &ChatInput, random: &mut Random) {
        let ready: Vec<_> = (0..self.stops.len())
            .filter(|&at| self.started.contains(&self.stops[at].0))
            .collect();
        if ready.is_empty() {
            return;
        }
        let pick = random.below(u64::try_from(ready.len()).unwrap());
        let at = ready[usize::try_from(pick).unwrap()];
        let (_, id) = if random.below(4) == 0 {
            self.stops[at].clone()
        } else {
            self.stops.swap_remove(at)
        };
        input.prompt_stopped(&id);
    }

    fn idle(&self) -> bool {
        self.running.is_none() && self.queue.is_empty()
    }
}

// Random edits of mixed-width drafts, some of them commands, with turns the
// CLI runs as it reads submissions, start reports with or without an id or
// a readable text that arrive after any later keys, Stops that arrive late
// or twice, interrupted turns with no Stop, and a screen drawn as the CLI
// runs or idles. No timer exists to advance. Send notes must stay closed
// whenever a prompt runs or waits, and while a definite Enter's start has
// not arrived when every start's text is read. A definite Enter must have
// really submitted. Once every turn has stopped, later prompts have run and
// the screen shows the CLI idle, notes must reopen.
#[test]
fn random_turns_and_reports_never_admit_notes_into_a_running_or_waiting_prompt() {
    // TAUMINUS_TURN_SEEDS runs more seeds.
    let seeds =
        std::env::var("TAUMINUS_TURN_SEEDS").map_or(1000_u64, |seeds| seeds.parse().unwrap());
    for seed in 1..=seeds {
        let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        // Half the runs report some starts without a readable text.
        let unread = seed % 2 == 0;
        let input = pane();
        let mut editor = Editor {
            draft: Vec::new(),
            wide_accent: random.below(2) == 0,
            submitted: String::new(),
        };
        let mut cli = Cli::default();
        let mut log = Vec::new();
        for _ in 0..96 {
            match random.below(8) {
                0..=3 => {
                    let keys = edit(&mut random);
                    log.push(runs(&keys));
                    let definite = input.state().turn.waiting(Waiting::Definite);
                    let enters = input.state().turn.enters.len();
                    record(&input, &keys);
                    let mut submitted = false;
                    for key in keys.chars() {
                        submitted |= editor.key(key);
                    }
                    let counted = input.state().turn.waiting(Waiting::Definite) - definite;
                    assert!(counted <= usize::from(submitted), "seed {seed}: {log:?}");
                    if submitted {
                        let text = editor.submitted.clone();
                        let kept = known(&input, enters);
                        cli.submit(&text, (counted == 1, kept), unread, &mut random);
                        log.push(format!("enter {} definite {}", cli.submitted, counted == 1));
                        assert!(input.raw_turn().is_none(), "seed {seed}: unread {log:?}");
                    }
                }
                4 => {
                    log.push(format!(
                        "start {:?}",
                        cli.starts.front().map(|start| start.0)
                    ));
                    cli.deliver_start(&input);
                }
                5 => {
                    cli.deliver_stop(&input, &mut random);
                    log.push("stop".into());
                }
                6 if cli.running.is_some() => {
                    cli.finish(random.below(6) == 0, random.below(2) == 0);
                    log.push("finish".into());
                }
                6 => cli.next(),
                // Output above the box changes, sometimes quoting the turn
                // footer's hint.
                _ => {
                    let quote = if random.below(2) == 0 {
                        "esc to interrupt"
                    } else {
                        ""
                    };
                    input.output(format!("\x1b[Hupdated {quote}").as_bytes());
                    log.push("output".into());
                }
            }
            // The CLI shows a queued prompt above its input box.
            if !cli.idle() {
                draw(&input, true, &editor.draft);
            } else if random.below(3) == 0 {
                draw(&input, false, &editor.draft);
                log.push("idle".into());
            }
            if input.raw_turn().is_some() {
                assert!(cli.idle(), "seed {seed}: notes into a prompt {log:?}");
                assert!(
                    unread || cli.definite.is_empty(),
                    "seed {seed}: notes before a definite start {log:?}"
                );
            }
        }
        ordinary_turns(&input, &mut editor, &mut cli, &mut random);
        assert!(
            input.raw_turn().is_some(),
            "seed {seed}: wedged {} {log:?}",
            summary(&input)
        );
    }
}

// Whether `ChatInput` kept the digest of an Enter `record` just added.
fn known(input: &ChatInput, enters: usize) -> bool {
    let state = input.state();
    state.turn.enters.len() > enters
        && state
            .turn
            .enters
            .back()
            .is_some_and(|enter| enter.digest.is_some())
}

// Every turn stops and every report arrives. Then ordinary turns with ids, as
// an interrupted turn without one may never stop, and with readable texts.
// Each one's start settles the oldest Enter, so a draft read wrong, or an
// unread start, holds notes only until enough later prompts have started.
fn ordinary_turns(input: &ChatInput, editor: &mut Editor, cli: &mut Cli, random: &mut Random) {
    while !cli.idle() {
        cli.finish(false, true);
    }
    let rounds = input.state().turn.enters.len() + 2;
    for _ in 0..rounds {
        let definite = input.state().turn.waiting(Waiting::Definite);
        let enters = input.state().turn.enters.len();
        record(input, "done\r");
        "done".chars().for_each(|key| assert!(!editor.key(key)));
        assert!(editor.key('\r'));
        let counted = input.state().turn.waiting(Waiting::Definite) - definite;
        cli.submitted += 1;
        if counted == 1 {
            cli.definite
                .push((cli.submitted, digest(&editor.submitted)));
        }
        cli.run(Prompt {
            order: cli.submitted,
            id: format!("prompt-{}", cli.submitted),
            reports_id: true,
            text: Some(digest(&editor.submitted)),
            exact: known(input, enters),
        });
        cli.finish(false, true);
        while !cli.starts.is_empty() {
            cli.deliver_start(input);
        }
        while !cli.stops.is_empty() {
            cli.deliver_stop(input, random);
        }
        draw_idle(input);
        if input.raw_turn().is_some() {
            return;
        }
    }
}

fn summary(input: &ChatInput) -> String {
    let state = input.state();
    format!(
        "enters {:?} latest {} saturated {} uncertain {} epoch {} touched {} retired {} \
         screen {:?}",
        state.turn.enters,
        state.turn.latest.is_some(),
        state.turn.saturated,
        state.uncertain,
        state.raw_epoch,
        state.touched,
        matches!(state.phase, Phase::Retired),
        state
            .turn
            .screen
            .as_ref()
            .map(|screen| (screen.shows_idle(), screen.shows_busy())),
    )
}
