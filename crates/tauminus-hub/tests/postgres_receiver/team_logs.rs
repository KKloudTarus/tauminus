// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;
use tauminus_hub::team_logs::{Action, Grant, Member, release, set_access};
use tauminus_team::{Hash, SealedTeamLog, seal_team_log};

// The fixture controls identity. A transport must authenticate this tuple before
// handing it to the Hub library.
fn member(vault: VaultId, keys: &DeviceKeys) -> Member<'_> {
    Member {
        vault,
        subject: &keys.card().user,
        device: keys.id(),
    }
}

fn deliver(
    who: &Member<'_>,
    digest: Hash,
    action: Action,
    log: &Log,
    keys: &Keyring,
    sink: &mut impl std::io::Write,
) -> Result<(), String> {
    let bytes = release(who, digest, action).map_err(|e| e.to_string())?;
    let sealed = SealedTeamLog::from_bytes(&bytes).expect("Hub released an invalid log");
    sink.write_all(
        &sealed
            .open(log, keys)
            .expect("client could not open the released log"),
    )
    .unwrap();
    Ok(())
}

fn denied(who: &Member<'_>, digest: Hash, action: Action, log: &Log, keys: &Keyring) {
    let mut sink = Vec::new();
    assert!(deliver(who, digest, action, log, keys, &mut sink).is_err());
    assert_eq!(sink.as_slice(), b"");
}

fn accepts(
    who: &Member<'_>,
    record: &SealedTeamLog,
    action: Action,
    log: &Log,
    keys: &Keyring,
    expected: &[u8],
) {
    let mut sink = Vec::new();
    deliver(who, record.digest(), action, log, keys, &mut sink).unwrap();
    assert_eq!(sink, expected);
}

struct Team {
    owner: DeviceKeys,
    editor: DeviceKeys,
    sibling: DeviceKeys,
    log: Log,
    entries: Vec<Entry>,
}

impl Team {
    fn new() -> Self {
        let owner = device("logs-owner");
        let editor = device("logs-editor");
        let sibling = device("logs-editor");
        let (log, genesis) = Log::create(VaultId::random().unwrap(), &owner).unwrap();
        let mut team = Self {
            owner,
            editor,
            sibling,
            log,
            entries: vec![genesis],
        };
        let keys = Keyring::open(&team.log, &team.owner).unwrap();
        team.apply(
            team.log
                .add_member(&team.owner, &keys, team.editor.card(), Role::Edit, false)
                .unwrap(),
        );
        team.apply(
            team.log
                .add_device(&team.owner, &keys, team.sibling.card())
                .unwrap(),
        );
        team
    }

    fn apply(&mut self, change: Entry) {
        let pin = self.log.invite();
        publish_change(&mut self.log, &mut self.entries, pin, change);
    }

    fn record(&self, version: u64, bytes: &[u8]) -> SealedTeamLog {
        let keys = Keyring::open(&self.log, &self.editor).unwrap();
        let sealed =
            seal_team_log(&self.log, &keys, &self.editor, [91; 16], version, bytes).unwrap();
        ok(&invoke(&["put-team-log"], &sealed.to_bytes()));
        sealed
    }
}

fn gate_vault(db: &mut Client, vault: VaultId) -> (postgres::Transaction<'_>, i32) {
    let mut tx = db.transaction().unwrap();
    let pid = tx
        .query_one(
            "SELECT pg_backend_pid() FROM tauminus_hub.vaults WHERE id=$1 FOR UPDATE",
            &[&&vault.0[..]],
        )
        .unwrap()
        .get(0);
    (tx, pid)
}

fn histories(db: &mut Client, vault: VaultId) -> Vec<Vec<u8>> {
    db.query(
        "SELECT history FROM (SELECT 0 AS seq, initial_history AS history
        FROM tauminus_hub.vaults WHERE id=$1 UNION ALL SELECT first_sequence, history
        FROM tauminus_hub.membership_batches WHERE vault=$1) batches ORDER BY seq",
        &[&&vault.0[..]],
    )
    .unwrap()
    .iter()
    .map(|row| row.get(0))
    .collect()
}

#[test]
#[ignore = "requires isolated local PostgreSQL"]
fn restoring_writer_preserves_each_versions_retention_decision() {
    ok(&invoke(&["init-db"], &[]));
    let mut team = Team::new();
    let vault = team.log.vault();
    let keys = Keyring::open(&team.log, &team.owner).unwrap();
    let reader = member(vault, &team.owner);
    set_access(&reader, reader.device, Grant::ViewAndExport).unwrap();

    let kept = team.record(1, b"first retained");
    let excluded = team.record(2, b"first excluded");
    accepts(
        &reader,
        &excluded,
        Action::Export,
        &team.log,
        &keys,
        b"first excluded",
    );
    let change_role = |team: &Team, role| {
        team.log
            .set_access(
                &team.owner,
                &keys,
                &team.editor.card().user,
                (role, false),
                &[],
            )
            .unwrap()
    };
    let retain = |team: &Team, record| {
        team.log
            .retain_team_logs(
                &team.owner,
                &keys,
                change_role(team, Role::Use),
                std::slice::from_ref(record),
            )
            .unwrap()
    };
    let check_originals = |team: &Team| {
        let reader = member(vault, &team.owner);
        for action in [Action::View, Action::Export] {
            accepts(&reader, &kept, action, &team.log, &keys, b"first retained");
            denied(&reader, excluded.digest(), action, &team.log, &keys);
        }
    };
    team.apply(retain(&team, &kept));
    check_originals(&team);
    team.apply(change_role(&team, Role::Edit));
    check_originals(&team);
    check_originals(&team);
    assert!(
        !invoke(&["put-team-log"], &excluded.to_bytes())
            .status
            .success()
    );
    let fresh = team.record(3, b"second retained");
    let retired = team.record(4, b"second excluded");
    let reader = member(vault, &team.owner);
    accepts(
        &reader,
        &fresh,
        Action::Export,
        &team.log,
        &keys,
        b"second retained",
    );
    accepts(
        &reader,
        &retired,
        Action::View,
        &team.log,
        &keys,
        b"second excluded",
    );
    team.apply(retain(&team, &fresh));
    team.apply(change_role(&team, Role::Edit));
    check_originals(&team);
    let reader = member(vault, &team.owner);
    for action in [Action::View, Action::Export] {
        accepts(
            &reader,
            &fresh,
            action,
            &team.log,
            &keys,
            b"second retained",
        );
        denied(&reader, retired.digest(), action, &team.log, &keys);
    }
}

#[test]
#[ignore = "requires isolated local PostgreSQL"]
fn restored_credentials_leave_uninterrupted_data_available_to_use_item() {
    ok(&invoke(&["init-db"], &[]));
    let mut team = Team::new();
    let user = team.editor.card().user.clone();
    let change = |team: &Team, credentials| {
        let keys = Keyring::open(&team.log, &team.owner).unwrap();
        team.log
            .set_access(&team.owner, &keys, &user, (Role::Edit, credentials), &[])
            .unwrap()
    };
    team.apply(change(&team, true));
    let writer = Keyring::open(&team.log, &team.editor).unwrap();
    let data = put_fixture(&team.log, &team.editor, &writer, KeyKind::Data, 11);
    let excluded = put_fixture(&team.log, &team.editor, &writer, KeyKind::Secrets, 12);
    let vault = hex(&team.log.vault().0);
    let owner = hex(&team.owner.id().0);
    let read = |item: &tauminus_team::SealedItem| {
        invoke(&["use-item", &vault, &owner, &hex(&item.digest())], &[])
    };
    delivered(&read(&excluded), &excluded);
    for grant in [false, true] {
        team.apply(change(&team, grant));
        delivered(&read(&data), &data);
        let no_bytes = read(&excluded);
        assert!(!no_bytes.status.success());
        assert_eq!(no_bytes.stdout.as_slice(), b"");
    }
    let current = Keyring::open(&team.log, &team.editor).unwrap();
    let fresh = put_fixture(&team.log, &team.editor, &current, KeyKind::Secrets, 13);
    delivered(&read(&fresh), &fresh);
}

#[test]
#[ignore = "requires isolated local PostgreSQL"]
fn upgrade_preserves_history_and_grants_no_access() {
    let mut db = database_config().connect(NoTls).unwrap();
    // The previous writer stored these three relations before device projections
    // or team-log permissions existed. Seed that format without calling a new writer.
    db.batch_execute(include_str!("../fixtures/pre_team_logs.sql"))
        .unwrap();
    let vault = VaultId::random().unwrap();
    let owner = device("upgrade-owner");
    let editor = device("upgrade-editor");
    let sibling = device("upgrade-editor");
    let (mut log, genesis) = Log::create(vault, &owner).unwrap();
    let keys = Keyring::open(&log, &owner).unwrap();
    let addition = log
        .add_member(&owner, &keys, editor.card(), Role::Edit, false)
        .unwrap();
    log.extend([&addition]).unwrap();
    let enrollment = log.add_device(&owner, &keys, sibling.card()).unwrap();
    log.extend([&enrollment]).unwrap();
    let first_sequence = i64::try_from(enrollment.seq).unwrap();
    let batches = vec![
        framed_membership(&[genesis, addition]),
        framed_membership(&[enrollment]),
    ];
    let pin = log.invite();
    let sequence = i64::try_from(pin.seq).unwrap();
    let keys = Keyring::open(&log, &owner).unwrap();
    let item = seal_item(
        &log,
        &keys,
        &owner,
        [91; 16],
        KeyKind::Data,
        91,
        b"synthetic fixture",
    )
    .unwrap();
    let mut seed = db.transaction().unwrap();
    seed.execute(
        "INSERT INTO tauminus_hub.vaults(id,first_hash,sequence,head_hash,initial_history) VALUES($1,$2,$3,$4,$5)",
        &[&&vault.0[..], &&pin.first[..], &sequence, &&pin.head[..], &batches[0]],
    ).unwrap();
    seed.execute(
        "INSERT INTO tauminus_hub.membership_batches(vault,first_sequence,history) VALUES($1,$2,$3)",
        &[&&vault.0[..], &first_sequence, &batches[1]],
    ).unwrap();
    seed.execute(
        "INSERT INTO tauminus_hub.item_versions(vault,item_id,digest,envelope) VALUES($1,$2,$3,$4)",
        &[
            &&vault.0[..],
            &&item.header.item[..],
            &&item.digest()[..],
            &item.to_bytes(),
        ],
    )
    .unwrap();
    seed.commit().unwrap();

    for _ in 0..2 {
        ok(&invoke(&["init-db"], &[]));
        assert_eq!(histories(&mut db, vault), batches);
        assert_eq!(stored(&mut db, vault), vec![item.to_bytes()]);
        let checkpoint = db.query_one(
            "SELECT first_hash, sequence, head_hash, member_devices_head FROM tauminus_hub.vaults WHERE id=$1",
            &[&&vault.0[..]],
        ).unwrap();
        assert_eq!(checkpoint.get::<_, &[u8]>(0), pin.first);
        assert_eq!(checkpoint.get::<_, i64>(1), sequence);
        assert_eq!(checkpoint.get::<_, &[u8]>(2), pin.head);
        assert_eq!(checkpoint.get::<_, &[u8]>(3), pin.head);
        let cards = db.query(
            "SELECT device, subject, sign_key, seal_key FROM tauminus_hub.member_devices WHERE vault=$1",
            &[&&vault.0[..]],
        ).unwrap();
        assert_eq!(cards.len(), 3);
        for card in [owner.card(), editor.card(), sibling.card()] {
            assert!(cards.iter().any(|row| row.get::<_, &[u8]>(0) == card.id().0
                && row.get::<_, &str>(1) == card.user.as_str()
                && row.get::<_, &[u8]>(2) == card.sign
                && row.get::<_, &[u8]>(3) == card.seal));
        }
        let count: i64 = db
            .query_one(
                "SELECT count(*) FROM tauminus_hub.team_log_access WHERE vault=$1",
                &[&&vault.0[..]],
            )
            .unwrap()
            .get(0);
        assert_eq!(count, 0);
    }
}

#[test]
#[ignore = "requires isolated local PostgreSQL"]
fn read_and_export_bind_member_device_vault_version_and_record_format() {
    ok(&invoke(&["init-db"], &[]));
    let mut db = database_config().connect(NoTls).unwrap();
    let team = Team::new();
    let log = &team.log;
    let vault = log.vault();
    let a = member(vault, &team.owner);
    let b = member(vault, &team.editor);
    let keys = Keyring::open(log, &team.editor).unwrap();
    let first = team.record(1, b"team fixture one");
    let second = team.record(2, b"team fixture two");
    let ordinary = put_fixture(log, &team.editor, &keys, KeyKind::Data, 91);
    let personal = b"{\"version\":2,\"width\":80,\"height\":24}\n[0,\"o\",\"personal-only\"]\n";
    assert!(!invoke(&["put-team-log"], personal).status.success());
    assert!(!invoke(&["put-item"], &first.to_bytes()).status.success());
    assert!(
        !invoke(&["put-team-log"], &ordinary.to_bytes())
            .status
            .success()
    );
    for who in [&a, &b] {
        for action in [Action::View, Action::Export] {
            denied(who, first.digest(), action, log, &keys);
        }
    }
    assert!(set_access(&b, b.device, Grant::ViewAndExport).is_err());
    set_access(&a, b.device, Grant::View).unwrap();
    accepts(&b, &first, Action::View, log, &keys, b"team fixture one");
    denied(&b, first.digest(), Action::Export, log, &keys);
    denied(
        &member(vault, &team.sibling),
        first.digest(),
        Action::View,
        log,
        &keys,
    );
    denied(
        &Member {
            subject: a.subject,
            ..b
        },
        first.digest(),
        Action::View,
        log,
        &keys,
    );
    let foreign = VaultId::random().unwrap();
    let (elsewhere, genesis) = Log::create(foreign, &team.owner).unwrap();
    ok(&submit(elsewhere.invite(), &[genesis]));
    let other = member(foreign, &team.owner);
    set_access(&other, other.device, Grant::ViewAndExport).unwrap();
    denied(&other, first.digest(), Action::View, log, &keys);

    set_access(&a, b.device, Grant::ViewAndExport).unwrap();
    let path = std::env::temp_dir().join(format!("tauminus-team-export-{}", hex(&vault.0)));
    let mut file = std::fs::File::create_new(&path).unwrap();
    deliver(&b, second.digest(), Action::Export, log, &keys, &mut file).unwrap();
    drop(file);
    assert_eq!(std::fs::read(&path).unwrap(), b"team fixture two");
    std::fs::remove_file(path).unwrap();
    let item_use = invoke(
        &[
            "use-item",
            &hex(&vault.0),
            &hex(&b.device.0),
            &hex(&first.digest()),
        ],
        &[],
    );
    assert!(!item_use.status.success());
    assert_eq!(item_use.stdout.as_slice(), b"");
    denied(&b, ordinary.digest(), Action::View, log, &keys);
    for bad in [ordinary.to_bytes(), second.to_bytes(), personal.to_vec()] {
        db.execute(
            "UPDATE tauminus_hub.team_log_versions SET envelope=$3 WHERE vault=$1 AND digest=$2",
            &[&&vault.0[..], &&first.digest()[..], &bad],
        )
        .unwrap();
        denied(&b, first.digest(), Action::View, log, &keys);
        denied(&b, first.digest(), Action::Export, log, &keys);
    }
    // A successful retry must make the genuine version available. The
    // ordinary duplicate after the repair must return the same bytes.
    for _ in 0..2 {
        ok(&invoke(&["put-team-log"], &first.to_bytes()));
        accepts(&b, &first, Action::View, log, &keys, b"team fixture one");
        let persisted: Vec<u8> = db
            .query_one(
                "SELECT envelope FROM tauminus_hub.team_log_versions WHERE vault=$1 AND digest=$2",
                &[&&vault.0[..], &&first.digest()[..]],
            )
            .unwrap()
            .get(0);
        assert_eq!(persisted, first.to_bytes());
    }
    set_access(&a, b.device, Grant::None).unwrap();
    denied(&b, second.digest(), Action::View, log, &keys);
    denied(&b, second.digest(), Action::Export, log, &keys);
}

#[test]
#[ignore = "requires isolated local PostgreSQL"]
fn queued_export_rechecks_action_after_downgrade() {
    ok(&invoke(&["init-db"], &[]));
    let config = database_config();
    let mut observer = config.connect(NoTls).unwrap();
    let mut gate = config.connect(NoTls).unwrap();
    let team = Team::new();
    let vault = team.log.vault();
    let a = member(vault, &team.owner);
    let b = member(vault, &team.editor);
    let keys = Keyring::open(&team.log, &team.editor).unwrap();
    let stored = team.record(1, b"still viewable");
    set_access(&a, b.device, Grant::ViewAndExport).unwrap();
    accepts(
        &b,
        &stored,
        Action::Export,
        &team.log,
        &keys,
        b"still viewable",
    );
    let before = histories(&mut observer, vault);
    let (hold, pid) = gate_vault(&mut gate, vault);
    std::thread::scope(|scope| {
        let downgrade =
            scope.spawn(|| set_access(&a, b.device, Grant::View).map_err(|e| e.to_string()));
        let setter = blocked_receiver(&mut observer, pid);
        let export = scope.spawn(|| denied(&b, stored.digest(), Action::Export, &team.log, &keys));
        blocked_receiver(&mut observer, setter);
        hold.commit().unwrap();
        downgrade.join().unwrap().unwrap();
        export.join().unwrap();
    });
    assert_eq!(histories(&mut observer, vault), before);
    accepts(
        &b,
        &stored,
        Action::View,
        &team.log,
        &keys,
        b"still viewable",
    );
}

#[test]
#[ignore = "requires isolated local PostgreSQL"]
fn queued_grant_cannot_outlive_its_admin() {
    ok(&invoke(&["init-db"], &[]));
    let config = database_config();
    let mut observer = config.connect(NoTls).unwrap();
    let mut gate = config.connect(NoTls).unwrap();
    let mut team = Team::new();
    let vault = team.log.vault();
    let owner_keys = Keyring::open(&team.log, &team.owner).unwrap();
    let editor_keys = Keyring::open(&team.log, &team.editor).unwrap();
    let stored = team.record(1, b"admin lost access");
    team.apply(
        team.log
            .set_access(
                &team.owner,
                &owner_keys,
                &team.editor.card().user,
                (Role::Admin, true),
                &[],
            )
            .unwrap(),
    );
    let a = member(vault, &team.owner);
    let b = member(vault, &team.editor);
    set_access(&a, b.device, Grant::View).unwrap();
    let demote = team
        .log
        .set_access(
            &team.owner,
            &owner_keys,
            b.subject,
            (Role::Edit, false),
            &[],
        )
        .unwrap();
    let (hold, pid) = gate_vault(&mut gate, vault);
    let demotion = membership(team.log.invite(), std::slice::from_ref(&demote));
    let demotion_pid = blocked_receiver(&mut observer, pid);
    std::thread::scope(|scope| {
        let grant = scope
            .spawn(|| set_access(&b, b.device, Grant::ViewAndExport).map_err(|e| e.to_string()));
        blocked_receiver(&mut observer, demotion_pid);
        hold.commit().unwrap();
        ok(&demotion.wait_with_output().unwrap());
        assert!(grant.join().unwrap().is_err());
    });
    team.log.extend([&demote]).unwrap();
    let may_export: bool = observer
        .query_one(
            "SELECT may_export FROM tauminus_hub.team_log_access WHERE vault=$1 AND device=$2",
            &[&&vault.0[..], &&b.device.0[..]],
        )
        .unwrap()
        .get(0);
    assert!(!may_export);
    denied(&b, stored.digest(), Action::Export, &team.log, &editor_keys);
    accepts(
        &b,
        &stored,
        Action::View,
        &team.log,
        &editor_keys,
        b"admin lost access",
    );
}

#[test]
#[ignore = "requires isolated local PostgreSQL"]
fn writer_removal_keeps_only_selected_versions_and_revokes_reader() {
    ok(&invoke(&["init-db"], &[]));
    let mut team = Team::new();
    let vault = team.log.vault();
    let owner_keys = Keyring::open(&team.log, &team.owner).unwrap();
    let editor_keys = Keyring::open(&team.log, &team.editor).unwrap();
    let sibling_keys = Keyring::open(&team.log, &team.sibling).unwrap();
    let first = team.record(1, b"retained log");
    let second = team.record(2, b"retired log");
    let a = member(vault, &team.owner);
    let b = member(vault, &team.editor);
    let sibling = member(vault, &team.sibling);
    for who in [&a, &b, &sibling] {
        set_access(&a, who.device, Grant::ViewAndExport).unwrap();
    }
    accepts(
        &sibling,
        &first,
        Action::View,
        &team.log,
        &sibling_keys,
        b"retained log",
    );
    accepts(
        &a,
        &second,
        Action::View,
        &team.log,
        &owner_keys,
        b"retired log",
    );
    let remove = team
        .log
        .remove_device(&team.owner, &owner_keys, sibling.device, &[])
        .unwrap();
    team.apply(remove);
    let a = member(vault, &team.owner);
    let b = member(vault, &team.editor);
    let sibling = member(vault, &team.sibling);
    denied(
        &sibling,
        first.digest(),
        Action::View,
        &team.log,
        &sibling_keys,
    );
    accepts(
        &b,
        &first,
        Action::Export,
        &team.log,
        &editor_keys,
        b"retained log",
    );
    accepts(
        &a,
        &first,
        Action::View,
        &team.log,
        &owner_keys,
        b"retained log",
    );
    let owner_keys = Keyring::open(&team.log, &team.owner).unwrap();
    let remove = team
        .log
        .remove_member(&team.owner, &owner_keys, b.subject, &[])
        .unwrap();
    let keep = team
        .log
        .retain_team_logs(
            &team.owner,
            &owner_keys,
            remove,
            std::slice::from_ref(&first),
        )
        .unwrap();
    team.apply(keep);
    let a = member(vault, &team.owner);
    let b = member(vault, &team.editor);
    let sibling = member(vault, &team.sibling);
    for action in [Action::View, Action::Export] {
        denied(&b, first.digest(), action, &team.log, &editor_keys);
        denied(&sibling, first.digest(), action, &team.log, &sibling_keys);
        accepts(&a, &first, action, &team.log, &owner_keys, b"retained log");
        denied(&a, second.digest(), action, &team.log, &owner_keys);
    }
    assert!(
        !invoke(&["put-team-log"], &second.to_bytes())
            .status
            .success()
    );
}
