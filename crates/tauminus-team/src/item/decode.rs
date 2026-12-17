// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::{ItemHeader, SealedRecord};
use crate::{DeviceId, KeyKind, TeamError, VaultId};

const INVALID: TeamError = TeamError::BadEntry("invalid sealed item encoding");

fn fixed<const N: usize>(input: &mut &[u8]) -> Result<[u8; N], TeamError> {
    let (field, rest) = input.split_at_checked(N).ok_or(INVALID)?;
    *input = rest;
    field.try_into().map_err(|_| INVALID)
}

fn field<'a>(input: &mut &'a [u8]) -> Result<&'a [u8], TeamError> {
    let n = usize::try_from(u64::from_be_bytes(fixed(input)?)).map_err(|_| INVALID)?;
    let (field, rest) = input.split_at_checked(n).ok_or(INVALID)?;
    *input = rest;
    Ok(field)
}

impl<const IS_LOG: bool> SealedRecord<IS_LOG> {
    /// Decodes a canonical envelope without opening the ciphertext.
    pub fn from_bytes(mut input: &[u8]) -> Result<Self, TeamError> {
        if field(&mut input)? != Self::SIGNED_DOMAIN {
            return Err(INVALID);
        }
        let mut bytes = field(&mut input)?;
        if field(&mut bytes)? != Self::DOMAIN {
            return Err(INVALID);
        }
        let header = ItemHeader {
            vault: VaultId(fixed(&mut bytes)?),
            item: fixed(&mut bytes)?,
            kind: match fixed::<1>(&mut bytes)? {
                [1] => KeyKind::Data,
                [2] if !IS_LOG => KeyKind::Secrets,
                _ => return Err(INVALID),
            },
            epoch: u32::from_be_bytes(fixed(&mut bytes)?),
            seq: u64::from_be_bytes(fixed(&mut bytes)?),
            head: fixed(&mut bytes)?,
            writer: DeviceId(fixed(&mut bytes)?),
            counter: u64::from_be_bytes(fixed(&mut bytes)?),
        };
        if !bytes.is_empty() {
            return Err(INVALID);
        }
        let nonce = fixed(&mut input)?;
        let sealed = field(&mut input)?;
        let signature = fixed(&mut input)?;
        if !input.is_empty() || sealed.len() < 16 {
            return Err(INVALID);
        }
        Ok(Self {
            header,
            nonce,
            sealed: sealed.to_vec(),
            signature,
        })
    }
}
