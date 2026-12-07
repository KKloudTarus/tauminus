// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Every change an install makes to the host is bounded by the case the user
//! confirmed, checked on the host right before the change: the sweep removes
//! only files with the exact partial or moved-aside name, and the publish
//! replaces only the failed file the offer named, while it still fails its
//! check. The publish is a link the host refuses while anything is at the
//! path, so a file that arrives at any moment before it stays, the same file.

use std::sync::{Arc, Mutex};

use super::fake_host::{Fault, NOW, Node, Rig, UID, helper_dir, helper_path, host, rig};
use crate::guard_broker::install::{
    FileId, HelperStatus, InstallOffer, InstallOutcome, InstallRequest, Origin, Plan, Rejected,
    aside_time, is_partial_name, new_aside_name, new_partial_name, offer_digest,
};
use crate::ports::{HostAction, Transport};

async fn offer(rig: &Rig) -> InstallOffer {
    match rig.installer.status(&host()).await {
        HelperStatus::Unavailable {
            offer: Some(offer), ..
        } => *offer,
        other => panic!("no offer: {other:?}"),
    }
}

fn request(offer: &InstallOffer) -> InstallRequest {
    InstallRequest {
        host: offer.host.clone(),
        digest: offer.digest.clone(),
        confirm_name: None,
    }
}

/// The folders down to the version's, private to the account.
fn folders(rig: &Rig) {
    let version = helper_dir();
    let mut at = super::fake_host::HOME.to_owned();
    for part in version
        .trim_start_matches(super::fake_host::HOME)
        .split('/')
        .filter(|part| !part.is_empty())
    {
        at = format!("{at}/{part}");
        rig.fs.set(
            &at,
            Node::Dir {
                mode: 0o700,
                uid: UID,
            },
        );
    }
}

fn file(bytes: &[u8]) -> Node {
    Node::File {
        bytes: bytes.to_vec(),
        mode: 0o700,
        uid: UID,
    }
}

/// The bytes at the helper's path, and when they last changed.
fn target(rig: &Rig) -> Option<(Vec<u8>, u64)> {
    let path = helper_path();
    let Node::File { bytes, .. } = rig.fs.node(&path)? else {
        panic!("not a file");
    };
    let modified = rig.fs.state().mtimes.get(&path).copied().unwrap_or(NOW);
    Some((bytes, modified))
}

/// A file was moved aside from the helper's path, and the partial linked
/// there.
fn replaced(rig: &Rig) -> bool {
    rig.fs
        .writes()
        .iter()
        .any(|write| write.starts_with(&format!("move {} ", helper_path())))
        && published(rig)
}

/// The partial was linked to the helper's path.
fn published(rig: &Rig) -> bool {
    rig.fs
        .writes()
        .iter()
        .any(|write| write.starts_with("link ") && write.contains(".partial-"))
}

/// How many times the file at the helper's path was run.
fn runs_of_target(rig: &Rig) -> usize {
    let path = helper_path();
    rig.commands
        .ran
        .lock()
        .unwrap()
        .iter()
        .filter(|argv| argv.len() == 2 && argv[0] == path && argv[1] == "version")
        .count()
}

/// A host with a damaged helper of this version at the path, and the offer
/// to replace it.
async fn damaged(rig: &Rig) -> InstallOffer {
    folders(rig);
    rig.fs.set(&helper_path(), file(b"damaged"));
    rig.fs.set_mtime(&helper_path(), NOW - 600);
    let offer = offer(rig).await;
    assert!(
        offer
            .steps
            .iter()
            .any(|step| step.action.starts_with("posix-rename")),
        "{:#?}",
        offer.steps
    );
    offer
}

/// Another desktop installs a working helper at the path.
fn install_elsewhere(rig: &Rig) {
    rig.fs.set(&helper_path(), file(&rig.bytes));
    rig.fs.set_mtime(&helper_path(), NOW - 5);
}

// -- the sweep --

#[test]
fn a_partial_name_is_the_prefix_and_exactly_16_lower_case_hex_digits() {
    for name in [
        "tauminus-guard.partial-0123456789abcdef",
        "tauminus-guard.partial-aaaaaaaaaaaaaaaa",
        "tauminus-guard.partial-0000000000000000",
    ] {
        assert!(is_partial_name(name), "{name}");
    }
    for name in [
        "tauminus-guard.partial-backup",
        "tauminus-guard.partial-",
        "tauminus-guard.partial-0123456789abcde",
        "tauminus-guard.partial-0123456789abcdef0",
        "tauminus-guard.partial-0123456789ABCDEF",
        "tauminus-guard.partial-0123456789abcdeF",
        "tauminus-guard.partial-0123456789abcdef.bak",
        "tauminus-guard.partial-0123456789abcdef~",
        "tauminus-guard.partial-0123456789abcdef/x",
        "tauminus-guard.partial-gggggggggggggggg",
        "tauminus-guard.partial- 123456789abcdef",
        "x-tauminus-guard.partial-0123456789abcdef",
        "tauminus-guard",
    ] {
        assert!(!is_partial_name(name), "{name}");
    }
}

#[test]
fn every_partial_name_an_install_makes_is_one_the_sweep_matches() {
    for _ in 0..1000 {
        let name = new_partial_name();
        assert!(is_partial_name(&name), "{name}");
    }
}

#[tokio::test]
async fn the_sweep_leaves_every_old_file_whose_name_is_not_exactly_a_partial_name() {
    let rig = rig();
    folders(&rig);
    let version = helper_dir();
    let stale = format!("{version}/tauminus-guard.partial-0123456789abcdef");
    let kept: Vec<String> = [
        "tauminus-guard.partial-backup",
        "tauminus-guard.partial-0123456789abcde",
        "tauminus-guard.partial-0123456789abcdef0",
        "tauminus-guard.partial-0123456789ABCDEF",
        "tauminus-guard.partial-0123456789abcdef.bak",
    ]
    .iter()
    .map(|name| format!("{version}/{name}"))
    .collect();
    for path in kept.iter().chain([&stale]) {
        rig.fs.set(path, file(b"x"));
        rig.fs.set_mtime(path, NOW - 7200);
    }
    let outcome = rig
        .installer
        .install(request(&offer(&rig).await), Origin::User)
        .await;
    assert!(outcome.installed(), "{outcome:?}");
    assert!(rig.fs.node(&stale).is_none(), "a stale partial stays");
    for path in &kept {
        assert!(rig.fs.node(path).is_some(), "{path} was removed");
    }
    // One `rm`, of the stale partial: nothing else was asked of the host.
    let removed: Vec<Vec<String>> = rig
        .commands
        .ran
        .lock()
        .unwrap()
        .iter()
        .filter(|argv| argv.first().is_some_and(|word| word == "rm"))
        .cloned()
        .collect();
    assert_eq!(
        removed,
        [vec![
            "rm".to_owned(),
            "-f".to_owned(),
            "--".to_owned(),
            stale.clone()
        ]]
    );
}

#[test]
fn a_moved_aside_name_is_the_prefix_the_seconds_and_16_lower_case_hex_digits() {
    assert_eq!(
        aside_time("tauminus-guard.failed-1700000000-0123456789abcdef"),
        Some(1_700_000_000)
    );
    assert_eq!(
        aside_time("tauminus-guard.failed-0-aaaaaaaaaaaaaaaa"),
        Some(0)
    );
    for name in [
        "tauminus-guard.failed-",
        "tauminus-guard.failed-1700000000",
        "tauminus-guard.failed-1700000000-",
        "tauminus-guard.failed-0123456789abcdef",
        "tauminus-guard.failed-1700000000-0123456789abcde",
        "tauminus-guard.failed-1700000000-0123456789abcdef0",
        "tauminus-guard.failed-1700000000-0123456789ABCDEF",
        "tauminus-guard.failed-1700000000-0123456789abcdef.bak",
        "tauminus-guard.failed-1700000000-0123456789abcdef/x",
        "tauminus-guard.failed-01700000000-0123456789abcdef",
        "tauminus-guard.failed-+1700000000-0123456789abcdef",
        "tauminus-guard.failed--1-0123456789abcdef",
        "tauminus-guard.failed-99999999999999999999-0123456789abcdef",
        "tauminus-guard.failed-1700000000-1-0123456789abcdef",
        "x-tauminus-guard.failed-1700000000-0123456789abcdef",
        "tauminus-guard.partial-0123456789abcdef",
    ] {
        assert_eq!(aside_time(name), None, "{name}");
    }
}

#[test]
fn every_moved_aside_name_an_install_makes_is_one_the_sweep_matches() {
    for _ in 0..1000 {
        let name = new_aside_name(NOW);
        assert_eq!(aside_time(&name), Some(NOW), "{name}");
        assert!(!is_partial_name(&name), "{name}");
    }
}

/// A moved-aside file is as old as the time in its name: a rename keeps the
/// modification time of the file it moves.
#[tokio::test]
async fn the_sweep_removes_only_old_moved_aside_files_of_the_account() {
    let rig = rig();
    folders(&rig);
    let version = helper_dir();
    let name = |seconds: u64| format!("{version}/tauminus-guard.failed-{seconds}-0123456789abcdef");
    let old = name(NOW - 7200);
    rig.fs.set(&old, file(b"x"));
    let young = name(NOW - 60);
    rig.fs.set(&young, file(b"x"));
    rig.fs.set_mtime(&young, NOW - 7200);
    let ahead = name(NOW + 7200);
    rig.fs.set(&ahead, file(b"x"));
    let theirs = name(NOW - 7201);
    rig.fs.set(
        &theirs,
        Node::File {
            bytes: b"x".to_vec(),
            mode: 0o700,
            uid: 0,
        },
    );
    let link = name(NOW - 7202);
    rig.fs.set(&link, Node::Link);
    let odd = format!(
        "{version}/tauminus-guard.failed-{}-0123456789ABCDEF",
        NOW - 7200
    );
    rig.fs.set(&odd, file(b"x"));
    rig.fs.set_mtime(&odd, NOW - 7200);
    let outcome = rig
        .installer
        .install(request(&offer(&rig).await), Origin::User)
        .await;
    assert!(outcome.installed(), "{outcome:?}");
    assert!(rig.fs.node(&old).is_none(), "an old moved-aside file stays");
    for path in [&young, &ahead, &theirs, &link, &odd] {
        assert!(rig.fs.node(path).is_some(), "{path} was removed");
    }
    let removed: Vec<Vec<String>> = rig
        .commands
        .ran
        .lock()
        .unwrap()
        .iter()
        .filter(|argv| argv.first().is_some_and(|word| word == "rm"))
        .cloned()
        .collect();
    assert_eq!(
        removed,
        [vec![
            "rm".to_owned(),
            "-f".to_owned(),
            "--".to_owned(),
            old.clone()
        ]]
    );
}

// -- the replacement --

#[test]
fn the_offer_digest_holds_the_file_it_replaces() {
    let id = |modified| FileId {
        size: 7,
        modified: Some(modified),
        uid: Some(UID),
        mode: Some(0o700),
    };
    let plan = |replaces| Plan {
        host: host(),
        account: UID.to_string(),
        version: super::fake_host::VERSION.to_owned(),
        sha256: "ab".repeat(32),
        size: 4096,
        home: super::fake_host::HOME.to_owned(),
        folders: vec![helper_dir()],
        path: helper_path(),
        partial: format!("{}/tauminus-guard.partial-0000000000000000", helper_dir()),
        binding: "login-a".to_owned(),
        replaces,
    };
    // The same steps, so only the bound file differs.
    let steps = vec![HostAction::new(Transport::Sftp, "close /a")];
    let creates = offer_digest(&plan(None), 4, &steps);
    let one = offer_digest(&plan(Some(id(100))), 4, &steps);
    let other = offer_digest(&plan(Some(id(101))), 4, &steps);
    assert_ne!(creates, one);
    assert_ne!(one, other);
    assert_eq!(one, offer_digest(&plan(Some(id(100))), 4, &steps));
}

#[tokio::test]
async fn a_damaged_helper_the_offer_named_is_replaced_after_its_check_fails_again() {
    let rig = rig();
    let offer = damaged(&rig).await;
    let outcome = rig.installer.install(request(&offer), Origin::User).await;
    assert!(outcome.installed(), "{outcome:?}");
    assert_eq!(target(&rig).unwrap().0, rig.bytes);
    assert!(replaced(&rig));
    // Run again right before the move, then the published file.
    assert_eq!(runs_of_target(&rig), 2);
    // The failed file moved aside was run there, then its name removed.
    let writes = rig.fs.writes();
    let aside = moved_to(&rig).expect("nothing moved aside");
    assert!(writes.contains(&format!("sweep {aside}")), "{writes:?}");
    assert!(rig.fs.asides().is_empty(), "{:?}", rig.fs.asides());
    assert!(rig.fs.partials().is_empty(), "{:?}", rig.fs.partials());
    assert!(
        rig.commands
            .ran
            .lock()
            .unwrap()
            .contains(&vec![aside, "version".to_owned()])
    );
}

/// Where the last install moved the file at the helper's path, if it did.
fn moved_to(rig: &Rig) -> Option<String> {
    let prefix = format!("move {} ", helper_path());
    rig.fs
        .writes()
        .iter()
        .rev()
        .find_map(|write| write.strip_prefix(&prefix).map(str::to_owned))
}

/// What a broker running the helper at the path keeps of it: the inode and
/// the modification time, which it compares at every heartbeat.
fn broker_id(rig: &Rig) -> Option<(u64, u64)> {
    let inode = rig.fs.inode(&helper_path())?;
    Some((inode, target(rig)?.1))
}

type Hook = Box<dyn FnOnce() + Send>;

/// A hook that runs a whole install from another desktop of the same host,
/// on its own thread and runtime, and keeps its outcome.
fn another_desktop(rig: &Rig, offer: &InstallOffer) -> (Hook, Arc<Mutex<Option<InstallOutcome>>>) {
    let installer = rig.another_installer();
    let asked = request(offer);
    let done = Arc::new(Mutex::new(None));
    let slot = Arc::clone(&done);
    let hook = Box::new(move || {
        let outcome = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(installer.install(asked, Origin::User))
        })
        .join()
        .unwrap();
        *slot.lock().unwrap() = Some(outcome);
    });
    (hook, done)
}

/// The review's case: two desktops repair the same failed helper. A pauses
/// after its last check of the path; B installs a working helper; A resumes.
/// What A moves aside is B's helper, which goes back as the same file, and a
/// broker running it keeps its inode and time.
#[tokio::test]
async fn a_working_helper_installed_after_the_last_check_stays_the_same_file() {
    let rig = rig();
    let offer = damaged(&rig).await;
    let (b, b_done) = another_desktop(&rig, &offer);
    let fs = rig.fs.clone();
    let broker = Arc::new(Mutex::new(None));
    let seen = Arc::clone(&broker);
    let id = move |fs: &super::fake_host::FakeFs| {
        let inode = fs.inode(&helper_path())?;
        let modified = fs
            .state()
            .mtimes
            .get(&helper_path())
            .copied()
            .unwrap_or(NOW);
        Some((inode, modified))
    };
    rig.fs.state().before_move = Some(Box::new(move || {
        b();
        // B's helper is in place, and a broker starts on it.
        *seen.lock().unwrap() = id(&fs);
    }));
    let outcome = rig.installer.install(request(&offer), Origin::User).await;
    assert!(
        b_done.lock().unwrap().as_ref().unwrap().installed(),
        "{:?}",
        b_done.lock().unwrap()
    );
    assert_eq!(outcome, InstallOutcome::Rejected(Rejected::TargetChanged));
    // B's helper is at the path, the same inode and time the broker holds.
    let held = broker.lock().unwrap().expect("no helper after B");
    assert_eq!(broker_id(&rig), Some(held));
    assert_eq!(target(&rig).unwrap().0, rig.bytes);
    // A moved it aside, saw another file there, and linked it back; A's
    // partial was never linked, and nothing of A's is left.
    let aside = moved_to(&rig).expect("A moved nothing");
    let writes = rig.fs.writes();
    let back = format!("link {aside} {}", helper_path());
    assert!(writes.contains(&back), "{writes:?}");
    assert_eq!(
        writes
            .iter()
            .filter(|write| write.starts_with("link ") && write.contains(".partial-"))
            .count(),
        1,
        "only B's partial is linked: {writes:?}"
    );
    assert!(rig.fs.asides().is_empty(), "{:?}", rig.fs.asides());
    assert!(rig.fs.partials().is_empty(), "{:?}", rig.fs.partials());
}

/// A working helper that shows the named file's identity (size, time, owner,
/// mode) is caught where it was moved: its check passes there, so it goes
/// back, the same file.
#[tokio::test]
async fn a_working_file_with_the_named_identity_is_put_back_after_its_check_there() {
    let rig = rig();
    let offer = damaged(&rig).await;
    let fs = rig.fs.clone();
    let commands = Arc::clone(&rig.commands);
    let before = Arc::new(Mutex::new(None));
    let seen = Arc::clone(&before);
    rig.fs.state().before_move = Some(Box::new(move || {
        fs.set(&helper_path(), file(b"working"));
        fs.set_mtime(&helper_path(), NOW - 600);
        *commands.working.lock().unwrap() = None;
        *seen.lock().unwrap() = fs.inode(&helper_path());
    }));
    let outcome = rig.installer.install(request(&offer), Origin::User).await;
    assert_eq!(outcome, InstallOutcome::Rejected(Rejected::TargetChanged));
    assert_eq!(target(&rig), Some((b"working".to_vec(), NOW - 600)));
    assert_eq!(rig.fs.inode(&helper_path()), *before.lock().unwrap());
    assert!(!published(&rig), "{:?}", rig.fs.writes());
    let aside = moved_to(&rig).expect("nothing moved aside");
    assert!(
        rig.commands
            .ran
            .lock()
            .unwrap()
            .contains(&vec![aside, "version".to_owned()]),
        "not checked where it was moved"
    );
    assert!(rig.fs.asides().is_empty(), "{:?}", rig.fs.asides());
    assert!(rig.fs.partials().is_empty(), "{:?}", rig.fs.partials());
}

/// Another failed file arrives after the last check: its check fails where
/// it was moved, as the named file's would, and its identity is not the named
/// one, so it goes back, the same file, and nothing is published.
#[tokio::test]
async fn another_failed_file_moved_aside_is_put_back_by_its_identity() {
    let rig = rig();
    let offer = damaged(&rig).await;
    let fs = rig.fs.clone();
    let before = Arc::new(Mutex::new(None));
    let seen = Arc::clone(&before);
    rig.fs.state().before_move = Some(Box::new(move || {
        fs.set(&helper_path(), file(b"broken by another"));
        fs.set_mtime(&helper_path(), NOW - 30);
        *seen.lock().unwrap() = fs.inode(&helper_path());
    }));
    let outcome = rig.installer.install(request(&offer), Origin::User).await;
    assert_eq!(outcome, InstallOutcome::Rejected(Rejected::TargetChanged));
    assert_eq!(
        target(&rig),
        Some((b"broken by another".to_vec(), NOW - 30))
    );
    assert_eq!(rig.fs.inode(&helper_path()), *before.lock().unwrap());
    assert!(!published(&rig), "{:?}", rig.fs.writes());
    assert!(rig.fs.asides().is_empty(), "{:?}", rig.fs.asides());
    assert!(rig.fs.partials().is_empty(), "{:?}", rig.fs.partials());
}

/// Two desktops create the helper where nothing is: both pass their last
/// look, and the host links only one. The other's file stays, the same one.
#[tokio::test]
async fn two_installs_on_an_empty_path_publish_exactly_one_helper() {
    let rig = rig();
    folders(&rig);
    let offer = offer(&rig).await;
    let (b, b_done) = another_desktop(&rig, &offer);
    let fs = rig.fs.clone();
    let after_b = Arc::new(Mutex::new(None));
    let seen = Arc::clone(&after_b);
    // Looks at the path: before the digest, before the link (inspect), then
    // the link's own look: B runs between A's last look and A's link.
    rig.fs.on_nth_lstat(
        &helper_path(),
        3,
        Box::new(move || {
            b();
            *seen.lock().unwrap() = fs.inode(&helper_path());
        }),
    );
    let outcome = rig.installer.install(request(&offer), Origin::User).await;
    assert!(b_done.lock().unwrap().as_ref().unwrap().installed());
    assert_eq!(outcome, InstallOutcome::Rejected(Rejected::TargetChanged));
    let held = after_b.lock().unwrap().expect("B published nothing");
    assert_eq!(rig.fs.inode(&helper_path()), Some(held));
    assert_eq!(target(&rig).unwrap().0, rig.bytes);
    let writes = rig.fs.writes();
    assert_eq!(
        writes
            .iter()
            .filter(|write| write.starts_with("link ") && write.contains(".partial-"))
            .count(),
        1,
        "{writes:?}"
    );
    assert!(rig.fs.partials().is_empty(), "{:?}", rig.fs.partials());
}

/// The file moved aside is another's, and by the time it goes back a third
/// file is at the path: the third stays, the moved file stays where it was
/// moved, the same file, and the install names that path.
#[tokio::test]
async fn a_file_that_cannot_go_back_stays_aside_and_is_named() {
    let rig = rig();
    let offer = damaged(&rig).await;
    let fs = rig.fs.clone();
    let bytes = rig.bytes.clone();
    let moved = Arc::new(Mutex::new(None));
    let seen = Arc::clone(&moved);
    rig.fs.state().before_move = Some(Box::new(move || {
        fs.set(&helper_path(), file(&bytes));
        fs.set_mtime(&helper_path(), NOW - 5);
        *seen.lock().unwrap() = fs.inode(&helper_path());
    }));
    let fs = rig.fs.clone();
    let third = Arc::new(Mutex::new(None));
    let put = Arc::clone(&third);
    rig.fs.state().on_move = Some(Box::new(move |_to: &str| {
        fs.set(&helper_path(), file(b"third"));
        *put.lock().unwrap() = fs.inode(&helper_path());
    }));
    let outcome = rig.installer.install(request(&offer), Origin::User).await;
    let aside = moved_to(&rig).expect("nothing moved aside");
    assert_eq!(
        outcome,
        InstallOutcome::Aside {
            path: aside.clone(),
            cause: Box::new(InstallOutcome::Rejected(Rejected::TargetChanged)),
        }
    );
    assert!(outcome.message().contains(&aside), "{}", outcome.message());
    assert!(!outcome.installed());
    // The third file is at the path, the moved one where it was moved.
    assert_eq!(rig.fs.inode(&helper_path()), *third.lock().unwrap());
    assert_eq!(rig.fs.inode(&aside), *moved.lock().unwrap());
    assert!(matches!(rig.fs.node(&aside), Some(Node::File { bytes, .. }) if bytes == rig.bytes));
    assert!(!published(&rig), "{:?}", rig.fs.writes());
    assert!(rig.fs.partials().is_empty(), "{:?}", rig.fs.partials());
    assert_eq!(rig.fs.asides(), [aside]);
}

/// The named file moved aside, and another install links its helper before
/// this one: that helper stays, and the failed file moved aside is removed.
#[tokio::test]
async fn the_failed_file_moved_aside_is_removed_when_another_helper_won() {
    let rig = rig();
    let offer = damaged(&rig).await;
    let fs = rig.fs.clone();
    let bytes = rig.bytes.clone();
    let theirs = Arc::new(Mutex::new(None));
    let put = Arc::clone(&theirs);
    rig.fs.state().on_move = Some(Box::new(move |_to: &str| {
        fs.set(&helper_path(), file(&bytes));
        fs.set_mtime(&helper_path(), NOW - 5);
        *put.lock().unwrap() = fs.inode(&helper_path());
    }));
    let outcome = rig.installer.install(request(&offer), Origin::User).await;
    assert_eq!(outcome, InstallOutcome::Rejected(Rejected::TargetChanged));
    assert_eq!(rig.fs.inode(&helper_path()), *theirs.lock().unwrap());
    assert_eq!(target(&rig), Some((rig.bytes.clone(), NOW - 5)));
    let aside = moved_to(&rig).expect("nothing moved aside");
    assert!(rig.fs.writes().contains(&format!("sweep {aside}")));
    assert!(rig.fs.asides().is_empty(), "{:?}", rig.fs.asides());
    assert!(rig.fs.partials().is_empty(), "{:?}", rig.fs.partials());
}

/// The link of the partial fails for another reason: the named file goes
/// back, the same file, and nothing is left aside.
#[tokio::test]
async fn a_failed_link_puts_the_named_file_back() {
    let rig = rig();
    let offer = damaged(&rig).await;
    let before = rig.fs.inode(&helper_path());
    rig.fs.state().faults.insert(Fault::Publish);
    let outcome = rig.installer.install(request(&offer), Origin::User).await;
    assert_eq!(
        outcome,
        InstallOutcome::Failed(crate::guard_broker::install::FailedAt::Rename)
    );
    assert_eq!(rig.fs.inode(&helper_path()), before);
    assert_eq!(target(&rig), Some((b"damaged".to_vec(), NOW - 600)));
    assert!(rig.fs.asides().is_empty(), "{:?}", rig.fs.asides());
    assert!(rig.fs.partials().is_empty(), "{:?}", rig.fs.partials());
}

/// A put back that fails leaves the named file where it was moved, and the
/// install names it.
#[tokio::test]
async fn a_put_back_that_fails_names_the_moved_file() {
    let rig = rig();
    let offer = damaged(&rig).await;
    {
        let mut state = rig.fs.state();
        state.faults.insert(Fault::Publish);
        state.faults.insert(Fault::PutBack);
    }
    let outcome = rig.installer.install(request(&offer), Origin::User).await;
    let aside = moved_to(&rig).expect("nothing moved aside");
    assert_eq!(
        outcome,
        InstallOutcome::Aside {
            path: aside.clone(),
            cause: Box::new(InstallOutcome::Failed(
                crate::guard_broker::install::FailedAt::Rename
            )),
        }
    );
    assert!(matches!(rig.fs.node(&aside), Some(Node::File { bytes, .. }) if bytes == b"damaged"));
    assert!(rig.fs.node(&helper_path()).is_none());
}

/// The brief's case: the offer named a damaged helper; another desktop
/// installs a working one; the original offer is confirmed. The working helper
/// is untouched, nothing is written or run, and the verdict the broker uses is
/// not dropped.
#[tokio::test]
async fn a_stale_offer_confirmed_after_a_working_helper_was_installed_leaves_it() {
    let rig = rig();
    let offer = damaged(&rig).await;
    install_elsewhere(&rig);
    *rig.locator.path.lock().unwrap() = Some(helper_path());
    let before = target(&rig);
    let outcome = rig.installer.install(request(&offer), Origin::User).await;
    assert_eq!(outcome, InstallOutcome::Rejected(Rejected::Differs));
    assert!(outcome.message().contains("Review the install again"));
    assert_eq!(target(&rig), before, "the working helper changed");
    assert!(rig.fs.writes().is_empty(), "{:?}", rig.fs.writes());
    assert!(
        rig.records.begun.lock().unwrap().is_empty(),
        "a consent was stored"
    );
    assert!(
        rig.commands
            .ran
            .lock()
            .unwrap()
            .iter()
            .all(|argv| argv[0] == "uname" || argv[0] == "id")
    );
    assert_eq!(
        *rig.locator.forgot.lock().unwrap(),
        0,
        "the kept verdict was dropped"
    );
    assert!(matches!(
        rig.installer.status(&host()).await,
        HelperStatus::Installed { .. }
    ));
}

/// The same, with the working helper installed after the consent was stored:
/// the look right before the rename sees another file.
#[tokio::test]
async fn a_working_helper_installed_after_the_consent_is_left_and_not_run() {
    let rig = rig();
    let offer = damaged(&rig).await;
    let fs = rig.fs.clone();
    let bytes = rig.bytes.clone();
    *rig.records.on_begin.lock().unwrap() = Some(Box::new(move || {
        fs.set(&helper_path(), file(&bytes));
        fs.set_mtime(&helper_path(), NOW - 5);
    }));
    let outcome = rig.installer.install(request(&offer), Origin::User).await;
    assert_eq!(outcome, InstallOutcome::Rejected(Rejected::TargetChanged));
    assert!(outcome.message().contains("Review the install again"));
    assert_eq!(target(&rig), Some((rig.bytes.clone(), NOW - 5)));
    assert!(!replaced(&rig) && !published(&rig), "{:?}", rig.fs.writes());
    assert!(rig.fs.partials().is_empty(), "{:?}", rig.fs.partials());
    assert_eq!(runs_of_target(&rig), 0, "another file was run");
}

/// The named file, unchanged, passes its check now (the cause of its failure
/// went away): it is a working helper and stays.
#[tokio::test]
async fn the_named_file_that_passes_its_check_again_is_left() {
    let rig = rig();
    let offer = damaged(&rig).await;
    let commands = Arc::clone(&rig.commands);
    *rig.records.on_begin.lock().unwrap() = Some(Box::new(move || {
        *commands.working.lock().unwrap() = None;
    }));
    let outcome = rig.installer.install(request(&offer), Origin::User).await;
    assert_eq!(outcome, InstallOutcome::Rejected(Rejected::TargetChanged));
    assert_eq!(target(&rig), Some((b"damaged".to_vec(), NOW - 600)));
    assert!(!replaced(&rig), "{:?}", rig.fs.writes());
    assert!(rig.fs.partials().is_empty(), "{:?}", rig.fs.partials());
    assert_eq!(runs_of_target(&rig), 1);
}

/// The file is swapped while its check runs: the look after the check sees
/// another identity.
#[tokio::test]
async fn a_file_swapped_while_its_check_runs_is_left() {
    let rig = rig();
    let offer = damaged(&rig).await;
    let fs = rig.fs.clone();
    // Looks at the path: before the digest, before the check, after it.
    rig.fs.on_nth_lstat(
        &helper_path(),
        3,
        Box::new(move || fs.set_mtime(&helper_path(), NOW - 1)),
    );
    let outcome = rig.installer.install(request(&offer), Origin::User).await;
    assert_eq!(outcome, InstallOutcome::Rejected(Rejected::TargetChanged));
    assert_eq!(target(&rig), Some((b"damaged".to_vec(), NOW - 1)));
    assert!(!replaced(&rig), "{:?}", rig.fs.writes());
    assert_eq!(runs_of_target(&rig), 1);
}

/// A check that could not reach the host is no failed check.
#[tokio::test]
async fn a_check_that_could_not_run_replaces_nothing() {
    let rig = rig();
    let offer = damaged(&rig).await;
    let commands = Arc::clone(&rig.commands);
    *rig.records.on_begin.lock().unwrap() = Some(Box::new(move || {
        *commands.unreachable.lock().unwrap() = Some(helper_path());
    }));
    let outcome = rig.installer.install(request(&offer), Origin::User).await;
    assert_eq!(outcome, InstallOutcome::Rejected(Rejected::TargetChanged));
    assert_eq!(target(&rig), Some((b"damaged".to_vec(), NOW - 600)));
    assert!(!replaced(&rig), "{:?}", rig.fs.writes());
}

/// The named file was removed after the consent: the install does not create
/// one in its place, since the user confirmed a replacement.
#[tokio::test]
async fn a_named_file_removed_after_the_consent_is_not_recreated() {
    let rig = rig();
    let offer = damaged(&rig).await;
    let fs = rig.fs.clone();
    *rig.records.on_begin.lock().unwrap() = Some(Box::new(move || {
        fs.state().remove(&helper_path());
    }));
    let outcome = rig.installer.install(request(&offer), Origin::User).await;
    assert_eq!(outcome, InstallOutcome::Rejected(Rejected::TargetChanged));
    assert!(target(&rig).is_none());
    assert!(!replaced(&rig) && !published(&rig), "{:?}", rig.fs.writes());
    assert!(rig.fs.partials().is_empty(), "{:?}", rig.fs.partials());
}

/// The offer saw nothing at the path; a working helper appears after the
/// consent. The install that would create the file leaves it.
#[tokio::test]
async fn a_file_that_appears_where_the_offer_saw_none_is_left_and_not_run() {
    let rig = rig();
    let offer = offer(&rig).await;
    assert!(
        !offer
            .steps
            .iter()
            .any(|step| step.action.starts_with("posix-rename")),
        "{:#?}",
        offer.steps
    );
    let fs = rig.fs.clone();
    let bytes = rig.bytes.clone();
    *rig.records.on_begin.lock().unwrap() = Some(Box::new(move || {
        fs.set(&helper_path(), file(&bytes));
        fs.set_mtime(&helper_path(), NOW - 5);
    }));
    let outcome = rig.installer.install(request(&offer), Origin::User).await;
    assert_eq!(outcome, InstallOutcome::Rejected(Rejected::TargetChanged));
    assert_eq!(target(&rig), Some((rig.bytes.clone(), NOW - 5)));
    assert!(!replaced(&rig) && !published(&rig), "{:?}", rig.fs.writes());
    assert_eq!(runs_of_target(&rig), 0);
}
