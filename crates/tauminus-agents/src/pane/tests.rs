// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::ops::{Deref, DerefMut};
use std::sync::LazyLock;

use tauminus_app::pane_status::PaneStatus;
use tauminus_domain::agent_status::{AgentState, InputKind, Source};
use tauminus_domain::osc_status::{MAX_CHANGES, StatusReport, StatusState};

use super::*;

const AT: HostTime = HostTime(1_000);

fn size(cols: u16, rows: u16) -> TerminalSize {
    TerminalSize::new(cols, rows).unwrap()
}

/// A pane and its session's scanner, as the tap has them.
struct Pane {
    screen: PaneScreen,
    status: PaneStatus,
}

impl Deref for Pane {
    type Target = PaneScreen;

    fn deref(&self) -> &PaneScreen {
        &self.screen
    }
}

impl DerefMut for Pane {
    fn deref_mut(&mut self) -> &mut PaneScreen {
        &mut self.screen
    }
}

fn pane() -> Pane {
    pane_of(size(40, 10), "demo")
}

fn pane_of(size: TerminalSize, agent: &str) -> Pane {
    Pane {
        screen: PaneScreen::new(size, agent, Arc::new(Sequence::new(1))),
        status: PaneStatus::default(),
    }
}

const SET: &str = r#"
id = "demo"
version = "7"

[[rules]]
id = "ask"
state = "blocked"
kind = "permission"
priority = 30
line_regex = ['^Allow\?$']

[[rules]]
id = "busy"
state = "working"
priority = 20
region = "bottom_non_empty_lines(2)"
contains = ["esc to interrupt"]

[[rules]]
id = "ready"
state = "idle"
priority = 10
region = "bottom_non_empty_lines(2)"
line_regex = ['^>']
"#;

/// Loaded once, as a rule book hands the same set to every evaluation.
fn rules() -> (Arc<RuleSet>, bool) {
    static LOADED: LazyLock<Arc<RuleSet>> =
        LazyLock::new(|| Arc::new(RuleSet::parse(SET).unwrap()));
    (Arc::clone(&LOADED), false)
}

/// The session's scanner reads `bytes`, and then the pane its changes and
/// the bytes.
fn feed(pane: &mut Pane, bytes: &[u8]) -> Vec<PaneSignal> {
    let mut out = Vec::new();
    pane.status.output(bytes);
    let changes = pane.status.records().drain();
    pane.screen.report(changes, &mut out);
    pane.screen.feed(bytes, AT, &mut out);
    out
}

/// Evaluates now, whatever `due` says, and again once an Idle has waited.
fn evaluate(pane: &mut Pane, rules: &(Arc<RuleSet>, bool)) -> Option<(String, ScreenReport)> {
    let now = Instant::now();
    let found = pane
        .evaluate(now, AT, Some(rules))
        .or_else(|| pane.evaluate(now + IDLE_AFTER, AT, Some(rules)));
    named(found)
}

fn named(signal: Option<PaneSignal>) -> Option<(String, ScreenReport)> {
    match signal {
        Some(PaneSignal::Evidence {
            evidence: Evidence::Screen(_, report),
            rule: Some(rule),
        }) => Some((rule.rule, report)),
        None => None,
        other => panic!("{other:?}"),
    }
}

#[test]
fn the_first_evaluation_is_due_at_once_then_after_output_only() {
    let mut pane = pane();
    let now = Instant::now();
    assert_eq!(pane.due(now), Some(now));
    pane.evaluate(now, AT, None);
    assert_eq!(pane.due(now), None);
    feed(&mut pane, b"x");
    assert_eq!(pane.due(now), Some(now + EVALUATE_EVERY));
}

#[test]
fn evaluation_runs_at_most_every_100_ms() {
    let mut pane = pane();
    let rules = rules();
    let start = Instant::now();
    let mut runs = 0;
    // A spinner writing every millisecond for one second.
    for ms in 0..1000 {
        let now = start + Duration::from_millis(ms);
        feed(&mut pane, b"\r> esc to interrupt");
        if pane.due(now).is_some_and(|due| due <= now) {
            pane.evaluate(now, AT, Some(&rules));
            runs += 1;
        }
    }
    assert_eq!(runs, 10);
}

#[test]
fn a_repeated_outcome_is_reported_once() {
    let mut pane = pane();
    let rules = rules();
    feed(&mut pane, b"> esc to interrupt");
    assert_eq!(
        evaluate(&mut pane, &rules),
        Some(("busy".into(), ScreenReport::Working))
    );
    feed(&mut pane, b"\r> esc to interrupt");
    assert_eq!(evaluate(&mut pane, &rules), None);
    // A change is reported.
    feed(&mut pane, b"\r\x1b[K> ");
    assert_eq!(
        evaluate(&mut pane, &rules),
        Some(("ready".into(), ScreenReport::Idle))
    );
}

#[test]
fn a_codex_counter_tick_keeps_the_first_working_report() {
    let rules = crate::rules::RuleBook::built_in()
        .rules_for(&tauminus_domain::HostRef::Local, "codex")
        .unwrap();
    let mut pane = pane_of(size(80, 8), "codex");
    feed(&mut pane, "• Working (0s • esc to interrupt)".as_bytes());
    assert_eq!(
        evaluate(&mut pane, &rules),
        Some(("screen_working_fallback".into(), ScreenReport::Working))
    );
    feed(&mut pane, "\r• Working (1s • esc to interrupt)".as_bytes());
    assert_eq!(evaluate(&mut pane, &rules), None);
    feed(&mut pane, b"\r\x1b[K\x1b]0;demo\x07");
    assert_eq!(
        evaluate(&mut pane, &rules),
        Some(("osc_title_idle".into(), ScreenReport::Idle))
    );
    feed(&mut pane, "• Working (2s • esc to interrupt)".as_bytes());
    assert_eq!(
        evaluate(&mut pane, &rules),
        Some(("screen_working_fallback".into(), ScreenReport::Working))
    );
}

#[test]
fn a_screen_with_no_match_reports_nothing_and_forgets_the_last_outcome() {
    let mut pane = pane();
    let rules = rules();
    feed(&mut pane, b"> ");
    assert!(evaluate(&mut pane, &rules).is_some());
    feed(&mut pane, b"\x1b[2J\x1b[Hplain text");
    assert_eq!(evaluate(&mut pane, &rules), None);
    // The same outcome as before the gap in matches is reported again.
    feed(&mut pane, b"\r\n> ");
    assert_eq!(
        evaluate(&mut pane, &rules),
        Some(("ready".into(), ScreenReport::Idle))
    );
}

#[test]
fn a_rule_that_only_holds_reports_nothing_and_keeps_the_last_outcome() {
    let set = format!(
        "{SET}\n[[rules]]\nid = \"menu\"\nstate = \"unknown\"\nskip_state_update = true\npriority = 40\ncontains = [\"menu\"]\n"
    );
    let rules = (Arc::new(RuleSet::parse(&set).unwrap()), false);
    let mut pane = pane();
    feed(&mut pane, b"> ");
    assert!(evaluate(&mut pane, &rules).is_some());
    feed(&mut pane, b"\r\nmenu");
    assert_eq!(evaluate(&mut pane, &rules), None);
    // The menu closes: the screen says what it said before.
    feed(&mut pane, b"\r\x1b[K");
    assert_eq!(evaluate(&mut pane, &rules), None);
}

#[test]
fn an_agent_with_no_rules_reports_nothing() {
    let mut pane = pane();
    feed(&mut pane, b"> esc to interrupt");
    assert_eq!(pane.evaluate(Instant::now(), AT, None), None);
}

#[test]
fn rules_that_are_gone_are_withdrawn_once() {
    let mut pane = pane();
    feed(&mut pane, b"> ");
    assert!(evaluate(&mut pane, &rules()).is_some());
    // An override for an agent with no rules of its own was cleared.
    assert!(pane.evaluate(Instant::now(), AT, None).is_some());
    assert_eq!(pane.evaluate(Instant::now(), AT, None), None);
    assert!(evaluate(&mut pane, &rules()).is_some());
}

#[test]
fn a_rule_reads_a_character_split_across_chunks() {
    let rules = (
        Arc::new(RuleSet::parse(&SET.replace("'^>'", "'^❯'")).unwrap()),
        false,
    );
    let bytes = "❯ ".as_bytes();
    let mut pane = pane();
    feed(&mut pane, &bytes[..1]);
    assert_eq!(evaluate(&mut pane, &rules), None);
    feed(&mut pane, &bytes[1..]);
    feed(&mut pane, b"x");
    assert_eq!(
        evaluate(&mut pane, &rules),
        Some(("ready".into(), ScreenReport::Idle))
    );
}

#[test]
fn rules_read_the_alternate_screen_while_it_shows() {
    let rules = rules();
    let mut pane = pane();
    feed(&mut pane, b"> ");
    assert_eq!(evaluate(&mut pane, &rules).unwrap().0, "ready");
    feed(&mut pane, b"\x1b[?1049h\x1b[HAllow?");
    assert_eq!(evaluate(&mut pane, &rules).unwrap().0, "ask");
    feed(&mut pane, b"\x1b[?1049l");
    assert_eq!(evaluate(&mut pane, &rules).unwrap().0, "ready");
}

#[test]
fn a_resize_is_evaluated_again() {
    let rules = rules();
    let mut pane = pane();
    feed(&mut pane, b"> esc to interrupt");
    assert_eq!(evaluate(&mut pane, &rules).unwrap().0, "busy");
    // Narrower: the hint is cut off the row.
    pane.resize(size(8, 10));
    assert!(pane.due(Instant::now()).is_some());
    assert_eq!(evaluate(&mut pane, &rules).unwrap().0, "ready");
}

#[test]
fn osc_7501_reports_in_one_chunk_all_come_back_in_order() {
    let mut pane = pane();
    let out = feed(
        &mut pane,
        b"\x1b]7501;app=demo:state=working\x07text\x1b]7501;app=demo:state=blocked:kind=permission\x1b\\\x1b]7501;app=demo:state=idle:id=child\x07",
    );
    let states: Vec<StatusState> = out
        .iter()
        .map(|signal| match signal {
            PaneSignal::Evidence {
                evidence: Evidence::Osc7501(_, state),
                rule: None,
            } => *state,
            other => panic!("{other:?}"),
        })
        .collect();
    // The child does not wait, so it is no change.
    assert_eq!(
        states,
        [
            StatusState::Working,
            StatusState::Blocked(Some(InputKind::Permission))
        ]
    );
}
/// The OSC 7501 states and stamps `out` holds, in order.
fn osc_states(out: &[PaneSignal]) -> Vec<(StatusState, u64)> {
    out.iter()
        .filter_map(|signal| match signal {
            PaneSignal::Evidence {
                evidence: Evidence::Osc7501(stamp, state),
                ..
            } => Some((*state, stamp.seq)),
            _ => None,
        })
        .collect()
}

#[test]
fn a_turn_end_followed_by_idle_in_one_chunk_keeps_both_in_order() {
    // As the codex replay sends them at the end of a turn.
    for (bytes, want) in [
        (
            &b"\x1b]7501;app=demo:state=working\x07\x1b]7501;app=demo:state=done\x07\x1b]7501;app=demo:state=idle\x07"[..],
            &[StatusState::Working, StatusState::Done, StatusState::Idle][..],
        ),
        (
            b"\x1b]7501;app=demo:state=error\x07\x1b]7501;app=demo:state=working\x07\x1b]7501;app=demo:state=idle\x07",
            &[StatusState::Error, StatusState::Working, StatusState::Idle],
        ),
        // A turn end that is the last report comes back once.
        (
            b"\x1b]7501;app=demo:state=idle\x07\x1b]7501;app=demo:state=done\x07",
            &[StatusState::Idle, StatusState::Done],
        ),
    ] {
        let states = osc_states(&feed(&mut pane(), bytes));
        assert_eq!(states.iter().map(|s| s.0).collect::<Vec<_>>(), want);
        assert!(states.windows(2).all(|pair| pair[0].1 < pair[1].1));
    }
}
#[test]
fn a_flood_of_reports_in_one_chunk_is_eight_a_loss_and_the_latest() {
    let chunk =
        b"\x1b]7501;app=demo:state=done\x07\x1b]7501;app=demo:state=working\x07".repeat(1_000);
    let out = feed(&mut pane(), &chunk);
    assert_eq!(out.len(), MAX_CHANGES + 2);
    assert_eq!(out[MAX_CHANGES], PaneSignal::ReportsLost);
    let states = osc_states(&out);
    assert_eq!(states.len(), MAX_CHANGES + 1);
    assert_eq!(states[0].0, StatusState::Done);
    assert_eq!(states[MAX_CHANGES].0, StatusState::Working);
}
#[test]
fn a_repeated_osc_7501_report_is_no_change() {
    let mut pane = pane();
    let mut chunk = b"\x1b]7501;app=demo:state=working\x07\x07".repeat(1_000);
    chunk.extend_from_slice(b"\x1b]7501;app=demo:state=idle\x07");
    let out = feed(&mut pane, &chunk);
    assert!(matches!(
        out[..],
        [
            PaneSignal::Evidence {
                evidence: Evidence::Osc7501(_, StatusState::Working),
                ..
            },
            PaneSignal::Evidence {
                evidence: Evidence::Osc7501(_, StatusState::Idle),
                ..
            },
            PaneSignal::Evidence {
                evidence: Evidence::Weak(_),
                ..
            }
        ]
    ));
}
#[test]
fn an_osc_7501_report_counts_only_when_it_names_the_panes_agent() {
    let mut pane = pane();
    for forged in [
        &b"\x1b]7501;state=blocked:kind=permission\x07"[..],
        b"\x1b]7501;app=codex:state=blocked:kind=permission\x07",
        b"\x1b]7501;app=demox:state=idle\x07",
        b"\x1b]7501;app=:state=idle\x07",
    ] {
        assert_eq!(feed(&mut pane, forged).len(), 0, "{forged:?}");
    }
    let out = feed(&mut pane, b"\x1b]7501;state=working:app=demo\x07");
    assert!(matches!(
        out[..],
        [PaneSignal::Evidence {
            evidence: Evidence::Osc7501(_, StatusState::Working),
            rule: None
        }]
    ));
}

#[test]
fn bells_and_notifications_in_one_chunk_are_one_weak_report() {
    let mut pane = pane();
    let out = feed(
        &mut pane,
        b"a\x07b\x07\x1b]9;done\x07\x1b]777;notify;t;b\x07",
    );
    assert_eq!(out.len(), 1);
    assert!(matches!(
        out[0],
        PaneSignal::Evidence {
            evidence: Evidence::Weak(_),
            rule: None
        }
    ));
    assert_eq!(feed(&mut pane, b"quiet").len(), 0);
}

#[test]
fn an_osc_split_across_chunks_is_reported_once_complete() {
    let mut pane = pane();
    assert_eq!(feed(&mut pane, b"\x1b]7501;app=demo:state=wor").len(), 0);
    assert_eq!(feed(&mut pane, b"king\x07").len(), 1);
}

#[test]
fn stamps_increase_across_sources_and_panes() {
    let sequence = Arc::new(Sequence::new(10));
    let mut one = Pane {
        screen: PaneScreen::new(size(40, 10), "demo", Arc::clone(&sequence)),
        status: PaneStatus::default(),
    };
    let mut two = PaneScreen::new(size(40, 10), "demo", Arc::clone(&sequence));
    let rules = rules();
    let mut seqs = Vec::new();
    let mut take = |signal: &PaneSignal| match signal {
        PaneSignal::Evidence { evidence, .. }
        | PaneSignal::Question { evidence, .. }
        | PaneSignal::AnotherQuestion { evidence, .. } => match evidence {
            Evidence::Osc7501(stamp, _) | Evidence::Screen(stamp, _) | Evidence::Weak(stamp) => {
                seqs.push(stamp.seq);
            }
            other => panic!("{other:?}"),
        },
        PaneSignal::Gap
        | PaneSignal::ReportsLost
        | PaneSignal::Redrawn
        | PaneSignal::Restore(_)
        | PaneSignal::StillWorking(_) => {
            panic!("gap")
        }
    };
    let mut out = feed(&mut one, b"\x1b]7501;app=demo:state=working\x07> ");
    two.feed(b"\x07", AT, &mut out);
    out.iter().for_each(&mut take);
    let now = Instant::now();
    assert_eq!(one.evaluate(now, AT, Some(&rules)), None);
    take(&one.evaluate(now + IDLE_AFTER, AT, Some(&rules)).unwrap());
    assert_eq!(seqs, [10, 11, 12]);
}

#[test]
fn after_a_gap_rules_stay_quiet_until_the_screen_is_cleared() {
    let rules = rules();
    let mut pane = pane();
    feed(&mut pane, b"> ");
    assert!(evaluate(&mut pane, &rules).is_some());
    pane.gap(size(40, 10));
    assert_eq!(pane.screen().text().trim(), "");
    // A partial redraw that would match.
    feed(&mut pane, b"\x1b[5;1H> esc to interrupt");
    assert!(pane.due(Instant::now()).is_some());
    assert_eq!(evaluate(&mut pane, &rules), None);
    // A full redraw with the modes set: the rules speak again, and report
    // even the outcome they reported before the gap.
    feed(&mut pane, b"\x1b[!p\x1b[2J\x1b[H> ");
    assert_eq!(
        evaluate(&mut pane, &rules),
        Some(("ready".into(), ScreenReport::Idle))
    );
}

#[test]
fn after_a_gap_a_clear_leaves_the_real_cursor_where_it_was() {
    let rules = rules();
    let mut pane = pane();
    // The real cursor is on row 7 when output is lost.
    feed(&mut pane, b"\x1b[7;1Hworking");
    pane.gap(size(40, 10));
    // ED 2 does not move the cursor: the real terminal prints the prompt on
    // row 7 and the model on row 1.
    feed(&mut pane, b"\x1b[2J> ");
    assert_eq!(evaluate(&mut pane, &rules), None);
    // An absolute cursor now, but the prompt before it is where the model
    // cannot tell, and the modes are unknown.
    feed(&mut pane, b"\x1b[H> ");
    assert_eq!(evaluate(&mut pane, &rules), None);
    // DECSTR sets the modes; the screen is still not known whole.
    feed(&mut pane, b"\x1b[!p\x1b[H> ");
    assert_eq!(evaluate(&mut pane, &rules), None);
    feed(&mut pane, b"\x1b[2J\x1b[H> ");
    assert_eq!(
        evaluate(&mut pane, &rules),
        Some(("ready".into(), ScreenReport::Idle))
    );
}

#[test]
fn after_a_gap_ris_ends_the_silence() {
    let rules = rules();
    let mut pane = pane();
    pane.gap(size(40, 10));
    feed(&mut pane, b"\x1bc> ");
    assert_eq!(
        evaluate(&mut pane, &rules),
        Some(("ready".into(), ScreenReport::Idle))
    );
}

#[test]
fn a_screen_out_of_sync_forgets_the_last_outcome() {
    let rules = rules();
    let mut pane = pane();
    pane.gap(size(40, 10));
    // In sync, but which screen is shown is still unknown.
    feed(&mut pane, b"\x1b[!p\x1b[2J\x1b[H> ");
    assert!(evaluate(&mut pane, &rules).is_some());
    // The program leaves an alternate screen the model never saw.
    feed(&mut pane, b"\x1b[?1049l");
    assert_eq!(evaluate(&mut pane, &rules), None);
    // Back in sync on the same screen: the outcome is reported again.
    feed(&mut pane, b"\x1b[!p\x1b[2J\x1b[H> ");
    assert!(evaluate(&mut pane, &rules).is_some());
}

#[test]
fn after_a_gap_osc_reports_still_come() {
    let mut pane = pane();
    pane.gap(size(40, 10));
    assert_eq!(
        feed(&mut pane, b"\x1b]7501;app=demo:state=idle\x07").len(),
        1
    );
}

#[test]
fn a_gap_takes_the_new_size() {
    let mut pane = pane();
    pane.gap(size(100, 30));
    assert_eq!(pane.screen().size(), size(100, 30));
}

#[test]
fn the_rule_ref_names_the_set_and_whether_it_is_an_override() {
    let set = Arc::new(RuleSet::parse(SET).unwrap());
    let mut pane = pane();
    feed(&mut pane, b"> ");
    let now = Instant::now();
    let overridden = (Arc::clone(&set), true);
    assert_eq!(pane.evaluate(now, AT, Some(&overridden)), None);
    let Some(PaneSignal::Evidence {
        rule: Some(rule), ..
    }) = pane.evaluate(now + IDLE_AFTER, AT, Some(&overridden))
    else {
        panic!("no evidence");
    };
    assert_eq!(
        rule,
        RuleRef {
            agent: "demo".into(),
            version: "7".into(),
            rule: "ready".into(),
            overridden: true
        }
    );
    // The same rule from the base set is another outcome.
    pane.rules_changed();
    let base = (set, false);
    assert_eq!(pane.evaluate(now, AT, Some(&base)), None);
    assert!(pane.evaluate(now + IDLE_AFTER, AT, Some(&base)).is_some());
}

#[test]
fn new_rules_are_due_without_output() {
    let mut pane = pane();
    let now = Instant::now();
    pane.evaluate(now, AT, None);
    assert_eq!(pane.due(now), None);
    pane.rules_changed();
    assert!(pane.due(now).is_some());
}

#[test]
fn a_root_question_from_the_panes_own_agent_reaches_the_list() {
    let mut pane = pane();
    let out = feed(
        &mut pane,
        b"\x1b]7501;app=demo:state=blocked:kind=question:msg=Q29udGludWU/:tauminuskeys=y.WWVz,n.Tm8\x07",
    );
    assert!(
        matches!(out.as_slice(), [PaneSignal::Question { question, .. }] if question.text == "Continue?" && question.keys == [('y', "Yes".into()), ('n', "No".into())])
    );
    let other = feed(
        &mut pane,
        b"\x1b]7501;app=other:state=blocked:msg=Q29udGludWU/\x07",
    );
    assert_eq!(other, Vec::<PaneSignal>::new());
}

const MS: fn(u64) -> Duration = Duration::from_millis;

/// A pane of a CLI typed by hand, and its rules.
fn typed() -> Pane {
    Pane {
        screen: PaneScreen::typed_by_hand(size(40, 10), "demo", Arc::new(Sequence::new(1))),
        status: PaneStatus::default(),
    }
}

/// What the pane says at `ms` after `start`.
fn at_ms(pane: &mut Pane, start: Instant, ms: u64) -> Option<(String, ScreenReport)> {
    named(pane.evaluate(start + MS(ms), AT, Some(&rules())))
}

/// `name` reporting `report`.
#[expect(clippy::unnecessary_wraps, reason = "compared with what a pane says")]
fn says(name: &str, report: ScreenReport) -> Option<(String, ScreenReport)> {
    Some((name.to_owned(), report))
}

#[test]
fn idle_needs_the_same_rule_for_300_ms() {
    let mut pane = pane();
    let start = Instant::now();
    feed(&mut pane, b"> ");
    assert_eq!(at_ms(&mut pane, start, 0), None);
    // No new output: the wait is due on its own.
    assert_eq!(pane.due(start), Some(start + IDLE_AFTER));
    assert_eq!(at_ms(&mut pane, start, 299), None);
    assert_eq!(
        at_ms(&mut pane, start, 300),
        says("ready", ScreenReport::Idle)
    );
    assert_eq!(pane.due(start), None);
}

/// The wait is for one rule of one loaded set: a newer version, or an
/// override of the same version, starts its own under the same rule name.
#[test]
fn a_new_rule_set_starts_the_idle_wait_over() {
    for (version, overridden) in [("8", false), ("7", true)] {
        let changed = SET
            .replace("\"7\"", &format!("\"{version}\""))
            .replace("['^>']", "['^> *$']");
        let next = (Arc::new(RuleSet::parse(&changed).unwrap()), overridden);
        let mut pane = pane();
        let start = Instant::now();
        feed(&mut pane, b"> ");
        assert_eq!(at_ms(&mut pane, start, 0), None);
        for ms in [220, 300, 519] {
            let found = pane.evaluate(start + MS(ms), AT, Some(&next));
            assert_eq!(named(found), None, "{version} {ms}");
        }
        assert_eq!(
            named(pane.evaluate(start + MS(520), AT, Some(&next))),
            says("ready", ScreenReport::Idle),
            "{version}"
        );
    }
}

#[test]
fn two_idle_rules_in_turn_do_not_add_up() {
    let set = format!(
        "{SET}\n[[rules]]\nid = \"composer\"\nstate = \"idle\"\npriority = 15\ncontains = [\"composer\"]\n"
    );
    let rules = (Arc::new(RuleSet::parse(&set).unwrap()), false);
    let mut pane = pane();
    let start = Instant::now();
    feed(&mut pane, b"> ");
    assert_eq!(pane.evaluate(start, AT, Some(&rules)), None);
    feed(&mut pane, b"composer");
    assert_eq!(pane.evaluate(start + MS(200), AT, Some(&rules)), None);
    assert_eq!(pane.evaluate(start + MS(300), AT, Some(&rules)), None);
    assert_eq!(
        named(pane.evaluate(start + MS(500), AT, Some(&rules))),
        says("composer", ScreenReport::Idle)
    );
}

#[test]
fn another_outcome_starts_the_idle_wait_over() {
    let mut pane = pane();
    let start = Instant::now();
    // A screen no rule matches, and a turn in progress, both between.
    for (other, told) in [
        (&b"\x1b[2J\x1b[Hplain"[..], None),
        (
            b"\x1b[2J\x1b[Hesc to interrupt",
            says("busy", ScreenReport::Working),
        ),
    ] {
        feed(&mut pane, b"\x1b[2J\x1b[H> ");
        assert_eq!(at_ms(&mut pane, start, 0), None);
        feed(&mut pane, other);
        assert_eq!(at_ms(&mut pane, start, 200), told);
        feed(&mut pane, b"\x1b[2J\x1b[H> ");
        assert_eq!(at_ms(&mut pane, start, 300), None, "{told:?}");
        assert_eq!(at_ms(&mut pane, start, 599), None);
        assert_eq!(
            at_ms(&mut pane, start, 600),
            says("ready", ScreenReport::Idle)
        );
        feed(&mut pane, b"\x1b[2J\x1b[Hnothing");
        assert_eq!(at_ms(&mut pane, start, 700), None);
    }
}

#[test]
fn three_seconds_without_a_match_mean_idle_for_a_cli_typed_by_hand() {
    let mut pane = typed();
    let start = Instant::now();
    feed(&mut pane, b"working on it");
    assert_eq!(at_ms(&mut pane, start, 0), None);
    assert_eq!(pane.due(start), Some(start + SILENCE_AFTER));
    // Output that matches nothing does not keep it from ending.
    for ms in (100..3000).step_by(100) {
        feed(&mut pane, b".");
        assert_eq!(at_ms(&mut pane, start, ms), None, "{ms}");
    }
    assert_eq!(
        at_ms(&mut pane, start, 3000),
        says(NO_MATCH, ScreenReport::Idle)
    );
    // Told once, however long it lasts.
    assert_eq!(pane.due(start), None);
    feed(&mut pane, b".");
    assert_eq!(at_ms(&mut pane, start, 9000), None);
}

#[test]
fn a_match_at_2_9_seconds_starts_the_silence_over() {
    let mut pane = typed();
    let start = Instant::now();
    feed(&mut pane, b"nothing");
    assert_eq!(at_ms(&mut pane, start, 0), None);
    feed(&mut pane, b"\r\x1b[Kesc to interrupt");
    assert_eq!(
        at_ms(&mut pane, start, 2900),
        says("busy", ScreenReport::Working)
    );
    assert_eq!(pane.due(start), None);
    feed(&mut pane, b"\r\x1b[Knothing");
    assert_eq!(at_ms(&mut pane, start, 3000), None);
    assert_eq!(at_ms(&mut pane, start, 5999), None);
    assert_eq!(
        at_ms(&mut pane, start, 6000),
        says(NO_MATCH, ScreenReport::Idle)
    );
}

#[test]
fn a_screen_that_is_not_whole_stops_the_silence() {
    let mut pane = typed();
    let start = Instant::now();
    feed(&mut pane, b"nothing");
    assert_eq!(at_ms(&mut pane, start, 0), None);
    pane.gap(size(40, 10));
    feed(&mut pane, b"nothing");
    assert_eq!(at_ms(&mut pane, start, 1000), None);
    assert_eq!(pane.due(start), None);
    assert_eq!(at_ms(&mut pane, start, 9000), None);
    // Whole again: the three seconds start here.
    feed(&mut pane, b"\x1bcnothing");
    assert_eq!(at_ms(&mut pane, start, 10_000), None);
    assert_eq!(at_ms(&mut pane, start, 12_999), None);
    assert!(at_ms(&mut pane, start, 13_000).is_some());
}

#[test]
fn an_agent_started_from_the_app_never_reads_silence_as_idle() {
    let mut pane = pane();
    let start = Instant::now();
    feed(&mut pane, b"nothing");
    assert_eq!(at_ms(&mut pane, start, 0), None);
    assert_eq!(pane.due(start), None);
    assert_eq!(at_ms(&mut pane, start, 60_000), None);
}

#[test]
fn a_prompt_that_stays_a_minute_stays_needs_input() {
    let mut pane = typed();
    let start = Instant::now();
    feed(&mut pane, b"Allow?");
    assert_eq!(
        at_ms(&mut pane, start, 0),
        says("ask", ScreenReport::NeedsInput(Some(InputKind::Permission)))
    );
    for ms in [3000, 30_000, 60_000] {
        assert_eq!(at_ms(&mut pane, start, ms), None);
        assert_eq!(pane.due(start), None);
    }
}

#[test]
fn an_empty_rule_set_is_unknown_and_never_idle() {
    let mut pane = typed();
    let empty = (Arc::new(RuleSet::parse_for("demo", "").unwrap()), true);
    let start = Instant::now();
    feed(&mut pane, b"> ");
    assert!(matches!(
        pane.evaluate(start, AT, Some(&empty)),
        Some(PaneSignal::Evidence {
            evidence: Evidence::Screen(_, ScreenReport::Withdrawn),
            rule: None,
        })
    ));
    for ms in [0, 300, 3000, 60_000] {
        assert_eq!(pane.evaluate(start + MS(ms), AT, Some(&empty)), None);
        assert_eq!(pane.due(start), None);
    }
}

/// Rules turned off while the screen is lost say nothing of a prompt it may
/// show: the gap ends only once the screen is whole.
#[test]
fn rules_turned_off_do_not_end_a_gap() {
    let mut pane = pane();
    let empty = (Arc::new(RuleSet::parse_for("demo", "").unwrap()), true);
    let start = Instant::now();
    let mut state = AgentState::launched(AT).apply(Evidence::Osc7501(
        Stamp { seq: 1, at: AT },
        StatusState::Working,
    ));
    pane.gap(size(40, 10));
    state = state.mark_gap(Source::Screen);
    let Some(PaneSignal::Evidence { evidence, .. }) = pane.evaluate(start, AT, Some(&empty)) else {
        panic!("the rules' word was not taken back");
    };
    state = state.apply(evidence);
    assert!(state.is_stale());
    assert_eq!(pane.evaluate(start, AT, Some(&empty)), None);
    feed(&mut pane, b"\x1bc plain");
    assert_eq!(
        pane.evaluate(start, AT, Some(&empty)),
        Some(PaneSignal::Redrawn)
    );
    assert!(!state.screen_redrawn().is_stale());
    assert_eq!(pane.evaluate(start, AT, Some(&empty)), None);
    // Turned off on a whole screen: both, one after the other.
    let mut pane = pane_of(size(40, 10), "demo");
    pane.gap(size(40, 10));
    feed(&mut pane, b"\x1bc plain");
    assert!(pane.evaluate(start, AT, Some(&empty)).is_some());
    assert!(pane.due(start).is_some());
    assert_eq!(
        pane.evaluate(start, AT, Some(&empty)),
        Some(PaneSignal::Redrawn)
    );
}

/// Screen text counts where it was printed among the reports of its batch,
/// so one batch and two leave the same turn. A prompt still goes first.
#[test]
fn screen_text_between_two_reports_of_a_batch_comes_between_them() {
    use tauminus_domain::agent_status::{AgentState, TurnResult};

    let report = |state: &str| format!("\x1b]7501;app=demo:state={state}\x07").into_bytes();
    let (idle, clear, working) = (report("idle"), report("clear"), report("working"));
    let (busy, ask) = (b"\r\nesc to interrupt".to_vec(), b"\r\nAllow?".to_vec());
    let join =
        |parts: &[&Vec<u8>]| -> Vec<u8> { parts.iter().flat_map(|p| p.iter().copied()).collect() };
    let rules = rules();
    // What one pane says of `batches`, and the turn result it leaves.
    let read = |batches: &[Vec<u8>]| {
        let mut pane = pane();
        let mut out = Vec::new();
        for batch in batches {
            pane.status.output(batch);
            let changes = pane.status.records().drain_at();
            let times = (Instant::now(), AT);
            pane.screen
                .take(batch, changes, times, Some(&rules), &mut out);
        }
        let mut state = AgentState::launched(AT);
        let mut names = Vec::new();
        for signal in out {
            let PaneSignal::Evidence { evidence, rule } = signal else {
                panic!("{signal:?}");
            };
            state = state.apply(evidence);
            names.push(match (evidence, rule) {
                (Evidence::Osc7501(_, state), _) => format!("{state:?}"),
                (_, Some(rule)) => rule.rule,
                other => panic!("{other:?}"),
            });
        }
        (names, state.result())
    };
    let ended = Some(TurnResult::Unconfirmed);
    for (one, two, names, result) in [
        (
            vec![join(&[&idle, &busy, &clear])],
            vec![idle.clone(), join(&[&busy, &clear])],
            ["Idle", "busy", "Clear"],
            None,
        ),
        (
            vec![join(&[&busy, &idle, &clear])],
            vec![busy.clone(), join(&[&idle, &clear])],
            ["busy", "Idle", "Clear"],
            ended,
        ),
        // The first report changes nothing: the `clear` is the only change.
        (
            vec![idle.clone(), join(&[&idle, &busy, &clear])],
            vec![idle.clone(), idle.clone(), join(&[&busy, &clear])],
            ["Idle", "busy", "Clear"],
            None,
        ),
    ] {
        for batches in [one, two] {
            let (seen, left) = read(&batches);
            assert_eq!((seen, left), (names.map(str::to_owned).to_vec(), result));
        }
    }
    // The last report changes nothing: the text still follows the first.
    let (seen, left) = read(&[join(&[&idle, &busy, &idle])]);
    assert_eq!((seen, left), (vec!["Idle".into(), "busy".into()], None));
    let (seen, _) = read(&[join(&[&idle, &ask, &working])]);
    assert_eq!(seen, ["ask", "Idle", "Working"]);
}

/// The outcome does not depend on how the output is cut into batches, with the
/// screen rules run between them whenever they could be.
#[test]
fn the_same_output_gives_the_same_state_however_it_is_cut() {
    use tauminus_domain::agent_status::{Activity, AgentState};

    let rules = crate::rules::RuleBook::built_in()
        .rules_for(&tauminus_domain::HostRef::Local, "claude-code")
        .unwrap();
    let report = |state: &str| format!("\x1b]7501;app=claude-code:state={state}\x07");
    let (idle, clear, working) = (report("idle"), report("clear"), report("working"));
    let busy = "\r\nesc to interrupt".to_owned();
    let gone = "\r\x1b[K".to_owned();
    // What `batches` leave.
    let read = |batches: &[&[u8]]| {
        let mut pane = pane_of(size(40, 10), "claude-code");
        let mut state = AgentState::launched(AT);
        for batch in batches {
            let mut out = Vec::new();
            pane.status.output(batch);
            let changes = pane.status.records().drain_at();
            let times = (Instant::now(), AT);
            pane.screen
                .take(batch, changes, times, Some(&rules), &mut out);
            out.extend(pane.screen.evaluate(times.0, AT, Some(&rules)));
            for signal in out {
                let PaneSignal::Evidence { evidence, .. } = signal else {
                    panic!("{signal:?}");
                };
                state = state.apply(evidence);
            }
        }
        (state.activity(), state.result(), state.result_serial())
    };
    for (parts, want) in [
        // Claude Code's `clear` and `idle` after the hint.
        (
            vec![&idle, &busy, &clear, &idle],
            Some((Activity::Idle, None, 0)),
        ),
        (vec![&idle, &busy, &idle, &clear, &idle], None),
        (vec![&busy, &idle, &clear, &idle], None),
        (vec![&idle, &idle, &busy, &clear, &idle], None),
        (vec![&idle, &busy, &gone, &working, &clear, &idle], None),
        (vec![&working, &busy, &idle, &gone, &clear], None),
    ] {
        let bytes: Vec<u8> = parts.iter().flat_map(|part| part.bytes()).collect();
        let whole = read(&[&bytes]);
        if let Some(want) = want {
            assert_eq!(whole, want);
        }
        // Each batch ends where a report does.
        let mut at_reports = Vec::new();
        let mut start = 0;
        for (end, &byte) in bytes.iter().enumerate() {
            if byte == 7 {
                at_reports.push(&bytes[start..=end]);
                start = end + 1;
            }
        }
        if start < bytes.len() {
            at_reports.push(&bytes[start..]);
        }
        let every_byte: Vec<&[u8]> = bytes.chunks(1).collect();
        assert_eq!(read(&at_reports), whole, "cut at each report: {parts:?}");
        assert_eq!(read(&every_byte), whole, "cut at every byte: {parts:?}");
    }
}

/// A change of a restore reaches the record between restore marks, so it
/// shows and is told to nobody; one after it does not.
#[test]
fn a_restored_change_comes_between_restore_marks() {
    let mut one = pane();
    let report = |state, restored| StatusChange::Report {
        report: StatusReport {
            state,
            question: None,
            app: Some("demo".to_owned()),
            id: None,
        },
        at: AT,
        restored,
    };
    let mut out = Vec::new();
    one.report(
        vec![
            report(StatusState::Done, true),
            report(StatusState::Working, false),
        ],
        &mut out,
    );
    let shape: Vec<_> = out
        .iter()
        .map(|signal| match signal {
            PaneSignal::Restore(on) => format!("restore {on}"),
            PaneSignal::Evidence {
                evidence: Evidence::Osc7501(_, state),
                ..
            } => format!("{state:?}"),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(shape, ["restore true", "Done", "restore false", "Working"]);
}

#[test]
fn a_question_is_told_apart_by_its_words() {
    let ask = |lines: &str| question(&format!("{lines}\n│ ● 1. Yes, allow once │\n│   2. No"));
    let spaced = ask("│ Allow execution of: printf 'a b'?");
    assert!(spaced.is_some());
    assert_ne!(spaced, ask("│ Allow execution of: printf 'ab'?"));
    assert_eq!(
        spaced,
        ask("│ Allow execution of:   │\n│ printf 'a b'?   │")
    );
    let first = ask("│ Do you want to proceed?\n│ node first.js");
    assert_ne!(first, ask("│ Do you want to proceed?\n│ node second.js"));
}
