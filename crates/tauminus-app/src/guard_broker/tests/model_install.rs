// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Every ordering of the results of an install, through the real `Install`:
//! nothing is written before the consent, a mismatch never publishes, a
//! background run never writes, the partial file never outlives the install,
//! a moved-aside file that is not the named one is never removed before it is
//! back, and one that remains is named.

use std::collections::BTreeSet;

use crate::guard_broker::install::{
    Aside, Event, ExecVerdict, FileId, Install, InstallOutcome, Origin, Plan, Published, PutBack,
    Rejected, Step, TargetFile,
};
use tauminus_domain::HostId;

// -- the install --

fn plan() -> Plan {
    Plan {
        host: HostId::parse("web").unwrap(),
        account: "1000".to_owned(),
        version: "1.2.3".to_owned(),
        sha256: "ab".repeat(32),
        size: 10,
        home: "/home/a".to_owned(),
        folders: vec![
            "/home/a/.local".to_owned(),
            "/home/a/.local/share".to_owned(),
            "/home/a/.local/share/tauminus".to_owned(),
            "/home/a/.local/share/tauminus/guard".to_owned(),
            "/home/a/.local/share/tauminus/guard/1.2.3".to_owned(),
        ],
        path: "/home/a/.local/share/tauminus/guard/1.2.3/tauminus-guard".to_owned(),
        partial: "/home/a/.local/share/tauminus/guard/1.2.3/tauminus-guard.partial-0".to_owned(),
        binding: "login-a".to_owned(),
        replaces: None,
    }
}

/// The file an offer named as failed, and another one.
const FAILED: FileId = FileId {
    size: 7,
    modified: Some(100),
    uid: Some(1000),
    mode: Some(0o700),
};
const OTHER: FileId = FileId {
    size: 7,
    modified: Some(101),
    uid: Some(1000),
    mode: Some(0o700),
};

/// The plans an install runs on: one that creates the file, one that
/// replaces the failed file the offer named.
fn plans() -> [Plan; 2] {
    [
        plan(),
        Plan {
            replaces: Some(FAILED),
            ..plan()
        },
    ]
}

fn events() -> Vec<Event> {
    let good = "ab".repeat(32);
    vec![
        Event::Consented(true),
        Event::Consented(false),
        Event::FolderOk,
        Event::FolderUnsafe,
        Event::FolderFailed,
        Event::Uploaded(good.clone()),
        Event::Uploaded("cd".repeat(32)),
        Event::UploadFailed { left: false },
        Event::UploadFailed { left: true },
        Event::Target(TargetFile::Absent),
        Event::Target(TargetFile::Failed(FAILED)),
        Event::Target(TargetFile::Failed(OTHER)),
        Event::Target(TargetFile::Changed),
        Event::Target(TargetFile::Unsafe),
        Event::Exec(ExecVerdict::Ok),
        Event::Exec(ExecVerdict::NoExec),
        Event::Exec(ExecVerdict::Bad),
        Event::Published(Published::Done),
        Event::Published(Published::Taken { left: false }),
        Event::Published(Published::Taken { left: true }),
        Event::Published(Published::Failed { left: false }),
        Event::Published(Published::Failed { left: true }),
        moved(Aside::Named),
        moved(Aside::Other),
        moved(Aside::Gone),
        moved(Aside::Failed),
        moved(Aside::Unknown),
        Event::PutBack(PutBack::Back),
        Event::PutBack(PutBack::Taken),
        Event::PutBack(PutBack::Failed),
        Event::Cleared(true),
        Event::Cleared(false),
        Event::Swept,
        Event::Discarded(true),
        Event::Discarded(false),
        Event::Final(ExecVerdict::Ok),
        Event::Final(ExecVerdict::Bad),
    ]
}

const ASIDE: &str = "/home/a/.local/share/tauminus/guard/1.2.3/tauminus-guard.failed-1-0";

fn moved(found: Aside) -> Event {
    Event::MovedAside {
        to: ASIDE.to_owned(),
        found,
    }
}

/// What the steps of one install have added up to, for the invariants.
#[derive(Clone, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "what the steps have added up to"
)]
struct Trace {
    consented: bool,
    uploaded: bool,
    partial_exists: bool,
    digest_ok: bool,
    exec_ok: bool,
    target: Option<TargetFile>,
    publishing: bool,
    /// The file the plan replaces.
    replaces: Option<FileId>,
    /// The step in flight, which the next event answers.
    asked: Option<&'static str>,
    /// A file was moved aside and its moved-aside name is not removed.
    aside: bool,
    /// What moved aside is the failed file the offer named.
    named: bool,
    /// Another's file is only at the moved-aside name: not back yet.
    displaced: bool,
}

fn observe(step: &Step, event_before: &Event, trace: &mut Trace, origin: Origin) {
    trace.asked = match step {
        Step::MoveAside => Some("move"),
        Step::PutBack => Some("put back"),
        Step::Clear => Some("clear"),
        _ => None,
    };
    // The event that led to `step` decides what it may be.
    match step {
        Step::Consent => assert_eq!(origin, Origin::User),
        Step::Folder(_) => assert!(trace.consented, "a folder before the consent"),
        Step::Sweep => assert!(trace.consented, "a removal before the consent"),
        Step::Upload => {
            assert!(trace.consented, "an upload before the consent");
            trace.partial_exists = true;
        }
        Step::Exec => {
            assert!(
                trace.partial_exists && trace.digest_ok,
                "ran an unverified file"
            );
        }
        Step::Inspect => assert!(trace.exec_ok),
        Step::MoveAside => {
            assert!(trace.consented && trace.digest_ok && trace.exec_ok);
            // Only the file the offer named, failing again, under a click.
            match trace.target {
                Some(TargetFile::Failed(id)) => {
                    assert_eq!(origin, Origin::User, "moved by a background run");
                    assert_eq!(trace.replaces, Some(id), "moved another file");
                }
                other => panic!("moved {other:?} aside"),
            }
        }
        Step::Publish => {
            assert!(trace.consented && trace.digest_ok && trace.exec_ok);
            // Created only where the offer saw nothing, and over the named
            // file only once that file, seen where it was moved, is the one.
            match trace.target {
                Some(TargetFile::Absent) => {
                    assert!(
                        trace.replaces.is_none() && !trace.aside,
                        "created over a named file"
                    );
                }
                Some(TargetFile::Failed(id)) => {
                    assert!(
                        origin == Origin::User && trace.aside && trace.named,
                        "published where the named file was not moved aside"
                    );
                    assert_eq!(trace.replaces, Some(id), "replaced another file");
                }
                other => panic!("published over {other:?}"),
            }
            trace.publishing = true;
            trace.partial_exists = false;
        }
        Step::PutBack => assert!(trace.aside, "put back what was never moved"),
        Step::Clear => {
            assert!(trace.aside, "cleared what was never moved");
            assert!(!trace.displaced, "removed another's file that is not back");
        }
        Step::Discard => {
            assert!(trace.partial_exists, "discarded a file never written");
            trace.partial_exists = false;
        }
        Step::Final => assert!(trace.publishing),
        Step::Done(outcome) => {
            assert!(
                !trace.aside
                    || matches!(outcome, InstallOutcome::Aside { path, .. } if path == ASIDE),
                "ended with a moved-aside file it does not name: {outcome:?}"
            );
            assert!(
                !trace.partial_exists
                    || matches!(event_before, Event::UploadFailed { left: false })
                    || matches!(outcome, InstallOutcome::Left { .. })
                    || matches!(outcome, InstallOutcome::Aside { cause, .. }
                        if matches!(**cause, InstallOutcome::Left { .. })),
                "ended with the partial file left: {outcome:?}"
            );
            if outcome.installed() {
                assert!(trace.consented && trace.digest_ok && trace.exec_ok && trace.publishing);
            }
            if origin == Origin::Background {
                assert!(!trace.consented && !trace.uploaded);
            }
        }
    }
}

fn learn(event: &Event, trace: &mut Trace) {
    // What a move, a put back and a removal did, only when they were asked.
    match (trace.asked, event) {
        (Some("move"), Event::MovedAside { to, found }) => {
            assert_eq!(to, ASIDE);
            if matches!(found, Aside::Named | Aside::Other | Aside::Unknown) {
                trace.aside = true;
                trace.named = *found == Aside::Named;
                trace.displaced = !trace.named;
            }
        }
        (Some("put back"), Event::PutBack(PutBack::Back)) => trace.displaced = false,
        (Some("clear"), Event::Cleared(true)) => trace.aside = false,
        _ => {}
    }
    match event {
        Event::Consented(ok) => trace.consented = trace.consented || *ok,
        Event::Uploaded(digest) => {
            trace.uploaded = true;
            trace.digest_ok = *digest == "ab".repeat(32);
        }
        Event::Exec(verdict) => trace.exec_ok = *verdict == ExecVerdict::Ok,
        Event::Target(found) => trace.target = Some(*found),
        _ => {}
    }
}

/// Every order of results the host may give, whatever step is in flight, up
/// to depth 5: an out-of-order result never yields a write.
#[test]
fn every_ordering_of_install_events_up_to_depth_5_keeps_its_invariants() {
    fn go(machine: &Install, trace: &Trace, origin: Origin, events: &[Event], depth: usize) {
        if depth == 0 {
            return;
        }
        for event in events {
            let mut machine = machine_clone(machine);
            let mut trace = trace.clone();
            learn(event, &mut trace);
            let step = machine.next(event.clone());
            observe(&step, event, &mut trace, origin);
            if !matches!(step, Step::Done(_)) {
                go(&machine, &trace, origin, events, depth - 1);
            }
        }
    }
    let events = events();
    for (origin, plan) in [Origin::User, Origin::Background]
        .into_iter()
        .flat_map(|origin| plans().map(|plan| (origin, plan)))
    {
        let mut trace = Trace {
            replaces: plan.replaces,
            ..Trace::default()
        };
        let mut machine = Install::new(plan, origin);
        let step = machine.next(Event::Start);
        observe(&step, &Event::Start, &mut trace, origin);
        if matches!(step, Step::Done(_)) {
            assert_eq!(origin, Origin::Background);
            assert_eq!(
                step,
                Step::Done(InstallOutcome::Rejected(Rejected::NotAsked))
            );
            continue;
        }
        go(&machine, &trace, origin, &events, 5);
    }
}

fn machine_clone(machine: &Install) -> Install {
    machine.clone()
}

/// The host answering each step as it may, all the way to the end: every
/// path of an install, with the outcome each one comes to.
#[test]
fn every_complete_install_ends_with_a_known_outcome_and_no_partial_file() {
    fn answers(step: &Step) -> Vec<Event> {
        let good = "ab".repeat(32);
        match step {
            Step::Consent => vec![Event::Consented(true), Event::Consented(false)],
            Step::Folder(_) => vec![Event::FolderOk, Event::FolderUnsafe, Event::FolderFailed],
            Step::Upload => vec![
                Event::Uploaded(good),
                Event::Uploaded("cd".repeat(32)),
                Event::UploadFailed { left: false },
                Event::UploadFailed { left: true },
            ],
            Step::Inspect => vec![
                Event::Target(TargetFile::Absent),
                Event::Target(TargetFile::Failed(FAILED)),
                Event::Target(TargetFile::Failed(OTHER)),
                Event::Target(TargetFile::Changed),
                Event::Target(TargetFile::Unsafe),
            ],
            Step::Exec => vec![
                Event::Exec(ExecVerdict::Ok),
                Event::Exec(ExecVerdict::NoExec),
                Event::Exec(ExecVerdict::Bad),
            ],
            Step::MoveAside => vec![
                moved(Aside::Named),
                moved(Aside::Other),
                moved(Aside::Gone),
                moved(Aside::Failed),
                moved(Aside::Unknown),
            ],
            Step::Publish => vec![
                Event::Published(Published::Done),
                Event::Published(Published::Taken { left: false }),
                Event::Published(Published::Taken { left: true }),
                Event::Published(Published::Failed { left: false }),
                Event::Published(Published::Failed { left: true }),
            ],
            Step::PutBack => vec![
                Event::PutBack(PutBack::Back),
                Event::PutBack(PutBack::Taken),
                Event::PutBack(PutBack::Failed),
            ],
            Step::Clear => vec![Event::Cleared(true), Event::Cleared(false)],
            Step::Sweep => vec![Event::Swept],
            Step::Discard => vec![Event::Discarded(true), Event::Discarded(false)],
            Step::Final => vec![
                Event::Final(ExecVerdict::Ok),
                Event::Final(ExecVerdict::Bad),
            ],
            Step::Done(_) => Vec::new(),
        }
    }
    fn go(
        machine: &Install,
        step: &Step,
        trace: &Trace,
        last: &Event,
        ends: &mut BTreeSet<String>,
    ) {
        if let Step::Done(outcome) = step {
            ends.insert(format!("{outcome:?}"));
            return;
        }
        for event in answers(step) {
            let mut machine = machine.clone();
            let mut trace = trace.clone();
            learn(&event, &mut trace);
            let next = machine.next(event.clone());
            observe(&next, &event, &mut trace, Origin::User);
            go(&machine, &next, &trace, &event, ends);
        }
        let _ = last;
    }
    let mut ends = BTreeSet::new();
    for plan in plans() {
        let mut trace = Trace {
            replaces: plan.replaces,
            ..Trace::default()
        };
        let mut machine = Install::new(plan, Origin::User);
        let step = machine.next(Event::Start);
        observe(&step, &Event::Start, &mut trace, Origin::User);
        go(&machine, &step, &trace, &Event::Start, &mut ends);
    }
    for outcome in [
        "Installed",
        "Rejected(TargetChanged)",
        "Left",
        "Aside { path: \"/home/a/.local/share/tauminus/guard/1.2.3/tauminus-guard.failed-1-0\", cause: Installed",
        "Aside { path: \"/home/a/.local/share/tauminus/guard/1.2.3/tauminus-guard.failed-1-0\", cause: Rejected(TargetChanged)",
        "Aside { path: \"/home/a/.local/share/tauminus/guard/1.2.3/tauminus-guard.failed-1-0\", cause: Failed(Rename)",
        "Corrupted",
        "NoExec",
        "CheckFailed",
        "Unsafe",
        "Failed(Record)",
        "Failed(Folder)",
        "Failed(Upload)",
        "Failed(Rename)",
    ] {
        assert!(
            ends.iter().any(|end| end.starts_with(outcome)),
            "{outcome} is never reached: {ends:?}"
        );
    }
}
