// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What happens to the `state.db` file before it is opened: telling a damaged
//! file from one that is merely busy, refusing a newer version in place, and
//! quarantining a damaged file with its `-wal` and `-shm` (ADR 0042).
//!
//! A quarantine is a sequence of renames followed by a notice. The record
//! `state.db.quarantine` is durable through four phases: renaming, creating
//! the fresh database, notice pending, and done (the record removed when the
//! user dismisses the notice). A restart in any phase resumes from the
//! record. No fresh database is created in phase 1. Nothing is deleted.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use rusqlite::config::DbConfig;
use rusqlite::{Connection, ErrorCode, OpenFlags};
use tauminus_app::state::{
    MAX_ID_BYTES, MAX_NAME_BYTES, MAX_PANE_TREE_BYTES, MAX_PATH_BYTES, MAX_TABS, QuarantineNotice,
    StateError,
};

use super::schema;

pub(super) const DB: &str = "state.db";
const RECORD: &str = "state.db.quarantine";
pub(super) const LOCK: &str = "state.db.lock";
/// The files that belong to one database, as suffixes of `state.db`.
const SUFFIXES: [&str; 3] = ["", "-wal", "-shm"];

/// What a SQLite failure says about the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Cause {
    /// The file is not a database or is malformed.
    Corrupt,
    /// The file is fine and the call can work later: busy, locked, read-only,
    /// disk full, permission, I/O.
    Retryable,
    /// Anything else. Never a reason to move a file.
    Other,
}

/// Sorts a SQLite error code. Only `Corrupt` leads to quarantine.
pub(super) fn classify(code: ErrorCode) -> Cause {
    match code {
        ErrorCode::NotADatabase | ErrorCode::DatabaseCorrupt => Cause::Corrupt,
        ErrorCode::DatabaseBusy
        | ErrorCode::DatabaseLocked
        | ErrorCode::DiskFull
        | ErrorCode::ReadOnly
        | ErrorCode::CannotOpen
        | ErrorCode::PermissionDenied
        | ErrorCode::SystemIoFailure
        | ErrorCode::OutOfMemory
        | ErrorCode::OperationInterrupted
        | ErrorCode::FileLockingProtocolFailed => Cause::Retryable,
        _ => Cause::Other,
    }
}

pub(super) fn cause(error: &rusqlite::Error) -> Cause {
    error.sqlite_error_code().map_or(Cause::Other, classify)
}

/// A stored value that is over its byte bound: the file was not written by
/// this store.
#[derive(Debug)]
pub(super) struct OverLimit;

impl std::fmt::Display for OverLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a stored value is over its limit")
    }
}

impl std::error::Error for OverLimit {}

/// The text of a SQLite error without the SQL it came from: a failed
/// statement's error can carry its text, and the DDL is not for the user.
pub(super) fn safe_text(error: &rusqlite::Error) -> String {
    match error {
        rusqlite::Error::SqliteFailure(failure, message) => {
            message.clone().unwrap_or_else(|| failure.to_string())
        }
        rusqlite::Error::SqlInputError { error, msg, .. } => {
            format!("{error}: {msg}")
        }
        rusqlite::Error::FromSqlConversionFailure(_, _, source) if source.is::<OverLimit>() => {
            OverLimit.to_string()
        }
        other => other.to_string(),
    }
}

/// A SQLite error as the port reports it. The detail goes to the log.
pub(super) fn state_error(error: &rusqlite::Error) -> StateError {
    tracing::warn!(%error, "state.db call failed");
    let text = safe_text(error);
    if matches!(
        error,
        rusqlite::Error::FromSqlConversionFailure(_, _, source) if source.is::<OverLimit>()
    ) {
        return StateError::Corrupt(text);
    }
    match cause(error) {
        Cause::Corrupt => StateError::Corrupt(text),
        Cause::Retryable => StateError::Unavailable(text),
        Cause::Other => StateError::Database(text),
    }
}

/// What a look at an existing file found.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Health {
    Healthy,
    Corrupt(String),
}

/// A private scratch folder, removed when it drops on every path.
pub(super) struct Scratch(pub(super) PathBuf);

impl Scratch {
    /// Creates a new folder under the system temp folder, 0700 on Unix.
    pub(super) fn new() -> Result<Self, StateError> {
        let base = std::env::temp_dir();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let mut last = None;
        for attempt in 0..100 {
            let path = base.join(format!(
                "tauminus-state-check-{}-{nanos}-{attempt}",
                std::process::id()
            ));
            #[cfg_attr(not(unix), allow(unused_mut, reason = "only Unix sets a mode"))]
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
            match builder.create(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => last = Some(e),
                Err(e) => {
                    tracing::warn!(path = %path.display(), error = %e, "cannot create the scratch folder");
                    return Err(StateError::Unavailable(
                        "a scratch folder for the check could not be created".into(),
                    ));
                }
            }
        }
        tracing::warn!(base = %base.display(), error = ?last, "no free scratch folder name");
        Err(StateError::Unavailable(
            "a scratch folder for the check could not be created".into(),
        ))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Largest copy made for the check, by file: the database matches the page
/// limit, the WAL is generous for one checkpoint interval, the shm is a
/// fixed-size index.
const COPY_BUDGETS: [(&str, u64); 3] = [
    ("", MAX_COPY_DB_BYTES),
    ("-wal", MAX_COPY_WAL_BYTES),
    ("-shm", MAX_COPY_SHM_BYTES),
];
/// The database's budget equals the size the store lets SQLite grow to.
pub(super) const MAX_COPY_DB_BYTES: u64 = 512 * 1024 * 1024;
/// The WAL a legal write can leave behind after an unclean exit. The largest
/// transaction is a replacement of `MAX_TABS` tabs with a full pane tree and
/// full fields each: `MAX_TABS * (MAX_PANE_TREE_BYTES + 5 * MAX_ID_BYTES +
/// MAX_PATH_BYTES + MAX_NAME_BYTES)`, 137 MiB. The WAL holds every page the
/// transaction touches, and a page the cache spills mid-transaction and
/// changes again is written twice, so twice the payload is the bound; 32 MiB
/// more covers frame headers, index pages and a small write after it. About
/// 306 MiB. After a checkpoint `journal_size_limit` truncates the WAL to
/// 64 MiB, so only a crash leaves more than that.
pub(super) const MAX_COPY_WAL_BYTES: u64 = 2 * WORST_TRANSACTION_BYTES + 32 * 1024 * 1024;
/// Payload bytes of the largest accepted write.
pub(super) const WORST_TRANSACTION_BYTES: u64 =
    (MAX_TABS * (MAX_PANE_TREE_BYTES + 5 * MAX_ID_BYTES + MAX_PATH_BYTES + MAX_NAME_BYTES)) as u64;
/// What `journal_size_limit` keeps of the WAL after a checkpoint.
pub(super) const WAL_KEEP_BYTES: i64 = 64 * 1024 * 1024;
pub(super) const MAX_COPY_SHM_BYTES: u64 = 1024 * 1024;
/// Time the check of the copy may take before SQLite is interrupted.
const DIAGNOSE_BUDGET: std::time::Duration = std::time::Duration::from_secs(60);
/// The quarantine record is read whole; it is far smaller than this.
pub(super) const MAX_RECORD_BYTES: u64 = 1024 * 1024;
/// Preserved paths a record keeps. Older ones stay on disk and drop out of
/// the notice, so the record cannot grow without bound.
const MAX_RECORD_PATHS: usize = 64;

/// Copies at most `max` bytes of `from` to `to`, mode 0600. A missing source
/// is skipped; a source that turns out larger than `max` while copying is
/// [`StateError::TooLarge`].
fn copy_bounded(from: &Path, to: &Path, max: u64) -> Result<(), StateError> {
    use std::io::Read as _;
    let mut source = match fs::File::open(from) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(copy_failure(from, &e)),
    };
    let mut target = create_new_private(to).map_err(|e| copy_failure(to, &e))?;
    let copied = std::io::copy(&mut (&mut source).take(max + 1), &mut target)
        .map_err(|e| copy_failure(from, &e))?;
    if copied > max {
        return Err(StateError::TooLarge {
            file: short_name(from),
            bytes: copied,
            max,
        });
    }
    Ok(())
}

fn copy_failure(path: &Path, error: &std::io::Error) -> StateError {
    tracing::warn!(path = %path.display(), %error, "cannot copy to check");
    StateError::Unavailable(format!(
        "{} could not be copied to be checked",
        short_name(path)
    ))
}

/// Examines the database in `dir` on a copy of `state.db`, `state.db-wal` and
/// `state.db-shm`, whichever exist. SQLite creates or rewrites the `-shm`
/// and creates the `-wal` even for a read-only connection, so looking at the
/// real files would change them; a file that is refused must stay exactly as
/// it was. The copy still sees a version that lives only in the WAL. Reads the
/// schema version, refuses a newer one, then runs `PRAGMA integrity_check`.
/// O(size of the files): the copy, then the check.
///
/// # Errors
/// [`StateError::NewerVersion`], or a retryable [`StateError::Unavailable`]
/// when the files cannot be examined for a reason that says nothing about
/// them.
pub(super) fn diagnose(dir: &Path) -> Result<Health, StateError> {
    diagnose_members(dir, true)
}

fn diagnose_members(dir: &Path, sidecars: bool) -> Result<Health, StateError> {
    // Sizes first, without following links and without reading: a file over
    // its budget is neither copied nor opened.
    for (suffix, max) in COPY_BUDGETS
        .into_iter()
        .filter(|(suffix, _)| sidecars || suffix.is_empty())
    {
        let path = dir.join(format!("{DB}{suffix}"));
        if let Ok(meta) = fs::symlink_metadata(&path)
            && meta.len() > max
        {
            return Err(StateError::TooLarge {
                file: short_name(&path),
                bytes: meta.len(),
                max,
            });
        }
    }
    let scratch = Scratch::new()?;
    for (suffix, max) in COPY_BUDGETS
        .into_iter()
        .filter(|(suffix, _)| sidecars || suffix.is_empty())
    {
        let from = dir.join(format!("{DB}{suffix}"));
        let to = scratch.0.join(format!("{DB}{suffix}"));
        copy_bounded(&from, &to, max)?;
    }
    let mut conn =
        match Connection::open_with_flags(scratch.0.join(DB), OpenFlags::SQLITE_OPEN_READ_WRITE) {
            Ok(conn) => conn,
            Err(e) => return judge(&e),
        };
    // The copy is examined with the same distrust as the real file, and the
    // whole check has a time budget.
    let _ = conn.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false);
    let _ = conn.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true);
    let _ = conn.pragma_update(None, "cell_size_check", true);
    let started = std::time::Instant::now();
    let _ = conn.progress_handler(1000, Some(move || started.elapsed() > DIAGNOSE_BUDGET));
    let version = match schema::version(&conn) {
        Ok(version) => version,
        Err(e) => return judge(&e),
    };
    let supported = schema::latest();
    if version > supported {
        return Err(StateError::NewerVersion {
            found: version,
            supported,
        });
    }
    if version < 0 {
        // Neither refused as newer nor migrated: not a value this store writes.
        return Ok(Health::Corrupt("the schema version is negative".into()));
    }
    match integrity(&conn) {
        Ok(None) => {}
        Ok(Some(problem)) => return Ok(Health::Corrupt(problem)),
        Err(e) => return judge(&e),
    }
    // A file this store did not make is set aside, not adopted: a version 0
    // file that already holds objects, or a current file whose schema is not
    // the one the migrations build.
    if version == 0 {
        return match schema::foreign(&conn) {
            Ok(false) => Ok(Health::Healthy),
            Ok(true) => Ok(Health::Corrupt(
                "the file holds tables this store did not create".into(),
            )),
            Err(e) => judge(&e),
        };
    }
    if version == supported {
        return match schema::verify(&conn) {
            Ok(None) => Ok(Health::Healthy),
            Ok(Some(problem)) => Ok(Health::Corrupt(problem)),
            Err(e) => judge(&e),
        };
    }
    let at = usize::try_from(version).unwrap_or(usize::MAX);
    match schema::verify_before(&conn, schema::MIGRATIONS, at) {
        Ok(None) => Ok(Health::Healthy),
        Ok(Some(problem)) => Ok(Health::Corrupt(problem)),
        Err(e) => judge(&e),
    }
}

fn judge(error: &rusqlite::Error) -> Result<Health, StateError> {
    match cause(error) {
        Cause::Corrupt => Ok(Health::Corrupt(error.to_string())),
        _ => Err(StateError::Unavailable(error.to_string())),
    }
}

/// `None` when `PRAGMA integrity_check` says `ok`, else its first complaint.
pub(super) fn integrity(conn: &Connection) -> rusqlite::Result<Option<String>> {
    let mut statement = conn.prepare("PRAGMA integrity_check(1)")?;
    let mut rows = statement.query([])?;
    let mut first = None;
    if let Some(row) = rows.next()? {
        first = Some(row.get::<_, String>(0)?);
    }
    Ok(match first {
        Some(text) if text == "ok" => None,
        Some(text) => Some(text),
        None => Some("integrity_check returned nothing".into()),
    })
}

pub(super) fn main_path(dir: &Path) -> PathBuf {
    dir.join(DB)
}

/// True when any of `state.db`, its WAL or its shm file exists.
pub(super) fn any_exists(dir: &Path) -> bool {
    SUFFIXES
        .iter()
        .any(|suffix| dir.join(format!("{DB}{suffix}")).exists())
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct ArchiveOrigin {
    stamp: String,
    identity: String,
    proof: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct ArchiveMember {
    identity: String,
    proof: String,
    origin: Option<ArchiveOrigin>,
}

type ArchiveGroup = [Option<ArchiveMember>; 3];
type ArchiveGroups = std::collections::BTreeMap<String, ArchiveGroup>;

/// Where a quarantine stands (ADR 0042). The record file holds it, so a
/// restart in any phase resumes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Record {
    pub phase: Phase,
    pub stamp: String,
    /// Full paths of the preserved files. In phase 1 these are the files of
    /// earlier quarantines whose notice was never dismissed; from phase 2 on
    /// they also hold this quarantine's files.
    pub paths: Vec<String>,
    /// Native identities bound to destination suffixes before the first move.
    pub planned: std::collections::BTreeMap<String, String>,
    /// Absent in legacy journals, which predate the frozen source set.
    pub frozen: bool,
    /// Content proof for a pending WAL, whose inode can survive replacement bytes.
    pub wal_digest: Option<String>,
    /// Retargeted unrelated members must never share a database basename.
    pub destinations: std::collections::BTreeMap<String, String>,
    /// All three expected members, including absences, of every pending group.
    pub groups: ArchiveGroups,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    /// Moving the files; the fresh database does not exist yet.
    Renaming = 1,
    /// All renames are done; the fresh database is being created.
    Creating = 2,
    /// The fresh database is committed; the notice shows until dismissed.
    NoticePending = 3,
}

impl Record {
    fn encode(&self) -> String {
        serde_json::json!({
            "phase": self.phase as u8,
            "time": self.stamp,
            "paths": self.paths,
            "planned": self.planned,
            "frozen": self.frozen,
            "wal_digest": self.wal_digest,
            "destinations": self.destinations,
            "groups": self.groups,
        })
        .to_string()
    }

    fn decode(text: &str) -> Option<Self> {
        let value: serde_json::Value = serde_json::from_str(text).ok()?;
        let phase = match value["phase"].as_u64()? {
            1 => Phase::Renaming,
            2 => Phase::Creating,
            3 => Phase::NoticePending,
            _ => return None,
        };
        let stamp = value["time"].as_str()?.to_string();
        if !valid_stamp(&stamp) {
            return None;
        }
        let listed = value["paths"].as_array()?;
        // A record this store wrote holds at most MAX_RECORD_PATHS. More is
        // not one of ours, and is refused before any per-path work.
        if listed.len() > MAX_RECORD_PATHS {
            return None;
        }
        let paths = listed
            .iter()
            .map(|p| p.as_str().map(str::to_string))
            .collect::<Option<Vec<_>>>()?;
        let planned: std::collections::BTreeMap<String, String> = serde_json::from_value(
            value
                .get("planned")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({})),
        )
        .ok()?;
        if planned.len() > SUFFIXES.len()
            || planned
                .iter()
                .any(|(suffix, id)| !SUFFIXES.contains(&suffix.as_str()) || id.len() > 128)
        {
            return None;
        }
        let destinations: std::collections::BTreeMap<String, String> = serde_json::from_value(
            value
                .get("destinations")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({})),
        )
        .ok()?;
        if destinations.len() > SUFFIXES.len()
            || destinations
                .iter()
                .any(|(suffix, stamp)| !SUFFIXES.contains(&suffix.as_str()) || !valid_stamp(stamp))
        {
            return None;
        }
        let wal_digest = match value.get("wal_digest") {
            None | Some(serde_json::Value::Null) => None,
            Some(value) => {
                let digest = value.as_str()?;
                if !valid_wal_proof(digest) {
                    return None;
                }
                Some(digest.to_owned())
            }
        };
        Some(Self {
            phase,
            stamp,
            paths,
            planned,
            wal_digest,
            frozen: value.get("frozen").map_or(
                Some(value.get("planned").is_some()),
                serde_json::Value::as_bool,
            )?,
            destinations,
            groups: decode_archive_groups(value.get("groups"))?,
        })
    }

    /// The notice the record stands for: the folder and the preserved names.
    pub(super) fn notice(
        &self,
        dir: &Path,
        generation: String,
    ) -> Result<QuarantineNotice, StateError> {
        validate_notice_archives(dir, self)?;
        // The record is read back from disk, so only names that exist in the
        // folder are shown; a name with a path in it reduces to its last part.
        let files = self
            .paths
            .iter()
            .filter_map(|p| Path::new(p).file_name())
            .filter(|n| dir.join(n).exists())
            .map(|n| n.to_string_lossy().into_owned())
            .collect();
        Ok(QuarantineNotice {
            generation,
            folder: dir.display().to_string(),
            files,
        })
    }
}

/// The record, if one exists.
///
/// # Errors
/// The record cannot be read or is not one. The store stays closed.
pub(super) fn read_record(dir: &Path) -> Result<Option<Record>, StateError> {
    Ok(read_record_generation(dir)?.map(|(record, _)| record))
}

pub(super) fn pending_notice(dir: &Path) -> Result<Option<QuarantineNotice>, StateError> {
    read_record_generation(dir)?
        .filter(|(record, _)| record.phase == Phase::NoticePending)
        .map(|(record, generation)| record.notice(dir, generation))
        .transpose()
}

/// Every displayed basename gets a complete membership set, including older
/// notices carried through a later quarantine. Legacy paths prove only the
/// members actually named by that journal, never an adjacent unlisted WAL.
fn notice_groups(dir: &Path, record: &Record) -> Result<ArchiveGroups, StateError> {
    let mut groups = record.groups.clone();
    for path in &record.paths {
        let Some(name) = Path::new(path).file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(rest) = name.strip_prefix("state.db.broken-") else {
            continue;
        };
        for (index, suffix) in SUFFIXES.iter().enumerate() {
            let Some(stamp) = rest
                .strip_suffix(*suffix)
                .filter(|stamp| valid_stamp(stamp))
            else {
                continue;
            };
            if record.groups.contains_key(stamp) {
                continue;
            }
            let members = groups.entry(stamp.to_owned()).or_insert([None, None, None]);
            let archived = target(dir, stamp, suffix);
            if lexists(&archived) {
                members[index] = Some(observe_archive_member(&archived, index)?);
            }
        }
    }
    for (stamp, members) in &mut groups {
        let database = target(dir, stamp, "");
        // Reading and closing an archive may checkpoint its WAL. Once no
        // sidecar remains, retaining that same database cannot mix files.
        let standalone =
            !lexists(&target(dir, stamp, "-wal")) && !lexists(&target(dir, stamp, "-shm"));
        if standalone
            && members[0].as_ref().is_some_and(|member| {
                native_identity(&database).is_ok_and(|identity| identity == member.identity)
            })
        {
            let mut current = observe_archive_member(&database, 0)?;
            if let Some(previous) = &members[0]
                && current.proof == previous.proof
            {
                current.origin.clone_from(&previous.origin);
            }
            members[0] = Some(current);
            members[1] = None;
            members[2] = None;
        }
    }
    Ok(groups)
}

fn notice_group_conflict(dir: &Path, stamp: &str, members: &ArchiveGroup) -> Option<String> {
    SUFFIXES.iter().enumerate().find_map(|(index, suffix)| {
        let archived = target(dir, stamp, suffix);
        if !lexists(&archived)
            || members[index].as_ref().is_some_and(|member| archive_member_matches(&archived, member, index))
        {
            return None;
        }
        let partner = target(dir, stamp, if index == 0 { "-wal" } else { "" });
        Some(format!(
            "{} and {} do not match the recorded recovery group; the originals were left unchanged and must be kept separate before recovery",
            short_name(&partner), short_name(&archived)
        ))
    })
}

pub(super) fn validate_notice_archives(dir: &Path, record: &Record) -> Result<(), StateError> {
    for (stamp, members) in notice_groups(dir, record)? {
        if let Some(reason) = notice_group_conflict(dir, &stamp, &members) {
            return Err(StateError::Quarantine(reason));
        }
    }
    Ok(())
}

/// A completed move no longer authorizes touching the active workspace.
/// Rebuild unsafe displayed groups under independent names, copying only
/// their verified members and leaving foreign adjacent files untouched.
pub(super) fn prepare_notice_archives(
    dir: &Path,
    now_secs: u64,
    mut record: Record,
) -> Result<Record, StateError> {
    let groups = notice_groups(dir, &record)?;
    let mut previous = record.clone();
    previous.groups.clone_from(&groups);
    let mut plan = ArchivePlan {
        paths: record.paths.clone(),
        reserved: groups.keys().cloned().collect(),
        groups: groups.clone(),
        ..ArchivePlan::default()
    };
    for (stamp, members) in &groups {
        if notice_group_conflict(dir, stamp, members).is_some() {
            rebuild_archive_group(
                dir,
                &previous,
                &std::collections::BTreeMap::default(),
                stamp,
                now_secs,
                &mut plan,
            )?;
            plan.groups.remove(stamp);
        }
    }
    if plan.groups.len() > MAX_RECORD_PATHS || plan.paths.len() > MAX_RECORD_PATHS {
        return Err(StateError::Unavailable(
            "the notice has too many independent recovery groups; the existing journal was kept"
                .into(),
        ));
    }
    if record.groups != plan.groups || record.paths != plan.paths {
        record.groups = plan.groups;
        record.paths = plan.paths;
        sync_dir(dir)?;
        write_record(dir, &record)?;
    }
    Ok(record)
}

fn read_record_generation(dir: &Path) -> Result<Option<(Record, String)>, StateError> {
    use sha2::{Digest as _, Sha256};
    use std::fmt::Write as _;
    use std::io::Read as _;

    let path = dir.join(RECORD);
    if let Ok(meta) = fs::symlink_metadata(&path)
        && meta.len() > MAX_RECORD_BYTES
    {
        return Err(StateError::TooLarge {
            file: RECORD.into(),
            bytes: meta.len(),
            max: MAX_RECORD_BYTES,
        });
    }
    let identity = match native_identity(&path) {
        Ok(identity) => identity,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(StateError::Unavailable(format!(
                "the quarantine record cannot be identified: {error}"
            )));
        }
    };
    let text = match (|| -> std::io::Result<String> {
        let file = fs::File::open(&path)?;
        let mut text = String::new();
        file.take(MAX_RECORD_BYTES + 1).read_to_string(&mut text)?;
        Ok(text)
    })() {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) if e.kind() != std::io::ErrorKind::InvalidData => {
            tracing::warn!(path = %path.display(), error = %e, "quarantine record temporarily unavailable");
            // A sharing violation, permissions or another I/O failure says
            // nothing about the record's contents. Never offer to replace a
            // potentially healthy workspace because its record is locked.
            return Err(StateError::Unavailable(format!(
                "the quarantine record {RECORD} cannot be read: {e}"
            )));
        }
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "quarantine record unreadable");
            return Err(StateError::Quarantine(format!(
                "the quarantine record {RECORD} cannot be read"
            )));
        }
    };
    if text.len() as u64 > MAX_RECORD_BYTES {
        return Err(StateError::TooLarge {
            file: RECORD.into(),
            bytes: text.len() as u64,
            max: MAX_RECORD_BYTES,
        });
    }
    if native_identity(&path).ok().as_ref() != Some(&identity) {
        return Err(StateError::Unavailable(
            "the quarantine record changed while it was read".into(),
        ));
    }
    let mut digest = Sha256::new();
    digest.update(identity.as_bytes());
    digest.update([0]);
    digest.update(text.as_bytes());
    let mut generation = String::with_capacity(64);
    for byte in digest.finalize() {
        let _ = write!(generation, "{byte:02x}");
    }
    Record::decode(&text)
        .map(|record| Some((record, generation)))
        .ok_or_else(|| {
            tracing::warn!(path = %path.display(), "quarantine record does not parse");
            StateError::Quarantine(format!(
                "the quarantine record {RECORD} is not readable; starting empty moves it aside"
            ))
        })
}

/// Keeps a copy of the record that start-empty is about to replace, as
/// `state.db.quarantine.broken-<time>`, and returns its path so the notice
/// can list it. The active record stays where it is: it is replaced
/// atomically by the next record written, never removed first, so a failure
/// at any point leaves a record for the next start. The copy is a hard link
/// (no read of a record that may be oversize or unreadable); where hard links
/// are not supported a record within the size cap is copied. Nothing is
/// deleted.
///
/// # Errors
/// No free name, the link or copy failed, or the folder could not be flushed.
pub(super) fn archive_record(dir: &Path, now_secs: u64) -> Result<String, StateError> {
    let from = dir.join(RECORD);
    let to = (0..1_000)
        .map(|i| {
            dir.join(format!(
                "{RECORD}.broken-{}",
                format_stamp(now_secs.saturating_add(i))
            ))
        })
        .find(|path| !lexists(path))
        .ok_or_else(|| StateError::Quarantine("no free name for the quarantine record".into()))?;
    let fail = |e: std::io::Error| {
        tracing::warn!(from = %from.display(), to = %to.display(), error = %e, "cannot archive the record");
        StateError::Quarantine(format!(
            "the quarantine record {RECORD} could not be archived"
        ))
    };
    if fs::hard_link(&from, &to).is_err() {
        let size = fs::symlink_metadata(&from).map_err(fail)?.len();
        if size > MAX_RECORD_BYTES {
            return Err(StateError::TooLarge {
                file: RECORD.into(),
                bytes: size,
                max: MAX_RECORD_BYTES,
            });
        }
        let mut target = create_new_private(&to).map_err(fail)?;
        target
            .write_all(&fs::read(&from).map_err(fail)?)
            .map_err(fail)?;
        target.sync_all().map_err(fail)?;
    }
    sync_dir(dir)?;
    Ok(to.display().to_string())
}

/// Removes the temporary database of a creation that did not finish. It is
/// this store's own file and is never reused.
pub(super) fn remove_stray_creating(dir: &Path) {
    for suffix in ["", "-wal", "-shm"] {
        let _ = fs::remove_file(dir.join(format!("{DB}.creating{suffix}")));
    }
}

/// `YYYYMMDDTHHMMSSZ`. The stamp becomes part of a file name, so a record
/// holding anything else is refused.
fn valid_stamp(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 16
        && bytes.iter().enumerate().all(|(i, b)| match i {
            8 => *b == b'T',
            15 => *b == b'Z',
            _ => b.is_ascii_digit(),
        })
}

fn target(dir: &Path, stamp: &str, suffix: &str) -> PathBuf {
    dir.join(format!("{DB}.broken-{stamp}{suffix}"))
}

/// Starts a quarantine: picks a free name and writes the phase 1 record.
/// `earlier` are the preserved paths of a notice nobody dismissed yet.
///
/// # Errors
/// No free name, or the record could not be written. Nothing was moved.
pub(super) fn begin(dir: &Path, now_secs: u64, earlier: Vec<String>) -> Result<Record, StateError> {
    let previous = match read_record(dir) {
        Ok(record) => record,
        // The caller has already preserved this unusable record for an
        // explicit fresh start. Its atomic replacement still happens here.
        Err(StateError::Quarantine(_) | StateError::TooLarge { .. }) => None,
        Err(error) => return Err(error),
    };
    let mut groups = previous
        .filter(|record| record.phase == Phase::NoticePending)
        .map_or_else(ArchiveGroups::new, |record| record.groups);
    if groups.len() >= MAX_RECORD_PATHS {
        return Err(StateError::Unavailable(
            "the existing notice has too many recovery groups; its journal was kept".into(),
        ));
    }
    let stamp = free_stamp_avoiding(dir, now_secs, &groups.keys().cloned().collect())?;
    groups.insert(stamp.clone(), observe_active_group(dir)?);
    let record = Record {
        phase: Phase::Renaming,
        groups,
        stamp,
        paths: earlier,
        planned: available_identities(dir),
        wal_digest: wal_digest(dir)?,
        frozen: true,
        destinations: std::collections::BTreeMap::default(),
    };
    write_record(dir, &record)?;
    Ok(record)
}

fn free_stamp(dir: &Path, now_secs: u64) -> Result<String, StateError> {
    free_stamp_avoiding(dir, now_secs, &std::collections::BTreeSet::default())
}

fn free_stamp_avoiding(
    dir: &Path,
    now_secs: u64,
    reserved: &std::collections::BTreeSet<String>,
) -> Result<String, StateError> {
    let stamp = (0..1_000)
        .map(|i| format_stamp(now_secs.saturating_add(i)))
        .find(|stamp| {
            !reserved.contains(stamp)
                && SUFFIXES
                    .iter()
                    .all(|suffix| !lexists(&target(dir, stamp, suffix)))
        })
        .ok_or_else(|| StateError::Quarantine("no free quarantine name".into()))?;
    Ok(stamp)
}

/// Retarget a partially moved set without ever separating its DB and WAL.
/// Old names remain durable until the replacement journal is durable too.
pub(super) fn retarget(
    dir: &Path,
    now_secs: u64,
    previous: &Record,
    earlier: Vec<String>,
) -> Result<Record, StateError> {
    check_legacy_pair(dir, previous)?;
    // Finish only proven interrupted hard links under the existing durable
    // journal. Copies below must not retain an alias of an original inode.
    let mut unlinked = false;
    for suffix in SUFFIXES {
        let archived = destination(dir, previous, suffix);
        let active = dir.join(format!("{DB}{suffix}"));
        if recorded(previous, &archived) && same_file(&active, &archived) {
            fs::remove_file(&active).map_err(|_| {
                StateError::Unavailable(format!("{} could not be moved", short_name(&active)))
            })?;
            unlinked = true;
        }
    }
    if unlinked {
        sync_dir(dir)?;
    }
    let planned = available_identities(dir);
    let mut plan = ArchivePlan {
        paths: earlier,
        ..ArchivePlan::default()
    };
    let groups: std::collections::BTreeSet<_> = if previous.groups.is_empty() {
        SUFFIXES
            .iter()
            .map(|suffix| {
                previous
                    .destinations
                    .get(*suffix)
                    .unwrap_or(&previous.stamp)
                    .clone()
            })
            .collect()
    } else {
        previous.groups.keys().cloned().collect()
    };
    for group in groups {
        rebuild_archive_group(dir, previous, &planned, &group, now_secs, &mut plan)?;
    }
    for suffix in planned.keys() {
        if plan.destinations.contains_key(suffix) {
            continue;
        }
        let stamp = reserve_archive_group(dir, now_secs, &mut plan)?;
        let index = suffix_index(suffix);
        let mut members = [None, None, None];
        members[index] = Some(observe_archive_member(
            &dir.join(format!("{DB}{suffix}")),
            index,
        )?);
        plan.groups.insert(stamp.clone(), members);
        plan.destinations.insert(suffix.clone(), stamp);
    }
    if plan.groups.len() > MAX_RECORD_PATHS {
        return Err(StateError::Unavailable(
            "the pending recovery has too many independent groups; the previous journal was kept"
                .into(),
        ));
    }
    sync_dir(dir)?;
    let stamp = match plan.first {
        Some(stamp) => stamp,
        None => free_stamp(dir, now_secs)?,
    };
    plan.groups
        .entry(stamp.clone())
        .or_insert([None, None, None]);
    plan.paths.push(archive_record(dir, now_secs)?);
    let record = Record {
        phase: Phase::Renaming,
        stamp,
        paths: plan.paths,
        planned,
        wal_digest: wal_digest(dir)?,
        frozen: true,
        destinations: plan.destinations,
        groups: plan.groups,
    };
    write_record(dir, &record)?;
    Ok(record)
}

#[derive(Debug, Default)]
struct ArchivePlan {
    paths: Vec<String>,
    reserved: std::collections::BTreeSet<String>,
    destinations: std::collections::BTreeMap<String, String>,
    groups: ArchiveGroups,
    first: Option<String>,
}

fn reserve_archive_group(
    dir: &Path,
    now_secs: u64,
    plan: &mut ArchivePlan,
) -> Result<String, StateError> {
    let stamp = free_stamp_avoiding(dir, now_secs, &plan.reserved)?;
    plan.reserved.insert(stamp.clone());
    plan.first.get_or_insert_with(|| stamp.clone());
    Ok(stamp)
}

fn rebuild_archive_group(
    dir: &Path,
    previous: &Record,
    planned: &std::collections::BTreeMap<String, String>,
    group: &str,
    now_secs: u64,
    plan: &mut ArchivePlan,
) -> Result<(), StateError> {
    let mut sources = Vec::new();
    for suffix in SUFFIXES {
        if let Some(source) = verified_group_source(dir, previous, planned, group, suffix)? {
            sources.push((suffix, source));
        }
    }
    plan.paths.retain(|name| {
        SUFFIXES
            .iter()
            .all(|suffix| Path::new(name).file_name() != target(dir, group, suffix).file_name())
    });
    if sources.is_empty() {
        return Ok(());
    }
    let stamp = reserve_archive_group(dir, now_secs, plan)?;
    let mut members = [None, None, None];
    for (suffix, source) in sources {
        let index = suffix_index(suffix);
        let before = observe_archive_member(&source, index)?;
        if source == dir.join(format!("{DB}{suffix}")) {
            plan.destinations.insert(suffix.to_owned(), stamp.clone());
            members[index] = Some(before);
        } else {
            if let Some(bytes) = before
                .proof
                .strip_prefix("oversize:")
                .and_then(|size| size.parse().ok())
            {
                return Err(StateError::TooLarge {
                    file: short_name(&source),
                    bytes,
                    max: COPY_BUDGETS[index].1,
                });
            }
            let copy = target(dir, &stamp, suffix);
            copy_no_replace(&source, &copy).map_err(|_| {
                StateError::Unavailable(
                    "the partially moved workspace could not be copied under an independent name"
                        .into(),
                )
            })?;
            let mut copied = observe_archive_member(&copy, index)?;
            if copied.proof != before.proof
                || !archive_member_matches(&source, &before, index)
                || previous
                    .groups
                    .get(group)
                    .and_then(|members| members[index].as_ref())
                    .is_some_and(|expected| expected.proof != copied.proof)
            {
                return Err(StateError::Unavailable("an original changed while its recovery copy was made; the previous journal was kept".into()));
            }
            let name = short_name(&source);
            let original_stamp = name
                .strip_prefix("state.db.broken-")
                .and_then(|name| name.strip_suffix(suffix))
                .filter(|stamp| valid_stamp(stamp))
                .ok_or_else(|| {
                    StateError::Unavailable("a recovery source has no valid archive name".into())
                })?;
            copied.origin = Some(ArchiveOrigin {
                stamp: original_stamp.to_owned(),
                identity: before.identity,
                proof: before.proof,
            });
            members[index] = Some(copied);
            plan.paths.push(copy.display().to_string());
        }
    }
    plan.groups.insert(stamp, members);
    Ok(())
}

fn check_legacy_pair(dir: &Path, previous: &Record) -> Result<(), StateError> {
    // Legacy journals contain no frozen identity or content proof. When both
    // originals are already aside, copying only the DB would hide committed WAL
    // data, while adopting an unlisted WAL could consume someone else's file.
    // A journal that names the database but not the WAL was written after the
    // moves, so there the WAL is known to be foreign and is kept separate.
    let database = target(dir, &previous.stamp, "");
    let wal = target(dir, &previous.stamp, "-wal");
    if !previous.frozen
        && previous.planned.is_empty()
        && !dir.join(format!("{DB}-wal")).exists()
        && lexists(&database)
        && lexists(&wal)
        && !recorded(previous, &database)
        && !recorded(previous, &wal)
    {
        return Err(StateError::Quarantine(format!(
            "{} and {} may be one interrupted workspace; their ownership is unknown. Both were left unchanged; move them together to another folder, then restart Tauminus",
            short_name(&database),
            short_name(&wal),
        )));
    }
    Ok(())
}

fn verified_group_source(
    dir: &Path,
    previous: &Record,
    planned: &std::collections::BTreeMap<String, String>,
    group: &str,
    suffix: &str,
) -> Result<Option<PathBuf>, StateError> {
    let index = suffix_index(suffix);
    let Some(members) = previous.groups.get(group) else {
        return Ok(source_in_group(dir, previous, planned, group, suffix));
    };
    let Some(expected) = &members[index] else {
        return Ok(None);
    };
    let archived = target(dir, group, suffix);
    if archive_member_matches(&archived, expected, index) {
        return Ok(Some(archived));
    }
    if let Some(origin) = &expected.origin {
        let original = target(dir, &origin.stamp, suffix);
        let proof = ArchiveMember {
            identity: origin.identity.clone(),
            proof: origin.proof.clone(),
            origin: None,
        };
        if archive_member_matches(&original, &proof, index) {
            return Ok(Some(original));
        }
    }
    let active = dir.join(format!("{DB}{suffix}"));
    if previous.destinations.get(suffix).unwrap_or(&previous.stamp) == group
        && archive_member_matches(&active, expected, index)
    {
        return Ok(Some(active));
    }
    if lexists(&archived)
        || expected
            .origin
            .as_ref()
            .is_some_and(|origin| lexists(&target(dir, &origin.stamp, suffix)))
    {
        return Err(StateError::Quarantine(format!(
            "{} no longer matches its recorded original; the journal and all candidate originals were kept for recovery",
            short_name(&archived)
        )));
    }
    Ok(None)
}

fn source_in_group(
    dir: &Path,
    previous: &Record,
    planned: &std::collections::BTreeMap<String, String>,
    group: &str,
    suffix: &str,
) -> Option<PathBuf> {
    let archived = target(dir, group, suffix);
    let active = dir.join(format!("{DB}{suffix}"));
    let belongs = previous.destinations.get(suffix).unwrap_or(&previous.stamp) == group;
    let legacy = !previous.frozen && previous.planned.is_empty();
    let owned = archived.exists()
        && (recorded(previous, &archived)
            || (legacy
                && suffix.is_empty()
                && group == previous.stamp
                && !main_path(dir).exists()));
    if suffix.is_empty() && owned {
        return Some(archived);
    }
    let matches = previous
        .planned
        .get(suffix)
        .is_some_and(|expected| planned.get(suffix) == Some(expected))
        && matches_wal_digest(&active, suffix, previous);
    if belongs && (matches || (legacy && planned.contains_key(suffix))) {
        Some(active)
    } else if owned {
        Some(archived)
    } else {
        None
    }
}

/// Make an independent file: opening SQLite on an old DB/WAL pair must not
/// write through to the replacement archive. A failed copy leaves the old
/// journal and originals intact; retries reserve another free stamp.
fn copy_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    if !fs::symlink_metadata(from)?.is_file() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    let mut source = fs::File::open(from)?;
    let mut destination = create_new_private(to)?;
    std::io::copy(&mut source, &mut destination)?;
    destination.sync_all()
}

/// Phase 1: runs the renames that remain, then records phase 2 with the full
/// paths of the preserved files. Safe to run again after any partial run.
/// O(1): three renames.
///
/// # Errors
/// A rename failed, or a source and its target both exist. The record stays
/// in phase 1.
pub(super) fn finish_renames(dir: &Path, mut record: Record) -> Result<Record, StateError> {
    check_pending(dir, &record)?;
    let mut changed = freeze_pending_groups(dir, &mut record)? || !record.frozen;
    record.frozen = true;
    for suffix in SUFFIXES {
        let from = dir.join(format!("{DB}{suffix}"));
        if !from.exists() {
            continue;
        }
        let identity = native_identity(&from).map_err(|error| {
            tracing::warn!(%error, path = %from.display(), "cannot identify a workspace file before archiving");
            StateError::Unavailable(format!("{} could not be identified for recovery", short_name(&from)))
        })?;
        match record.planned.get(suffix) {
            Some(expected) if expected != &identity => {
                return Err(StateError::Quarantine(format!(
                    "{} changed before it could be preserved",
                    short_name(&from)
                )));
            }
            Some(_) => {}
            None => {
                record.planned.insert(suffix.to_owned(), identity);
                changed = true;
            }
        }
    }
    if changed {
        write_record(dir, &record)?;
    }
    // A record that is visible is not yet known to be durable: the flush that
    // followed its rename may have failed. Flush before the first move, and
    // move nothing if that fails, so a power loss cannot leave a partly
    // moved set without the record that ties it together.
    sync_dir(dir)?;
    check_sources(dir, &record)?;
    for suffix in SUFFIXES {
        let from = dir.join(format!("{DB}{suffix}"));
        let to = destination(dir, &record, suffix);
        if !from.exists() {
            continue;
        }
        if lexists(&to) && same_file(&from, &to) {
            // A crash between the link and the removal: finish the move.
            fs::remove_file(&from).map_err(|e| {
                tracing::warn!(path = %from.display(), error = %e, "cannot remove the old name");
                StateError::Unavailable(format!("{} could not be moved", short_name(&from)))
            })?;
            continue;
        }
        move_no_replace(&from, &to).map_err(|e| {
            tracing::warn!(from = %from.display(), to = %to.display(), error = %e, "rename failed");
            if lexists(&to) && !same_file(&from, &to) {
                StateError::Quarantine(format!(
                    "{} and {} both exist",
                    short_name(&from),
                    short_name(&to)
                ))
            } else {
                StateError::Unavailable(format!("{} could not be moved", short_name(&from)))
            }
        })?;
    }
    for suffix in SUFFIXES {
        let moved = destination(dir, &record, suffix);
        if moved.exists() {
            let name = moved.display().to_string();
            if !record.paths.contains(&name) {
                record.paths.push(name);
            }
        }
    }
    check_archive_groups(dir, &record)?;
    // Persist actual ownership while still in phase 1. If this flush fails
    // and the source is later restored, these moved files remain attributable
    // to the old attempt instead of being confused with foreign destinations.
    // The flush also makes all moves durable before phase 2 is published.
    write_record(dir, &record)?;
    record.phase = Phase::Creating;
    write_record(dir, &record)?;
    Ok(record)
}

/// Upgrade an older move record before touching another source. The DB may
/// already be aside while its WAL is still active; both locations belong to
/// the same frozen group, including the names absent from that group.
fn freeze_pending_groups(dir: &Path, record: &mut Record) -> Result<bool, StateError> {
    if !record.groups.is_empty() {
        return Ok(false);
    }
    let mut groups = ArchiveGroups::new();
    for (index, suffix) in SUFFIXES.iter().enumerate() {
        let stamp = record
            .destinations
            .get(*suffix)
            .unwrap_or(&record.stamp)
            .clone();
        let archived = target(dir, &stamp, suffix);
        let active = dir.join(format!("{DB}{suffix}"));
        let already_moved = lexists(&archived)
            && (recorded(record, &archived) || (suffix.is_empty() && !main_path(dir).exists()));
        let source = if already_moved { &archived } else { &active };
        let members = groups.entry(stamp).or_insert([None, None, None]);
        if !lexists(source) {
            continue;
        }
        let member = observe_archive_member(source, index)?;
        if record
            .planned
            .get(*suffix)
            .is_some_and(|expected| expected != &member.identity)
        {
            return Err(StateError::Quarantine(format!(
                "{} changed before its recovery group could be recorded",
                short_name(source)
            )));
        }
        record
            .planned
            .insert((*suffix).to_owned(), member.identity.clone());
        if *suffix == "-wal" {
            record.wal_digest = Some(member.proof.clone());
        }
        members[index] = Some(member);
    }
    record.groups = groups;
    check_archive_groups(dir, record)?;
    Ok(true)
}

fn destination(dir: &Path, record: &Record, suffix: &str) -> PathBuf {
    target(
        dir,
        record.destinations.get(suffix).unwrap_or(&record.stamp),
        suffix,
    )
}

/// Check the entire frozen set before the first mutation, also when a prompt
/// is revalidated under the workspace lock.
pub(super) fn check_pending(dir: &Path, record: &Record) -> Result<(), StateError> {
    check_destinations(dir, record)?;
    check_sources(dir, record)
}

/// The refusal for an active database that has a WAL which may belong to
/// another one. Without a WAL the database can be diagnosed on its own, so a
/// healthy restoration is still recognized.
pub(super) fn check_diagnosable(dir: &Path, record: &Record) -> Result<(), StateError> {
    if record.frozen
        && lexists(&dir.join(format!("{DB}-wal")))
        && let Err(error) = check_sources(dir, record)
    {
        if main_path(dir).exists() {
            // A WAL from the interrupted move cannot judge a replacement DB.
            // Examine only a private copy of the main file before offering reset.
            return match diagnose_members(dir, false) {
                Ok(Health::Healthy) => Err(StateError::Unavailable(
                    "state.db can be read independently of the old WAL; keep the files unchanged and retire the stale recovery record before reopening Tauminus".into(),
                )),
                Ok(Health::Corrupt(_)) => Err(error),
                Err(error) => Err(error),
            };
        }
        return Err(error);
    }
    Ok(())
}

/// Establish source membership before SQLite can combine an active DB with
/// a sidecar left behind by another database's interrupted move.
pub(super) fn check_sources(dir: &Path, record: &Record) -> Result<(), StateError> {
    for suffix in SUFFIXES {
        let source = dir.join(format!("{DB}{suffix}"));
        if !lexists(&source) {
            continue;
        }
        let found = native_identity(&source).map_err(|_| {
            StateError::Unavailable(format!(
                "{} could not be identified for recovery",
                short_name(&source)
            ))
        })?;
        // Bytes written over the database in place keep its identity, and the
        // old WAL would then supply its own pages to the new contents.
        let same_database = !suffix.is_empty()
            || record
                .groups
                .get(record.destinations.get("").unwrap_or(&record.stamp))
                .and_then(|members| members[0].as_ref())
                .is_none_or(|member| archive_member_matches(&source, member, 0));
        if !same_database || !matches_wal_digest(&source, suffix, record) {
            return Err(StateError::Quarantine(format!(
                "{} changed before it could be preserved",
                short_name(&source)
            )));
        }
        match record.planned.get(suffix) {
            Some(expected) if expected != &found => {
                return Err(StateError::Quarantine(format!(
                    "{} changed before it could be preserved",
                    short_name(&source)
                )));
            }
            None if record.frozen => {
                return Err(StateError::Quarantine(format!(
                    "{} appeared after recovery began and must be kept separate",
                    short_name(&source)
                )));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Refuse a conflicting member before moving any part of a SQLite file set.
pub(super) fn check_destinations(dir: &Path, record: &Record) -> Result<(), StateError> {
    check_archive_groups(dir, record)?;
    let main_unmoved = main_path(dir).exists();
    for suffix in SUFFIXES {
        let from = dir.join(format!("{DB}{suffix}"));
        let to = destination(dir, record, suffix);
        let source_exists = from.exists();
        let unrecorded_sidecar = !suffix.is_empty() && !recorded(record, &to);
        let wrong_identity = record.planned.contains_key(suffix) && !recorded(record, &to);
        // A restored active DB cannot conflict with an already copied WAL
        // belonging to another archived database group.
        let shares_main = record.destinations.get(suffix).unwrap_or(&record.stamp)
            == record.destinations.get("").unwrap_or(&record.stamp);
        if ((main_unmoved && shares_main) || source_exists || unrecorded_sidecar || wrong_identity)
            && lexists(&to)
            && !same_file(&from, &to)
        {
            let reason = if source_exists {
                format!("{} and {} both exist", short_name(&from), short_name(&to))
            } else {
                format!(
                    "{} already exists and must be kept separate",
                    short_name(&to)
                )
            };
            return Err(StateError::Quarantine(reason));
        }
    }
    Ok(())
}

/// Paths attributable to this record's moves. If the phase-1 database is
/// still present, a distinct target cannot belong to this attempt: moves
/// start with the database. Only a proven interrupted hard link is kept.
/// The moved DB can be inferred from move ordering, but absent sidecars
/// require recorded ownership or a proven interrupted hard link.
pub(super) fn archived_paths(dir: &Path, record: &Record) -> Vec<String> {
    let main_unmoved = record.phase == Phase::Renaming && main_path(dir).exists();
    SUFFIXES
        .iter()
        .filter_map(|suffix| {
            let path = destination(dir, record, suffix);
            let from = dir.join(format!("{DB}{suffix}"));
            let linked = same_file(&from, &path);
            let proven = record.planned.contains_key(*suffix) && recorded(record, &path);
            let owned = if main_unmoved {
                linked || proven
            } else {
                (suffix.is_empty() && !record.planned.contains_key(""))
                    || recorded(record, &path)
                    || linked
            };
            owned.then_some(path)
        })
        .filter(|path| lexists(path))
        .map(|path| path.display().to_string())
        .collect()
}

fn recorded(record: &Record, path: &Path) -> bool {
    for (stamp, members) in &record.groups {
        for (index, suffix) in SUFFIXES.iter().enumerate() {
            if path
                .file_name()
                .is_some_and(|name| name == format!("{DB}.broken-{stamp}{suffix}").as_str())
            {
                return members[index]
                    .as_ref()
                    .is_some_and(|member| archive_member_matches(path, member, index));
            }
        }
    }
    for suffix in SUFFIXES {
        let destination = format!(
            "{DB}.broken-{}{suffix}",
            record.destinations.get(suffix).unwrap_or(&record.stamp)
        );
        if path
            .file_name()
            .is_some_and(|name| name == destination.as_str())
            && let Some(expected) = record.planned.get(suffix)
        {
            return native_identity(path).is_ok_and(|found| &found == expected)
                && matches_wal_digest(path, suffix, record);
        }
    }
    record
        .paths
        .iter()
        .any(|name| Path::new(name).file_name() == path.file_name())
}

fn valid_wal_proof(proof: &str) -> bool {
    (proof.len() == 64 && proof.bytes().all(|byte| byte.is_ascii_hexdigit()))
        || proof.strip_prefix("oversize:").is_some_and(|size| {
            size.parse::<u64>()
                .is_ok_and(|size| size > MAX_COPY_WAL_BYTES)
        })
}

fn matches_wal_digest(path: &Path, suffix: &str, record: &Record) -> bool {
    suffix != "-wal"
        || record.wal_digest.as_ref().is_none_or(|expected| {
            if let Some(size) = expected.strip_prefix("oversize:") {
                return fs::symlink_metadata(path).is_ok_and(|meta| {
                    meta.is_file() && Some(meta.len()) == size.parse::<u64>().ok()
                });
            }
            content_digest(path).is_ok_and(|found| &found == expected)
        })
}

fn wal_digest(dir: &Path) -> Result<Option<String>, StateError> {
    let path = dir.join(format!("{DB}-wal"));
    if !lexists(&path) {
        return Ok(None);
    }
    // Oversized WALs are refused before SQLite opens them. Preserve them
    // unread on explicit reset, and reject a later shrink before reuse.
    let metadata = fs::symlink_metadata(&path).map_err(|_| {
        StateError::Unavailable("state.db-wal could not be identified for recovery".into())
    })?;
    if metadata.is_file() && metadata.len() > MAX_COPY_WAL_BYTES {
        return Ok(Some(format!("oversize:{}", metadata.len())));
    }
    content_digest(&path).map(Some).map_err(|_| {
        StateError::Unavailable("state.db-wal could not be fingerprinted for recovery".into())
    })
}

fn content_digest(path: &Path) -> std::io::Result<String> {
    content_digest_bounded(path, MAX_COPY_WAL_BYTES)
}

fn content_digest_bounded(path: &Path, max: u64) -> std::io::Result<String> {
    use sha2::{Digest as _, Sha256};
    use std::fmt::Write as _;
    use std::io::Read as _;
    let identity = native_identity(path)?;
    let mut file = fs::File::open(path)?;
    let before = file.metadata()?;
    let size = before.len();
    if size > max {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let mut digest = Sha256::new();
    let mut left = size;
    let mut buffer = [0_u8; 8 * 1024];
    while left != 0 {
        let limit = usize::try_from(left.min(buffer.len() as u64)).expect("bounded read");
        let count = file.read(&mut buffer[..limit])?;
        if count == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        digest.update(&buffer[..count]);
        left -= count as u64;
    }
    let after = file.metadata()?;
    if after.len() != size
        || after.modified()? != before.modified()?
        || native_identity(path)? != identity
    {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let mut text = String::with_capacity(64);
    for byte in digest.finalize() {
        let _ = write!(text, "{byte:02x}");
    }
    Ok(text)
}

/// Bind a displayed recovery choice to all current source files and the raw
/// journal, including a malformed journal whose error text may be unchanged.
pub(super) fn recovery_generation(dir: &Path) -> Result<String, StateError> {
    use sha2::{Digest as _, Sha256};
    use std::fmt::Write as _;
    let mut digest = Sha256::new();
    for (name, max) in [
        (DB, MAX_COPY_DB_BYTES),
        ("state.db-wal", MAX_COPY_WAL_BYTES),
        ("state.db-shm", MAX_COPY_SHM_BYTES),
        (RECORD, MAX_RECORD_BYTES),
    ] {
        digest.update(name.as_bytes());
        digest.update([0]);
        let path = dir.join(name);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                digest.update(b"absent");
                continue;
            }
            Err(error) => {
                return Err(StateError::Unavailable(format!(
                    "{name} cannot be observed for recovery: {error}"
                )));
            }
        };
        let identity = native_identity(&path).map_err(|_| {
            StateError::Unavailable(format!("{name} cannot be identified for recovery"))
        })?;
        digest.update(identity.as_bytes());
        digest.update(metadata.len().to_le_bytes());
        let modified = metadata.modified().map_err(|_| {
            StateError::Unavailable(format!("{name} cannot be observed for recovery"))
        })?;
        digest.update(format!("{modified:?}").as_bytes());
        // Oversized sources remain unread, as in diagnosis. Their identity,
        // length and modification time still bind the displayed choice.
        if metadata.len() <= max {
            let contents = content_digest_bounded(&path, max).map_err(|_| {
                StateError::Unavailable(format!("{name} changed or could not be read for recovery"))
            })?;
            digest.update(contents.as_bytes());
        }
        digest.update([0]);
    }
    let mut generation = String::with_capacity(64);
    for byte in digest.finalize() {
        let _ = write!(generation, "{byte:02x}");
    }
    Ok(generation)
}

fn suffix_index(suffix: &str) -> usize {
    SUFFIXES
        .iter()
        .position(|candidate| *candidate == suffix)
        .expect("known SQLite suffix")
}

fn archive_proof(path: &Path, index: usize) -> std::io::Result<String> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    let max = COPY_BUDGETS[index].1;
    if metadata.len() > max {
        return Ok(format!("oversize:{}", metadata.len()));
    }
    content_digest_bounded(path, max)
}

fn observe_archive_member(path: &Path, index: usize) -> Result<ArchiveMember, StateError> {
    let failure = || {
        StateError::Unavailable(format!(
            "{} could not be verified for recovery",
            short_name(path)
        ))
    };
    let identity = native_identity(path).map_err(|_| failure())?;
    let proof = archive_proof(path, index).map_err(|_| failure())?;
    if native_identity(path).ok().as_ref() != Some(&identity) {
        return Err(failure());
    }
    Ok(ArchiveMember {
        identity,
        proof,
        origin: None,
    })
}

fn archive_member_matches(path: &Path, member: &ArchiveMember, index: usize) -> bool {
    native_identity(path).is_ok_and(|identity| identity == member.identity)
        && archive_proof(path, index).is_ok_and(|proof| proof == member.proof)
        && native_identity(path).is_ok_and(|identity| identity == member.identity)
}

fn observe_active_group(dir: &Path) -> Result<ArchiveGroup, StateError> {
    let mut members = [None, None, None];
    for (index, suffix) in SUFFIXES.iter().enumerate() {
        let path = dir.join(format!("{DB}{suffix}"));
        if lexists(&path) {
            members[index] = Some(observe_archive_member(&path, index)?);
        }
    }
    Ok(members)
}

fn decode_archive_groups(value: Option<&serde_json::Value>) -> Option<ArchiveGroups> {
    let groups: ArchiveGroups =
        serde_json::from_value(value.cloned().unwrap_or_else(|| serde_json::json!({}))).ok()?;
    if groups.len() > MAX_RECORD_PATHS
        || groups.iter().any(|(stamp, members)| {
            !valid_stamp(stamp)
                || members.iter().enumerate().any(|(index, member)| {
                    member.as_ref().is_some_and(|member| {
                        !valid_archive_identity(&member.identity, &member.proof, index)
                            || member.origin.as_ref().is_some_and(|origin| {
                                !valid_stamp(&origin.stamp)
                                    || !valid_archive_identity(
                                        &origin.identity,
                                        &origin.proof,
                                        index,
                                    )
                            })
                    })
                })
        })
    {
        return None;
    }
    Some(groups)
}

fn valid_archive_identity(identity: &str, proof: &str, index: usize) -> bool {
    !identity.is_empty()
        && identity.len() <= 128
        && ((proof.len() == 64 && proof.bytes().all(|byte| byte.is_ascii_hexdigit()))
            || proof.strip_prefix("oversize:").is_some_and(|size| {
                size.parse::<u64>()
                    .is_ok_and(|size| size > COPY_BUDGETS[index].1)
            }))
}

/// Complete names are checked for every group, including copied-only groups
/// and the deliberately absent partners of DB-only or WAL-only groups.
pub(super) fn check_archive_groups(dir: &Path, record: &Record) -> Result<(), StateError> {
    for (stamp, members) in &record.groups {
        for (index, suffix) in SUFFIXES.iter().enumerate() {
            let archived = target(dir, stamp, suffix);
            match &members[index] {
                None if lexists(&archived) => {
                    return Err(StateError::Quarantine(format!(
                        "{} appeared beside another preserved file and must be kept separate",
                        short_name(&archived)
                    )));
                }
                Some(member) => {
                    if archive_member_matches(&archived, member, index) {
                        continue;
                    }
                    let active = dir.join(format!("{DB}{suffix}"));
                    let unmoved = record.phase == Phase::Renaming
                        && record.destinations.get(*suffix).unwrap_or(&record.stamp) == stamp
                        && !lexists(&archived)
                        && lexists(&active);
                    if unmoved && !archive_member_matches(&active, member, index) {
                        return Err(StateError::Quarantine(format!(
                            "{} changed before it could be preserved",
                            short_name(&active)
                        )));
                    }
                    if !unmoved {
                        return Err(StateError::Quarantine(format!(
                            "{} no longer matches its recorded recovery group; all originals were kept",
                            short_name(&archived)
                        )));
                    }
                }
                None => {}
            }
        }
    }
    Ok(())
}

fn available_identities(dir: &Path) -> std::collections::BTreeMap<String, String> {
    SUFFIXES
        .iter()
        .filter_map(|suffix| {
            native_identity(&dir.join(format!("{DB}{suffix}")))
                .ok()
                .map(|id| ((*suffix).to_owned(), id))
        })
        .collect()
}

fn native_identity(path: &Path) -> std::io::Result<String> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    Ok(match file_id::get_file_id(path)? {
        file_id::FileId::Inode {
            device_id,
            inode_number,
        } => format!("unix:{device_id:x}:{inode_number:x}"),
        file_id::FileId::LowRes {
            volume_serial_number,
            file_index,
        } => format!("win32:{volume_serial_number:x}:{file_index:x}"),
        file_id::FileId::HighRes {
            volume_serial_number,
            file_id,
        } => format!("win128:{volume_serial_number:x}:{file_id:x}"),
    })
}

/// Phase 3: the fresh database is committed.
pub(super) fn notice_pending(dir: &Path, mut record: Record) -> Result<Record, StateError> {
    record.phase = Phase::NoticePending;
    write_record(dir, &record)?;
    Ok(record)
}

/// Phase 4: the user dismissed the notice. Removes the record.
///
/// Nothing moves after this step, so the order it needs is only that the
/// removal is eventually durable. If the flush fails the error is reported;
/// after a power loss the record may come back in phase 3, which shows the
/// notice once more and is dismissed again. Nothing is lost either way.
pub(super) fn done(dir: &Path, generation: &str) -> Result<(), StateError> {
    let Some((record, current)) = read_record_generation(dir)? else {
        return Ok(());
    };
    if record.phase != Phase::NoticePending || current != generation {
        return Err(StateError::Unavailable(
            "the workspace notice changed; read it again before dismissing it".into(),
        ));
    }
    match fs::remove_file(dir.join(RECORD)) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(StateError::Quarantine(format!("remove the record: {e}"))),
    }
    sync_dir(dir)?;
    Ok(())
}

/// Writes the record whole through a temporary file and a rename, so a
/// crash leaves the old record or the new one.
fn write_record(dir: &Path, record: &Record) -> Result<(), StateError> {
    let fail = |e: std::io::Error| {
        tracing::warn!(error = %e, dir = %dir.display(), "cannot write the quarantine record");
        StateError::Unavailable(format!(
            "the quarantine record {RECORD} could not be written"
        ))
    };
    let temporary = dir.join(format!("{RECORD}.tmp"));
    let mut kept = record.clone();
    if kept.paths.len() > MAX_RECORD_PATHS {
        kept.paths.drain(..kept.paths.len() - MAX_RECORD_PATHS);
    }
    let mut file = replace_private(&temporary).map_err(fail)?;
    file.write_all(kept.encode().as_bytes()).map_err(fail)?;
    file.sync_all().map_err(fail)?;
    drop(file);
    fs::rename(&temporary, dir.join(RECORD)).map_err(fail)?;
    sync_dir(dir)?;
    Ok(())
}

/// The last part of a path, for messages. Full paths go to the log only.
pub(super) fn short_name(path: &Path) -> String {
    path.file_name()
        .map_or_else(|| "?".into(), |n| n.to_string_lossy().into_owned())
}

/// Creates a file that must not exist yet, mode 0600 on Unix. `create_new`
/// is `O_CREAT | O_EXCL`, which fails on a symbolic link at the name instead
/// of following it.
pub(super) fn create_new_private(path: &Path) -> std::io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

/// Removes a stale file at `path`, then creates it new and private.
pub(super) fn replace_private(path: &Path) -> std::io::Result<fs::File> {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    create_new_private(path)
}

/// Refuses a symbolic link or anything but a regular file at the names the
/// store reads or writes: a planted link would make a write land elsewhere.
///
/// # Errors
/// [`StateError::Unavailable`] naming the file.
pub(super) fn check_regular(dir: &Path) -> Result<(), StateError> {
    for name in ["state.db", "state.db-wal", "state.db-shm", RECORD, LOCK] {
        match fs::symlink_metadata(dir.join(name)) {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => {
                tracing::warn!(path = %dir.join(name).display(), "not a regular file");
                return Err(StateError::Unavailable(format!(
                    "{name} is a link or not a regular file"
                )));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                tracing::warn!(path = %dir.join(name).display(), error = %e, "cannot examine");
                return Err(StateError::Unavailable(format!(
                    "{name} cannot be examined"
                )));
            }
        }
    }
    Ok(())
}

/// True when a name exists, a dangling link included.
pub(super) fn lexists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

/// Moves `from` to `to` without ever replacing `to`.
///
/// On Unix a hard link fails when the target exists, then the source name is
/// removed; an interruption between the two leaves both names on one file,
/// which [`same_file`] recognises at the next start. Elsewhere the target is
/// checked first and the file renamed: the store holds its lock, so nothing
/// else creates the target in between, and no half-moved state exists.
pub(super) fn move_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    if let Some(result) = MOVE_HOOK.with(|hook| hook.borrow_mut().as_mut().map(|f| f(from, to))) {
        return result;
    }
    #[cfg(unix)]
    {
        match fs::hard_link(from, to) {
            Ok(()) => fs::remove_file(from),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(e),
            Err(_) if lexists(to) => Err(std::io::ErrorKind::AlreadyExists.into()),
            Err(_) => fs::rename(from, to),
        }
    }
    #[cfg(not(unix))]
    {
        if lexists(to) {
            return Err(std::io::ErrorKind::AlreadyExists.into());
        }
        fs::rename(from, to)
    }
}

/// True when both names are regular files and the same file: the state after
/// a crash between the link and the removal in [`move_no_replace`]. Links are
/// not followed, so an archive name that is a symbolic link to the active
/// file is never taken for a completed hard link.
fn same_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        match (fs::symlink_metadata(a), fs::symlink_metadata(b)) {
            (Ok(a), Ok(b)) => {
                a.is_file() && b.is_file() && a.dev() == b.dev() && a.ino() == b.ino()
            }
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        // Nothing here makes a hard link, so no half-moved pair arises.
        let _ = (a, b);
        false
    }
}

/// Flushes the folder so the renames and creations in it are durable.
///
/// Fail closed: where a directory flush is supported, an error is returned
/// and the caller stops, so the record never runs ahead of the moves it
/// orders. Two cases are not errors. Where the filesystem does not support a
/// directory flush (`Unsupported` or `InvalidInput`, as some network
/// filesystems answer), the flush is skipped. On Windows a directory cannot
/// be opened for a flush: there, rename durability relies on the filesystem,
/// and the record phases keep a restart safe regardless, because the record
/// file itself is flushed before the first move and each move is resumed
/// file by file, whichever subset of them survived.
pub(super) fn sync_dir(dir: &Path) -> Result<(), StateError> {
    match flush_dir(dir) {
        Ok(()) => Ok(()),
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::InvalidInput
            ) =>
        {
            tracing::debug!(error = %e, "directory flush is not supported here");
            Ok(())
        }
        Err(e) => {
            tracing::warn!(dir = %dir.display(), error = %e, "cannot flush the state folder");
            Err(StateError::Unavailable(
                "the state folder could not be flushed to disk".into(),
            ))
        }
    }
}

#[cfg_attr(
    not(unix),
    allow(clippy::unnecessary_wraps, reason = "only Unix flushes a folder")
)]
fn flush_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    if let Some(result) = FLUSH_HOOK.with(|hook| hook.borrow_mut().as_mut().map(|f| f(dir))) {
        return result;
    }
    #[cfg(unix)]
    {
        fs::File::open(dir)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

#[cfg(test)]
type FlushHook = Box<dyn FnMut(&Path) -> std::io::Result<()>>;

#[cfg(test)]
type MoveHook = Box<dyn FnMut(&Path, &Path) -> std::io::Result<()>>;

#[cfg(test)]
thread_local! {
    /// Replaces a move on this thread, including a failed unlink after linking.
    pub(super) static MOVE_HOOK: std::cell::RefCell<Option<MoveHook>> =
        const { std::cell::RefCell::new(None) };
    /// Replaces the folder flush on this thread, for tests.
    pub(super) static FLUSH_HOOK: std::cell::RefCell<Option<FlushHook>> =
        const { std::cell::RefCell::new(None) };
}

/// UTC time as `YYYYMMDDTHHMMSSZ`.
pub(super) fn format_stamp(secs: u64) -> String {
    let days = i64::try_from(secs / 86_400).unwrap_or(0);
    let rest = secs % 86_400;
    let (year, month, day) = civil(days);
    format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

/// Days since 1970-01-01 to (year, month, day), proleptic Gregorian.
fn civil(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}
