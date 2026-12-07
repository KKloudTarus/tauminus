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
