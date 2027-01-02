// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;
use crate::agent_status::{
    Activity, Evidence, ExitCause, HookReport, HostTime, InputKind, ProcessReport, ScreenReport,
    Stamp,
};
use crate::osc_status::StatusState;

fn stamp(seq: u64) -> Stamp {
    Stamp {
        seq,
        at: HostTime(seq),
    }
}

fn after(state: AgentState, evidence: &[Evidence]) -> AgentState {
    evidence.iter().fold(state, |state, &e| state.apply(e))
}

fn idle_by_hook() -> AgentState {
    after(
        AgentState::launched(HostTime(0)),
        &[Evidence::Hook(stamp(1), HookReport::Idle)],
    )
}

#[test]
fn an_explicit_send_only_accepts_current_hook_or_osc_status() {
    let starting = AgentState::launched(HostTime(0));
    let idle = idle_by_hook();
    let waiting = idle.apply(Evidence::Hook(stamp(2), HookReport::NeedsInput(None)));
    let osc = starting.apply(Evidence::Osc7501(stamp(1), StatusState::Working));
    let screen = starting.apply(Evidence::Screen(stamp(1), ScreenReport::Idle));
    for (state, verdict) in [
        (idle, Ok(())),
        (osc, Ok(())),
        (waiting.mark_stale(), Err(Refusal::NeedsInput)),
        (idle.mark_stale(), Err(Refusal::Stale)),
        (starting, Err(Refusal::Starting)),
        (AgentState::discovered(HostTime(0)), Err(Refusal::Unknown)),
        (screen, Err(Refusal::Inferred)),
    ] {
        assert_eq!(check_user_send(&state), verdict);
    }
}

#[test]
fn an_idle_or_working_agent_reported_by_hook_or_osc_requires_confirmation() {
    assert_eq!(check(&idle_by_hook()), Err(Refusal::Advisory));
    let working = idle_by_hook().apply(Evidence::Hook(stamp(2), HookReport::Working));
    assert_eq!(check(&working), Err(Refusal::Advisory));
    let osc = after(
        AgentState::launched(HostTime(0)),
        &[Evidence::Osc7501(stamp(1), StatusState::Idle)],
    );
    assert_eq!(check(&osc), Err(Refusal::Advisory));
}

/// The attack: a process with the launch key appends a Stop numbered
/// `u64::MAX`. The real permission request that comes after still lands and the
/// gate refuses the agent, as it would without the forged line.
#[test]
fn a_forged_hook_number_does_not_hide_a_permission_prompt_from_the_gate() {
    use crate::agent_status::Outcome;
    let idle = idle_by_hook();
    let forged = idle.apply(Evidence::Hook(
        stamp(u64::MAX),
        HookReport::TurnEnded(Outcome::Completed),
    ));
    assert_eq!(forged, idle, "the forged line changed nothing");
    let prompted = forged.apply(Evidence::Hook(
        stamp(2),
        HookReport::NeedsInput(Some(InputKind::Permission)),
    ));
    assert_eq!(check(&prompted), Err(Refusal::NeedsInput));
}

#[test]
fn needs_input_is_refused_from_every_source_and_named_before_staleness() {
    for evidence in [
        Evidence::Hook(
            stamp(2),
            HookReport::NeedsInput(Some(InputKind::Permission)),
        ),
        Evidence::Osc7501(stamp(2), StatusState::Blocked(None)),
        Evidence::Screen(stamp(2), ScreenReport::NeedsInput(None)),
    ] {
        // From a fresh launch: a lower source never overrides a live hook.
        let waiting = AgentState::launched(HostTime(0)).apply(evidence);
        assert_eq!(check(&waiting), Err(Refusal::NeedsInput));
        assert_eq!(check(&waiting.mark_stale()), Err(Refusal::NeedsInput));
    }
    // A bell only suggests it, and is refused all the same.
    let suggested = AgentState::launched(HostTime(0)).apply(Evidence::Weak(stamp(1)));
    assert_eq!(check(&suggested), Err(Refusal::NeedsInput));
}

#[test]
fn a_report_forged_in_the_pane_never_opens_the_gate_over_a_screen_prompt() {
    let prompt = Evidence::Screen(
        stamp(1),
        ScreenReport::NeedsInput(Some(InputKind::Permission)),
    );
    for forgery in [
        Evidence::Osc7501(stamp(1), StatusState::Idle),
        Evidence::Osc7501(stamp(1), StatusState::Working),
        Evidence::Osc7501(stamp(1), StatusState::Done),
        Evidence::Osc7501(stamp(1), StatusState::Clear),
    ] {
        for trace in [[prompt, forgery], [forgery, prompt]] {
            let state = after(AgentState::launched(HostTime(0)), &trace);
            assert_eq!(check(&state), Err(Refusal::NeedsInput), "{trace:?}");
        }
    }
    // With no prompt on screen, that report is still only advisory.
    let osc = after(
        AgentState::launched(HostTime(0)),
        &[Evidence::Osc7501(stamp(1), StatusState::Idle)],
    );
    assert_eq!(check(&osc), Err(Refusal::Advisory));
}

#[test]
fn unknown_starting_stale_and_inferred_have_distinct_reasons() {
    let starting = AgentState::launched(HostTime(0));
    let unknown = AgentState::discovered(HostTime(0));
    let stale = idle_by_hook().mark_stale();
    let gap = idle_by_hook().mark_gap(Source::Hook);
    let exited = idle_by_hook().apply(Evidence::Process(
        stamp(1),
        ProcessReport::Exited(ExitCause::Exited { code: 0 }),
    ));
    let screen =
        AgentState::launched(HostTime(0)).apply(Evidence::Screen(stamp(1), ScreenReport::Idle));
    assert_eq!(check(&starting), Err(Refusal::Starting));
    assert_eq!(check(&unknown), Err(Refusal::Unknown));
    assert_eq!(check(&exited), Err(Refusal::Unknown));
    assert_eq!(check(&stale), Err(Refusal::Stale));
    assert_eq!(check(&gap), Err(Refusal::Stale));
    assert_eq!(check(&screen), Err(Refusal::Inferred));
    let reasons = [
        Refusal::NeedsInput,
        Refusal::Stale,
        Refusal::Starting,
        Refusal::Unknown,
        Refusal::Inferred,
        Refusal::Busy,
        Refusal::Gone,
        Refusal::Changed,
        Refusal::Failed,
        Refusal::PartialWrite,
        Refusal::SecretPrompt,
        Refusal::SoftwareFlow,
        Refusal::Transferring,
        Refusal::Retargeted,
        Refusal::PromptMoved,
    ]
    .map(Refusal::reason);
    for (i, a) in reasons.iter().enumerate() {
        for b in &reasons[i + 1..] {
            assert_ne!(a, b);
        }
    }
}

#[test]
fn a_running_process_alone_is_no_reason_to_send() {
    let running = AgentState::launched(HostTime(0))
        .apply(Evidence::Process(stamp(1), ProcessReport::Running));
    assert_eq!(check(&running), Err(Refusal::Unknown));
}

/// Rule 4 (#1181): a hook's Needs input no longer holds the activity, but
/// Send text stays refused until a later hook or an OSC 7501 `working`.
#[test]
fn a_hooks_needs_input_holds_send_text_until_a_hook_or_an_osc_working() {
    use crate::agent_status::Outcome;
    let working = Evidence::Hook(stamp(1), HookReport::Working);
    let asks = Evidence::Hook(
        stamp(2),
        HookReport::NeedsInput(Some(InputKind::Permission)),
    );
    let osc = |seq, state| Evidence::Osc7501(stamp(seq), state);
    let asked = after(AgentState::launched(HostTime(0)), &[working, asks]);
    // Without a `working`, whatever OSC 7501 shows.
    for state in [
        StatusState::Idle,
        StatusState::Done,
        StatusState::Blocked(None),
    ] {
        let state = after(asked, &[osc(1, state)]);
        assert_eq!(
            check_user_send(&state),
            Err(Refusal::NeedsInput),
            "{state:?}"
        );
        assert!(check(&state).is_err());
    }
    let approved = after(asked, &[says(1, 3, StatusState::Working)]);
    assert_eq!(approved.activity(), Activity::Working);
    assert_eq!(check_user_send(&approved), Ok(()));
    assert_eq!(check(&approved), Err(Refusal::Advisory));
    // A `working` that came before the question does not answer it.
    let before = after(
        AgentState::launched(HostTime(0)),
        &[working, osc(1, StatusState::Working), asks],
    );
    assert_eq!(before.activity(), Activity::Working);
    assert_eq!(check_user_send(&before), Err(Refusal::NeedsInput));
    assert!(check(&before).is_err());
    // A later hook says otherwise.
    for report in [
        HookReport::Working,
        HookReport::Idle,
        HookReport::TurnEnded(Outcome::Completed),
        HookReport::Cancelled,
    ] {
        let state = after(before, &[Evidence::Hook(stamp(3), report)]);
        assert_eq!(check_user_send(&state), Ok(()), "{report:?}");
    }
    // The process took the question with it.
    let exited = after(
        before,
        &[Evidence::Process(
            stamp(1),
            ProcessReport::Exited(ExitCause::Exited { code: 0 }),
        )],
    );
    assert_eq!(check_user_send(&exited), Err(Refusal::Unknown));
}

#[test]
fn a_forged_working_over_a_screen_prompt_opens_neither_gate_under_a_hook() {
    let state = after(
        AgentState::launched(HostTime(0)),
        &[
            Evidence::Hook(stamp(1), HookReport::Working),
            Evidence::Screen(stamp(1), ScreenReport::NeedsInput(None)),
            Evidence::Osc7501(stamp(1), StatusState::Working),
        ],
    );
    assert_eq!(state.activity(), Activity::NeedsInput);
    assert_eq!(check(&state), Err(Refusal::NeedsInput));
    assert_eq!(check_user_send(&state), Err(Refusal::NeedsInput));
    let approved = after(state, &[Evidence::Screen(stamp(2), ScreenReport::Working)]);
    assert_eq!(approved.activity(), Activity::Working);
    assert_eq!(check_user_send(&approved), Ok(()));
}

fn timed(seq: u64, ms: u64) -> Stamp {
    Stamp {
        seq,
        at: HostTime(ms),
    }
}

fn asks_by_hook(seq: u64, ms: u64) -> Evidence {
    Evidence::Hook(
        timed(seq, ms),
        HookReport::NeedsInput(Some(InputKind::Permission)),
    )
}

fn says(seq: u64, ms: u64, state: StatusState) -> Evidence {
    Evidence::Osc7501(timed(seq, ms), state)
}

/// Hooks and the pane's reports come by different paths, so the order they are
/// applied in says nothing: only their times do (#1181).
#[test]
fn only_a_working_received_after_a_hooks_question_opens_the_gate() {
    let working = StatusState::Working;
    let mut state = AgentState::launched(HostTime(0)).apply(asks_by_hook(1, 100));
    // From before the question, or of the same millisecond.
    for (seq, ms) in [(1, 99), (2, 100)] {
        state = state.apply(says(seq, ms, working));
        assert_eq!(check_user_send(&state), Err(Refusal::NeedsInput), "{ms}");
    }
    // Nor does anything the screen shows.
    for (seq, report) in [
        (1, ScreenReport::Working),
        (2, ScreenReport::Idle),
        (3, ScreenReport::TurnEnded),
    ] {
        state = state.apply(Evidence::Screen(timed(seq, 200), report));
        assert_eq!(
            check_user_send(&state),
            Err(Refusal::NeedsInput),
            "{report:?}"
        );
    }
    assert_eq!(check_user_send(&state.apply(says(3, 101, working))), Ok(()));
    // A question that arrives after a newer `working` holds until the program
    // says it again.
    let late = after(
        AgentState::launched(HostTime(0)),
        &[says(1, 101, working), asks_by_hook(1, 100)],
    );
    assert_eq!(check_user_send(&late), Err(Refusal::NeedsInput));
    assert_eq!(check_user_send(&late.apply(says(2, 102, working))), Ok(()));
}

#[test]
fn a_hooks_turn_end_from_before_an_osc_question_does_not_open_the_gate() {
    use crate::agent_status::Outcome;
    let asked = AgentState::launched(HostTime(0)).apply(says(
        1,
        100,
        StatusState::Blocked(Some(InputKind::Permission)),
    ));
    for report in [
        HookReport::TurnEnded(Outcome::Completed),
        HookReport::TurnEnded(Outcome::Failed),
        HookReport::Cancelled,
    ] {
        for ms in [99, 100] {
            let state = asked.apply(Evidence::Hook(timed(1, ms), report));
            // The status still follows the hook (module rule 1).
            assert_eq!(state.activity(), Activity::Idle, "{report:?}");
            assert_eq!(
                check_user_send(&state),
                Err(Refusal::NeedsInput),
                "{report:?} {ms}"
            );
            // Screen reports answer nothing either.
            let shown = state.apply(Evidence::Screen(timed(1, 200), ScreenReport::Working));
            assert_eq!(check_user_send(&shown), Err(Refusal::NeedsInput));
            // A later report of OSC 7501 does, and so does a later hook.
            let said = state.apply(says(2, 101, StatusState::Idle));
            assert_eq!(check_user_send(&said), Ok(()), "{report:?}");
            let hooked = state.apply(Evidence::Hook(timed(2, 101), HookReport::Idle));
            assert_eq!(check_user_send(&hooked), Ok(()), "{report:?}");
        }
        let state = asked.apply(Evidence::Hook(timed(1, 101), report));
        assert_eq!(check_user_send(&state), Ok(()), "{report:?}");
    }
}

/// A saved host's hooks are stamped by that host's clock, which says nothing
/// about when this one read a report.
#[test]
fn across_two_clocks_no_time_opens_the_gate() {
    use crate::agent_status::Outcome;
    let launched = AgentState::launched(HostTime(0)).with_hooks_on_another_clock();
    let asked = after(
        launched,
        &[asks_by_hook(1, 100), says(1, 900, StatusState::Working)],
    );
    assert_eq!(check_user_send(&asked), Err(Refusal::NeedsInput));
    let answered = asked.apply(Evidence::Hook(timed(2, 101), HookReport::Working));
    assert_eq!(check_user_send(&answered), Ok(()));
    // Nor does a hook's turn end answer what OSC 7501 asks; OSC 7501 does.
    let asked = after(
        launched,
        &[
            says(1, 100, StatusState::Blocked(None)),
            Evidence::Hook(timed(1, 900), HookReport::TurnEnded(Outcome::Completed)),
        ],
    );
    assert_eq!(check_user_send(&asked), Err(Refusal::NeedsInput));
    let answered = asked.apply(says(2, 101, StatusState::Working));
    assert_eq!(check_user_send(&answered), Ok(()));
}

/// The user's own CLI takes their snippets and broadcasts, but no automatic
/// answer to its question, nor input while a question may be hidden.
#[test]
fn an_agent_typed_by_hand_refuses_a_question_and_an_unsure_status() {
    let found = || AgentState::discovered(HostTime(0));
    let osc = |seq, state| Evidence::Osc7501(stamp(seq), state);
    let screen = |seq, report| Evidence::Screen(stamp(seq), report);
    let asks = StatusState::Blocked(Some(InputKind::Permission));
    for (seen, verdict) in [
        (vec![], Err(Refusal::Unknown)),
        (vec![osc(1, StatusState::Idle)], Ok(())),
        (vec![osc(1, StatusState::Working)], Ok(())),
        (vec![osc(1, asks)], Err(Refusal::NeedsInput)),
        (vec![osc(1, asks), osc(2, StatusState::Working)], Ok(())),
        (
            vec![osc(1, StatusState::Idle), osc(2, StatusState::Clear)],
            Err(Refusal::Unknown),
        ),
        (vec![screen(1, ScreenReport::Idle)], Ok(())),
        (
            vec![screen(1, ScreenReport::NeedsInput(None))],
            Err(Refusal::NeedsInput),
        ),
    ] {
        assert_eq!(check_observed(&after(found(), &seen)), verdict, "{seen:?}");
    }
    let idle = after(found(), &[osc(1, StatusState::Idle)]);
    assert_eq!(
        check_observed(&idle.mark_gap(Source::Osc7501)),
        Err(Refusal::Stale)
    );
}
