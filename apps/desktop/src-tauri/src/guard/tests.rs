// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;
use tauminus_app::guard_broker::{Unavailable, wire::Key};
use tauminus_app::state::MemoryStateStore;

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("tauminus-guard-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn a_windows_host_says_agents_are_unavailable_and_offers_no_action() {
    let view = helper_view(HelperStatus::Unavailable {
        why: Unavailable::WindowsHost,
        offer: None,
    });
    let HelperStateView::Unavailable {
        code,
        reason,
        action,
        offer,
    } = view
    else {
        panic!("not unavailable");
    };
    assert_eq!(code, "windows-host");
    assert!(reason.contains("unavailable") && reason.contains("no Windows build"));
    assert_eq!(action, None);
    assert_eq!(offer, None);
}

#[test]
fn a_missing_or_older_helper_names_its_action_and_carries_the_offer() {
    let offer = InstallOffer {
        host: HostId::parse("web").unwrap(),
        version: "1.2.3".into(),
        sha256: "ab".repeat(32),
        size: 2048,
        account: "1000".into(),
        path: "/home/a/.local/share/tauminus/guard/1.2.3/tauminus-guard".into(),
        steps: vec!["mkdir /home/a/.local (when missing)".into()],
        confirm_name: Some("web".into()),
        policy_revision: 4,
        update: true,
    };
    for (why, code, action) in [
        (
            Unavailable::NotInstalled,
            "not-installed",
            Some(GuardActionView::Install),
        ),
        (
            Unavailable::TooOld {
                have: "1.2.2".into(),
                need: "1.2.3".into(),
            },
            "too-old",
            Some(GuardActionView::Update),
        ),
        (
            Unavailable::CheckFailed,
            "check-failed",
            Some(GuardActionView::Install),
        ),
        (Unavailable::NoExec, "no-exec", None),
    ] {
        let HelperStateView::Unavailable {
            code: got,
            action: got_action,
            offer: got_offer,
            reason,
        } = helper_view(HelperStatus::Unavailable {
            why,
            offer: Some(offer.clone()),
        })
        else {
            panic!();
        };
        assert_eq!((got.as_str(), got_action), (code, action));
        assert!(!reason.is_empty(), "a reason");
        let got_offer = got_offer.unwrap();
        assert_eq!(got_offer.size, 2048);
        assert_eq!(got_offer.policy_revision, "4");
        assert_eq!(got_offer.confirm_name.as_deref(), Some("web"));
        assert!(got_offer.update);
    }
}

#[test]
fn the_broker_states_map_one_to_one() {
    assert_eq!(broker_view(None), BrokerStateView::None);
    assert_eq!(
        broker_view(Some(BrokerState::Starting)),
        BrokerStateView::Starting
    );
    assert_eq!(
        broker_view(Some(BrokerState::Waiting("link lost"))),
        BrokerStateView::Waiting {
            reason: "link lost".into()
        }
    );
    assert_eq!(
        broker_view(Some(BrokerState::NeedsAttention("folder-unsafe"))),
        BrokerStateView::NeedsAttention {
            reason: "folder-unsafe".into()
        }
    );
    let BrokerStateView::Blocked { reason } =
        broker_view(Some(BrokerState::Blocked(Unavailable::WindowsHost)))
    else {
        panic!();
    };
    assert!(reason.contains("Windows"));
}

#[test]
fn an_install_result_has_a_fixed_kind_and_a_message() {
    assert_eq!(install_view(&InstallOutcome::Corrupted).kind, "corrupted");
    assert!(
        install_view(&InstallOutcome::Corrupted)
            .message
            .contains("corrupted")
    );
    assert_eq!(install_view(&InstallOutcome::NoExec).kind, "noExec");
    let done = install_view(&InstallOutcome::Installed {
        path: "/x".into(),
        version: "1.2.3".into(),
    });
    assert!(done.installed);
    assert_eq!(done.kind, "installed");
}

#[test]
fn ids_and_revisions_from_the_view_are_digits_below_2_pow_53() {
    assert_eq!(whole("0").unwrap(), 0);
    assert_eq!(whole("7").unwrap(), 7);
    assert_eq!(whole("9007199254740991").unwrap(), 9_007_199_254_740_991);
    for bad in [
        "",
        "-1",
        "+1",
        "1.5",
        " 1",
        "1 ",
        "1e3",
        "0x10",
        "9007199254740992",
        "99999999999999999999",
        "٣",
    ] {
        assert!(whole(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn a_reply_error_maps_to_a_code_and_a_sentence_the_dialog_can_show() {
    for (error, code) in [
        (ReplyError::Unknown, ErrorCode::NotFound),
        (ReplyError::Revision, ErrorCode::NotAllowed),
        (ReplyError::NotLive, ErrorCode::Unavailable),
        (ReplyError::Busy, ErrorCode::Busy),
    ] {
        let mapped = reply_error(error);
        assert_eq!(
            serde_json::to_value(&mapped).unwrap()["code"],
            serde_json::to_value(code).unwrap()
        );
    }
    assert!(
        reply_error(ReplyError::Revision)
            .message
            .contains("policy changed")
    );
}

#[test]
fn an_approval_and_its_end_reach_the_view_with_their_ids() {
    let key = |text: &str| Key::new(text).unwrap();
    let host = HostId::parse("web").unwrap();
    let approval = Approval {
        id: ApprovalId { run: 9, id: 3 },
        revision: 5,
        agent: key("0123456789abcdef0123456789abcdef"),
        session: None,
        cwd: "/srv".into(),
        command: "rm -rf build".into(),
        findings: vec![("recursive-delete".into(), "rm -rf build".into())],
    };
    let GuardApprovalEventView::Request { approval: shown } = event_view(ApprovalEvent::Request {
        host: host.clone(),
        approval,
    }) else {
        panic!();
    };
    assert_eq!(
        (
            shown.run.as_str(),
            shown.id.as_str(),
            shown.revision.as_str()
        ),
        ("9", "3", "5")
    );
    assert_eq!(shown.host_id, "web");
    assert_eq!(shown.findings[0].rule, "recursive-delete");
    let GuardApprovalEventView::Withdrawn {
        reason, run, id, ..
    } = event_view(ApprovalEvent::Withdrawn {
        host,
        id: ApprovalId { run: 9, id: 3 },
        why: Why::PolicyChanged,
    })
    else {
        panic!();
    };
    assert_eq!((run.as_str(), id.as_str()), ("9", "3"));
    assert_eq!(reason, "policy changed, ask again");
}

#[test]
fn the_bundled_helpers_are_read_once_per_target_and_capped_at_3_mib() {
    // No folder: no helper, and the guard says so.
    assert!(
        BundledHelpers::new(None)
            .helper(Target::LinuxX86_64)
            .is_none()
    );
    let dir = temp_dir("bundle");
    let helpers = BundledHelpers::new(Some(dir.clone()));
    assert!(helpers.helper(Target::LinuxX86_64).is_none());
    std::fs::write(dir.join("tauminus-guard-x86_64-unknown-linux-musl"), b"abc").unwrap();
    // The first answer was kept: a file that appears later is not read.
    assert!(helpers.helper(Target::LinuxX86_64).is_none());
    let fresh = BundledHelpers::new(Some(dir.clone()));
    let bundled = fresh.helper(Target::LinuxX86_64).unwrap();
    assert_eq!(bundled.version(), HELPER_VERSION);
    assert_eq!(
        bundled.sha256(),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    // Another target has no file.
    assert!(fresh.helper(Target::MacAarch64).is_none());
    // Over 3 MiB, and empty: none.
    std::fs::write(
        dir.join("tauminus-guard-aarch64-unknown-linux-musl"),
        vec![0_u8; MAX_HELPER_BYTES + 1],
    )
    .unwrap();
    std::fs::write(dir.join("tauminus-guard-aarch64-apple-darwin"), b"").unwrap();
    assert!(fresh.helper(Target::LinuxAarch64).is_none());
    assert!(fresh.helper(Target::MacAarch64).is_none());
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn the_device_id_is_made_once_and_kept() {
    let state: Arc<dyn StateStore> = Arc::new(MemoryStateStore::default());
    let first = device_id(&state).await.unwrap();
    assert_eq!(first.len(), 32);
    assert!(first.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(device_id(&state).await.unwrap(), first);
    let other: Arc<dyn StateStore> = Arc::new(MemoryStateStore::default());
    assert_ne!(device_id(&other).await.unwrap(), first);
}

#[test]
fn the_run_seed_and_the_jitter_stay_in_range() {
    assert!(run_seed() < (1 << 51));
    let unit = jitter();
    assert!((0.0..1.0).contains(&unit));
}

#[test]
fn a_build_without_the_guard_answers_every_command_with_a_store_failure() {
    let error = GuardState(None).ready().err().expect("no guard");
    assert_eq!(
        serde_json::to_value(&error).unwrap()["code"],
        serde_json::to_value(ErrorCode::StoreFailed).unwrap()
    );
}
