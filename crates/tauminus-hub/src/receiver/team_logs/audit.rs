// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Recording ACL history. The caller holds the verified vault checkpoint lock.

use super::{DeviceId, Error, Grant, Log, Role, Transaction};
use serde::Serialize;

#[derive(Serialize)]
pub(crate) struct Event {
    pub ordinal: i64,
    pub membership_sequence: i64,
    pub actor_device: String,
    pub target_device: String,
    pub resulting_grant: String,
}

pub(super) fn record(
    tx: &mut Transaction<'_>,
    log: &Log,
    actor: DeviceId,
    target: DeviceId,
    grant: Grant,
) -> Result<(), Error> {
    let grant = match grant {
        Grant::None => "none",
        Grant::View => "view",
        Grant::ViewAndExport => "view_and_export",
    };
    tx.execute(
        "INSERT INTO tauminus_hub.recording_access_events
            (vault,ordinal,membership_sequence,actor_device,target_device,resulting_grant)
         VALUES ($1, (SELECT COALESCE(MAX(ordinal),0)+1
                      FROM tauminus_hub.recording_access_events WHERE vault=$1), $2,$3,$4,$5)",
        &[
            &&log.vault().0[..],
            &i64::try_from(log.head().0)?,
            &&actor.0[..],
            &&target.0[..],
            &grant,
        ],
    )?;
    Ok(())
}

pub(crate) fn page(
    tx: &mut Transaction<'_>,
    log: &Log,
    role: Role,
    after: i64,
    target: Option<DeviceId>,
) -> Result<Vec<Event>, Error> {
    if role != Role::Admin {
        return Err("only a current vault admin may read its recording access audit".into());
    }
    let rows = tx.query(
        "SELECT ordinal,membership_sequence,encode(actor_device,'hex'),
                encode(target_device,'hex'),resulting_grant
         FROM tauminus_hub.recording_access_events
         WHERE vault=$1 AND ordinal>$2 AND ($3::bytea IS NULL OR target_device=$3)
         ORDER BY ordinal LIMIT 100",
        &[
            &&log.vault().0[..],
            &after,
            &target.as_ref().map(|d| &d.0[..]),
        ],
    )?;
    rows.iter()
        .map(|r| {
            Ok(Event {
                ordinal: r.try_get(0)?,
                membership_sequence: r.try_get(1)?,
                actor_device: r.try_get(2)?,
                target_device: r.try_get(3)?,
                resulting_grant: r.try_get(4)?,
            })
        })
        .collect()
}
