// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The common authorization boundary for member-facing Hub operations.

use crate::receiver;
use postgres::{Client, IsolationLevel, Transaction};
use ring::digest;
use std::time::{SystemTime, UNIX_EPOCH};
use tauminus_team::{DeviceCard, DeviceId, Log, Role, UserId, VaultId};

/// The result of token introspection on an authenticated mutual-TLS connection.
/// Only the Hub's transport constructs this identity.
pub struct SignedIn {
    pub(crate) subject: String,
    pub(crate) audience: String,
    pub(crate) until: i64,
    pub(crate) leaf: Vec<u8>,
}

impl std::fmt::Debug for SignedIn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignedIn").finish_non_exhaustive()
    }
}

/// Presented with each request. The signature enrolls the TLS leaf in this vault and audience.
#[derive(Debug)]
pub struct DeviceProof {
    pub vault: VaultId,
    pub device: DeviceId,
    pub binding: [u8; 64],
}

/// Valid only in the operation running under the vault's current membership lock.
#[derive(Debug)]
pub struct VerifiedMember<'a> {
    card: &'a DeviceCard,
    vault: VaultId,
    role: Role,
}
impl VerifiedMember<'_> {
    pub fn subject(&self) -> &UserId {
        &self.card.user
    }
    pub fn device(&self) -> DeviceId {
        self.card.id()
    }
    pub fn vault(&self) -> VaultId {
        self.vault
    }
    pub fn role(&self) -> Role {
        self.role
    }
}

#[derive(Debug)]
pub enum Error {
    Invalid,
    Unauthenticated,
    Denied,
    Capacity,
    Unavailable,
}
impl From<postgres::Error> for Error {
    fn from(_: postgres::Error) -> Self {
        Self::Unavailable
    }
}
fn receiver_error(error: &(dyn std::error::Error + 'static)) -> Error {
    if error.is::<postgres::Error>() {
        Error::Unavailable
    } else {
        Error::Denied
    }
}
impl SignedIn {
    fn current(&self) -> Result<(), Error> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| Error::Unavailable)?
            .as_secs();
        if u64::try_from(self.until).is_ok_and(|expiry| now < expiry) {
            Ok(())
        } else {
            Err(Error::Unauthenticated)
        }
    }
}

/// All member-facing handlers enter through this function. The handler sees the
/// same verified log and transaction used for the membership and expiry checks.
pub fn with_verified_member<T>(
    caller: &SignedIn,
    proof: &DeviceProof,
    preflight: impl FnOnce(&mut Client, VaultId, DeviceId) -> Result<(), Box<dyn std::error::Error>>,
    operation: impl FnOnce(
        &mut Transaction<'_>,
        &Log,
        &VerifiedMember<'_>,
    ) -> Result<T, Box<dyn std::error::Error>>,
) -> Result<T, Error> {
    caller.current()?;
    let mut db = receiver::database().map_err(|_| Error::Unavailable)?;
    let row=db.query_opt(
        "SELECT v.first_hash,v.sequence,v.head_hash,m.sign_key,m.seal_key FROM tauminus_hub.vaults v
         JOIN tauminus_hub.member_devices m ON m.vault=v.id
         WHERE v.id=$1 AND m.device=$2 AND m.subject=$3 AND v.member_devices_head=v.head_hash",
        &[&&proof.vault.0[..],&&proof.device.0[..],&caller.subject],
    )?.ok_or(Error::Denied)?;
    let checkpoint = receiver::checkpoint(&row).map_err(|_| Error::Unavailable)?;
    let card = DeviceCard {
        user: UserId::new(&caller.subject).map_err(|_| Error::Denied)?,
        sign: row
            .try_get::<_, &[u8]>(3)?
            .try_into()
            .map_err(|_| Error::Unavailable)?,
        seal: row
            .try_get::<_, &[u8]>(4)?
            .try_into()
            .map_err(|_| Error::Unavailable)?,
    };
    if card.id() != proof.device {
        return Err(Error::Denied);
    }
    let leaf = digest::digest(&digest::SHA256, &caller.leaf);
    card.verify_hub_certificate(
        &caller.audience,
        proof.vault,
        leaf.as_ref().try_into().map_err(|_| Error::Unavailable)?,
        &proof.binding,
    )
    .map_err(|_| Error::Denied)?;
    // Preflight can reject unavailable resources cheaply. It never grants access.
    // The operation repeats the authorization-sensitive lookup under the vault lock.
    preflight(&mut db, proof.vault, proof.device)
        .map_err(|error| receiver_error(error.as_ref()))?;
    let log = receiver::current(
        &mut db,
        proof.vault,
        Some((checkpoint.seq, checkpoint.head)),
        |_| {},
    )
    .map_err(|error| receiver_error(error.as_ref()))?;
    if log.invite() != checkpoint || log.device_at(proof.device, checkpoint.seq) != Some(&card) {
        return Err(Error::Denied);
    }
    let (role, _) = log
        .role_at(&card.user, checkpoint.seq)
        .ok_or(Error::Denied)?;
    let mut tx = db
        .build_transaction()
        .isolation_level(IsolationLevel::ReadCommitted)
        .start()?;
    if receiver::checkpoint(&tx.query_one(receiver::LOCK, &[&&proof.vault.0[..]])?)
        .map_err(|_| Error::Unavailable)?
        != checkpoint
    {
        return Err(Error::Denied);
    }
    caller.current()?;
    let result = operation(
        &mut tx,
        &log,
        &VerifiedMember {
            card: &card,
            vault: proof.vault,
            role,
        },
    )
    .map_err(|error| receiver_error(error.as_ref()))?;
    caller.current()?;
    tx.commit()?;
    Ok(result)
}
