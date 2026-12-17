// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Build the indexed eligibility check from each verified membership commit.

use super::{Error, LOCK, checkpoint, current};
use postgres::{Client, Transaction};
use tauminus_team::{Log, VaultId};

pub(super) fn replace(tx: &mut Transaction<'_>, log: &Log) -> Result<(), Error> {
    let vault = log.vault();
    let mut devices = Vec::new();
    let mut subjects = Vec::new();
    let mut signing = Vec::new();
    let mut sealing = Vec::new();
    for card in log.active_devices() {
        devices.push(card.id().0.to_vec());
        subjects.push(card.user.as_str());
        signing.push(&card.sign[..]);
        sealing.push(&card.seal[..]);
    }
    tx.execute(
        "DELETE FROM tauminus_hub.member_devices WHERE vault=$1",
        &[&&vault.0[..]],
    )?;
    tx.execute(
        "INSERT INTO tauminus_hub.member_devices (vault,device,subject,sign_key,seal_key)
         SELECT $1, device, subject, sign_key, seal_key
         FROM unnest($2::bytea[], $3::text[], $4::bytea[], $5::bytea[])
         AS m(device,subject,sign_key,seal_key)",
        &[&&vault.0[..], &devices, &subjects, &signing, &sealing],
    )?;
    tx.execute(
        "UPDATE tauminus_hub.vaults SET member_devices_head=$2 WHERE id=$1",
        &[&&vault.0[..], &&log.head().1[..]],
    )?;
    Ok(())
}

// Upgrade one pre-existing vault at a time. A concurrent membership writer
// installs its own projection under the same lock.
pub(super) fn backfill(db: &mut Client) -> Result<(), Error> {
    while let Some(row) = db.query_opt(
        "SELECT id FROM tauminus_hub.vaults
         WHERE member_devices_head IS DISTINCT FROM head_hash ORDER BY id LIMIT 1",
        &[],
    )? {
        let vault = VaultId(row.try_get::<_, &[u8]>(0)?.try_into()?);
        let log = current(db, vault, None, |_| {})?;
        let mut tx = db.transaction()?;
        if checkpoint(&tx.query_one(LOCK, &[&&vault.0[..]])?)? == log.invite() {
            replace(&mut tx, &log)?;
        }
        tx.commit()?;
    }
    Ok(())
}
