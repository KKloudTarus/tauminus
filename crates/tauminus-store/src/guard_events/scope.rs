// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The verified local launch scope for a helper's opaque agent and session
//! tokens. Only registrations create mappings. Replay snapshots an encrypted
//! mapping into the event, so later registration or host removal cannot change
//! the attribution of a previously committed denial.

use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauminus_app::guard_broker::audit::GuardEvent;
use zeroize::Zeroizing;

use super::{db_error, open_sealed, seal_event};

pub(super) const SCHEMA: &str = "
    CREATE TABLE launch_scopes (
        host TEXT NOT NULL, agent TEXT NOT NULL, token TEXT NOT NULL,
        fingerprint BLOB NOT NULL, sealed BLOB NOT NULL,
        PRIMARY KEY(host, agent, token)
    ) WITHOUT ROWID;";
const MAX_SCOPE: usize = 16 * 1024;

#[derive(Deserialize, Serialize)]
pub(super) struct LaunchScope {
    pub(super) token: Option<String>,
    pub(super) session: String,
    pub(super) project: Option<String>,
}

fn scope_id(database: &str, host: &str, agent: &str) -> String {
    // Agent keys are fixed-width hex, distinct from an event's integer row ID.
    format!("{database}/launch/{host}/{agent}")
}

pub(super) fn register(
    tx: &Transaction<'_>,
    database: &str,
    public: &[u8; 32],
    host: &str,
    agent: &str,
    scope: &LaunchScope,
) -> Result<(), String> {
    let plain =
        Zeroizing::new(serde_json::to_vec(scope).map_err(|_| "invalid guard launch scope")?);
    if plain.len() > MAX_SCOPE {
        return Err("guard launch scope exceeds the size limit".into());
    }
    let id = scope_id(database, host, agent);
    let fingerprint: [u8; 32] = Sha256::new()
        .chain_update(id.as_bytes())
        .chain_update(&*plain)
        .finalize()
        .into();
    let token = scope.token.as_deref().unwrap_or_default();
    let existing: Option<[u8; 32]> = tx
        .query_row(
            "SELECT fingerprint FROM launch_scopes WHERE host=?1 AND agent=?2 AND token=?3",
            params![host, agent, token],
            |row| row.get(0),
        )
        .optional()
        .map_err(db_error)?;
    if let Some(existing) = existing {
        return if fingerprint == existing {
            Ok(())
        } else {
            Err("guard registration conflicts with its original launch".into())
        };
    }
    let sealed =
        seal_event(&id, public, &plain).map_err(|_| "could not seal guard launch scope")?;
    tx.execute(
        "INSERT INTO launch_scopes(host,agent,token,fingerprint,sealed) VALUES (?1,?2,?3,?4,?5)",
        params![host, agent, token, fingerprint, sealed],
    )
    .map_err(db_error)?;
    Ok(())
}

pub(super) fn find(tx: &Transaction<'_>, event: &GuardEvent) -> Result<Option<Vec<u8>>, String> {
    let Some(agent) = event.agent.as_ref() else {
        return Ok(None);
    };
    if let Some(token) = event.session.as_ref() {
        return tx
            .query_row(
                "SELECT sealed FROM launch_scopes WHERE host=?1 AND agent=?2 AND token=?3",
                params![event.host, agent, token],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_error);
    }
    // Some helper denials have no session token. The agent key alone can
    // identify the launch only when there is a single verified binding.
    let mut statement = tx
        .prepare("SELECT sealed FROM launch_scopes WHERE host=?1 AND agent=?2 LIMIT 2")
        .map_err(db_error)?;
    let mut rows = statement
        .query(params![event.host, agent])
        .map_err(db_error)?;
    let first = rows
        .next()
        .map_err(db_error)?
        .map(|row| row.get(0))
        .transpose()
        .map_err(db_error)?;
    Ok(if rows.next().map_err(db_error)?.is_none() {
        first
    } else {
        None
    })
}

pub(super) fn apply(
    database: &str,
    event: &mut GuardEvent,
    sealed: &[u8],
    secret: &[u8; 32],
) -> Result<(), String> {
    let agent = event
        .agent
        .as_ref()
        .ok_or("missing agent for guard launch scope")?;
    let plain = open_sealed(
        sealed,
        &scope_id(database, &event.host, agent),
        secret,
        MAX_SCOPE,
    )?;
    let scope: LaunchScope =
        serde_json::from_slice(&plain).map_err(|_| "invalid guard launch scope")?;
    if event.session.is_some() && event.session != scope.token {
        return Err("session does not match its guard launch scope".into());
    }
    event.session = Some(scope.session);
    event.project = scope.project;
    Ok(())
}
