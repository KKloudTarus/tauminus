// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The built-in rule sets against real screens.
//!
//! Each agent directory under `tests/fixtures` holds `stream.bin`, the bytes
//! the agent wrote to a 200 x 50 pane in one session, and one
//! `<state>.screen` file per moment captured: the byte offset reached, the
//! pane title, and the rows the terminal showed. Captured from Claude Code 2.1.334
//! and codex-cli 0.173.0; paths were rewritten to equal-length stand-ins.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tauminus_agents::pane::{IDLE_AFTER, NO_MATCH, PaneScreen, Sequence};
use tauminus_agents::rules::{Input, Rule, RuleSet};
use tauminus_agents::tap::QUEUE_BYTES;
use tauminus_agents::{AgentScreens, RuleBook, Screen};
use tauminus_app::observer::driver::Driver;
use tauminus_app::observer::fake::{FakeProbe, FakeProducer, identity, status};
use tauminus_app::observer::feed::Feed;
use tauminus_app::observer::{
    ChangeKind, ObservationHub, Observations, ObserverMode, RunStatus, StreamItem,
};
use tauminus_app::pane_status::PaneStatus;
use tauminus_app::ports::{
    Candidate, CliId, ForegroundProbe, ForegroundRead, ObserverCapability, OutputTap, PaneSignal,
    ProbeRoot, ReaderHold, Repaint, ScreenCheckpoint, ScreenModel, TerminalEvent, TerminalInput,
    TerminalStream, Terminator, Unavailable,
};
use tauminus_app::{SessionConfig, SessionManager};
use tauminus_domain::agent_gate::{Refusal, check, check_user_send};
use tauminus_domain::agent_status::{
    Activity, AgentState, Evidence, HostTime, InputKind, ScreenReport, Source, TurnResult,
};
use tauminus_domain::osc_status::{OscScanner, OscSignal, StatusState};
use tauminus_domain::{HostRef, SessionId, SessionMeta, TerminalSize};
use tokio::runtime::Handle;
use tokio::sync::mpsc;

const PERMISSION: ScreenReport = ScreenReport::NeedsInput(Some(InputKind::Permission));

/// The state, the rule expected to match, and its activity.
const CLAUDE: [(&str, &str, ScreenReport); 8] = [
    ("start", "folder-trust", PERMISSION),
    ("idle", "live_prompt_box", ScreenReport::Idle),
    ("typed", "live_prompt_box", ScreenReport::Idle),
    ("working", "live_turn_working", ScreenReport::Working),
    ("permission", "bash_permission_prompt", PERMISSION),
    ("denied", "live_prompt_box", ScreenReport::Idle),
    ("working2", "live_turn_working", ScreenReport::Working),
    ("answered", "live_prompt_box", ScreenReport::Idle),
];

const CODEX: [(&str, &str, ScreenReport); 6] = [
    ("start", "osc_title_idle", ScreenReport::Idle),
    ("typed", "osc_title_idle", ScreenReport::Idle),
    ("working", "osc_title_working", ScreenReport::Working),
    (
        "permission",
        "osc_title_blocked",
        ScreenReport::NeedsInput(None),
    ),
    ("denied", "osc_title_idle", ScreenReport::Idle),
    ("answered", "osc_title_idle", ScreenReport::Idle),
];

struct Fixture {
    name: String,
    screen: Screen,
    /// The rows the terminal showed.
    rows: Vec<String>,
    title: String,
}

/// The rule of `set` that matches `screen`.
fn matching<'a>(set: &'a RuleSet, screen: &Screen) -> Option<&'a Rule> {
    let mut content = String::new();
    screen.content(&mut content);
    set.evaluate(Input {
        screen: &content,
        title: screen.title(),
        progress: screen.progress(),
    })
}

fn dir(agent: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(agent)
}

fn load(agent: &str, state: &str) -> Fixture {
    let stream = std::fs::read(dir(agent).join("stream.bin")).unwrap();
    let file = std::fs::read_to_string(dir(agent).join(format!("{state}.screen"))).unwrap();
    let mut lines = file.lines();
    let offset: usize = lines
        .next()
        .and_then(|l| l.strip_prefix("offset: "))
        .unwrap()
        .parse()
        .unwrap();
    let title = lines
        .next()
        .and_then(|l| l.strip_prefix("title: "))
        .unwrap();
    assert_eq!(lines.next(), Some(""));
    let rows = lines.map(|l| l.trim_end().to_owned()).collect();
    let mut screen = Screen::new(TerminalSize::new(200, 50).unwrap());
    screen.feed(&stream[..offset]);
    Fixture {
        name: format!("{agent}/{state}"),
        screen,
        rows,
        title: title.to_owned(),
    }
}

fn fixtures() -> Vec<(Fixture, &'static str, &'static str, ScreenReport)> {
    let claude = CLAUDE
        .map(|(state, rule, report)| (load("claude-code", state), "claude-code", rule, report));
    let codex = CODEX.map(|(state, rule, report)| (load("codex", state), "codex", rule, report));
    claude.into_iter().chain(codex).collect()
}

#[test]
fn the_grid_shows_what_the_terminal_showed() {
    for (fixture, ..) in fixtures() {
        for row in 0..50 {
            // The capture prints a no-break space as a space in some rows only.
            let ours = fixture.screen.row_text(row).replace('\u{a0}', " ");
            let ours = ours.trim_end();
            let theirs = fixture
                .rows
                .get(row)
                .map_or(String::new(), |r| r.replace('\u{a0}', " "));
            let theirs = theirs.trim_end();
            assert_eq!(ours, theirs, "{} row {row}", fixture.name);
        }
        assert_eq!(fixture.screen.title(), fixture.title, "{}", fixture.name);
    }
}

#[test]
fn a_five_column_prompt_matches_its_single_row_rule() {
    let set = RuleSet::parse(
        r#"
id = "codex"
[[rules]]
id = "prompt"
state = "working"
region = "bottom_non_empty_lines(2)"
line_regex = ['^abc☰x$']
"#,
    )
    .unwrap();
    let mut screen = Screen::new(TerminalSize::new(5, 2).unwrap());
    screen.feed("abc☰x".as_bytes());
    let found = matching(&set, &screen).expect("the five-column prompt on one row");
    assert_eq!(found.name(), "prompt");
    assert_eq!(found.report(), Some(ScreenReport::Working));
}

#[test]
fn saved_screens_match_the_expected_rule_and_activity() {
    let book = RuleBook::built_in();
    let mut wrong = Vec::new();
    for (fixture, agent, rule, report) in fixtures() {
        let (set, _) = book.rules_for(&HostRef::Local, agent).unwrap();
        let found = matching(&set, &fixture.screen).map(|found| (found.name(), found.report()));
        if found != Some((rule, Some(report))) {
            wrong.push((fixture.name.clone(), found.map(|(n, r)| (n.to_owned(), r))));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Claude Code 2.1.345 on Windows `ConPTY` (#838). The 64-column capture
/// wraps the question. At 20 columns the question scrolls away, the choices
/// and footer wrap, and Down moves the selection without answering.
/// Only the workspace paths and hyperlink ids were anonymized.
#[test]
fn windows_workspace_trust_reports_permission_until_the_composer_returns() {
    let rules = RuleBook::built_in()
        .rules_for(&HostRef::Local, "claude-code")
        .unwrap();
    let now = tokio::time::Instant::now();
    for (cols, rows) in [(64, 24), (32, 24), (29, 36), (20, 24)] {
        let path = dir("claude-code").join(format!("trust-windows-{cols}x{rows}.bin"));
        let capture = std::fs::read(path).unwrap();
        let mut pane = PaneScreen::new(
            TerminalSize::new(cols, rows).unwrap(),
            "claude-code",
            Arc::new(Sequence::new(1)),
        );
        let mut signals = Vec::new();
        let reports = reports_of("claude-code");
        read(&mut pane, &reports, &capture, HostTime(1), &mut signals);
        assert!(signals.is_empty(), "the OSC 7501 query reports no status");
        assert_eq!(pane.screen().title(), "claude");
        let Some(PaneSignal::Evidence {
            evidence: Evidence::Screen(_, PERMISSION),
            rule: Some(rule),
        }) = pane.evaluate(now, HostTime(1), Some(&rules))
        else {
            panic!("the {cols}-column Windows trust prompt must report permission");
        };
        assert_eq!(rule.rule, "folder-trust");

        // The same dialog in the transcript above a live composer.
        let composer = format!("\x1b[{rows};1H\r\n? for shortcuts");
        pane.feed(composer.as_bytes(), HostTime(2), &mut signals);
        assert_eq!(pane.evaluate(now, HostTime(2), Some(&rules)), None);
        assert!(matches!(
            pane.evaluate(now + IDLE_AFTER, HostTime(2), Some(&rules)),
            Some(PaneSignal::Evidence {
                evidence: Evidence::Screen(_, ScreenReport::Idle),
                ..
            })
        ));
    }
}

/// Real 2.1.345 Windows worktrees. A first-time launch offers to exit.
/// An already trusted folder whose repository is new can continue without
/// its project permissions. The narrow layout shortens the scope notice.
#[test]
fn a_linked_worktree_reports_permission_at_both_repository_notice_sizes() {
    let (rules, _) = RuleBook::built_in()
        .rules_for(&HostRef::Local, "claude-code")
        .unwrap();
    for cols in [80, 32, 20, 18, 16] {
        let rows = 24;
        let path = dir("claude-code").join(format!("scope-{cols}x{rows}.bin"));
        let mut screen = Screen::new(TerminalSize::new(cols, rows).unwrap());
        screen.feed(&std::fs::read(path).unwrap());
        let Some(rule) = matching(&rules, &screen) else {
            panic!("the {cols}-column repository trust controls must report permission");
        };
        assert_eq!(rule.report(), Some(PERMISSION));
    }
}

/// Continuous Windows `ConPTY` recordings with the repository untrusted.
/// At both sizes the user moves Down, Up, then confirms No.
#[test]
fn declining_repository_permissions_returns_the_running_agent_to_idle() {
    let rules = RuleBook::built_in()
        .rules_for(&HostRef::Local, "claude-code")
        .unwrap();
    for (cols, rows, selection_offsets) in
        [(100, 36, [1934, 1990, 2046]), (14, 24, [1503, 1565, 1627])]
    {
        let path = dir("claude-code").join(format!("scope-{cols}x{rows}.bin"));
        let recording = std::fs::read(path).unwrap();
        let mut pane = PaneScreen::new(
            TerminalSize::new(cols, rows).unwrap(),
            "claude-code",
            Arc::new(Sequence::new(1)),
        );
        let mut state = AgentState::launched(HostTime(0));
        let now = tokio::time::Instant::now();
        let mut from = 0;
        for (to, expected) in [
            (selection_offsets[0], PERMISSION), // No is selected by default.
            (selection_offsets[1], PERMISSION), // Down highlights Yes without accepting.
            (selection_offsets[2], PERMISSION), // Up returns to No.
            (recording.len(), ScreenReport::Idle), // Enter refuses the permissions.
        ] {
            let at = HostTime(to as u64);
            let mut signals = Vec::new();
            pane.feed(&recording[from..to], at, &mut signals);
            from = to;
            // The pane deduplicates consecutive reports. Check each selection
            // still matches, as well as the activity its reports produce.
            let Some(rule) = matching(&rules.0, pane.screen()) else {
                panic!("no active screen rule at byte {to} on the {cols}-column screen");
            };
            assert_eq!(rule.report(), Some(expected), "at {to}");
            signals.extend(pane.evaluate(now, at, Some(&rules)));
            signals.extend(pane.evaluate(now + IDLE_AFTER, at, Some(&rules)));
            state = applied(state, &signals);
            if expected == PERMISSION {
                assert_eq!(state.activity(), Activity::NeedsInput);
                assert_eq!(state.input_kind(), Some(InputKind::Permission));
            } else {
                assert_eq!(state.activity(), Activity::Idle);
                assert_eq!(state.input_kind(), None);
            }
        }
    }
}

#[test]
fn a_short_composer_box_needs_its_live_mode_footer() {
    let (rules, _) = RuleBook::built_in()
        .rules_for(&HostRef::Local, "claude-code")
        .unwrap();
    let is_idle = |cols, text: &str| {
        let mut screen = Screen::new(TerminalSize::new(cols, 24).unwrap());
        screen.feed(text.as_bytes());
        matching(&rules, &screen).is_some_and(|rule| rule.report() == Some(ScreenReport::Idle))
    };
    let border = "─".repeat(14);
    let composer = format!("{border}\r\n>\r\n{border}");
    for (text, idle) in [
        (format!("{composer}\r\n  ⏵⏵ auto  ·"), true),
        (format!("{composer}\r\n  ⏸ manual"), true),
        (format!("{composer}\r\n  ⏸ plan  ·"), true),
        (format!("{composer}\r\n  ⏵⏵ accept"), true),
        (format!("{composer}\r\n  ⏵⏵ don't"), true),
        (composer.clone(), false),
        (format!("{composer}\r\n  ordinary text"), false),
        (format!("{composer}\r\n  ⏸ paused"), false),
        (format!("{composer}\r\n  ⏸ manual\r\n  ◐ still busy"), false),
        (format!("{composer}\r\n  ⏸ manual\r\n  ◐ mediumish"), false),
        (format!("{composer}\r\n  ⏸ manual\r\n  ◐ low"), false),
        (format!("{composer}\r\n  ⏸ manual\r\n  ◐ medium x"), false),
        (format!("{composer}\r\n  ⏸ manual\r\n  ○ low · /run"), false),
        (format!("{composer}\r\n  ⏸ manual\r\n  ○ low · /…"), true),
        (format!("{composer}\r\n  ⏸ manual\r\n  ◐ medium …"), true),
        (format!("{composer}\r\n  ⏸ manual\r\n  ◐ mediu…"), true),
        (format!("{composer}\r\n  ⏸ manual\r\n  ● high · …"), true),
        (format!("{composer}\r\n  ⏸ manual\r\n  ◉ xhigh ·…"), true),
        (format!("{composer}\r\n  ⏸ manual\r\n  ◈ max · /…"), true),
        (format!("{composer}\r\n  ⏸ manual\r\n  Not logs…"), false),
        (
            format!("{composer}\r\n  ⏸ manual\r\n  Not logge…\r\n  ◐ medium …\r\nMore output"),
            false,
        ),
        (
            format!("{composer}\r\n  ⏸ manual\r\n  Note about a\r\n  ◐ medium …"),
            false,
        ),
        ("  ⏵⏵ auto  ·".to_owned(), false),
        (format!("{composer}\r\n  ⏸ manual\r\nEnd of example"), false),
    ] {
        assert_eq!(is_idle(14, &text), idle, "{text}");
    }

    // The low-effort footer reveals more of its command at each width.
    for (cols, hint) in [
        (15, "/e…"),
        (16, "/ef…"),
        (17, "/eff…"),
        (18, "/effo…"),
        (19, "/effort"),
    ] {
        let border = "─".repeat(usize::from(cols));
        let text = format!("{border}\r\n>\r\n{border}\r\n  ⏸ manual\r\n  ○ low · {hint}");
        assert!(is_idle(cols, &text), "{text}");
    }
}

#[test]
fn quoting_trust_text_without_the_active_dialog_does_not_report_permission() {
    let (rules, _) = RuleBook::built_in()
        .rules_for(&HostRef::Local, "claude-code")
        .unwrap();
    for quote in [
        "\x1b]0;claude\x07Is this a project you created or one you trust?\r\n\
         The old footer said:\r\n Enter to confirm · Esc to cancel",
        " Security guide\r\n   No, exit\r\n   Yes, I trust this folder\r\n enter to confirm · esc to cancel",
        " > No, exit\r\n   Yes, I trust this folder\r\n enter to confirm · esc to cancel",
        " Security guide\r\n > No, exit\r\n   Yes, I trust this folder\r\n enter to confirm · esc to cancel\r\nEnd of example",
    ] {
        let mut screen = Screen::new(TerminalSize::new(100, 24).unwrap());
        screen.feed(quote.as_bytes());
        assert!(matching(&rules, &screen).is_none(), "{quote}");
    }
}

#[test]
fn repository_trust_requires_the_notice_one_selection_and_a_live_footer() {
    let (rules, _) = RuleBook::built_in()
        .rules_for(&HostRef::Local, "claude-code")
        .unwrap();
    let notice = " Security guide\r\n Trust the whole repository:\r\n example";
    let no = "No, continue without these permissions";
    let yes = "Yes, I trust this folder and its repository";
    let footer = " enter to confirm · esc to cancel";
    for quote in [
        format!("{notice}\r\n   {no}\r\n   {yes}\r\n{footer}"),
        format!("{notice}\r\n > {no}\r\n > {yes}\r\n{footer}"),
        format!(" > {no}\r\n   {yes}\r\n{footer}"),
        format!(" Security guide\r\n Example\r\n > {no}\r\n   {yes}\r\n{footer}"),
        format!("{notice}\r\n > {no}\r\n   {yes}\r\n{footer}\r\nEnd of example"),
        format!("{notice}\r\n > {no}\r\n   {yes}\r\n{footer}\r\n? for shortcuts"),
    ] {
        let mut screen = Screen::new(TerminalSize::new(100, 36).unwrap());
        screen.feed(quote.as_bytes());
        if let Some(rule) = matching(&rules, &screen) {
            assert_ne!(rule.report(), Some(PERMISSION), "{quote}");
        }
    }
}

#[test]
fn a_shell_screen_matches_no_built_in_rule() {
    let book = RuleBook::built_in();
    let mut screen = Screen::new(TerminalSize::new(200, 50).unwrap());
    screen.feed(b"\x1b]2;user@host: ~\x07$ ls\r\nCargo.toml  src\r\n$ echo 'Do you want to proceed?'\r\nDo you want to proceed?\r\n$ ");
    // Codex says Idle with any title that shows no turn and no question.
    for (agent, expected) in [("claude-code", None), ("codex", Some("osc_title_idle"))] {
        let (set, _) = book.rules_for(&HostRef::Local, agent).unwrap();
        let found = matching(&set, &screen).map(Rule::name);
        assert_eq!(found, expected, "{agent}");
    }
}

/// The rule that matches a 200 x 50 screen showing `text`, and its report.
fn verdict_on(agent: &str, text: &str) -> (String, ScreenReport) {
    let book = RuleBook::built_in();
    let (set, _) = book.rules_for(&HostRef::Local, agent).unwrap();
    let mut screen = Screen::new(TerminalSize::new(200, 50).unwrap());
    screen.feed(text.as_bytes());
    let Some(rule) = matching(&set, &screen) else {
        panic!("{agent}: no rule matches");
    };
    (rule.name().to_owned(), rule.report().unwrap())
}

#[test]
fn a_permission_dialog_quoted_above_the_idle_box_is_idle() {
    let line = "─".repeat(200);
    let claude = format!(
        "❯ what does the permission dialog look like?\r\n● It looks like this:\r\n  Do you want to proceed?\r\n  ❯ 1. Yes\r\n    2. No\r\n  Esc to cancel\r\n\r\n{line}\r\n❯\u{a0}\r\n{line}\r\n  ? for shortcuts"
    );
    assert_eq!(verdict_on("claude-code", &claude).1, ScreenReport::Idle);
    // The input box alone, with no hint under it.
    let boxed = format!(
        "  Do you want to proceed?\r\n  ❯ 1. Yes\r\n    2. No\r\n  Esc to cancel\r\n\r\n{line}\r\n❯\u{a0}draft\r\n{line}"
    );
    assert_eq!(
        verdict_on("claude-code", &boxed),
        ("live_prompt_box".to_owned(), ScreenReport::Idle)
    );
    let codex = "• The approval dialog reads:\r\n  Would you like to run the following command?\r\n  $ ls\r\n  Press enter to confirm or esc to cancel\r\n\r\n› \r\n\r\n  ? for shortcuts";
    // Codex has no Idle rule on the screen: its title says it. A quoted dialog
    // above the composer matches nothing.
    let quoted = |text: &str| {
        let (set, _) = RuleBook::built_in()
            .rules_for(&HostRef::Local, "codex")
            .unwrap();
        let mut screen = Screen::new(TerminalSize::new(200, 50).unwrap());
        screen.feed(text.as_bytes());
        matching(&set, &screen).map(|rule| rule.name().to_owned())
    };
    assert_eq!(quoted(codex), None);
    let drafted = "  Would you like to run the following command?\r\n  $ ls\r\n  Press enter to confirm or esc to cancel\r\n\r\n› run it\r\n  model low · ~/work";
    assert_eq!(quoted(drafted), None);
}

/// Needs input rules matched while the session replays, in order, with
/// repeats folded and other screens as "-". Evaluated after every 256
/// bytes.
fn outcomes(agent: &str) -> Vec<String> {
    let book = RuleBook::built_in();
    let (set, _) = book.rules_for(&HostRef::Local, agent).unwrap();
    let stream = std::fs::read(dir(agent).join("stream.bin")).unwrap();
    let mut screen = Screen::new(TerminalSize::new(200, 50).unwrap());
    let mut seen: Vec<String> = Vec::new();
    for chunk in stream.chunks(256) {
        screen.feed(chunk);
        let now = match matching(&set, &screen) {
            Some(rule) if matches!(rule.report(), Some(ScreenReport::NeedsInput(_))) => rule.name(),
            _ => "-",
        };
        if seen.last().map_or(now != "-", |last| last != now) {
            seen.push(now.to_owned());
        }
    }
    seen
}

#[test]
fn a_replayed_session_needs_input_only_while_a_dialog_is_up() {
    // Each run of Needs input in the recorded sessions, with the gaps
    // between them as "-": the live dialogs still match, and nothing else
    // does. Codex puts "Action Required" in the title a moment before it
    // draws the dialog.
    assert_eq!(
        outcomes("claude-code"),
        [
            "folder-trust",
            "-",
            "bash_permission_prompt",
            // The same dialog, half erased.
            "legacy_no_prompt_blocker",
            "-"
        ]
    );
    assert_eq!(outcomes("codex"), ["osc_title_blocked", "-"]);
}

#[test]
fn a_permission_dialog_quoted_in_the_transcript_is_no_prompt() {
    // The dialog text scrolled up into the transcript, and the footer below
    // says the turn runs: the rule needs the choices and the footer right
    // under the question.
    let book = RuleBook::built_in();
    let (set, _) = book.rules_for(&HostRef::Local, "claude-code").unwrap();
    let mut screen = Screen::new(TerminalSize::new(200, 50).unwrap());
    screen.feed(
        "❯ what does \"Do you want to proceed?\" mean\r\n● It is the permission dialog.\r\n· Thinking…\r\n  ⏸ manual mode on · esc to interrupt\r\n"
            .as_bytes(),
    );
    let Some(rule) = matching(&set, &screen) else {
        panic!("no match");
    };
    assert_eq!(rule.report(), Some(ScreenReport::Working));
}

/// Spec: evaluation takes under 1 ms on the fixture screens. Covers reading
/// the last 24 rows and every rule of the agent's set.
#[test]
#[expect(clippy::print_stderr, reason = "a measure to read")]
fn evaluation_takes_under_a_millisecond() {
    const RUNS: u32 = 200;
    let book = RuleBook::built_in();
    let mut slowest = (Duration::ZERO, String::new());
    for (fixture, agent, ..) in fixtures() {
        let (set, _) = book.rules_for(&HostRef::Local, agent).unwrap();
        let started = Instant::now();
        for _ in 0..RUNS {
            std::hint::black_box(matching(&set, &fixture.screen));
        }
        let each = started.elapsed() / RUNS;
        if each > slowest.0 {
            slowest = (each, fixture.name.clone());
        }
    }
    // Debug builds run the regex engine about 20 times slower.
    let bound = Duration::from_millis(if cfg!(debug_assertions) { 20 } else { 1 });
    eprintln!("slowest evaluation: {:?} on {}", slowest.0, slowest.1);
    assert!(slowest.0 < bound, "{slowest:?}");
}

/// The byte offset a saved screen was captured at.
fn offset(agent: &str, state: &str) -> usize {
    let file = std::fs::read_to_string(dir(agent).join(format!("{state}.screen"))).unwrap();
    file.lines()
        .next()
        .and_then(|l| l.strip_prefix("offset: "))
        .unwrap()
        .parse()
        .unwrap()
}

/// Pins a known limit: after a gap the rules wait for a full redraw with
/// the cursor and every mode set, and both agents clear their whole screen
/// only when they start and exit, with no DECSTR or RIS. A
/// gap mid-session silences the screen rules for the rest of it, until the
/// consumer asks the program to redraw (issue #153).
#[test]
fn after_a_gap_mid_session_the_rules_stay_quiet() {
    let book = RuleBook::built_in();
    for (agent, before, after) in [
        ("claude-code", "idle", ["working", "permission", "answered"]),
        ("codex", "start", ["working", "permission", "answered"]),
    ] {
        let rules = book.rules_for(&HostRef::Local, agent).unwrap();
        let stream = std::fs::read(dir(agent).join("stream.bin")).unwrap();
        let size = TerminalSize::new(200, 50).unwrap();
        let mut pane = PaneScreen::new(size, agent, Arc::new(Sequence::new(1)));
        let mut out = Vec::new();
        let mut at = offset(agent, before);
        pane.feed(&stream[..at], HostTime(1), &mut out);
        let now = tokio::time::Instant::now();
        let first = pane
            .evaluate(now, HostTime(1), Some(&rules))
            .or_else(|| pane.evaluate(now + IDLE_AFTER, HostTime(1), Some(&rules)));
        assert!(first.is_some(), "{agent}");
        pane.gap(size);
        for state in after {
            let to = offset(agent, state);
            pane.feed(&stream[at..to], HostTime(1), &mut out);
            at = to;
            let found = pane.evaluate(now, HostTime(1), Some(&rules));
            assert!(
                !matches!(
                    found,
                    Some(PaneSignal::Evidence {
                        evidence: Evidence::Screen(..),
                        ..
                    })
                ),
                "{agent}/{state}: {found:?}"
            );
        }
    }
}

/// Codex reports `done` and then `idle` as a turn ends. Read as one chunk,
/// the turn end still comes through, before the idle.
#[test]
fn the_codex_turn_end_survives_a_replay_read_as_one_chunk() {
    let stream = std::fs::read(dir("codex").join("stream.bin")).unwrap();
    let size = TerminalSize::new(200, 50).unwrap();
    let mut pane = PaneScreen::new(size, "codex", Arc::new(Sequence::new(1)));
    let reports = reports_of("codex");
    // The turns before the last one, which more than fill the queue of one
    // read. The last turn's end then comes in one chunk.
    let last_turn = 20_181;
    let mut out = Vec::new();
    for part in stream[..last_turn].chunks(1024) {
        read(&mut pane, &reports, part, HostTime(1), &mut out);
    }
    out.clear();
    read(
        &mut pane,
        &reports,
        &stream[last_turn..],
        HostTime(1),
        &mut out,
    );
    let states: Vec<StatusState> = out
        .iter()
        .filter_map(|signal| match signal {
            PaneSignal::Evidence {
                evidence: Evidence::Osc7501(_, state),
                ..
            } => Some(*state),
            _ => None,
        })
        .collect();
    assert_eq!(
        states,
        [
            StatusState::Idle,
            StatusState::Working,
            StatusState::Done,
            StatusState::Idle,
            StatusState::Clear
        ]
    );
}

/// `bytes` as a session reads them: its scanner keeps the reports, and the
/// pane takes the changes and the bytes.
fn read(
    pane: &mut PaneScreen,
    reports: &PaneStatus,
    bytes: &[u8],
    at: HostTime,
    out: &mut Vec<PaneSignal>,
) {
    reports.output(bytes);
    let changes = reports.records().drain();
    pane.report(changes, out);
    pane.feed(bytes, at, out);
}

/// The scanner of a session whose pane runs `agent`.
fn reports_of(agent: &str) -> PaneStatus {
    let reports = PaneStatus::default();
    reports.records().expect(agent);
    reports
}

/// Applies the evidence in `signals`, in order.
fn applied(state: AgentState, signals: &[PaneSignal]) -> AgentState {
    signals.iter().fold(state, |state, signal| match signal {
        PaneSignal::Evidence { evidence, .. }
        | PaneSignal::Question { evidence, .. }
        | PaneSignal::AnotherQuestion { evidence, .. }
        | PaneSignal::StillWorking(evidence) => state.apply(*evidence),
        PaneSignal::Gap
        | PaneSignal::ReportsLost
        | PaneSignal::Redrawn
        | PaneSignal::Restore(_) => state,
    })
}

/// A program in the pane can print the OSC 7501 sequence that names the
/// agent (a file shown with `cat`, a command's output). Whatever it prints
/// while the agent's permission prompt is on screen leaves the status at
/// Needs input and the send gate closed (module rule 8 of `agent_status`,
/// ADR 0038).
#[test]
fn a_forged_osc_7501_report_cannot_open_the_gate_over_a_real_permission_prompt() {
    let book = RuleBook::built_in();
    for agent in ["claude-code", "codex"] {
        let rules = book.rules_for(&HostRef::Local, agent).unwrap();
        let stream = std::fs::read(dir(agent).join("stream.bin")).unwrap();
        let size = TerminalSize::new(200, 50).unwrap();
        let now = tokio::time::Instant::now();
        let to = offset(agent, "permission");
        for forged in ["idle", "working", "done", "error", "clear", "blocked"] {
            let mut pane = PaneScreen::new(size, agent, Arc::new(Sequence::new(1)));
            let mut out = Vec::new();
            let reports = reports_of(agent);
            read(&mut pane, &reports, &stream[..to], HostTime(1), &mut out);
            out.extend(pane.evaluate(now, HostTime(1), Some(&rules)));
            let mut state = applied(AgentState::launched(HostTime(0)), &out);
            assert_eq!(
                state.activity(),
                Activity::NeedsInput,
                "{agent}: the prompt is not read"
            );

            let sequence = format!("\x1b]7501;state={forged}:app={agent}\x1b\\");
            let mut out = Vec::new();
            read(
                &mut pane,
                &reports,
                sequence.as_bytes(),
                HostTime(2),
                &mut out,
            );
            assert!(
                !out.is_empty() || forged == "blocked",
                "{agent}/{forged}: the report must reach the state to prove the rule"
            );
            state = applied(state, &out);
            assert_eq!(
                check(&state),
                Err(Refusal::NeedsInput),
                "{agent}/{forged}: {state:?}"
            );
        }
    }
}

/// Without a prompt on screen, the report sets activity but cannot authorize a send.
#[test]
fn a_genuine_osc_7501_report_with_no_prompt_still_sets_the_status() {
    for agent in ["claude-code", "codex"] {
        let size = TerminalSize::new(200, 50).unwrap();
        let mut pane = PaneScreen::new(size, agent, Arc::new(Sequence::new(1)));
        let mut out = Vec::new();
        let sequence = format!("\x1b]7501;state=idle:app={agent}\x1b\\");
        read(
            &mut pane,
            &reports_of(agent),
            sequence.as_bytes(),
            HostTime(2),
            &mut out,
        );
        let state = applied(AgentState::launched(HostTime(0)), &out);
        assert_eq!(state.activity(), Activity::Idle, "{agent}");
        assert_eq!(check(&state), Err(Refusal::Advisory), "{agent}");
    }
}

/// What Claude Code and Codex wrote from start to Ctrl+C with no prompt sent
/// (#1049): `no-prompt-<version>-<os>.bin`, from a `ConPTY` pane on Windows 11
/// and a `script` pty on Linux, with user and temporary paths rewritten. And
/// what Claude Code wrote through short prompts in the default permission
/// mode, `prompts-<version>-<os>.bin`: folder trust, an answer, a write it
/// asked permission for and was refused, and a task interrupted with Escape.
/// Through all of them it only sets a spinner title (OSC 0).
/// Claude asks `OSC 7501 ; ?` on both systems; neither answers, sets the title
/// (OSC 0), prints a link (OSC 8) or asks for colours (OSC 10, 11) with a
/// status report. Read whole and in every split, none of it is evidence, and
/// a run the observer found keeps an Unknown activity.
#[test]
fn a_status_query_titles_and_links_with_no_prompt_are_no_evidence() {
    let captures = [
        ("claude-code", "no-prompt-2.1.355-windows.bin"),
        ("claude-code", "no-prompt-2.1.355-linux.bin"),
        ("claude-code", "prompts-2.1.355-windows.bin"),
        ("codex", "no-prompt-0.179.0-windows.bin"),
        ("codex", "no-prompt-0.154.0-linux.bin"),
    ];
    let size = TerminalSize::new(80, 24).unwrap();
    for (agent, file) in captures {
        let stream = std::fs::read(dir(agent).join(file)).unwrap();
        if agent == "claude-code" {
            let query = b"\x1b]7501;?";
            assert!(
                stream.windows(query.len()).any(|w| w == query),
                "{file}: the capture no longer holds the query it proves"
            );
        }
        for chunk in [stream.len(), 1, 2, 3, 7, 64] {
            let mut pane = PaneScreen::new(size, agent, Arc::new(Sequence::new(1)));
            let mut out = Vec::new();
            let reports = reports_of(agent);
            for part in stream.chunks(chunk) {
                read(&mut pane, &reports, part, HostTime(1), &mut out);
            }
            assert!(out.is_empty(), "{file} in {chunk}-byte chunks: {out:?}");
            let state = applied(AgentState::discovered(HostTime(0)), &out);
            assert_eq!(state.activity(), Activity::Unknown, "{file}");

            // The same bytes from a pane the observer found the agent in.
            let producer = FakeProducer::new();
            let generation = producer.attach(1);
            producer.found(1, generation, agent, 7).unwrap();
            let mut scanner = OscScanner::new();
            let mut seq = 0;
            for part in stream.chunks(chunk) {
                for signal in scanner.feed(part) {
                    if let OscSignal::Status(report) = signal {
                        seq += 1;
                        producer
                            .status_report(1, generation, 7, &report, seq)
                            .unwrap();
                    }
                }
            }
            assert_eq!(seq, 0, "{file}: no status report");
            let rows = producer.hub.snapshot().rows;
            assert_eq!(rows[0].status, status(agent), "{file}");
        }
    }
}

/// What Codex 0.180.0 wrote on Windows 11 through short prompts (#1049),
/// `prompts-0.180.0-windows.bin`: an answer, a command its automatic review
/// refused, and a task interrupted with Escape. Each turn is reported with
/// OSC 7501 of the root record: working, then done and idle, and an
/// interrupted turn goes from working straight to idle. Read whole and in
/// every split it gives the same reports, and a run the observer found
/// follows them.
#[test]
fn codex_reports_each_turn_with_osc_7501() {
    let stream = std::fs::read(dir("codex").join("prompts-0.180.0-windows.bin")).unwrap();
    let want = [
        StatusState::Idle,
        StatusState::Working,
        StatusState::Done,
        StatusState::Idle,
        StatusState::Working,
        StatusState::Done,
        StatusState::Idle,
        StatusState::Working,
        StatusState::Idle,
        StatusState::Clear,
    ];
    for chunk in [stream.len(), 1, 2, 3, 7, 64] {
        let mut scanner = OscScanner::new();
        let mut reports = Vec::new();
        for part in stream.chunks(chunk) {
            for signal in scanner.feed(part) {
                if let OscSignal::Status(report) = signal {
                    reports.push(report);
                }
            }
        }
        let states: Vec<_> = reports.iter().map(|r| r.state).collect();
        assert_eq!(states, want, "{chunk}-byte chunks");
        // Every one but the release names Codex and no child record.
        for report in &reports[..reports.len() - 1] {
            assert_eq!(report.app.as_deref(), Some("codex"), "{report:?}");
            assert_eq!(report.id, None, "{report:?}");
        }

        // An observed run follows them: working while a turn runs.
        let producer = FakeProducer::new();
        let generation = producer.attach(1);
        producer.found(1, generation, "codex", 7).unwrap();
        let mut seen = Vec::new();
        for (seq, report) in (1..).zip(&reports) {
            producer
                .status_report(1, generation, 7, report, seq)
                .unwrap();
            seen.push(producer.hub.snapshot().rows[0].status.activity);
        }
        assert_eq!(seen[1], Activity::Working, "{seen:?}");
        assert_eq!(seen[7], Activity::Working, "{seen:?}");
        assert_ne!(
            seen[8],
            Activity::Working,
            "an interrupted turn ends: {seen:?}"
        );
    }
}

// CLIs typed by hand, over the whole path: the session's pump, the
// observer's feed and task, and the readers of their screens (ADR 0051).

/// A local shell whose adapter minted a probe root.
struct Rooted;

impl Terminator for Rooted {
    fn terminate(&self) {}

    fn probe_root(&self) -> Option<ProbeRoot> {
        Some(ProbeRoot::new(1))
    }
}

/// [`AgentScreens`], with the size of each checkpoint a reader started from
/// and the readers that ended.
struct Watched {
    screens: AgentScreens,
    started: Mutex<Vec<usize>>,
    ended: Arc<AtomicUsize>,
}

struct Counted {
    tap: Arc<dyn OutputTap>,
    ended: Arc<AtomicUsize>,
}

impl OutputTap for Counted {
    fn output(&self, bytes: &[u8]) {
        self.tap.output(bytes);
    }

    fn resize(&self, size: TerminalSize) {
        self.tap.resize(size);
    }

    fn repainted(&self) {
        self.tap.repainted();
    }

    fn hold(&self, why: ReaderHold, held: bool) {
        self.tap.hold(why, held);
    }

    fn end(&self) {
        self.ended.fetch_add(1, Ordering::Relaxed);
        self.tap.end();
    }
}

impl ScreenModel for Watched {
    fn screen_hash(&self, size: TerminalSize, contents: &[u8]) -> Option<u64> {
        self.screens.screen_hash(size, contents)
    }

    fn watch(
        &self,
        host: &HostRef,
        agent: &str,
        size: TerminalSize,
        signals: mpsc::Sender<PaneSignal>,
        status: Arc<PaneStatus>,
    ) -> Arc<dyn OutputTap> {
        self.screens.watch(host, agent, size, signals, status)
    }

    fn read(
        &self,
        host: &HostRef,
        agent: &str,
        from: ScreenCheckpoint,
        signals: mpsc::Sender<PaneSignal>,
    ) -> Arc<dyn OutputTap> {
        self.started.lock().unwrap().push(from.contents.len());
        Arc::new(Counted {
            tap: self.screens.read(host, agent, from, signals),
            ended: Arc::clone(&self.ended),
        })
    }
}

const PID: u32 = 7;

/// One local terminal with a shell at its prompt.
struct Typed {
    sessions: SessionManager,
    session: SessionId,
    events: mpsc::Sender<TerminalEvent>,
    hub: Arc<ObservationHub>,
    probe: Arc<FakeProbe>,
    readers: Arc<Watched>,
    _input: mpsc::Receiver<TerminalInput>,
}

impl Typed {
    async fn open(size: TerminalSize) -> Self {
        let hub = Arc::new(ObservationHub::new(ObserverMode::Passive));
        let probe = Arc::new(FakeProbe::new(ObserverCapability::Supported));
        hub.register_backend(HostRef::Local, probe.capability());
        let sessions = SessionManager::new(SessionConfig::default());
        let (feed, queues) = Feed::new(Arc::clone(&hub));
        sessions.set_observer_feed(Arc::new(feed));
        let readers = Arc::new(Watched {
            screens: AgentScreens::new(RuleBook::built_in(), Handle::current()),
            started: Mutex::default(),
            ended: Arc::default(),
        });
        let driver = Driver::new(
            Arc::clone(&hub),
            Arc::clone(&probe) as Arc<dyn ForegroundProbe>,
            queues,
        )
        .with_screens(Arc::clone(&readers) as Arc<dyn ScreenModel>);
        tokio::spawn(driver.run());
        probe.set(ProbeRoot::new(1), ForegroundRead::NoForeground);
        let slot = sessions.reserve().unwrap().with_size(size);
        let (events, received) = mpsc::channel(64);
        let (input, input_received) = mpsc::channel(64);
        let stream = TerminalStream {
            input,
            events: received,
            terminator: Box::new(Rooted),
        };
        let session = sessions.attach_kept(slot, stream, SessionMeta::local(), None);
        wait(3000).await;
        Self {
            sessions,
            session,
            events,
            hub,
            probe,
            readers,
            _input: input_received,
        }
    }

    async fn enter(&self) {
        self.sessions
            .write(self.session, b"\r".to_vec())
            .await
            .unwrap();
    }

    /// The user types a CLI's name: `read` is what the probe then finds.
    async fn types(&self, read: ForegroundRead) {
        self.enter().await;
        self.probe.set(ProbeRoot::new(1), read);
    }

    async fn output(&self, bytes: &[u8]) {
        self.events
            .send(TerminalEvent::Output(bytes.to_vec()))
            .await
            .unwrap();
    }

    /// A part of a picture the terminal's holder paints.
    async fn paints(&self, paint: Repaint) {
        self.events
            .send(TerminalEvent::Repaint(paint))
            .await
            .unwrap();
    }

    async fn draws(&self, text: &str) {
        self.paints(Repaint::Bytes(text.as_bytes().to_vec())).await;
    }

    /// Clears the screen and draws `text`.
    async fn shows(&self, text: &str) {
        self.output(format!("\x1b[2J\x1b[H{text}").as_bytes()).await;
    }

    fn row(&self) -> Option<RunStatus> {
        self.hub
            .snapshot()
            .rows
            .first()
            .map(|row| row.status.clone())
    }

    fn activity(&self) -> Option<Activity> {
        self.row().map(|row| row.activity)
    }

    fn rule(&self) -> Option<String> {
        self.row().and_then(|row| row.rule).map(|rule| rule.rule)
    }

    fn started(&self) -> usize {
        self.readers.started.lock().unwrap().len()
    }

    fn ended(&self) -> usize {
        self.readers.ended.load(Ordering::Relaxed)
    }

    fn exit(&self) {
        self.probe
            .set(ProbeRoot::new(1), ForegroundRead::NoForeground);
        self.probe.exit(identity(PID));
    }
}

async fn wait(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

fn candidate(cli: &str) -> Candidate {
    Candidate {
        cli: CliId::new(cli).unwrap(),
        process: identity(PID),
    }
}

/// A CLI typed by hand that shows `screen` before its run is found, on the
/// alternate screen.
async fn running(cli: &str, screen: &str) -> Typed {
    let typed = Typed::open(TerminalSize::new(80, 24).unwrap()).await;
    typed.types(ForegroundRead::Candidate(candidate(cli))).await;
    typed
        .output(format!("\x1b[?2004h\x1b[?1049h\x1b[2J\x1b[H{screen}").as_bytes())
        .await;
    wait(1500).await;
    assert!(typed.row().is_some(), "the run is bound");
    typed
}

const GEMINI_WORKING: &str = "⠋ Thinking (esc to cancel, 3s)";
const GEMINI_ASKS: &str = "│ Allow execution of: ping?\r\n│ 1. Yes, allow once";

#[tokio::test(start_paused = true)]
async fn only_the_question_still_on_the_kept_gemini_screen_is_restored() {
    const KEPT: &str = "│ Allow execution of: ping?\r\n│ ● 1. Yes, allow once\r\n│   2. No (esc)\x1b[24;1HElapsed: 01";
    const PING: &str = "\x1b[2J\x1b[H│ Allow execution of: ping?\r\n│ 1. Yes, allow once";
    const DATE: &str = "\x1b[2J\x1b[H│ Allow execution of: date?\r\n│ 1. Yes, allow once";
    let outputs = [
        ("\x1b[24;1HElapsed: 02", true),
        (
            "\x1b[H\n\x1b[2K│   1. Yes, allow once\r\n│ ● 2. No (esc)",
            true,
        ),
        ("", true),
        ("\x1b[?25h", true),
        ("\x1b]2;Gemini\x07", true),
        (PING, true),
        (DATE, false),
    ];
    // The first view asks for the same picture again before the first screen read.
    let cases = outputs.map(|case| (case, false)).into_iter();
    for ((output, restored), replayed) in cases.chain(outputs.map(|case| (case, true))) {
        let typed = Typed::open(TerminalSize::new(80, 24).unwrap()).await;
        assert_eq!(
            typed.hub.snapshot().rows,
            [] as [tauminus_app::observer::Observation; 0]
        );
        typed.probe.set(
            ProbeRoot::new(1),
            ForegroundRead::Candidate(candidate("gemini-cli")),
        );
        typed.paints(Repaint::Start { fresh: true }).await;
        typed.draws(&format!("\x1b[?1049h{KEPT}")).await;
        typed.paints(Repaint::End { same: false }).await;
        if !output.is_empty() {
            typed.output(output.as_bytes()).await;
        }
        if replayed {
            typed.paints(Repaint::Start { fresh: true }).await;
            typed.draws(&format!("\x1b[?1049h{KEPT}{output}")).await;
            typed.paints(Repaint::End { same: true }).await;
        }
        wait(3000).await;
        let mark = || typed.hub.snapshot().rows[0].restored;
        assert_eq!(
            asked(&typed),
            (Activity::NeedsInput, 0, 1),
            "{output:?} {replayed}"
        );
        assert_eq!(mark(), restored.then_some((1, 0)), "{output:?} {replayed}");
        typed.shows(GEMINI_WORKING).await;
        wait(500).await;
        assert_eq!(typed.activity(), Some(Activity::Working));
        typed.shows(GEMINI_ASKS).await;
        wait(500).await;
        assert_eq!(
            asked(&typed),
            (Activity::NeedsInput, 0, 2),
            "{output:?} {replayed}"
        );
        assert_eq!(mark(), restored.then_some((1, 0)), "{output:?} {replayed}");
    }
}

#[tokio::test(start_paused = true)]
async fn another_gemini_question_under_the_same_rule_is_a_new_request() {
    let ask = |command: &str, yes: &str, no: &str, seconds: u32| {
        format!(
            "\x1b[2J\x1b[H│ Allow execution of: {command}?\r\n│ {yes} 1. Yes, allow once\r\n│ {no} 2. No (esc)\x1b[24;1HElapsed: {seconds}"
        )
    };
    let typed = Typed::open(TerminalSize::new(80, 24).unwrap()).await;
    typed
        .types(ForegroundRead::Candidate(candidate("gemini-cli")))
        .await;
    typed.shows(&format!("\x1b[?1049h{GEMINI_WORKING}")).await;
    wait(1500).await;
    for (screen, request) in [
        (ask("ping", "●", " ", 1), 1),
        (ask("ping", "●", " ", 2), 1),
        (ask("ping", " ", "●", 3), 1),
        // Half a box, then the whole one.
        (
            "\x1b[2J\x1b[H│ Allow execution of: da\r\n│ ● 1. Yes".into(),
            1,
        ),
        (ask("date", "●", " ", 4), 1),
        (ask("date", " ", "●", 5), 2),
        ("\x1b[2J".into(), 2),
        (ask("date", "●", " ", 6), 2),
        ("\x1b[2J".into(), 2),
        (ask("whoami", "●", " ", 7), 2),
    ] {
        typed.shows(&screen).await;
        wait(250).await;
        assert_eq!(
            asked(&typed),
            (Activity::NeedsInput, 0, request),
            "{screen}"
        );
    }
    wait(1000).await;
    assert_eq!(asked(&typed), (Activity::NeedsInput, 0, 3));
    wait(60_000).await;
    assert_eq!(asked(&typed), (Activity::NeedsInput, 0, 3));
}

#[tokio::test(start_paused = true)]
async fn a_changed_space_after_a_resize_is_a_new_request_live_and_restored() {
    let ask = |command: &str, yes: &str, no: &str, seconds: u32| {
        format!(
            "\x1b[2J\x1b[H│ Allow execution of: {command}?\r\n│ {yes} 1. Yes, allow once\r\n│ {no} 2. No (esc)\x1b[24;1HElapsed: {seconds}"
        )
    };
    let first = ask("printf 'a b'", "●", " ", 1);
    for restored in [false, true] {
        let typed = Typed::open(TerminalSize::new(80, 24).unwrap()).await;
        if restored {
            typed.probe.set(
                ProbeRoot::new(1),
                ForegroundRead::Candidate(candidate("gemini-cli")),
            );
            typed.paints(Repaint::Start { fresh: true }).await;
            typed.draws(&format!("\x1b[?1049h{first}")).await;
            typed.paints(Repaint::End { same: false }).await;
        } else {
            typed
                .types(ForegroundRead::Candidate(candidate("gemini-cli")))
                .await;
            typed.output(format!("\x1b[?1049h{first}").as_bytes()).await;
        }
        wait(3000).await;
        let mark = || typed.hub.snapshot().rows[0].restored;
        assert_eq!(asked(&typed), (Activity::NeedsInput, 0, 1), "{restored}");
        assert_eq!(mark(), restored.then_some((1, 0)));

        let narrow = TerminalSize::new(60, 24).unwrap();
        typed
            .events
            .send(TerminalEvent::Resized(narrow))
            .await
            .unwrap();
        for (screen, request) in [
            ("\x1b[?25h".into(), 1),
            (ask("printf 'a b'", "●", " ", 2), 1),
            (ask("printf 'a b'", " ", "●", 3), 1),
        ] {
            typed.output(screen.as_bytes()).await;
            wait(1000).await;
            assert_eq!(
                asked(&typed),
                (Activity::NeedsInput, 0, request),
                "{restored} {screen}"
            );
            assert_eq!(mark(), restored.then_some((1, 0)), "{restored} {screen}");
        }

        let narrower = TerminalSize::new(50, 24).unwrap();
        typed
            .events
            .send(TerminalEvent::Resized(narrower))
            .await
            .unwrap();
        typed
            .output(ask("printf 'ab'", "●", " ", 4).as_bytes())
            .await;
        wait(6200).await;
        assert_eq!(asked(&typed), (Activity::NeedsInput, 0, 2), "{restored}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_question_after_a_silence_is_one_request() {
    let ask = |command: &str| {
        format!(
            "\x1b[2J\x1b[H│ Allow execution of: {command}?\r\n│ ● 1. Yes, allow once\r\n│   2. No"
        )
    };
    let typed = Typed::open(TerminalSize::new(80, 24).unwrap()).await;
    typed
        .types(ForegroundRead::Candidate(candidate("gemini-cli")))
        .await;
    typed.shows(&format!("\x1b[?1049h{GEMINI_WORKING}")).await;
    wait(1500).await;
    typed.shows(&ask("ping")).await;
    wait(1000).await;
    assert_eq!(asked(&typed), (Activity::NeedsInput, 0, 1));
    typed.shows("\x1b[2J\x1b[HReady").await;
    wait(5000).await;
    assert_eq!(typed.activity(), Some(Activity::Idle));
    typed.shows(&ask("date")).await;
    wait(1000).await;
    assert_eq!(asked(&typed).2, 2);
}

/// Gemini CLI 0.74.1 at 60 columns, with a truncated folder name.
const GEMINI_TRUST: &str = "ℹ Skipping project agents due to untrusted folder. To
  enable, ensure that the project root is trusted.

 ╭────────────────────────────────────────────────────────╮
 │                                                        │
 │ Do you trust the files in this folder?                 │
 │                                                        │
 │ Trusting a folder allows Gemini CLI to load its local  │
 │ configurations, including custom commands, hooks, MCP  │
 │ servers, agent skills, and settings. These             │
 │ configurations could execute code on your behalf or    │
 │ change the behavior of the CLI.                        │
 │                                                        │
 │                                                        │
 │   1. Trust folder (long-folder-0123456789-abcdefghijk… │
 │ ● 2. Trust parent folder (home)                        │
 │   3. Don't trust                                       │
 │                                                        │
 ╰────────────────────────────────────────────────────────╯";

#[tokio::test(start_paused = true)]
async fn gemini_folder_trust_needs_a_live_choice_and_survives_silence() {
    let dialog = GEMINI_TRUST.replace('\n', "\r\n");
    let typed = Typed::open(TerminalSize::new(60, 37).unwrap()).await;
    typed
        .types(ForegroundRead::Candidate(candidate("gemini-cli")))
        .await;
    typed.shows(&format!("\x1b[?1049h{dialog}")).await;
    wait(5000).await;
    assert_eq!(typed.activity(), Some(Activity::NeedsInput));
    assert_eq!(typed.rule().as_deref(), Some("folder_trust"));

    let first = asked(&typed);
    let unselected = dialog.replace('●', " ");
    for option in [1, 3] {
        let moved = unselected.replace(&format!("  {option}."), &format!("● {option}."));
        typed.shows(&moved).await;
        wait(500).await;
        assert_eq!(asked(&typed), first);
    }

    let (_, boxed) = dialog.split_once("\r\n\r\n").unwrap();
    typed
        .shows(&format!(
            "4. Be specific for the best results\r\n\r\n{boxed}"
        ))
        .await;
    wait(5000).await;
    assert_eq!(asked(&typed), first);

    typed.enter().await;
    typed
        .output(b"\r\nGemini CLI is restarting to apply the trust changes...\r\n")
        .await;
    wait(13_000).await;
    assert_eq!(typed.activity(), Some(Activity::Starting));
    typed.shows("Type your message").await;
    wait(2000).await;
    assert_eq!(typed.activity(), Some(Activity::Starting));
    wait(2000).await;
    let ready = typed.row().unwrap();
    assert_eq!((ready.activity, ready.result), (Activity::Idle, None));
    for quote in [
        unselected,
        format!("✦ The dialog reads:\r\n{boxed}"),
        format!("{dialog}\r\n> Type your message"),
    ] {
        typed.shows(&quote).await;
        wait(500).await;
        assert_eq!(typed.activity(), Some(Activity::Idle));
    }
}

#[tokio::test(start_paused = true)]
async fn gemini_folder_trust_in_a_short_pane_keeps_the_choices_but_hides_the_title() {
    let cropped = " │ Trusting a folder allows Gemini CLI to load its local  │
 │ configurations, including custom commands, hooks, MCP  │
 │ servers, agent skills, and settings. These             │
 │ ... last 3 lines hidden (Ctrl+O to show) ...           │
 │                                                        │
 │   1. Trust folder (long-folder-0123456789-abcdefghijk… │
 │   2. Trust parent folder (home)                        │
 │ ● 3. Don't trust                                       │
 │                                                        │
 ╰────────────────────────────────────────────────────────╯
   Press Ctrl+O to show more lines";
    let typed = Typed::open(TerminalSize::new(60, 14).unwrap()).await;
    typed
        .types(ForegroundRead::Candidate(candidate("gemini-cli")))
        .await;
    typed
        .shows(&format!("\x1b[?1049h{}", cropped.replace('\n', "\r\n")))
        .await;
    wait(5000).await;
    assert_eq!(typed.activity(), Some(Activity::NeedsInput));
    assert_eq!(typed.rule().as_deref(), Some("folder_trust"));
    typed.shows("Type your message").await;
    wait(5000).await;
    typed
        .shows(&format!("✦ Example:\r\n{}", cropped.replace('\n', "\r\n")))
        .await;
    wait(500).await;
    assert_eq!(typed.activity(), Some(Activity::Idle));
}

#[tokio::test(start_paused = true)]
async fn gemini_folder_trust_in_a_narrow_pane_wraps_the_title() {
    let dialog = " \
4. Be specific for the best results

ℹ Skipping project agents due to
  untrusted folder. To enable, ensure
  that the project root is trusted.

 ╭────────────────────────────────────╮
 │                                    │
 │ Do you trust the files in this     │
 │ folder?                            │
 │                                    │
 │ Trusting a folder allows Gemini    │
 │ CLI to load its local              │
 │ configurations.                    │
 │                                    │
 │ ● 1. Trust folder (g45)            │
 │   2. Trust parent folder (opw)     │
 │   3. Don't trust                   │
 │                                    │
 ╰────────────────────────────────────╯";
    let typed = Typed::open(TerminalSize::new(40, 37).unwrap()).await;
    typed
        .types(ForegroundRead::Candidate(candidate("gemini-cli")))
        .await;
    typed
        .shows(&format!("\x1b[?1049h{}", dialog.replace('\n', "\r\n")))
        .await;
    wait(5000).await;
    assert_eq!(typed.activity(), Some(Activity::NeedsInput));
    assert_eq!(typed.rule().as_deref(), Some("folder_trust"));
}

#[test]
fn gemini_folder_trust_blocks_both_sends_during_a_working_report() {
    let agent = "gemini-cli";
    let rules = RuleBook::built_in()
        .rules_for(&HostRef::Local, agent)
        .unwrap();
    let mut pane = PaneScreen::new(
        TerminalSize::new(60, 37).unwrap(),
        agent,
        Arc::new(Sequence::new(1)),
    );
    let mut out = Vec::new();
    let reports = reports_of(agent);
    read(
        &mut pane,
        &reports,
        GEMINI_TRUST.replace('\n', "\r\n").as_bytes(),
        HostTime(1),
        &mut out,
    );
    out.extend(pane.evaluate(tokio::time::Instant::now(), HostTime(1), Some(&rules)));
    let state = applied(AgentState::launched(HostTime(0)), &out);
    assert_eq!(state.activity(), Activity::NeedsInput);
    out.clear();
    read(
        &mut pane,
        &reports,
        b"\x1b]7501;state=working:app=gemini-cli\x1b\\",
        HostTime(2),
        &mut out,
    );
    let state = applied(state, &out);
    assert_eq!(state.osc_report(), Some(StatusState::Working));
    assert_eq!(check(&state), Err(Refusal::NeedsInput));
    assert_eq!(check_user_send(&state), Err(Refusal::NeedsInput));

    out.clear();
    read(
        &mut pane,
        &reports,
        b"\r\nGemini CLI is restarting to apply the trust changes...\r\n",
        HostTime(3),
        &mut out,
    );
    out.extend(pane.evaluate(tokio::time::Instant::now(), HostTime(3), Some(&rules)));
    let restarting = applied(state, &out);
    assert_eq!(check_user_send(&restarting), Err(Refusal::Starting));
    assert_eq!(check(&restarting), Err(Refusal::Starting));

    out.clear();
    read(
        &mut pane,
        &reports,
        b"\x1b[2J\x1b[HThinking (esc to cancel, 3s)",
        HostTime(4),
        &mut out,
    );
    out.extend(pane.evaluate(tokio::time::Instant::now(), HostTime(4), Some(&rules)));
    let running = applied(restarting, &out);
    assert_eq!(check_user_send(&running), Ok(()));
    assert_eq!(check(&running), Err(Refusal::Advisory));
}

#[tokio::test(start_paused = true)]
async fn gemini_waits_for_a_selection_but_not_a_quoted_answer() {
    for cols in [80, 60] {
        let typed = Typed::open(TerminalSize::new(cols, 24).unwrap()).await;
        typed
            .types(ForegroundRead::Candidate(candidate("gemini-cli")))
            .await;
        typed.shows(&format!("\x1b[?1049h{GEMINI_WORKING}")).await;
        wait(1500).await;
        assert_eq!(typed.activity(), Some(Activity::Working));
        typed
            .shows("esc to interrupt\r\nDo you want to proceed?\r\n1. Yes 2. No")
            .await;
        wait(200).await;
        assert_eq!(typed.activity(), Some(Activity::Working), "{cols}");
        typed.output(b"\r\n\r\n> Type your message").await;
        wait(200).await;
        assert_eq!(typed.activity(), Some(Activity::Working), "{cols}");
        wait(4800).await;
        assert_eq!(typed.activity(), Some(Activity::Idle), "{cols}");
        assert_eq!(typed.rule().as_deref(), Some(NO_MATCH));

        typed.enter().await;
        typed.shows(GEMINI_WORKING).await;
        wait(200).await;
        assert_eq!(typed.activity(), Some(Activity::Working));
        typed
            .shows("│ Do you want to proceed?\r\n│ ❯ 1. Yes, allow once\r\n│   2. No")
            .await;
        wait(200).await;
        assert_eq!(typed.activity(), Some(Activity::NeedsInput), "{cols}");
        wait(60_000).await;
        assert_eq!(typed.activity(), Some(Activity::NeedsInput), "{cols}");
        typed.enter().await;
        typed.shows(GEMINI_WORKING).await;
        wait(200).await;
        assert_eq!(typed.activity(), Some(Activity::Working));
    }
}

/// Two commands in a shell without OSC 133. Kiro has no matching screen text.
async fn kiro_after_progress(own: &str) -> Typed {
    let typed = Typed::open(TerminalSize::new(80, 24).unwrap()).await;
    typed.enter().await;
    typed.output(b"\x1b]2;/ kiro: old\x07\x1b]9;4;3;\x07").await;
    wait(3000).await;
    typed
        .types(ForegroundRead::Candidate(candidate("kiro-cli")))
        .await;
    typed.shows(&format!("\x1b[?1049h{own}")).await;
    wait(50).await;
    typed.output(b"Ready").await;
    wait(1500).await;
    assert_eq!(typed.started(), 1);
    typed
}

#[tokio::test(start_paused = true)]
async fn kiro_does_not_inherit_an_earlier_commands_title_or_progress() {
    let typed = kiro_after_progress("").await;
    assert_eq!(typed.activity(), Some(Activity::Unknown));
    wait(3000).await;
    assert_eq!(typed.activity(), Some(Activity::Idle));
    assert_eq!(typed.rule().as_deref(), Some(NO_MATCH));
}

#[tokio::test(start_paused = true)]
async fn kiros_own_progress_survives_the_submission() {
    let typed = kiro_after_progress("\x1b]9;4;3;\x07").await;
    wait(3000).await;
    assert_eq!(typed.activity(), Some(Activity::Working));
    assert_eq!(typed.rule().as_deref(), Some("osc_progress_working"));
}

#[tokio::test(start_paused = true)]
async fn a_cli_typed_by_hand_is_read_from_the_screen_it_already_shows() {
    let typed = running("gemini-cli", GEMINI_WORKING).await;
    // Nothing was written since the run was found.
    assert_eq!(typed.activity(), Some(Activity::Working));
    let row = typed.row().unwrap();
    assert_eq!(row.source, Some(Source::Screen));
    let rule = row.rule.unwrap();
    assert_eq!(rule.rule, "esc_cancel_working");
    assert_eq!(rule.version, "2027.01.01.1");
    assert_eq!(typed.started(), 1);
    typed.shows(GEMINI_ASKS).await;
    wait(200).await;
    assert_eq!(typed.activity(), Some(Activity::NeedsInput));
    wait(60_000).await;
    assert_eq!(typed.activity(), Some(Activity::NeedsInput));
    typed.exit();
    wait(1000).await;
    assert_eq!(typed.row(), None);
    assert_eq!(typed.ended(), 1, "the reader goes with the run");
    wait(5000).await;
    assert_eq!((typed.row(), typed.started()), (None, 1));
}

#[tokio::test(start_paused = true)]
async fn three_seconds_of_silence_end_a_turn_unconfirmed() {
    // At its prompt before any turn: Idle, with no result.
    let typed = running("gemini-cli", "Type your message").await;
    wait(3000).await;
    let row = typed.row().unwrap();
    assert_eq!((row.activity, row.result), (Activity::Idle, None));
    assert_eq!(typed.rule().as_deref(), Some(NO_MATCH));
    typed.shows(GEMINI_WORKING).await;
    wait(200).await;
    assert_eq!(typed.activity(), Some(Activity::Working));
    typed.shows("The answer.").await;
    wait(2900).await;
    assert_eq!(typed.activity(), Some(Activity::Working));
    wait(300).await;
    let row = typed.row().unwrap();
    assert_eq!(
        (row.activity, row.result),
        (Activity::Idle, Some(TurnResult::Unconfirmed))
    );
}

#[tokio::test(start_paused = true)]
async fn the_screen_is_not_read_while_the_cli_reports_itself() {
    let typed = running("gemini-cli", GEMINI_ASKS).await;
    assert_eq!(typed.activity(), Some(Activity::NeedsInput));
    // The prompt the screen showed does not outlive the first report.
    typed
        .output(b"\x1b]7501;app=gemini-cli:state=working\x07")
        .await;
    wait(100).await;
    assert_eq!(typed.activity(), Some(Activity::Working));
    assert_eq!(typed.ended(), 1);
    typed.shows(GEMINI_ASKS).await;
    wait(5000).await;
    assert_eq!(typed.activity(), Some(Activity::Working));
    assert_eq!(typed.row().unwrap().source, Some(Source::Osc7501));
    assert_eq!(typed.started(), 1);
    // The report withdrawn, the screen speaks again.
    typed
        .output(b"\x1b]7501;app=gemini-cli:state=clear\x07")
        .await;
    wait(1500).await;
    assert_eq!(typed.started(), 2);
    assert_eq!(typed.activity(), Some(Activity::NeedsInput));
    assert_eq!(typed.row().unwrap().source, Some(Source::Screen));
}

#[tokio::test(start_paused = true)]
async fn a_headless_candidate_without_interactive_evidence_has_no_reader() {
    let typed = Typed::open(TerminalSize::new(80, 24).unwrap()).await;
    let cli = candidate("gemini-cli");
    typed.types(ForegroundRead::Candidate(cli.clone())).await;
    typed.shows(GEMINI_ASKS).await;
    wait(5000).await;
    let snapshot = typed.hub.snapshot();
    assert_eq!(snapshot.badges.len(), 1);
    assert_eq!(snapshot.badges[0].cli, cli.cli);
    assert_eq!(snapshot.rows, []);
    assert_eq!(typed.started(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_one_shot_run_that_prints_a_permission_dialog_makes_no_row() {
    let typed = Typed::open(TerminalSize::new(80, 24).unwrap()).await;
    // The fake counts a process as alive only once it was read as a
    // candidate; without this a run bound by mistake would be refused.
    for read in [
        ForegroundRead::Candidate(candidate("claude-code")),
        ForegroundRead::NoForeground,
    ] {
        typed.probe.set(ProbeRoot::new(1), read);
    }
    typed
        .types(ForegroundRead::OneShot(candidate("claude-code")))
        .await;
    typed
        .output(
            "\x1b[?2004h Do you want to proceed?\r\n ❯ 1. Yes\r\n   2. No\r\n Esc to cancel"
                .as_bytes(),
        )
        .await;
    for _ in 0..10 {
        wait(500).await;
        assert_eq!(typed.row(), None);
    }
    assert_eq!(typed.started(), 0);
}

/// The CLI is stopped and the shell is back at its prompt. What runs next is
/// not the CLI, also before a read says so: it changes nothing until `fg`.
#[tokio::test(start_paused = true)]
async fn what_runs_after_a_stopped_cli_changes_nothing() {
    let typed = running("gemini-cli", GEMINI_WORKING).await;
    let before = typed.row().unwrap();
    assert_eq!(before.activity, Activity::Working);
    let stopped = ForegroundRead::Unavailable(Unavailable::Suspended);
    typed.probe.set(ProbeRoot::new(1), stopped.clone());
    typed.output(b"\x1b]133;D;148\x07").await;
    wait(20).await;
    let one_shot = ForegroundRead::OneShot(candidate("gemini-cli"));
    for read in [one_shot, ForegroundRead::OtherProcess] {
        typed.probe.set(ProbeRoot::new(1), read);
        typed.enter().await;
        typed.shows(GEMINI_ASKS).await;
        for _ in 0..30 {
            wait(100).await;
            let row = typed.row().unwrap();
            assert_eq!(
                (row.activity, row.result, row.rule.as_ref()),
                (Activity::Working, None, before.rule.as_ref())
            );
        }
        assert!(typed.row().unwrap().stale);
        typed.output(b"\x1b]133;D;0\x07").await;
        typed.probe.set(ProbeRoot::new(1), stopped.clone());
        wait(3000).await;
    }
    // `fg` brings the run back, and its screen is read again.
    typed
        .types(ForegroundRead::Candidate(candidate("gemini-cli")))
        .await;
    typed.shows(GEMINI_ASKS).await;
    wait(3000).await;
    let row = typed.row().unwrap();
    assert_eq!((row.stale, row.activity), (false, Activity::NeedsInput));
}

/// A mark the program wrote itself: a read finds it still in front, and the
/// three seconds of silence still count from the last match.
#[tokio::test(start_paused = true)]
async fn a_shell_mark_from_the_cli_itself_does_not_move_the_silence_deadline() {
    let typed = running("gemini-cli", GEMINI_WORKING).await;
    typed.shows("The answer.").await;
    // The three seconds run out before the read at 150 ms answers.
    wait(2900).await;
    typed.output(b"\x1b]133;D;0\x07").await;
    wait(50).await;
    assert_eq!(typed.activity(), Some(Activity::Working));
    wait(300).await;
    let row = typed.row().unwrap();
    assert_eq!(
        (row.stale, row.activity, row.result),
        (false, Activity::Idle, Some(TurnResult::Unconfirmed))
    );
}

/// A `clear` with no report to release says nothing: the reader and its
/// three seconds of silence stay.
#[tokio::test(start_paused = true)]
async fn a_release_of_nothing_does_not_move_the_silence_deadline() {
    const BARE: &str = "\x1b]7501;state=clear\x07";
    const NAMED: &str = "\x1b]7501;app=gemini-cli:state=clear\x07";
    const REPORT: &str = "\x1b]7501;app=gemini-cli:state=working\x07";
    for (released, clear) in [(false, BARE), (true, BARE), (true, NAMED)] {
        let typed = running("gemini-cli", GEMINI_WORKING).await;
        if released {
            typed.output(format!("{REPORT}{NAMED}").as_bytes()).await;
            wait(1500).await;
        }
        assert_eq!(typed.activity(), Some(Activity::Working));
        assert_eq!(typed.row().unwrap().source, Some(Source::Screen));
        let (started, serial) = (typed.started(), typed.row().unwrap().result_serial);
        typed.shows("The answer.").await;
        wait(2800).await;
        typed.output(clear.as_bytes()).await;
        wait(400).await;
        let row = typed.row().unwrap();
        assert_eq!(
            (row.activity, row.result, row.result_serial),
            (Activity::Idle, Some(TurnResult::Unconfirmed), serial + 1),
            "{released} {clear:?}"
        );
        assert_eq!(typed.started(), started, "{released} {clear:?}");
    }
}

/// A terminal's holder draws the screen anew for longer than the silence had
/// left. Nothing is decided on the old screen or on half a picture.
#[tokio::test(start_paused = true)]
async fn nothing_is_decided_while_the_screen_is_drawn_anew() {
    for fresh in [false, true] {
        let typed = running("gemini-cli", GEMINI_WORKING).await;
        typed.shows("The answer.").await;
        wait(2800).await;
        typed.paints(Repaint::Start { fresh }).await;
        typed.draws("\x1b[?1049h\x1b[2J\x1b[HThe answer.").await;
        wait(600).await;
        assert_eq!(typed.row().unwrap().result_serial, 0, "{fresh}");
        typed.draws(&format!("\r\n{GEMINI_ASKS}")).await;
        typed.paints(Repaint::End { same: false }).await;
        for _ in 0..50 {
            wait(100).await;
            assert_eq!(typed.row().unwrap().result_serial, 0, "{fresh}");
        }
        assert_eq!(typed.activity(), Some(Activity::NeedsInput), "{fresh}");
    }
}

/// A run found in the middle of a picture is read once the picture is whole.
#[tokio::test(start_paused = true)]
async fn a_reader_asked_for_during_a_picture_waits_for_its_end() {
    let typed = Typed::open(TerminalSize::new(80, 24).unwrap()).await;
    typed
        .types(ForegroundRead::Candidate(candidate("gemini-cli")))
        .await;
    typed.output(b"\x1b[?2004h\x1b[?1049h").await;
    typed.paints(Repaint::Start { fresh: false }).await;
    typed
        .draws(&format!("\x1b[?1049h\x1b[2J\x1b[H{GEMINI_WORKING}"))
        .await;
    wait(1500).await;
    assert_eq!(typed.activity(), Some(Activity::Unknown));
    assert_eq!(typed.started(), 0);
    typed.draws(&format!("\x1b[2J\x1b[H{GEMINI_ASKS}")).await;
    typed.paints(Repaint::End { same: false }).await;
    wait(500).await;
    assert_eq!(typed.activity(), Some(Activity::NeedsInput));
    assert_eq!(typed.started(), 1);
}

/// The same picture again is no new screen: the reader stays, and its three
/// seconds of silence still count from the last match.
#[tokio::test(start_paused = true)]
async fn an_unchanged_picture_does_not_move_the_silence_deadline() {
    let typed = running("gemini-cli", GEMINI_WORKING).await;
    typed.shows("The answer.").await;
    wait(2000).await;
    typed.paints(Repaint::Start { fresh: true }).await;
    typed.draws("\x1b[?1049h\x1b[2J\x1b[HThe answer.").await;
    typed.paints(Repaint::End { same: true }).await;
    wait(900).await;
    assert_eq!(typed.activity(), Some(Activity::Working));
    wait(300).await;
    let row = typed.row().unwrap();
    assert_eq!(
        (row.activity, row.result),
        (Activity::Idle, Some(TurnResult::Unconfirmed))
    );
    assert_eq!(typed.started(), 1);
}

/// The activity, the result serial and the request count of the row.
fn asked(typed: &Typed) -> (Activity, u64, u64) {
    let row = typed.hub.snapshot().rows[0].clone();
    (row.status.activity, row.status.result_serial, row.request)
}

/// A question the screen shows is one request, also once its holder painted
/// it again and another reader read it; the same question asked again after
/// an answer is a new one.
#[tokio::test(start_paused = true)]
async fn a_question_read_from_the_screen_is_one_request() {
    for same in [true, false] {
        let typed = running("gemini-cli", GEMINI_WORKING).await;
        typed.shows(GEMINI_ASKS).await;
        wait(300).await;
        assert_eq!(asked(&typed), (Activity::NeedsInput, 0, 1), "{same}");
        typed.paints(Repaint::Start { fresh: true }).await;
        typed
            .draws(&format!("\x1b[?1049h\x1b[2J\x1b[H{GEMINI_ASKS}"))
            .await;
        wait(600).await;
        typed.paints(Repaint::End { same }).await;
        for step in 0..50 {
            wait(100).await;
            assert_eq!(asked(&typed), (Activity::NeedsInput, 0, 1), "{same} {step}");
        }
        assert_eq!(typed.started(), if same { 1 } else { 2 });
        typed.enter().await;
        typed.shows(GEMINI_WORKING).await;
        wait(30).await;
        typed.shows(GEMINI_ASKS).await;
        wait(500).await;
        assert_eq!(asked(&typed), (Activity::NeedsInput, 0, 2), "{same}");
    }
}

/// A stopped CLI and a shell back at its prompt, marked by a primary `A`
/// alone: a dialog printed 20 ms later, by a background job with no Enter or
/// by a one-shot run of another process, changes nothing.
#[tokio::test(start_paused = true)]
async fn a_dialog_printed_after_a_stopped_cli_changes_nothing() {
    let one_shot = ForegroundRead::OneShot(Candidate {
        cli: CliId::new("gemini-cli").unwrap(),
        process: identity(PID + 1),
    });
    for enter in [false, true] {
        let typed = running("gemini-cli", GEMINI_WORKING).await;
        let before = typed.row().unwrap();
        assert_eq!(before.activity, Activity::Working);
        typed.probe.set(
            ProbeRoot::new(1),
            ForegroundRead::Unavailable(Unavailable::Suspended),
        );
        typed.output(b"\x1b[?1049l\x1b]133;A\x07$ ").await;
        if enter {
            wait(500).await;
            typed.probe.set(ProbeRoot::new(1), one_shot.clone());
            typed.enter().await;
            typed.output(b"\x1b]133;C\x07").await;
        }
        wait(20).await;
        typed.output(GEMINI_ASKS.as_bytes()).await;
        for step in 0..50 {
            wait(100).await;
            let row = typed.row().unwrap();
            assert_eq!(
                (row.activity, row.result, row.rule.as_ref()),
                (Activity::Working, None, before.rule.as_ref()),
                "{enter} {step}"
            );
        }
    }
}

async fn suspend_without_marks() -> Typed {
    let typed = running("gemini-cli", GEMINI_WORKING).await;
    assert_eq!(typed.activity(), Some(Activity::Working));
    typed
        .sessions
        .write(typed.session, vec![0x1a])
        .await
        .unwrap();
    typed.probe.set(
        ProbeRoot::new(1),
        ForegroundRead::Unavailable(Unavailable::Suspended),
    );
    typed
        .output(b"\x1b[?1049l\x1b[?2004l\r\n[1]+  Stopped  gemini\r\n$ ")
        .await;
    typed
}

async fn resume_gemini(typed: &Typed) {
    typed
        .types(ForegroundRead::Candidate(candidate("gemini-cli")))
        .await;
    typed.shows(GEMINI_ASKS).await;
    wait(3000).await;
    let row = typed.row().unwrap();
    assert_eq!((row.stale, row.activity), (false, Activity::NeedsInput));
    assert_eq!(row.result_serial, 0);
}

#[tokio::test(start_paused = true)]
async fn ctrl_z_without_marks_blocks_a_dialog_before_the_first_read() {
    let claude = ForegroundRead::OneShot(Candidate {
        cli: CliId::new("claude-code").unwrap(),
        process: identity(PID + 1),
    });
    for read in [claude, ForegroundRead::OtherProcess] {
        let typed = suspend_without_marks().await;
        wait(20).await;
        typed.types(read).await;
        typed.shows(GEMINI_ASKS).await;
        for _ in 0..100 {
            wait(70).await;
            let row = typed.row().unwrap();
            assert_eq!((row.activity, row.result_serial), (Activity::Working, 0));
        }
        resume_gemini(&typed).await;
    }
}

#[tokio::test(start_paused = true)]
async fn ctrl_z_without_marks_cannot_finish_a_turn_at_the_shell() {
    let typed = suspend_without_marks().await;
    wait(3300).await;
    let row = typed.row().unwrap();
    assert_eq!((row.activity, row.result_serial), (Activity::Working, 0));
    resume_gemini(&typed).await;
}

/// The same in a shell that sends no marks: once a read found the job
/// stopped at the prompt, a dialog the next command prints changes nothing.
#[tokio::test(start_paused = true)]
async fn a_dialog_printed_after_a_stopped_cli_changes_nothing_without_marks() {
    let typed = running("gemini-cli", GEMINI_WORKING).await;
    let before = typed.row().unwrap();
    let stopped = ForegroundRead::Unavailable(Unavailable::Suspended);
    typed.probe.set(ProbeRoot::new(1), stopped);
    typed
        .output(b"\x1b[?1049l\x1b[?2004l\r\n[1]+  Stopped  gemini\r\n$ ")
        .await;
    wait(500).await;
    // `true`, read once it ended.
    typed.enter().await;
    wait(500).await;
    let one_shot = ForegroundRead::OneShot(Candidate {
        cli: CliId::new("gemini-cli").unwrap(),
        process: identity(PID + 1),
    });
    typed.probe.set(ProbeRoot::new(1), one_shot);
    typed.enter().await;
    wait(20).await;
    typed.output(GEMINI_ASKS.as_bytes()).await;
    for step in 0..50 {
        wait(100).await;
        let row = typed.row().unwrap();
        assert_eq!(
            (row.activity, row.result, row.rule.as_ref()),
            (Activity::Working, None, before.rule.as_ref()),
            "{step}"
        );
    }
    // `fg` brings it back.
    typed
        .types(ForegroundRead::Candidate(candidate("gemini-cli")))
        .await;
    typed.shows(GEMINI_ASKS).await;
    wait(3000).await;
    let row = typed.row().unwrap();
    assert_eq!((row.stale, row.activity), (false, Activity::NeedsInput));
}

/// Output still queued when a picture ends is drawn before the silence it
/// came in counts: a match in it keeps the turn going.
#[tokio::test(start_paused = true)]
async fn output_queued_at_the_end_of_a_picture_is_read_before_the_silence() {
    for split in [false, true] {
        let typed = running("gemini-cli", GEMINI_WORKING).await;
        typed.shows("The answer.").await;
        wait(2000).await;
        typed.paints(Repaint::Start { fresh: true }).await;
        typed.draws("\x1b[?1049h\x1b[2J\x1b[HThe answer.").await;
        wait(1500).await;
        assert_eq!(typed.row().unwrap().result_serial, 0, "{split}");
        // No timer from here to the end: the pump takes it all in one turn.
        typed.output(b"\x1b[2J\x1b[H").await;
        if split {
            let size = TerminalSize::new(80, 24).unwrap();
            typed
                .events
                .send(TerminalEvent::Resized(size))
                .await
                .unwrap();
        }
        typed.output(GEMINI_WORKING.as_bytes()).await;
        typed.paints(Repaint::End { same: true }).await;
        for step in 0..50 {
            wait(100).await;
            let row = typed.row().unwrap();
            assert_eq!(
                (row.activity, row.result, row.result_serial),
                (Activity::Working, None, 0),
                "{split} {step}"
            );
        }
    }
}

/// Turning a CLI's rules off in the middle of a turn ends no turn.
#[tokio::test(start_paused = true)]
async fn rules_turned_off_during_a_turn_leave_no_result() {
    let typed = running("gemini-cli", GEMINI_WORKING).await;
    assert_eq!(typed.activity(), Some(Activity::Working));
    typed
        .readers
        .screens
        .set_override(HostRef::Local, "gemini-cli", "")
        .unwrap();
    wait(5000).await;
    let row = typed.row().unwrap();
    assert_eq!(
        (row.activity, row.result, row.result_serial),
        (Activity::Unknown, None, 0)
    );
}

#[tokio::test(start_paused = true)]
async fn a_checkpoint_larger_than_the_queue_reaches_the_reader() {
    let size = TerminalSize::new(600, 500).unwrap();
    let typed = Typed::open(size).await;
    typed
        .types(ForegroundRead::Candidate(candidate("gemini-cli")))
        .await;
    let row: String = "0123456789".chars().cycle().take(599).collect();
    let mut screen = String::from("\x1b[?2004h\x1b[?1049h\x1b[2J\x1b[H");
    for _ in 0..480 {
        screen.push_str(&row);
        screen.push_str("\r\n");
    }
    screen.push_str(GEMINI_WORKING);
    for part in screen.as_bytes().chunks(16 * 1024) {
        typed.output(part).await;
    }
    wait(2000).await;
    assert_eq!(typed.activity(), Some(Activity::Working));
    let started = typed.readers.started.lock().unwrap().clone();
    assert_eq!(started.len(), 1, "no gap made it start over");
    assert!(started[0] > QUEUE_BYTES, "{started:?}");
}

/// The recordings of real sessions, with what the status was from which
/// second on.
const TRUTH: &str = include_str!("fixtures/recordings/truth.json");

const RECORDINGS: [(&str, &str, &str); 7] = [
    (
        "claude-code",
        "claude-silent",
        include_str!("fixtures/recordings/claude-silent.jsonl"),
    ),
    (
        "claude-code",
        "claude-answer",
        include_str!("fixtures/recordings/claude-answer.jsonl"),
    ),
    (
        "claude-code",
        "claude-narrow",
        include_str!("fixtures/recordings/claude-narrow.jsonl"),
    ),
    (
        "codex",
        "codex-answer",
        include_str!("fixtures/recordings/codex-answer.jsonl"),
    ),
    (
        "opencode",
        "opencode-silent",
        include_str!("fixtures/recordings/opencode-silent.jsonl"),
    ),
    (
        "opencode",
        "opencode-answer",
        include_str!("fixtures/recordings/opencode-answer.jsonl"),
    ),
    (
        "opencode",
        "opencode-narrow",
        include_str!("fixtures/recordings/opencode-narrow.jsonl"),
    ),
];

/// `chunks` without their OSC 7501 sequences, however they were split.
fn without_reports(chunks: &[String]) -> Vec<Vec<u8>> {
    let all: Vec<u8> = chunks.concat().into_bytes();
    let mut cut = vec![false; all.len()];
    let mut at = 0;
    while at < all.len() {
        if all[at..].starts_with(b"\x1b]7501;") {
            let body = &all[at..];
            let end = (0..body.len())
                .find_map(|i| match body[i] {
                    0x07 => Some(i + 1),
                    0x1b if body.get(i + 1) == Some(&b'\\') => Some(i + 2),
                    _ => None,
                })
                .unwrap();
            cut[at..at + end].fill(true);
            at += end;
        } else {
            at += 1;
        }
    }
    let mut start = 0;
    chunks
        .iter()
        .map(|chunk| {
            let range = start..start + chunk.len();
            start = range.end;
            range.filter(|&i| !cut[i]).map(|i| all[i]).collect()
        })
        .collect()
}

/// The row over time, `None` while there is none, over one recording typed
/// into a terminal of its size.
async fn replay(cli: &str, recording: &str, size: TerminalSize) -> Vec<(f64, Option<Activity>)> {
    let typed = Typed::open(size).await;
    let mut lines = recording.lines();
    let meta: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
    let (times, texts): (Vec<f64>, Vec<String>) = lines
        .map(|line| serde_json::from_str::<(f64, String)>(line).unwrap())
        .unzip();
    let mut events: Vec<(f64, Option<Vec<u8>>, &str)> = times
        .into_iter()
        .zip(without_reports(&texts))
        .map(|(at, bytes)| (at, Some(bytes), ""))
        .collect();
    for mark in meta["meta"]["marks"].as_array().unwrap() {
        let name = mark[1].as_str().unwrap();
        events.push((mark[0].as_f64().unwrap(), None, name));
    }
    events.sort_by(|a, b| a.0.total_cmp(&b.0));

    let mut changes = typed.hub.subscribe();
    let start = tokio::time::Instant::now();
    let timeline = Arc::<Mutex<Vec<(f64, Option<Activity>)>>>::default();
    let seen = Arc::clone(&timeline);
    let listener = tokio::spawn(async move {
        while let Some(item) = changes.next().await {
            let StreamItem::Change(change) = item else {
                panic!("the replay fell behind");
            };
            let at = start.elapsed().as_secs_f64();
            match change.kind {
                ChangeKind::Upsert(row) => {
                    seen.lock().unwrap().push((at, Some(row.status.activity)));
                }
                ChangeKind::Removed(_) => seen.lock().unwrap().push((at, None)),
                ChangeKind::Badge { .. } => {}
            }
        }
    });
    typed.types(ForegroundRead::Candidate(candidate(cli))).await;
    for (at, bytes, mark) in events {
        tokio::time::sleep_until(start + Duration::from_secs_f64(at)).await;
        if let Some(bytes) = bytes {
            typed.output(&bytes).await;
        } else if ["submit", "approve", "deny", "trust-answered"]
            .iter()
            .any(|entered| mark.ends_with(entered))
        {
            typed.enter().await;
        } else if mark == "exit" {
            typed.exit();
        }
    }
    wait(5000).await;
    listener.abort();
    if let Err(error) = listener.await {
        assert!(error.is_cancelled(), "{error}");
    }
    let timeline = timeline.lock().unwrap();
    timeline.clone()
}

#[tokio::test(start_paused = true)]
#[expect(clippy::print_stderr, reason = "a measure to read")]
async fn the_seven_recordings_without_reports_follow_the_truth() {
    let truth: serde_json::Value = serde_json::from_str(TRUTH).unwrap();
    let mut failed = Vec::new();
    for (cli, name, recording) in RECORDINGS {
        let size = TerminalSize::new(
            truth[name]["cols"].as_u64().unwrap().try_into().unwrap(),
            truth[name]["rows"].as_u64().unwrap().try_into().unwrap(),
        )
        .unwrap();
        let timeline = replay(cli, recording, size).await;
        let shows = |at: f64| {
            timeline
                .iter()
                .take_while(|(changed, _)| *changed <= at)
                .last()
                .and_then(|&(_, activity)| activity)
        };
        let during = |from: f64, to: f64| {
            let inside = timeline
                .iter()
                .filter(move |(changed, _)| *changed > from && *changed <= to);
            std::iter::once(shows(from))
                .chain(inside.map(|&(_, activity)| activity))
                .collect::<Vec<_>>()
        };
        let steps: Vec<(f64, &str)> = truth[name]["truth"]
            .as_array()
            .unwrap()
            .iter()
            .map(|step| (step[0].as_f64().unwrap(), step[1].as_str().unwrap()))
            .collect();
        // Samples of 10 ms, but for the first second after each change.
        let (mut right, mut all) = (0u32, 0u32);
        for pair in steps.windows(2) {
            let ((from, word), (until, _)) = (pair[0], pair[1]);
            let expected = match word {
                "needs input" => Activity::NeedsInput,
                "working" => Activity::Working,
                "idle" => Activity::Idle,
                other => panic!("{other}"),
            };
            let mut at = from + 1.0;
            while at < until {
                all += 1;
                right += u32::from(shows(at) == Some(expected));
                at += 0.01;
            }
            if expected == Activity::NeedsInput
                && !during(from - 0.5, until).contains(&Some(Activity::NeedsInput))
            {
                failed.push(format!("{name}: missed the prompt at {from} s"));
            }
            if expected != Activity::Idle
                && during(from + 1.0, until - 0.5).contains(&Some(Activity::Idle))
            {
                failed.push(format!("{name}: {word} from {from} s ended early"));
            }
        }
        let score = 100.0 * f64::from(right) / f64::from(all);
        eprintln!("{name}: {score:.1} % of {all} samples right");
        if score < 97.0 {
            failed.push(format!("{name}: {score:.1} % right\n{timeline:?}"));
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

enum Then {
    Shows(String),
    Resized(u16),
    RulesOff,
}

/// How many other questions a Gemini pane tells of after its first, each step
/// taken so many ms after the one before.
fn other_questions(steps: Vec<(u64, Then)>) -> usize {
    let rules = RuleBook::built_in()
        .rules_for(&HostRef::Local, "gemini-cli")
        .unwrap();
    let size = |cols| TerminalSize::new(cols, 24).unwrap();
    let mut pane = PaneScreen::new(size(80), "gemini-cli", Arc::new(Sequence::new(1)));
    let mut now = tokio::time::Instant::now();
    let mut told = Vec::new();
    let end = (5000, Then::Shows(String::new()));
    for (after, then) in steps.into_iter().chain([end]) {
        let until = now + Duration::from_millis(after);
        while let Some(due) = pane.due(now).filter(|due| *due <= until) {
            now = now.max(due);
            told.extend(pane.evaluate(now, HostTime(1), Some(&rules)));
        }
        now = until;
        match then {
            Then::Shows(screen) => pane.feed(screen.as_bytes(), HostTime(1), &mut told),
            Then::Resized(cols) => pane.resize(size(cols)),
            Then::RulesOff => {
                told.extend(pane.evaluate(now, HostTime(1), None));
                pane.rules_changed();
            }
        }
    }
    assert!(matches!(
        told[0],
        PaneSignal::Evidence {
            evidence: Evidence::Screen(_, ScreenReport::NeedsInput(_)),
            ..
        }
    ));
    told.iter()
        .filter(|signal| matches!(signal, PaneSignal::AnotherQuestion { .. }))
        .count()
}

fn ask(command: &str) -> Then {
    Then::Shows(format!(
        "\x1b[2J\x1b[H│ Allow execution of: {command}?\r\n│ ● 1. Yes, allow once\r\n│   2. No"
    ))
}

#[test]
fn another_question_is_told_however_soon_it_comes_and_the_same_never() {
    use Then::{Resized, RulesOff, Shows};
    let half = || Shows("\x1b[2J\x1b[H│ Allow execution of: da\r\n│ ● 1. Yes".into());
    let cut = || Shows("\x1b[2J\x1b[H│ Allow execu…\r\n│ ● 1. Yes\r\n│   2. No".into());
    let wrapped = |yes: &str, no: &str| {
        Shows(format!(
            "\x1b[2J\x1b[H│ Allow execution of: ping?\r\n│ {yes} Yes, allow it now and for\r\n\
             │   the rest of this session\r\n│ {no} No, cancel"
        ))
    };
    let unnumbered = |command: &str| {
        Shows(format!(
            "\x1b[2J\x1b[H│ Do you want to proceed?\r\n│ Allow execution of: {command}\r\n\
             │ ● Yes, allow once\r\n│   No"
        ))
    };
    let cases = [
        (
            "a command that looks like an answer",
            vec![(0, unnumbered("ping")), (900, unnumbered("date"))],
            1,
        ),
        (
            "replaced early",
            vec![(0, ask("ping")), (150, ask("date"))],
            1,
        ),
        (
            "replaced late",
            vec![(0, ask("ping")), (900, ask("date"))],
            1,
        ),
        ("drawn in parts", vec![(0, half()), (150, ask("date"))], 0),
        (
            "replaced after a resize",
            vec![(0, ask("ping")), (900, Resized(60)), (0, ask("date"))],
            1,
        ),
        (
            "the same after a resize",
            vec![(0, ask("ping")), (900, Resized(60)), (0, ask("ping"))],
            0,
        ),
        (
            "cut shorter by a resize",
            vec![(0, ask("ping")), (900, Resized(20)), (0, cut())],
            0,
        ),
        (
            "a selection that moves past a wrapped answer",
            vec![(0, wrapped("●", " ")), (900, wrapped(" ", "●"))],
            0,
        ),
        // The rules ask anew once they are back: that is the new request.
        (
            "replaced while the rules were off",
            vec![(0, ask("ping")), (900, RulesOff), (0, ask("date"))],
            0,
        ),
    ];
    for (how, steps, others) in cases {
        assert_eq!(other_questions(steps), others, "{how}");
    }
}

#[test]
fn a_changed_space_is_another_question_unless_a_row_ends_there() {
    use Then::Resized;
    let cases = [
        (
            "a space taken out after a resize",
            vec![
                (0, ask("printf 'a b'")),
                (900, Resized(60)),
                (0, ask("printf 'ab'")),
            ],
            1,
        ),
        (
            "a space put in after a resize",
            vec![
                (0, ask("printf 'ab'")),
                (900, Resized(60)),
                (0, ask("printf 'a b'")),
            ],
            1,
        ),
        (
            "a space taken out early",
            vec![(0, ask("printf 'a b'")), (150, ask("printf 'ab'"))],
            1,
        ),
        // A new width wraps between words, or inside a long one.
        (
            "wrapped at a space by a resize",
            vec![
                (0, ask("printf 'a b'")),
                (900, Resized(40)),
                (0, ask("printf 'a\r\n│ b'")),
            ],
            0,
        ),
        (
            "wrapped inside a word by a resize",
            vec![
                (0, ask("printf 'ab'")),
                (900, Resized(40)),
                (0, ask("printf 'a\r\n│ b'")),
            ],
            0,
        ),
        (
            "unwrapped by a resize",
            vec![
                (0, ask("printf 'a\r\n│ b c'")),
                (900, Resized(120)),
                (0, ask("printf 'ab c'")),
            ],
            0,
        ),
        (
            "a space taken out beside a wrap",
            vec![
                (0, ask("printf 'a b c'")),
                (900, Resized(40)),
                (0, ask("printf 'a\r\n│ bc'")),
            ],
            1,
        ),
    ];
    for (how, steps, others) in cases {
        assert_eq!(other_questions(steps), others, "{how}");
    }
}
