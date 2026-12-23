// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Proof that both ends of a connection know the session's secret.
//!
//! The socket's folder already keeps other accounts out. The secret keeps out
//! other programs of the same account: an agent in the next session must not
//! be able to type into this one.

use std::fmt;

use sha2::{Digest, Sha256};

use super::HeldId;

/// 32 random bytes, new for each connection.
pub type Nonce = [u8; 32];

const BLOCK: usize = 64;

/// What a client that proved itself may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// See the screen.
    Watch,
    /// See it, and take control: type, resize, end the session.
    Control,
}

/// Who made a proof, so one side's proof cannot be sent back as the other's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Client,
    Holder,
}

/// The secret of one session, or the key a [`Role`] derives from it.
#[derive(Clone)]
pub struct Secret([u8; 32]);

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(..)")
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        self.0.fill(0);
        // Keeps the write: without a reader it could be removed as dead.
        std::hint::black_box(&self.0);
    }
}

impl Secret {
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// The key of a role. Handing out the watch key gives no way back to the
    /// secret, so its owner cannot take control.
    #[must_use]
    pub fn key(&self, role: Role) -> Self {
        match role {
            Role::Control => self.clone(),
            Role::Watch => Self(hmac(&self.0, &[b"tauminus hold v1 watch key"])),
        }
    }

    /// The proof `side` sends in `role` on the connection of these nonces.
    /// `self` is that role's [`key`](Self::key).
    pub fn proof(
        &self,
        side: Side,
        role: Role,
        session: HeldId,
        client: &Nonce,
        holder: &Nonce,
    ) -> [u8; 32] {
        let label: &[u8] = match side {
            Side::Client => b"tauminus hold v1 client",
            Side::Holder => b"tauminus hold v1 holder",
        };
        let role = [match role {
            Role::Watch => 1,
            Role::Control => 2,
        }];
        // Every part has a fixed length for its label, so no two inputs
        // produce the same bytes.
        hmac(&self.0, &[label, &role, session.as_bytes(), client, holder])
    }

    /// Whether `proof` is the one [`proof`](Self::proof) makes, in a time that
    /// does not depend on where they differ.
    pub fn verify(
        &self,
        proof: &[u8; 32],
        side: Side,
        role: Role,
        session: HeldId,
        client: &Nonce,
        holder: &Nonce,
    ) -> bool {
        let expected = self.proof(side, role, session, client, holder);
        let difference = expected
            .iter()
            .zip(proof)
            .fold(0, |all, (a, b)| all | (a ^ b));
        std::hint::black_box(difference) == 0
    }
}

/// HMAC-SHA256 (RFC 2104) with a 32-byte key.
fn hmac(key: &[u8; 32], parts: &[&[u8]]) -> [u8; 32] {
    let pad = |fill: u8| {
        let mut block = [fill; BLOCK];
        for (byte, key) in block.iter_mut().zip(key) {
            *byte ^= key;
        }
        block
    };
    let mut inner = Sha256::new();
    inner.update(pad(0x36));
    for part in parts {
        inner.update(part);
    }
    let mut outer = Sha256::new();
    outer.update(pad(0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_matches_the_published_vector() {
        // RFC 4231, case 1, whose 20-byte key is padded with zeros as HMAC
        // itself pads it.
        let mut key = [0; 32];
        key[..20].fill(0x0b);
        let expected = "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7";
        assert_eq!(
            data_encoding::HEXLOWER.encode(&hmac(&key, &[b"Hi ", b"There"])),
            expected
        );
    }

    #[test]
    fn a_proof_holds_only_for_its_side_role_session_and_nonces() {
        let secret = Secret::from_bytes([7; 32]);
        let session = HeldId::from_bytes([1; 16]);
        let (client, holder) = ([2; 32], [3; 32]);
        let proof = secret.proof(Side::Client, Role::Control, session, &client, &holder);
        let holds = |secret: &Secret, side, role, session, client: &Nonce, holder: &Nonce| {
            secret.verify(&proof, side, role, session, client, holder)
        };
        let other = HeldId::from_bytes([9; 16]);
        assert!(holds(
            &secret,
            Side::Client,
            Role::Control,
            session,
            &client,
            &holder
        ));
        assert!(!holds(
            &secret,
            Side::Holder,
            Role::Control,
            session,
            &client,
            &holder
        ));
        assert!(!holds(
            &secret,
            Side::Client,
            Role::Watch,
            session,
            &client,
            &holder
        ));
        assert!(!holds(
            &secret,
            Side::Client,
            Role::Control,
            other,
            &client,
            &holder
        ));
        assert!(!holds(
            &secret,
            Side::Client,
            Role::Control,
            session,
            &holder,
            &client
        ));
        assert!(!holds(
            &secret.key(Role::Watch),
            Side::Client,
            Role::Control,
            session,
            &client,
            &holder
        ));
        assert!(!holds(
            &Secret::from_bytes([8; 32]),
            Side::Client,
            Role::Control,
            session,
            &client,
            &holder
        ));
    }

    #[test]
    fn a_secret_stays_out_of_debug_output() {
        assert_eq!(format!("{:?}", Secret::from_bytes([7; 32])), "Secret(..)");
    }
}
