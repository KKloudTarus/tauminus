// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Every change an install makes to the host is bounded by the case the user
//! confirmed, checked on the host right before the change: the sweep removes
//! only files with the exact partial name, and the publish replaces only the
//! failed file the offer named, while it still fails its check.

use std::sync::Arc;

use super::fake_host::{NOW, Node, Rig, UID, helper_dir, helper_path, host, rig};
use crate::guard_broker::install::{
    FileId, HelperStatus, InstallOffer, InstallOutcome, InstallRequest, Origin, Plan, Rejected,
    is_partial_name, new_partial_name, offer_digest,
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

fn replaced(rig: &Rig) -> bool {
    rig.fs
        .writes()
        .iter()
        .any(|write| write.starts_with("replace "))
}

fn published(rig: &Rig) -> bool {
    rig.fs
        .writes()
        .iter()
        .any(|write| write.starts_with("publish "))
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
    // Run again right before the rename, then the published file.
    assert_eq!(runs_of_target(&rig), 2);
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
        fs.state().nodes.remove(&helper_path());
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
