// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ring::digest::{SHA256, digest};
use serde_json::{Value, json};
use std::{
    io::{BufRead as _, BufReader},
    path::Path,
};
use tauminus_hub::team_logs::{Grant, Member, set_access};

fn client(dir: &Path, mode: &str) -> Command {
    let mut command = Command::new(if cfg!(windows) { "python" } else { "python3" });
    command
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/member_requests.py"
        ))
        .arg(mode)
        .arg(dir)
        .arg(env!("CARGO_BIN_EXE_tauminus-hub"));
    command
}
fn proof(dir: &Path, name: &str, vault: VaultId, device: &DeviceKeys) -> Value {
    let der = std::fs::read(dir.join(format!("{name}.der"))).unwrap();
    let hash = digest(&SHA256, &der);
    let signature =
        device.bind_hub_certificate("tauminus-test", vault, hash.as_ref().try_into().unwrap());
    json!({"vault":hex(&vault.0),"device":hex(&device.id().0),"binding":hex(&signature)})
}

fn queue_export_behind_downgrade(
    db: &mut Client,
    admin: &Member<'_>,
    device: tauminus_team::DeviceId,
    input: &mut std::process::ChildStdin,
) {
    let mut observer = database_config().connect(NoTls).unwrap();
    let mut gate = db.transaction().unwrap();
    let pid = gate
        .query_one(
            "SELECT pg_backend_pid() FROM tauminus_hub.vaults WHERE id=$1 FOR UPDATE",
            &[&&admin.vault.0[..]],
        )
        .unwrap()
        .get(0);
    std::thread::scope(|scope| {
        let downgrade =
            scope.spawn(|| set_access(admin, device, Grant::View).map_err(|e| e.to_string()));
        let setter = blocked_receiver(&mut observer, pid);
        writeln!(input, "queue export downgrade").unwrap();
        blocked_receiver(&mut observer, setter);
        gate.commit().unwrap();
        downgrade.join().unwrap().unwrap();
    });
}

#[test]
#[ignore = "requires isolated PostgreSQL, Python 3, and OpenSSL (ci/hub-postgres.sh)"]
fn signed_in_members_use_enrolled_devices_for_each_log_request() {
    let mut db = database_config().connect(NoTls).unwrap();
    ok(&invoke(&["init-db"], &[]));
    let dir = tempfile::tempdir().unwrap();
    assert!(client(dir.path(), "prepare").status().unwrap().success());
    let owner = device("owner");
    let reader = device("reader");
    let vault = VaultId::random().unwrap();
    let (mut log, first) = Log::create(vault, &owner).unwrap();
    let keys = Keyring::open(&log, &owner).unwrap();
    let pin = log.invite();
    let add = log
        .add_member(&owner, &keys, reader.card(), Role::View, false)
        .unwrap();
    log.extend([&add]).unwrap();
    ok(&submit(pin, &[first, add]));
    // An older installation has the signed history but no eligibility index.
    db.execute(
        "DELETE FROM tauminus_hub.member_devices WHERE vault=$1",
        &[&&vault.0[..]],
    )
    .unwrap();
    db.execute(
        "UPDATE tauminus_hub.vaults SET member_devices_head=NULL WHERE id=$1",
        &[&&vault.0[..]],
    )
    .unwrap();
    ok(&invoke(&["init-db"], &[]));
    let indexed: i64 = db
        .query_one(
            "SELECT count(*) FROM tauminus_hub.member_devices WHERE vault=$1",
            &[&&vault.0[..]],
        )
        .unwrap()
        .get(0);
    assert_eq!(indexed, 2);
    let keys = Keyring::open(&log, &owner).unwrap();
    let sealed =
        tauminus_team::seal_team_log(&log, &keys, &owner, [7; 16], 1, b"private team recording")
            .unwrap();
    ok(&invoke(&["put-team-log"], &sealed.to_bytes()));
    let admin = Member {
        vault,
        subject: &owner.card().user,
        device: owner.id(),
    };
    set_access(&admin, reader.id(), Grant::View).unwrap();
    set_access(&admin, owner.id(), Grant::ViewAndExport).unwrap();
    let inputs = json!({"owner":proof(dir.path(),"owner",vault,&owner),"reader":proof(dir.path(),"reader",vault,&reader),
        "version":hex(&sealed.digest()),"envelope":STANDARD.encode(sealed.to_bytes())});
    let mut child = client(dir.path(), "exercise")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    writeln!(input, "{inputs}").unwrap();
    let mut line = String::new();
    output.read_line(&mut line).unwrap();
    assert_eq!(line.trim_end(), "queue request");
    let mut gate = db.transaction().unwrap();
    let pid = gate
        .query_one(
            "SELECT pg_backend_pid() FROM tauminus_hub.vaults WHERE id=$1 FOR UPDATE",
            &[&&vault.0[..]],
        )
        .unwrap()
        .get(0);
    writeln!(input, "queue request").unwrap();
    blocked_receiver(&mut database_config().connect(NoTls).unwrap(), pid);
    gate.query_one("SELECT pg_sleep(4)", &[]).unwrap();
    gate.commit().unwrap();
    line.clear();
    output.read_line(&mut line).unwrap();
    assert_eq!(line.trim_end(), "grant export");
    set_access(&admin, reader.id(), Grant::ViewAndExport).unwrap();
    writeln!(input, "grant export").unwrap();
    line.clear();
    output.read_line(&mut line).unwrap();
    assert_eq!(line.trim_end(), "queue export downgrade");
    queue_export_behind_downgrade(&mut db, &admin, reader.id(), &mut input);
    line.clear();
    output.read_line(&mut line).unwrap();
    assert_eq!(line.trim_end(), "restore export");
    set_access(&admin, reader.id(), Grant::ViewAndExport).unwrap();
    writeln!(input, "restore export").unwrap();
    line.clear();
    output.read_line(&mut line).unwrap();
    assert_eq!(line.trim_end(), "remove member");
    let removal = log
        .remove_member(&owner, &keys, &reader.card().user, &[])
        .unwrap();
    ok(&submit(log.invite(), &[removal]));
    writeln!(input, "remove member").unwrap();
    drop(input);
    assert!(child.wait().unwrap().success());
}
