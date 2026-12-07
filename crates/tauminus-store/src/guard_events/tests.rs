// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use curve25519_dalek::montgomery::MontgomeryPoint;
use rand::TryRng as _;
use tauminus_app::ports::Secret;
use tauminus_app::vault::{DEFAULT_IDLE, Vault, VaultError};

use super::*;
use crate::vault::{Kdf, VaultFile};
use crate::{FileVaultBackend, OsKeychain};

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        let mut suffix = [0u8; 8];
        rand::rngs::SysRng.try_fill_bytes(&mut suffix).unwrap();
        let dir = std::env::temp_dir().join(format!("tauminus-guard-events-{suffix:02x?}"));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn event(time_ms: u64, session: &str, reason: &str) -> GuardEvent {
    GuardEvent {
        time_ms,
        call_id: None,
        phase: GuardEventPhase::Final,
        host: "build".into(),
        project: Some("project-a".into()),
        session: Some(session.into()),
        agent: Some("agent-a".into()),
        command_class: vec!["fixture-rule".into()],
        decision: "denied".into(),
        policy_revision: Some(4),
        decided_by: "guard-helper".into(),
        reason: reason.into(),
        command: Some("printf fixture-sealed-command-canary".into()),
        command_sha256: None,
    }
}

#[tokio::test]
async fn locked_writes_reopen_with_the_vault_in_session_order() {
    let dir = Dir::new();
    let store_dir = dir.0.join("events");
    let vault = Vault::new(
        Arc::new(
            FileVaultBackend::new(
                VaultFile::new(dir.0.join("vault.json")),
                Arc::new(OsKeychain::new()),
            )
            .with_kdf(Kdf {
                memory_kib: 19 * 1024,
                iterations: 2,
                parallelism: 1,
            }),
        ),
        DEFAULT_IDLE,
    );
    let password = || Secret::new("fixture master password".into());
    let store = Arc::new(FileGuardEventStore::new(store_dir.clone()));
    let audit = SealedGuardAudit::new(Arc::clone(&vault), Arc::clone(&store));
    assert_eq!(
        audit
            .append(GuardBatch::Call(event(0, "one", "no-key-yet")))
            .await,
        Err(AuditError::Failed)
    );
    vault.create(password()).await.unwrap();
    let checked_public = vault.recording_public_key().await.unwrap();
    vault.lock().await;
    assert!(matches!(
        vault.recording_keys().await,
        Err(VaultError::Locked)
    ));
    let public = vault.recording_public_key().await.unwrap();
    assert_eq!(public, checked_public);

    for (time, session, reason) in [
        (30, "one", "policy-unavailable"),
        (40, "two", "denied"),
        (20, "one", "user-denied"),
    ] {
        audit
            .append(GuardBatch::Call(event(time, session, reason)))
            .await
            .unwrap();
    }
    drop(audit);
    drop(store);
    for entry in fs::read_dir(&store_dir).unwrap() {
        let raw = fs::read(entry.unwrap().path()).unwrap();
        for marker in [
            b"fixture-sealed-command-canary".as_slice(),
            b"fixture-rule",
            b"policy-unavailable",
        ] {
            assert!(!raw.windows(marker.len()).any(|bytes| bytes == marker));
        }
    }
    let store = FileGuardEventStore::new(store_dir);
    assert!(store.read_session(&[19; 32], "one").is_err());
    vault.unlock(password()).await.unwrap();
    let keys = vault.recording_keys().await.unwrap();
    let rows = store.read_session(&keys.secret, "one").unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        (rows[0].time_ms, rows[0].reason.as_str()),
        (30, "policy-unavailable")
    );
    assert_eq!(
        (rows[1].time_ms, rows[1].reason.as_str()),
        (20, "user-denied")
    );
    assert_eq!(
        rows[0].command.as_deref(),
        Some("printf fixture-sealed-command-canary")
    );
    assert_eq!(rows[0].project.as_deref(), Some("project-a"));
    assert_eq!(store.read_session(&keys.secret, "two").unwrap().len(), 1);
}

fn spool(host: &str, epoch: &str, sequences: &[u64], dropped: Option<u64>) -> GuardBatch {
    GuardBatch::Spool {
        host: host.into(),
        epoch: epoch.into(),
        records: sequences
            .iter()
            .map(|&seq| {
                let mut row = event(seq, "one", "policy-unavailable");
                row.host = host.into();
                row.command = None;
                row.command_sha256 = Some("cd".repeat(32));
                (seq, row)
            })
            .collect(),
        dropped,
        time_ms: 100,
    }
}

fn reasons(store: &FileGuardEventStore, secret: &[u8; 32]) -> Vec<String> {
    let mut all = Vec::new();
    store.for_each(secret, |row| all.push(row.reason)).unwrap();
    all
}

#[test]
fn partial_spool_batch_rolls_back_and_overlapping_replays_commit_once() {
    let dir = Dir::new();
    let secret = [7; 32];
    let public = MontgomeryPoint::mul_base_clamped(secret).to_bytes();
    let store = FileGuardEventStore::new(dir.0.clone());
    assert!(
        store
            .append(&public, &spool("build", "a", &[1, 1], Some(2)))
            .is_err()
    );
    assert!(reasons(&store, &secret).is_empty());
    let parallel = FileGuardEventStore::new(dir.0.clone());
    let batch = spool("build", "a", &[1, 3], Some(2));
    std::thread::scope(|scope| {
        let first = scope.spawn(|| store.append(&public, &batch));
        let second = scope.spawn(|| parallel.append(&public, &batch));
        first.join().unwrap().unwrap();
        second.join().unwrap().unwrap();
    });
    drop(parallel);
    drop(store);
    let store = FileGuardEventStore::new(dir.0.clone());
    store
        .append(&public, &spool("build", "a", &[3, 5], None))
        .unwrap();
    store
        .append(&public, &spool("build", "a", &[5], Some(4)))
        .unwrap();
    assert_eq!(
        reasons(&store, &secret),
        [
            "policy-unavailable",
            "policy-unavailable",
            "guard spool dropped 2 denials (total 2)",
            "policy-unavailable",
            "guard spool dropped 2 denials (total 4)",
        ]
    );
}

#[test]
fn four_recent_epochs_survive_restart_and_only_the_removed_hosts_marks_are_forgotten() {
    let dir = Dir::new();
    let secret = [8; 32];
    let public = MontgomeryPoint::mul_base_clamped(secret).to_bytes();
    let store = FileGuardEventStore::new(dir.0.clone());
    for epoch in ["a", "b", "c", "d", "e"] {
        store
            .append(&public, &spool("build", epoch, &[1], None))
            .unwrap();
    }
    store
        .append(&public, &spool("other", "e", &[1], None))
        .unwrap();
    drop(store);
    let store = FileGuardEventStore::new(dir.0.clone());
    for epoch in ["b", "c", "d", "e"] {
        store
            .append(&public, &spool("build", epoch, &[1], None))
            .unwrap();
    }
    assert_eq!(reasons(&store, &secret).len(), 6);
    store
        .append(&public, &spool("build", "a", &[1], None))
        .unwrap();
    assert_eq!(reasons(&store, &secret).len(), 7);
    store.forget_host("build").unwrap();
    assert_eq!(reasons(&store, &secret).len(), 7);
    store
        .append(&public, &spool("build", "e", &[1], None))
        .unwrap();
    store
        .append(&public, &spool("other", "e", &[1], None))
        .unwrap();
    assert_eq!(reasons(&store, &secret).len(), 8);
}

#[test]
fn a_write_failure_is_reported_and_a_later_append_can_recover() {
    let dir = Dir::new();
    let secret = [9; 32];
    let public = MontgomeryPoint::mul_base_clamped(secret).to_bytes();
    let path = dir.0.join("events");
    fs::write(&path, b"fixture blocks creation of the database directory").unwrap();
    let store = FileGuardEventStore::new(path.clone());
    let batch = GuardBatch::Call(event(1, "one", "allowed"));
    assert!(store.append(&public, &batch).is_err());
    fs::remove_file(path).unwrap();
    assert!(store.append(&[0; 32], &batch).is_err());
    assert!(reasons(&store, &secret).is_empty());
    store.append(&public, &batch).unwrap();
    assert_eq!(reasons(&store, &secret), ["allowed"]);
}

#[test]
fn an_incomplete_record_is_reported_before_its_event_is_emitted() {
    let dir = Dir::new();
    let secret = [10; 32];
    let public = MontgomeryPoint::mul_base_clamped(secret).to_bytes();
    let store = FileGuardEventStore::new(dir.0.clone());
    store
        .append(&public, &GuardBatch::Call(event(1, "one", "first")))
        .unwrap();
    store
        .append(&public, &GuardBatch::Call(event(2, "one", "second")))
        .unwrap();
    drop(store);
    // An interrupted import left a partial final stream.
    let db = Connection::open(dir.0.join(FILE)).unwrap();
    db.execute(
        "UPDATE events SET sealed=substr(sealed, 1, length(sealed)-1) WHERE id=2",
        [],
    )
    .unwrap();
    drop(db);
    let store = FileGuardEventStore::new(dir.0.clone());
    let mut seen = Vec::new();
    let result = store.for_each(&secret, |row| seen.push(row.time_ms));
    assert!(result.is_err());
    assert_eq!(seen, [1]);
}

#[test]
fn a_history_reader_does_not_block_writes_or_include_later_appends() {
    let dir = Dir::new();
    let secret = [11; 32];
    let public = MontgomeryPoint::mul_base_clamped(secret).to_bytes();
    let store = FileGuardEventStore::new(dir.0.clone());
    store
        .append(&public, &GuardBatch::Call(event(1, "one", "first")))
        .unwrap();
    let mut seen = Vec::new();
    store
        .for_each(&secret, |row| {
            seen.push(row.time_ms);
            store
                .append(&public, &GuardBatch::Call(event(2, "one", "second")))
                .unwrap();
        })
        .unwrap();
    assert_eq!(seen, [1]);
    assert_eq!(reasons(&store, &secret), ["first", "second"]);
}

#[test]
fn stalled_allow_stays_a_proposal_and_its_replayed_denial_recovers_the_original_scope() {
    let dir = Dir::new();
    let secret = [12; 32];
    let public = MontgomeryPoint::mul_base_clamped(secret).to_bytes();
    let request = "0123456789abcdef0123456789abcdef";
    let mut proposal = event(10, "one", "clean");
    proposal.call_id = Some(request.into());
    proposal.phase = GuardEventPhase::Proposal;
    let store = FileGuardEventStore::new(dir.0.clone());
    proposal.decision = "allowed".into();
    assert!(
        store
            .append(&public, &GuardBatch::Call(proposal.clone()))
            .is_err()
    );
    proposal.decision = "proposed-allow".into();
    store
        .append(&public, &GuardBatch::Call(proposal.clone()))
        .unwrap();
    let mut other = proposal.clone();
    other.host = "other-host".into();
    other.project = Some("different-project".into());
    other.session = Some("two".into());
    store.append(&public, &GuardBatch::Call(other)).unwrap();
    drop(store);
    let store = FileGuardEventStore::new(dir.0.clone());
    assert_eq!(
        store.read_session(&secret, "one").unwrap(),
        [proposal.clone()]
    );

    let mut denied = event(40, "one", "recording-failed");
    denied.call_id = Some(request.into());
    denied.session = None;
    denied.project = None;
    denied.agent = None;
    denied.command = None;
    denied.command_class.clear();
    denied.policy_revision = None;
    denied.command_sha256 = Some("cd".repeat(32));
    store
        .append(
            &public,
            &GuardBatch::Spool {
                host: denied.host.clone(),
                epoch: "fixture-epoch".into(),
                records: vec![(1, denied)],
                dropped: None,
                time_ms: 50,
            },
        )
        .unwrap();
    let events = store.read_session(&secret, "one").unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0], proposal);
    let final_event = &events[1];
    assert_eq!(final_event.call_id, proposal.call_id);
    assert_eq!(final_event.phase, GuardEventPhase::Final);
    assert_eq!(final_event.decision, "denied");
    assert_eq!(final_event.reason, "recording-failed");
    assert_eq!(final_event.command, proposal.command);
    assert_eq!(final_event.command_class, proposal.command_class);
    assert_eq!(final_event.policy_revision, proposal.policy_revision);
    assert_eq!(final_event.project, proposal.project);
    assert_eq!(final_event.session, proposal.session);
    assert_eq!(final_event.agent, proposal.agent);
    assert!(final_event.command_sha256.is_some());
    assert_eq!(store.read_session(&secret, "two").unwrap().len(), 1);
}

#[test]
fn earlier_unconfirmed_allows_reopen_as_legacy_proposals() {
    let dir = Dir::new();
    let secret = [13; 32];
    let public = MontgomeryPoint::mul_base_clamped(secret).to_bytes();
    let store = FileGuardEventStore::new(dir.0.clone());
    // The old on-disk payload had neither a phase nor a hook request ID.
    let old = br#"{"time_ms":3,"host":"build","project":null,"session":"one","agent":"old","command_class":[],"decision":"allowed","policy_revision":1,"decided_by":"guard-helper","reason":"clean","command":"pwd","command_sha256":null}"#;
    store
        .write(|tx| {
            let id = format!("{}/1", identity(tx)?);
            let sealed = seal_event(&id, &public, old).unwrap();
            tx.execute("INSERT INTO events (id, sealed) VALUES (1, ?1)", [sealed])
                .unwrap();
            Ok(())
        })
        .unwrap();
    drop(store);
    let store = FileGuardEventStore::new(dir.0.clone());
    let rows = store.read_session(&secret, "one").unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].phase, GuardEventPhase::Legacy);
    assert_eq!(rows[0].decision, "proposed-allow");
    assert_eq!(rows[0].call_id, None);
    assert_eq!(rows[0].command.as_deref(), Some("pwd"));
}

#[test]
fn replay_enriches_the_first_matching_final_and_preserves_other_calls_and_outcomes() {
    let dir = Dir::new();
    let secret = [14; 32];
    let public = MontgomeryPoint::mul_base_clamped(secret).to_bytes();
    let store = FileGuardEventStore::new(dir.0.clone());
    let mut live = event(1, "one", "recording-failed");
    live.call_id = Some("01".repeat(16));
    store
        .append(&public, &GuardBatch::Call(live.clone()))
        .unwrap();
    let mut same_command = live.clone();
    same_command.call_id = Some("02".repeat(16));
    same_command.time_ms = 2;
    store
        .append(&public, &GuardBatch::Call(same_command.clone()))
        .unwrap();
    let mut replay = live.clone();
    replay.session = None;
    replay.time_ms = 3;
    replay.command = None;
    replay.command_sha256 = Some("ab".repeat(32));
    let mut other_replay = replay.clone();
    other_replay.call_id.clone_from(&same_command.call_id);
    let mut other_reason = replay.clone();
    other_reason.reason = "no-verdict".to_owned();
    store
        .append(
            &public,
            &GuardBatch::Spool {
                host: "build".into(),
                epoch: "fixture-epoch".into(),
                records: vec![(1, replay), (2, other_replay), (3, other_reason)],
                dropped: None,
                time_ms: 4,
            },
        )
        .unwrap();
    let rows = store.read_session(&secret, "one").unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!((rows[0].time_ms, &rows[0].call_id), (1, &live.call_id));
    assert_eq!(
        (rows[1].time_ms, &rows[1].call_id),
        (2, &same_command.call_id)
    );
    assert_eq!(rows[2].reason, "no-verdict");
    assert_eq!(rows[2].call_id, live.call_id);
    assert!(
        rows.iter()
            .all(|row| row.command_sha256 == Some("ab".repeat(32)))
    );
    assert_eq!(
        reasons(&store, &secret).len(),
        5,
        "raw sealed observations are preserved"
    );
}
