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

mod groups;
mod staged;
#[cfg(test)]
pub(super) fn trim_record_for_test(record: &mut Record) -> Result<(), StateError> {
    groups::trim_record(record)
}
use groups::{
    VerifiedGroups, archive_member_matches, freeze_pending_groups, is_complete,
    observe_active_group, observe_archive_member,
};
pub(super) use groups::{check_archive_groups, check_destinations, check_sources};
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

/// How old a file's times must be before an unchanged time proves that nothing
/// was written since. The coarsest clock is FAT's, 2 s; one second more covers
/// the tick by which a filesystem's clock trails the system clock.
pub(super) const SETTLED: std::time::Duration = std::time::Duration::from_secs(3);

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
    let found = diagnose_members(dir, true);
    #[cfg(test)]
    DIAGNOSED_HOOK.with(|hook| {
        if let Some(diagnosed) = hook.borrow_mut().as_mut() {
            diagnosed(dir);
        }
    });
    found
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

/// The active files as they were just before a diagnosis, by identity, length
/// and times. Reads no contents, so a check costs far less than a diagnosis.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct ActiveFiles([Option<ActiveFile>; 3]);

#[derive(Debug, PartialEq, Eq)]
struct ActiveFile {
    identity: String,
    bytes: u64,
    modified: std::time::SystemTime,
    changed: std::time::SystemTime,
}

impl ActiveFiles {
    /// `None` when these facts could not prove later that nothing changed: a
    /// file cannot be observed, is open for writing, or was written so
    /// recently that another write could leave its times as they are.
    pub(super) fn observe(dir: &Path) -> Option<Self> {
        let now = std::time::SystemTime::now();
        let mut files = [None, None, None];
        for (file, suffix) in files.iter_mut().zip(SUFFIXES) {
            let path = dir.join(format!("{DB}{suffix}"));
            // Before the times are read, so they include every closed write.
            let idle = no_writer(&path);
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return None,
            };
            let modified = metadata.modified().ok()?;
            let changed = change_time(&metadata)?;
            let settled = [modified, changed]
                .into_iter()
                .all(|time| now.duration_since(time).is_ok_and(|age| age >= SETTLED));
            if !settled || !idle {
                return None;
            }
            *file = Some(ActiveFile {
                identity: native_identity(&path).ok()?,
                bytes: metadata.len(),
                modified,
                changed,
            });
        }
        Some(Self(files))
    }

    pub(super) fn unchanged(&self, dir: &Path) -> bool {
        Self::observe(dir).as_ref() == Some(self)
    }
}

/// The inode change time, which a program cannot set back as it can the
/// modification time.
#[cfg(unix)]
fn change_time(metadata: &fs::Metadata) -> Option<std::time::SystemTime> {
    use std::os::unix::fs::MetadataExt as _;
    let seconds = u64::try_from(metadata.ctime()).ok()?;
    let nanos = u32::try_from(metadata.ctime_nsec()).ok()?;
    std::time::UNIX_EPOCH.checked_add(std::time::Duration::new(seconds, nanos))
}

/// The standard library has no stable change time here.
#[cfg(not(unix))]
fn change_time(metadata: &fs::Metadata) -> Option<std::time::SystemTime> {
    metadata.modified().ok()
}

/// False while a program has the file open for writing: Windows may record
/// the time of its writes only when it closes the file.
#[cfg(windows)]
fn no_writer(path: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt as _;
    const FILE_SHARE_READ: u32 = 1;
    const FILE_SHARE_DELETE: u32 = 4;
    fs::File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
        .open(path)
        .is_ok()
}

/// Elsewhere a write call sets the file's times at once. A write through a
/// shared mapping of another program may not, and is not noticed here.
#[cfg(not(windows))]
fn no_writer(_path: &Path) -> bool {
    true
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
    /// The standalone image of the verified DB/WAL pair. None is legacy;
    /// an empty value records that a new pair could not be checkpointed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    checkpoint: Option<String>,
    /// A fresh informed choice preserved only part of this database group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    incomplete: Option<String>,
    /// Expected proof of the missing original WAL beside an incomplete database.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    missing_member: Option<ArchivePeer>,
}

type ArchiveGroup = [Option<ArchiveMember>; 3];
type ArchiveGroups = std::collections::BTreeMap<String, ArchiveGroup>;

/// The recorded proof of an expected member that was missing when its
/// warning was saved. An older group may have no proof for that member.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct MissingProof {
    pub(super) index: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) identity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) proof: Option<String>,
}

/// The expected identity, digest, checkpoint image or absence of one member
/// of a warned recovery group.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct GroupProof {
    pub(super) index: usize,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) absent: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) identity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) proof: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) checkpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) path_stamp: Option<String>,
}

/// The expected proof of the original WAL a partial database was separated
/// from. Its file stays at the original archive stamp.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct ArchivePeer {
    pub(super) identity: String,
    pub(super) proof: String,
}

/// A warning kept in the journal. Missing warnings carry the expected
/// member proofs so a restored file can be verified; old text-only entries
/// read as other warnings that stay until dismissal. Warnings for a whole
/// group keep stored proofs even when a later quarantine carries them on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SavedWarning {
    pub(super) text: String,
    pub(super) missing: Vec<MissingProof>,
    pub(super) whole: Vec<GroupProof>,
}

impl MissingProof {
    /// Whether the file at `path` is the expected member. Equal content is
    /// enough, also for a copy. An oversize proof holds only the length, so
    /// it needs the same file.
    fn verifies(&self, path: &Path) -> bool {
        let (Some(identity), Some(expected)) = (&self.identity, &self.proof) else {
            return false;
        };
        archive_proof(path, self.index).is_ok_and(|proof| proof == *expected)
            && (!expected.starts_with("oversize:")
                || native_identity(path).is_ok_and(|current| current == *identity))
    }
}

impl From<&str> for SavedWarning {
    fn from(text: &str) -> Self {
        Self::other(text.to_owned())
    }
}

impl SavedWarning {
    pub(super) fn other(text: String) -> Self {
        Self {
            text,
            missing: Vec::new(),
            whole: Vec::new(),
        }
    }

    pub(super) fn missing(text: String, missing: Vec<MissingProof>) -> Self {
        Self {
            text,
            missing,
            whole: Vec::new(),
        }
    }

    pub(super) fn with_whole(mut self, whole: Vec<GroupProof>) -> Self {
        self.whole = whole;
        self
    }

    fn still_missing(&mut self, dir: &Path, stamp: &str) -> bool {
        if !self.whole.is_empty() {
            if self.whole_verifies(dir, stamp) {
                return false;
            }
            self.describe(dir, stamp);
            return true;
        }
        if self.missing.is_empty() {
            return true;
        }
        self.missing
            .retain(|proof| !proof.verifies(&target(dir, stamp, SUFFIXES[proof.index])));
        if self.missing.is_empty() {
            return false;
        }
        self.describe(dir, stamp);
        true
    }

    fn member_path(dir: &Path, stamp: &str, member: &GroupProof) -> PathBuf {
        target(
            dir,
            member.path_stamp.as_deref().unwrap_or(stamp),
            SUFFIXES[member.index],
        )
    }

    fn whole_member_verified(dir: &Path, stamp: &str, member: &GroupProof) -> bool {
        let path = Self::member_path(dir, stamp, member);
        let (Some(identity), Some(proof)) = (&member.identity, &member.proof) else {
            return false;
        };
        archive_proof(&path, member.index).is_ok_and(|current| {
            &current == proof
                && (!proof.starts_with("oversize:")
                    || native_identity(&path).is_ok_and(|found| &found == identity))
        })
    }

    fn whole_verifies(&self, dir: &Path, stamp: &str) -> bool {
        let members: Vec<&GroupProof> = self.whole.iter().filter(|p| p.index != 2).collect();
        if members.is_empty() {
            return false;
        }
        let mut pair = true;
        for member in &members {
            let path = Self::member_path(dir, stamp, member);
            if member.absent {
                if lexists(&path) {
                    pair = false;
                }
                continue;
            }
            if !Self::whole_member_verified(dir, stamp, member) {
                pair = false;
            }
        }
        if pair {
            return true;
        }
        let database = members.iter().any(|member| {
            member.index == 0
                && !member.absent
                && member.checkpoint.as_ref().is_some_and(|checkpoint| {
                    !checkpoint.is_empty()
                        && archive_proof(&Self::member_path(dir, stamp, member), 0)
                            .is_ok_and(|current| &current == checkpoint)
                })
        });
        database
            && !lexists(&target(
                dir,
                self.whole
                    .iter()
                    .find(|member| member.index == 1)
                    .and_then(|member| member.path_stamp.as_deref())
                    .unwrap_or(stamp),
                "-wal",
            ))
            && !members.iter().any(|member| {
                member.index == 0
                    && member.absent
                    && lexists(&Self::member_path(dir, stamp, member))
            })
    }

    fn missing_names(&self, dir: &Path, stamp: &str) -> Vec<String> {
        let mut names = Vec::new();
        if self.whole.is_empty() {
            for proof in &self.missing {
                if let Some(suffix) = SUFFIXES.get(proof.index) {
                    let name = short_name(&target(dir, stamp, suffix));
                    if !name.is_empty() {
                        names.push(name);
                    }
                }
            }
        } else {
            for member in &self.whole {
                if member.index == 2 || member.absent {
                    continue;
                }
                let path = Self::member_path(dir, stamp, member);
                let name = short_name(&path);
                if !name.is_empty() && !Self::whole_member_verified(dir, stamp, member) {
                    names.push(name);
                }
            }
        }
        names
    }

    /// Say what is at each expected name now, and keep the added sentences.
    fn describe(&mut self, dir: &Path, stamp: &str) {
        if !self.whole.is_empty() {
            let mut absent_names = Vec::new();
            let mut present_names = Vec::new();
            for member in &self.whole {
                if member.index == 2 || member.absent {
                    continue;
                }
                let path = Self::member_path(dir, stamp, member);
                let name = short_name(&path);
                if name.is_empty() {
                    continue;
                }
                if !lexists(&path) {
                    absent_names.push(name);
                } else if !Self::whole_member_verified(dir, stamp, member) {
                    present_names.push(name);
                }
            }
            for word in self.text.split_whitespace() {
                let name = word
                    .trim_end_matches(['.', ',', ';', ':', ')', '('])
                    .trim_matches(|c: char| {
                        !c.is_ascii_alphanumeric() && c != '-' && c != '_' && c != '.'
                    });
                if !name.contains(".broken-") {
                    continue;
                }
                if absent_names.iter().any(|existing| existing == name)
                    || present_names.iter().any(|existing| existing == name)
                {
                    continue;
                }
                if !lexists(&dir.join(name)) {
                    absent_names.push(name.to_owned());
                }
            }
            let mut parts = Vec::new();
            if !absent_names.is_empty() {
                parts.push(format!(
                    "the preserved file {} is missing at this path",
                    absent_names.join(" and ")
                ));
            }
            if !present_names.is_empty() {
                parts.push(format!(
                    "the file now at {} could not be verified as the original",
                    present_names.join(" and ")
                ));
            }
            if self.text.contains("could not be verified with ")
                || self.text.contains("could not be verified. Keep")
            {
                // A saved partial or verification warning keeps its earlier
                // wording; any current status is added after it.
                let base = self
                    .text
                    .split_once(" This recovery still needs attention: ")
                    .map_or_else(|| self.text.clone(), |(base, _)| base.to_owned());
                self.text = if parts.is_empty() {
                    base
                } else {
                    format!(
                        "{base} This recovery still needs attention: {}.",
                        parts.join("; ")
                    )
                };
                return;
            }
            if parts.is_empty() {
                return;
            }
            let added = self
                .text
                .split_once(KEEP_TOGETHER)
                .map_or("", |(_, added)| added);
            self.text = format!(
                "Committed changes may be missing: {}. {KEEP_TOGETHER}{added}",
                parts.join("; ")
            );
            return;
        }
        if let Some(text) = missing_warning_text(dir, stamp, &self.missing) {
            let added = self
                .text
                .split_once(KEEP_TOGETHER)
                .map_or("", |(_, added)| added);
            self.text = format!("{text}{added}");
        }
    }
}

impl serde::Serialize for SavedWarning {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.missing.is_empty() && self.whole.is_empty() {
            serializer.serialize_str(&self.text)
        } else {
            use serde::ser::SerializeMap as _;
            let entries = 2 + usize::from(!self.whole.is_empty());
            let mut map = serializer.serialize_map(Some(entries))?;
            map.serialize_entry("text", &self.text)?;
            if !self.missing.is_empty() || self.whole.is_empty() {
                map.serialize_entry("missing", &self.missing)?;
            }
            if !self.whole.is_empty() {
                map.serialize_entry("whole", &self.whole)?;
            }
            map.end()
        }
    }
}

impl<'de> serde::Deserialize<'de> for SavedWarning {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        match value {
            serde_json::Value::String(text) => Ok(Self::other(text)),
            serde_json::Value::Object(map) => {
                let text = map
                    .get("text")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| serde::de::Error::custom("warning text is missing"))?
                    .to_owned();
                let whole: Vec<GroupProof> = match map.get("whole") {
                    Some(value) => {
                        serde_json::from_value(value.clone()).map_err(serde::de::Error::custom)?
                    }
                    None => Vec::new(),
                };
                let missing: Vec<MissingProof> = match map.get("missing") {
                    Some(value) => {
                        serde_json::from_value(value.clone()).map_err(serde::de::Error::custom)?
                    }
                    None if !whole.is_empty() => Vec::new(),
                    None => return Err(serde::de::Error::custom("warning proof is missing")),
                };
                if missing.is_empty() && whole.is_empty() {
                    return Err(serde::de::Error::custom("warning proof is empty"));
                }
                Ok(Self {
                    text,
                    missing,
                    whole,
                })
            }
            _ => Err(serde::de::Error::custom("unknown warning entry")),
        }
    }
}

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
    /// Warnings already shown for a group, kept until the notice is dismissed.
    pub warnings: std::collections::BTreeMap<String, SavedWarning>,
    /// Unlisted WALs that were left uncopied, with the reason. Bound like
    /// the other journal lists; a retry never copies the same file again.
    pub unlisted_skipped: std::collections::BTreeMap<String, String>,
    /// Identity and digest of each archived recovery journal, by file name.
    pub journal_proofs: std::collections::BTreeMap<String, PathProof>,
}

/// The recorded identity and content proof of an archived recovery journal.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct PathProof {
    pub(super) identity: String,
    pub(super) proof: String,
}

impl PathProof {
    fn verifies(&self, path: &Path) -> bool {
        let Ok(metadata) = fs::symlink_metadata(path) else {
            return false;
        };
        if !metadata.is_file() {
            return false;
        }
        if let Some(size) = self.proof.strip_prefix("oversize:") {
            size.parse::<u64>().ok() == Some(metadata.len())
                && native_identity(path).is_ok_and(|found| found == self.identity)
        } else {
            content_digest_bounded(path, MAX_RECORD_BYTES).is_ok_and(|proof| proof == self.proof)
        }
    }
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
            "warnings": self.warnings,
            "unlisted_skipped": self.unlisted_skipped,
            "journal_proofs": self.journal_proofs,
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
        let warnings: std::collections::BTreeMap<String, SavedWarning> = serde_json::from_value(
            value
                .get("warnings")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({})),
        )
        .ok()?;
        if warnings.len() > MAX_RECORD_PATHS
            || warnings
                .iter()
                .any(|(stamp, warning)| !valid_stamp(stamp) || !valid_saved_warning(warning))
        {
            return None;
        }
        let unlisted_skipped = decode_unlisted_skipped(value.get("unlisted_skipped"))?;
        let journal_proofs = decode_journal_proofs(value.get("journal_proofs"))?;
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
            warnings,
            unlisted_skipped,
            journal_proofs,
        })
    }

    /// The notice the record stands for: the folder and the preserved names.
    pub(super) fn notice(&self, dir: &Path, generation: &str) -> QuarantineNotice {
        // The store has independently opened a healthy installed workspace.
        // Unresolved archives remain strict recovery inputs, but cannot turn
        // that workspace into a read-only session or hide its warning.
        let (warnings, unresolved, extra_files) = VerifiedGroups::notice_state(dir, self);
        // The record is read back from disk, so only names that exist in the
        // folder are shown; a name with a path in it reduces to its last part.
        // An expected archive member that is missing stays listed as unresolved.
        let mut files: Vec<String> = self
            .paths
            .iter()
            .filter_map(|p| Path::new(p).file_name())
            .filter(|n| {
                dir.join(n).exists() || unresolved.contains(&n.to_string_lossy().into_owned())
            })
            .map(|n| n.to_string_lossy().into_owned())
            .collect();
        for name in extra_files {
            if !name.is_empty() && !files.contains(&name) {
                files.push(name);
            }
        }
        for name in &unresolved {
            if !name.is_empty() && !files.contains(name) {
                files.push(name.clone());
            }
        }
        while files.len() > MAX_RECORD_PATHS {
            let Some(index) = files.iter().position(|name| !unresolved.contains(name)) else {
                break;
            };
            files.remove(index);
        }
        if files.len() > MAX_RECORD_PATHS {
            files.truncate(MAX_RECORD_PATHS);
        }
        // Another file at the path is not missing: its warning says that it
        // could not be verified.
        let missing: Vec<String> = files
            .iter()
            .filter(|name| unresolved.contains(*name) && !lexists(&dir.join(name)))
            .cloned()
            .collect();
        let generation = notice_generation(generation, &files, &warnings);
        QuarantineNotice {
            generation,
            folder: dir.display().to_string(),
            files,
            missing,
            warnings,
        }
    }
}

/// The visible projection participates in consent even when the preserved
/// journal must stay byte-identical. Active workspace writes do not change
/// the decision about this recovery notice.
fn notice_generation(record: &str, files: &[String], warnings: &[String]) -> String {
    use sha2::{Digest as _, Sha256};
    use std::fmt::Write as _;
    let mut digest = Sha256::new();
    digest.update(record.as_bytes());
    for parts in [files, warnings] {
        digest.update(parts.len().to_le_bytes());
        for part in parts {
            digest.update(part.len().to_le_bytes());
            digest.update(part.as_bytes());
        }
    }
    let mut result = String::with_capacity(64);
    for byte in digest.finalize() {
        let _ = write!(result, "{byte:02x}");
    }
    result
}

/// The record, if one exists.
///
/// # Errors
/// The record cannot be read or is not one. The store stays closed.
pub(super) fn read_record(dir: &Path) -> Result<Option<Record>, StateError> {
    Ok(read_record_generation(dir)?.map(|(record, _)| record))
}

pub(super) fn pending_notice(dir: &Path) -> Result<Option<QuarantineNotice>, StateError> {
    Ok(read_record_generation(dir)?
        .filter(|(record, _)| record.phase == Phase::NoticePending)
        .map(|(record, generation)| record.notice(dir, &generation)))
}

/// A completed move no longer authorizes touching the active workspace.
/// Rebuild unsafe displayed groups under independent names, copying only
/// their verified members and leaving foreign adjacent files untouched.
pub(super) fn prepare_notice_archives(
    dir: &Path,
    now_secs: u64,
    mut record: Record,
) -> Result<Record, StateError> {
    let mut verified = VerifiedGroups::read(dir, &record)?;
    let groups = verified.groups().clone();
    let previous = verified.record(&record);
    let mut unlisted_skipped = record.unlisted_skipped.clone();
    let mut plan = ArchivePlan {
        paths: record.paths.clone(),
        reserved: groups.keys().cloned().collect(),
        groups: previous.groups.clone(),
        ..ArchivePlan::default()
    };
    for path in verified.missing_paths(dir) {
        if !plan.paths.contains(&path) {
            plan.paths.push(path);
        }
    }
    let mut extra_warnings: std::collections::BTreeMap<String, SavedWarning> =
        std::collections::BTreeMap::new();
    for (stamp, members) in &groups {
        if !verified.can_rebuild(stamp) {
            continue;
        }
        if !is_complete(dir, stamp, members) {
            match rebuild_archive_group(dir, &previous, &verified, stamp, now_secs, &mut plan) {
                Ok(Some(new_stamp)) => {
                    plan.groups.remove(stamp);
                    if record.warnings.contains_key(stamp) {
                        plan.warning_moves.push((stamp.clone(), new_stamp));
                    }
                }
                Ok(None) => {}
                Err(_) => {
                    extra_warnings.insert(
                        stamp.clone(),
                        SavedWarning::other(groups::verification_warning(dir, stamp, members)),
                    );
                }
            }
        }
    }
    copy_unlisted_wals(
        dir,
        now_secs,
        &mut verified,
        &mut plan,
        &mut unlisted_skipped,
    );
    let current_warnings = verified.warning_map(dir);
    let mut warnings = record.warnings.clone();
    for (stamp, warning) in extra_warnings {
        warnings.entry(stamp).or_insert(warning);
    }
    merge_saved_warnings(dir, &mut warnings, &current_warnings, false);
    // A legacy pair without a checkpoint proof saves its missing state the
    // first time it is seen, so a later foreign file cannot turn it into a
    // silently paired archive.
    let legacy_missing: std::collections::BTreeMap<String, SavedWarning> = current_warnings
        .iter()
        .filter(|(stamp, warning)| {
            if warning.missing.is_empty() {
                return false;
            }
            if warning.missing.iter().any(|proof| proof.proof.is_none()) {
                return true;
            }
            !main_path(dir).exists()
                && groups
                    .get(*stamp)
                    .and_then(|members| members[0].as_ref())
                    .is_none_or(|database| database.checkpoint.is_none())
        })
        .map(|(stamp, warning)| (stamp.clone(), warning.clone()))
        .collect();
    merge_saved_warnings(dir, &mut warnings, &legacy_missing, true);
    for (old, new) in &plan.warning_moves {
        if let Some(text) = warnings.remove(old) {
            warnings.entry(new.clone()).or_insert(text);
        }
    }
    if record != previous
        || record.groups != plan.groups
        || record.paths != plan.paths
        || record.warnings != warnings
        || record.unlisted_skipped != unlisted_skipped
    {
        record.planned.clone_from(&previous.planned);
        record.wal_digest.clone_from(&previous.wal_digest);
        record.groups = plan.groups;
        record.paths = plan.paths;
        record.warnings = warnings;
        record.unlisted_skipped = unlisted_skipped;
        groups::trim_record(&mut record)?;
        sync_dir(dir)?;
        publish_record(dir, &record, Some(&mut plan.copies))?;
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

fn observe_journal_proof(path: &Path) -> Option<PathProof> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    let identity = native_identity(path).ok()?;
    let proof = if metadata.len() > MAX_RECORD_BYTES {
        format!("oversize:{}", metadata.len())
    } else {
        content_digest_bounded(path, MAX_RECORD_BYTES).ok()?
    };
    Some(PathProof { identity, proof })
}

fn is_journal_archive_name(name: &str) -> Option<&str> {
    name.strip_prefix("state.db.quarantine.broken-")
        .filter(|stamp| valid_stamp(stamp))
}

fn journal_proofs_for(
    dir: &Path,
    paths: &[String],
    previous: std::collections::BTreeMap<String, PathProof>,
) -> std::collections::BTreeMap<String, PathProof> {
    let mut proofs = previous;
    for path in paths {
        let Some(name) = Path::new(path).file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if is_journal_archive_name(name).is_none() || proofs.contains_key(name) {
            continue;
        }
        if let Some(proof) = observe_journal_proof(&dir.join(name)) {
            proofs.insert(name.to_owned(), proof);
        }
    }
    proofs
}

/// Warnings for archived recovery journals that are missing or changed.
pub(super) fn journal_archive_observations(
    dir: &Path,
    record: &Record,
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut warnings = Vec::new();
    let mut missing = Vec::new();
    let mut unverified = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for path in &record.paths {
        let Some(name) = Path::new(path).file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if name.is_empty()
            || is_journal_archive_name(name).is_none()
            || !seen.insert(name.to_owned())
        {
            continue;
        }
        let at = dir.join(name);
        if !lexists(&at) {
            missing.push(name.to_owned());
            warnings.push(format!(
                "Committed changes may be missing: the preserved recovery journal {name} is missing at this path. {KEEP_TOGETHER}"
            ));
        } else if record
            .journal_proofs
            .get(name)
            .is_some_and(|proof| !proof.verifies(&at))
        {
            unverified.push(name.to_owned());
            warnings.push(format!(
                "Committed changes may be missing: the file now at {name} could not be verified as the original recovery journal. {KEEP_TOGETHER}"
            ));
        }
    }
    (warnings, missing, unverified)
}

fn decode_journal_proofs(
    value: Option<&serde_json::Value>,
) -> Option<std::collections::BTreeMap<String, PathProof>> {
    let proofs: std::collections::BTreeMap<String, PathProof> =
        serde_json::from_value(value.cloned().unwrap_or_else(|| serde_json::json!({}))).ok()?;
    if proofs.len() > MAX_RECORD_PATHS
        || proofs.iter().any(|(name, proof)| {
            is_journal_archive_name(name).is_none()
                || !valid_path_proof(&proof.identity, &proof.proof)
        })
    {
        return None;
    }
    Some(proofs)
}

fn valid_path_proof(identity: &str, proof: &str) -> bool {
    !identity.is_empty()
        && identity.len() <= 128
        && ((proof.len() == 64 && proof.bytes().all(|byte| byte.is_ascii_hexdigit()))
            || proof.strip_prefix("oversize:").is_some_and(|size| {
                size.parse::<u64>()
                    .is_ok_and(|size| size > MAX_RECORD_BYTES)
            }))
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
    archive_record_owned(dir, now_secs).map(|(path, _)| path)
}

fn archive_record_owned(dir: &Path, now_secs: u64) -> Result<(String, bool), StateError> {
    let from = dir.join(RECORD);
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name
                .to_str()
                .and_then(|name| name.strip_prefix("state.db.quarantine.broken-"))
                .is_some_and(valid_stamp)
                && same_identity(&from, &entry.path())
            {
                sync_dir(dir)?;
                return Ok((entry.path().display().to_string(), false));
            }
        }
    }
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
    Ok((to.display().to_string(), true))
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
    let mut warnings = previous
        .as_ref()
        .map(|record| record.warnings.clone())
        .unwrap_or_default();
    let mut groups = ArchiveGroups::new();
    if let Some(previous) = previous.as_ref() {
        let carried = VerifiedGroups::carried(dir, previous)?;
        merge_saved_warnings(dir, &mut warnings, &carried.warnings, true);
        groups = carried.groups;
    }
    let stamp = free_stamp_avoiding(dir, now_secs, &groups.keys().cloned().collect())?;
    groups.insert(stamp.clone(), observe_active_group(dir)?);
    let journal_proofs = journal_proofs_for(
        dir,
        &earlier,
        previous
            .as_ref()
            .map(|record| record.journal_proofs.clone())
            .unwrap_or_default(),
    );
    let mut record = Record {
        phase: Phase::Renaming,
        groups,
        stamp,
        paths: earlier,
        planned: available_identities(dir),
        wal_digest: wal_digest(dir)?,
        frozen: true,
        destinations: std::collections::BTreeMap::default(),
        warnings,
        unlisted_skipped: previous
            .as_ref()
            .map(|record| record.unlisted_skipped.clone())
            .unwrap_or_default(),
        journal_proofs,
    };
    groups::trim_record(&mut record)?;
    write_record(dir, &mut record)?;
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
#[expect(
    clippy::too_many_lines,
    reason = "the retarget plan keeps every archive group decision together"
)]
pub(super) fn retarget(
    dir: &Path,
    now_secs: u64,
    previous: &Record,
    earlier: Vec<String>,
) -> Result<Record, StateError> {
    let mut verified = VerifiedGroups::read_for_choice(dir, previous)?;
    let previous = &verified.record(previous);
    let mut unlisted_skipped = previous.unlisted_skipped.clone();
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
    for path in verified.missing_paths(dir) {
        if !plan.paths.contains(&path) {
            plan.paths.push(path);
        }
    }
    let active_stamps: std::collections::BTreeSet<String> = std::iter::once(previous.stamp.clone())
        .chain(previous.destinations.values().cloned())
        .collect();
    for (group, members) in &previous.groups {
        // Historical groups stay where they are and never enter a new copy plan.
        if !active_stamps.contains(group) {
            let kept = verified
                .expected_group(group)
                .cloned()
                .unwrap_or_else(|| members.clone());
            if kept.iter().any(Option::is_some) {
                plan.groups.insert(group.clone(), kept);
            }
            continue;
        }
        if !verified.can_rebuild(group) {
            continue;
        }
        if let Some(new_stamp) =
            rebuild_archive_group(dir, previous, &verified, group, now_secs, &mut plan)?
            && previous.warnings.contains_key(group)
        {
            plan.warning_moves.push((group.clone(), new_stamp));
        }
    }
    copy_unlisted_wals(
        dir,
        now_secs,
        &mut verified,
        &mut plan,
        &mut unlisted_skipped,
    );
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
    sync_dir(dir)?;
    let stamp = match plan.first {
        Some(stamp) => stamp,
        None => free_stamp(dir, now_secs)?,
    };
    plan.groups
        .entry(stamp.clone())
        .or_insert([None, None, None]);
    let (archived_record, created) = archive_record_owned(dir, now_secs)?;
    if created {
        plan.copies
            .remember(Path::new(&archived_record))
            .map_err(|error| {
                StateError::Unavailable(format!(
                    "the archived journal could not be tracked: {error}"
                ))
            })?;
    }
    plan.paths.push(archived_record);
    let mut warnings = previous.warnings.clone();
    for (old, new) in &plan.warning_moves {
        if let Some(text) = warnings.remove(old) {
            warnings.entry(new.clone()).or_insert(text);
        }
    }
    let current_warnings = verified.warning_map(dir);
    merge_saved_warnings(dir, &mut warnings, &current_warnings, true);
    if let Some(wal_stamp) = plan.destinations.get("-wal").cloned()
        && let Some(moved) = plan
            .groups
            .get(&wal_stamp)
            .and_then(|group| group[1].as_ref())
    {
        for (stamp, warning) in &mut warnings {
            let mut renamed = None;
            for member in &mut warning.whole {
                if member.index == 1
                    && !member.absent
                    && member.identity.as_deref() == Some(moved.identity.as_str())
                    && member.proof.as_deref() == Some(moved.proof.as_str())
                {
                    let old_stamp = member.path_stamp.as_deref().unwrap_or(stamp);
                    let old_name = short_name(&target(dir, old_stamp, "-wal"));
                    let new_name = short_name(&target(dir, &wal_stamp, "-wal"));
                    renamed = Some((old_name, new_name));
                    member.path_stamp = Some(wal_stamp.clone());
                }
            }
            if let Some((old_name, new_name)) = renamed {
                warning.text = replace_file_name_token(&warning.text, &old_name, &new_name);
            }
        }
    }
    let journal_proofs = journal_proofs_for(dir, &plan.paths, previous.journal_proofs.clone());
    let mut record = Record {
        phase: Phase::Renaming,
        stamp,
        paths: plan.paths,
        planned,
        wal_digest: wal_digest(dir)?,
        frozen: true,
        destinations: plan.destinations,
        groups: plan.groups,
        warnings,
        unlisted_skipped,
        journal_proofs,
    };
    groups::trim_record(&mut record)?;
    publish_record(dir, &record, Some(&mut plan.copies))?;
    Ok(record)
}

#[derive(Debug, Default)]
struct ArchivePlan {
    paths: Vec<String>,
    reserved: std::collections::BTreeSet<String>,
    destinations: std::collections::BTreeMap<String, String>,
    groups: ArchiveGroups,
    first: Option<String>,
    copies: staged::Copies,
    warning_moves: Vec<(String, String)>,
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

#[expect(
    clippy::too_many_lines,
    reason = "a rebuild copies every verified member as one plan"
)]
fn rebuild_archive_group(
    dir: &Path,
    previous: &Record,
    verified: &VerifiedGroups,
    group: &str,
    now_secs: u64,
    plan: &mut ArchivePlan,
) -> Result<Option<String>, StateError> {
    let mut sources = Vec::new();
    for suffix in SUFFIXES {
        if let Some(source) = verified.source_for(dir, previous, group, suffix)? {
            sources.push((suffix, source));
        }
    }
    if sources.is_empty() {
        return Ok(None);
    }
    let mut local = ArchivePlan {
        paths: plan.paths.clone(),
        reserved: plan.reserved.clone(),
        destinations: plan.destinations.clone(),
        groups: plan.groups.clone(),
        first: plan.first.clone(),
        copies: staged::Copies::default(),
        warning_moves: Vec::new(),
    };
    local.paths.retain(|name| {
        SUFFIXES
            .iter()
            .all(|suffix| Path::new(name).file_name() != target(dir, group, suffix).file_name())
    });
    let stamp = reserve_archive_group(dir, now_secs, &mut local)?;
    let mut members = [None, None, None];
    for (suffix, source) in sources {
        let index = suffix_index(suffix);
        let mut before = observe_archive_member(&source, index)?;
        if let Some(expected) = previous
            .groups
            .get(group)
            .and_then(|members| members[index].as_ref())
        {
            before.checkpoint.clone_from(&expected.checkpoint);
            before.incomplete.clone_from(&expected.incomplete);
            before.missing_member.clone_from(&expected.missing_member);
        }
        if source == dir.join(format!("{DB}{suffix}")) {
            local.destinations.insert(suffix.to_owned(), stamp.clone());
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
            copy_no_replace(&source, &copy, &mut local.copies, COPY_BUDGETS[index].1)
                .map_err(|error| {
                    copy_error(
                        &source,
                        error,
                        "the partially moved workspace could not be copied under an independent name",
                    )
                })?;
            let mut copied = observe_archive_member(&copy, index)?;
            copied.checkpoint.clone_from(&before.checkpoint);
            copied.incomplete.clone_from(&before.incomplete);
            copied.missing_member.clone_from(&before.missing_member);
            local.copies.seal(&copy, index, copied.proof.clone());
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
            local.paths.push(copy.display().to_string());
        }
    }
    local.groups.insert(stamp.clone(), members);
    plan.paths = local.paths;
    plan.reserved = local.reserved;
    plan.destinations = local.destinations;
    plan.groups = local.groups;
    plan.first = local.first;
    plan.copies.append(&mut local.copies);
    Ok(Some(stamp))
}

fn copy_unlisted_wal(
    dir: &Path,
    source: &Path,
    original_stamp: &str,
    now_secs: u64,
    plan: &mut ArchivePlan,
) -> Result<(), StateError> {
    let before = observe_archive_member(source, 1)?;
    if let Some(size) = before
        .proof
        .strip_prefix("oversize:")
        .and_then(|size| size.parse::<u64>().ok())
    {
        return Err(StateError::TooLarge {
            file: short_name(source),
            bytes: size,
            max: MAX_COPY_WAL_BYTES,
        });
    }
    let stamp = reserve_archive_group(dir, now_secs, plan)?;
    let copy = target(dir, &stamp, "-wal");
    copy_no_replace(source, &copy, &mut plan.copies, MAX_COPY_WAL_BYTES).map_err(|error| {
        copy_error(
            source,
            error,
            "the separately kept WAL could not be copied under an independent name",
        )
    })?;
    let mut copied = observe_archive_member(&copy, 1)?;
    plan.copies.seal(&copy, 1, copied.proof.clone());
    if copied.proof != before.proof || !archive_member_matches(source, &before, 1) {
        return Err(StateError::Unavailable(
            "an original changed while its recovery copy was made; the previous journal was kept"
                .into(),
        ));
    }
    copied.origin = Some(ArchiveOrigin {
        stamp: original_stamp.to_owned(),
        identity: before.identity,
        proof: before.proof,
    });
    let mut group = [None, None, None];
    group[1] = Some(copied);
    plan.groups.insert(stamp, group);
    plan.paths.push(copy.display().to_string());
    Ok(())
}

fn copy_unlisted_wals(
    dir: &Path,
    now_secs: u64,
    verified: &mut VerifiedGroups,
    plan: &mut ArchivePlan,
    unlisted_skipped: &mut std::collections::BTreeMap<String, String>,
) {
    let installed = main_path(dir).exists();
    for (original, path) in verified.unlisted_wals().to_vec() {
        let name = short_name(&path);
        if verified.is_unlisted_skipped(&name) {
            continue;
        }
        let outcome = if installed {
            match observe_archive_member(&path, 1) {
                Ok(member) if member.proof.starts_with("oversize:") => Err("over the copy limit"),
                Err(_) => Err("copy failed"),
                Ok(_) => continue,
            }
        } else {
            copy_unlisted_wal(dir, &path, &original, now_secs, plan).map_err(|error| match error {
                StateError::TooLarge { .. } => "over the copy limit",
                _ => "copy failed",
            })
        };
        if let Err(reason) = outcome {
            unlisted_skipped.insert(name.clone(), reason.to_owned());
            verified.mark_unlisted_skipped(&name, reason);
        }
    }
}

fn copy_error(source: &Path, error: CopyError, unavailable: &str) -> StateError {
    match error {
        CopyError::TooLarge { bytes, max } => StateError::TooLarge {
            file: short_name(source),
            bytes,
            max,
        },
        CopyError::Io => StateError::Unavailable(unavailable.into()),
    }
}

#[derive(Debug, Clone, Copy)]
enum CopyError {
    TooLarge { bytes: u64, max: u64 },
    Io,
}

impl From<std::io::Error> for CopyError {
    fn from(_error: std::io::Error) -> Self {
        Self::Io
    }
}

/// Make an independent file: opening SQLite on an old DB/WAL pair must not
/// write through to the replacement archive. A failed copy leaves the old
/// journal and originals intact; retries reserve another free stamp.
fn copy_no_replace(
    from: &Path,
    to: &Path,
    copies: &mut staged::Copies,
    max: u64,
) -> Result<(), CopyError> {
    use std::io::Read as _;
    if !fs::symlink_metadata(from)?.is_file() {
        return Err(CopyError::Io);
    }
    let mut source = fs::File::open(from)?;
    let mut destination = create_new_private(to)?;
    copies.remember(to)?;
    let written = std::io::copy(&mut (&mut source).take(max + 1), &mut destination)?;
    if written > max {
        return Err(CopyError::TooLarge {
            bytes: written,
            max,
        });
    }
    destination.sync_all()?;
    Ok(())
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
    let changed = freeze_pending_groups(dir, &mut record)? || !record.frozen;
    record.frozen = true;
    // Only a file of the frozen set may move under this record's name.
    check_sources(dir, &record)?;
    if changed {
        write_record(dir, &mut record)?;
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
    write_record(dir, &mut record)?;
    record.phase = Phase::Creating;
    write_record(dir, &mut record)?;
    Ok(record)
}

fn destination(dir: &Path, record: &Record, suffix: &str) -> PathBuf {
    target(
        dir,
        record.destinations.get(suffix).unwrap_or(&record.stamp),
        suffix,
    )
}

/// Check that every recorded recovery member is still present and verified.
pub(super) fn check_members(dir: &Path, record: &Record) -> Result<(), StateError> {
    VerifiedGroups::read(dir, record).map(drop)
}

/// Check that a fresh choice could still use this record. Open and choice
/// revalidation both refuse through the same pending check.
pub(super) fn check_choice(dir: &Path, record: &Record) -> Result<(), StateError> {
    VerifiedGroups::read_for_choice(dir, record).map(drop)
}

/// Warnings for the verified groups of `record`, keyed by group stamp.
pub(super) fn record_warnings(
    dir: &Path,
    record: &Record,
) -> Result<std::collections::BTreeMap<String, SavedWarning>, StateError> {
    Ok(VerifiedGroups::read(dir, record)?.warning_map(dir))
}

const KEEP_TOGETHER: &str = "Keep the surviving files together for recovery.";

fn is_file_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')
}

fn continues_file_name(text: &str, index: usize) -> bool {
    let Some(rest) = text.get(index..) else {
        return false;
    };
    let mut chars = rest.chars();
    let Some(c) = chars.next() else {
        return false;
    };
    if c == '.' {
        return chars.next().is_some_and(is_file_name_char);
    }
    is_file_name_char(c)
}

/// Replace only exact filename tokens, keeping punctuation and other names.
pub(super) fn replace_file_name_token(text: &str, old: &str, new: &str) -> String {
    if old.is_empty() || old == new {
        return text.to_owned();
    }
    let mut result = String::with_capacity(text.len());
    let mut copied = 0;
    let mut search = 0;
    while let Some(offset) = text[search..].find(old) {
        let start = search + offset;
        let end = start + old.len();
        let before_ok = text[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !is_file_name_char(c));
        let after_ok = !continues_file_name(text, end);
        if before_ok && after_ok {
            result.push_str(&text[copied..start]);
            result.push_str(new);
            copied = end;
        }
        search = end;
    }
    if copied == 0 {
        return text.to_owned();
    }
    result.push_str(&text[copied..]);
    result
}

/// A name is called missing only while nothing is there. A file that came
/// back without a matching proof is named as unverified instead.
pub(super) fn missing_warning_text(
    dir: &Path,
    stamp: &str,
    missing: &[MissingProof],
) -> Option<String> {
    let (present, absent): (Vec<PathBuf>, Vec<PathBuf>) = missing
        .iter()
        .filter_map(|proof| SUFFIXES.get(proof.index))
        .map(|suffix| target(dir, stamp, suffix))
        .partition(|path| lexists(path));
    let names = |paths: &[PathBuf]| {
        let names: Vec<String> = paths.iter().map(|path| short_name(path)).collect();
        names.join(" and ")
    };
    let mut parts = Vec::new();
    if !absent.is_empty() {
        parts.push(format!(
            "the preserved file {} is missing at this path",
            names(&absent)
        ));
    }
    if !present.is_empty() {
        parts.push(format!(
            "the file now at {} could not be verified as the original",
            names(&present)
        ));
    }
    if parts.is_empty() {
        return None;
    }
    Some(format!(
        "Committed changes may be missing: {}. {KEEP_TOGETHER}",
        parts.join("; ")
    ))
}

/// Saved warnings are only added to. A saved missing warning leaves when
/// every missing member verifies against its recorded proof, and a rebuild
/// keeps the warning under its new stamp.
pub(super) fn merge_saved_warnings(
    dir: &Path,
    saved: &mut std::collections::BTreeMap<String, SavedWarning>,
    current: &std::collections::BTreeMap<String, SavedWarning>,
    add_new: bool,
) {
    let stamps: Vec<String> = saved.keys().cloned().collect();
    for stamp in stamps {
        let keep = saved
            .get_mut(&stamp)
            .is_some_and(|warning| warning.still_missing(dir, &stamp));
        if !keep {
            saved.remove(&stamp);
        }
    }
    if !add_new {
        return;
    }
    for (stamp, warning) in current {
        match saved.get_mut(stamp) {
            Some(existing) => {
                if existing.missing.is_empty() || warning.missing.is_empty() {
                    continue;
                }
                let mut changed = false;
                for proof in &warning.missing {
                    if let Some(slot) = existing
                        .missing
                        .iter_mut()
                        .find(|old| old.index == proof.index)
                    {
                        if slot.identity.is_none() && proof.identity.is_some() {
                            slot.identity.clone_from(&proof.identity);
                            slot.proof.clone_from(&proof.proof);
                            changed = true;
                        }
                    } else {
                        existing.missing.push(proof.clone());
                        changed = true;
                    }
                }
                if changed {
                    existing.missing.sort_by_key(|proof| proof.index);
                    existing.describe(dir, stamp);
                }
            }
            None => {
                saved.insert(stamp.clone(), warning.clone());
            }
        }
    }
}

pub(super) fn save_record(dir: &Path, record: &mut Record) -> Result<(), StateError> {
    write_record(dir, record)
}

/// Check the entire frozen set before the first mutation, also when a prompt
/// is revalidated under the workspace lock.
pub(super) fn check_pending(dir: &Path, record: &Record) -> Result<(), StateError> {
    let verified = VerifiedGroups::read(dir, record)?.record(record);
    check_destinations(dir, &verified)?;
    check_sources(dir, &verified)
}

/// The refusal for an active database that has a WAL which may belong to
/// another one. Without a WAL the database can be diagnosed on its own, so a
/// healthy restoration is still recognized.
pub(super) fn check_diagnosable(dir: &Path, record: &Record) -> Result<(), StateError> {
    if lexists(&dir.join(format!("{DB}-wal")))
        && let Err(error) = groups::check_active_binding(dir, record)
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
    for (name, max) in recovery_candidates(dir) {
        let active = name == DB || name == "state.db-wal" || name == "state.db-shm";
        digest.update(name.as_bytes());
        digest.update([0]);
        let path = dir.join(&name);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                digest.update(b"absent");
                continue;
            }
            Err(error) if active => {
                return Err(StateError::Unavailable(format!(
                    "{name} cannot be observed for recovery: {error}"
                )));
            }
            Err(_) => {
                digest.update(b"unreadable");
                continue;
            }
        };
        digest.update([u8::from(metadata.is_file())
            | u8::from(metadata.file_type().is_symlink()) << 1
            | u8::from(metadata.is_dir()) << 2]);
        digest.update(metadata.len().to_le_bytes());
        match metadata.modified() {
            Ok(modified) => digest.update(format!("{modified:?}").as_bytes()),
            Err(_) if active => {
                return Err(StateError::Unavailable(format!(
                    "{name} cannot be observed for recovery"
                )));
            }
            Err(_) => digest.update(b"unreadable"),
        }
        // Only the active database files may stop recovery. A finished
        // archive that cannot be identified or read is part of the observed
        // generation as unreadable.
        match native_identity(&path) {
            Ok(identity) => {
                digest.update(identity.as_bytes());
                // Oversized sources remain unread, as in diagnosis. Their
                // identity, length and modification time still bind the choice.
                if metadata.len() <= max {
                    match content_digest_bounded(&path, max) {
                        Ok(contents) => digest.update(contents.as_bytes()),
                        Err(_) if active => {
                            return Err(StateError::Unavailable(format!(
                                "{name} changed or could not be read for recovery"
                            )));
                        }
                        Err(_) => digest.update(b"unreadable"),
                    }
                }
            }
            Err(_) if active => {
                return Err(StateError::Unavailable(format!(
                    "{name} cannot be identified for recovery"
                )));
            }
            Err(_) => digest.update(b"unreadable"),
        }
        digest.update([0]);
    }
    let mut generation = String::with_capacity(64);
    for byte in digest.finalize() {
        let _ = write!(generation, "{byte:02x}");
    }
    Ok(generation)
}

/// Include absences and every archived candidate that confirmation may
/// inspect, not just the active files. All names are bounded basenames from
/// a valid record; untrusted paths cannot escape the state directory.
fn recovery_candidates(dir: &Path) -> std::collections::BTreeMap<String, u64> {
    let mut names = std::collections::BTreeMap::from([
        (DB.to_owned(), MAX_COPY_DB_BYTES),
        ("state.db-wal".into(), MAX_COPY_WAL_BYTES),
        ("state.db-shm".into(), MAX_COPY_SHM_BYTES),
        (RECORD.to_owned(), MAX_RECORD_BYTES),
    ]);
    if let Ok(Some(record)) = read_record(dir) {
        let mut stamps = std::collections::BTreeSet::from([record.stamp]);
        stamps.extend(record.destinations.into_values());
        for (stamp, members) in record.groups {
            stamps.insert(stamp);
            stamps.extend(
                members
                    .into_iter()
                    .flatten()
                    .filter_map(|member| member.origin.map(|origin| origin.stamp)),
            );
        }
        for path in record.paths {
            let Some(name) = Path::new(&path).file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if let Some(stamp) = name
                .strip_prefix("state.db.quarantine.broken-")
                .filter(|stamp| valid_stamp(stamp))
            {
                names.insert(
                    format!("state.db.quarantine.broken-{stamp}"),
                    MAX_RECORD_BYTES,
                );
            }
            for (suffix, _) in COPY_BUDGETS {
                if let Some(stamp) = name
                    .strip_prefix("state.db.broken-")
                    .and_then(|rest| rest.strip_suffix(suffix))
                    .filter(|stamp| valid_stamp(stamp))
                {
                    stamps.insert(stamp.to_owned());
                }
            }
        }
        for stamp in stamps {
            for (suffix, max) in COPY_BUDGETS {
                names.insert(format!("{DB}.broken-{stamp}{suffix}"), max);
            }
        }
    }
    names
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

fn decode_archive_groups(value: Option<&serde_json::Value>) -> Option<ArchiveGroups> {
    let groups: ArchiveGroups =
        serde_json::from_value(value.cloned().unwrap_or_else(|| serde_json::json!({}))).ok()?;
    if groups.len() > MAX_RECORD_PATHS
        || groups.iter().any(|(stamp, members)| {
            !valid_stamp(stamp)
                || members.iter().enumerate().any(|(index, member)| {
                    member.as_ref().is_some_and(|member| {
                        !valid_archive_identity(&member.identity, &member.proof, index)
                            || member.checkpoint.as_ref().is_some_and(|proof| {
                                index != 0 || (!proof.is_empty() && !valid_wal_proof(proof))
                            })
                            || member.incomplete.as_ref().is_some_and(|name| {
                                index != 0 || name.len() > 128 || name.contains(['/', '\\', '\0'])
                            })
                            || member.origin.as_ref().is_some_and(|origin| {
                                !valid_stamp(&origin.stamp)
                                    || !valid_archive_identity(
                                        &origin.identity,
                                        &origin.proof,
                                        index,
                                    )
                            })
                            || member.missing_member.as_ref().is_some_and(|peer| {
                                index != 0
                                    || !valid_archive_identity(&peer.identity, &peer.proof, 1)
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

fn decode_unlisted_skipped(
    value: Option<&serde_json::Value>,
) -> Option<std::collections::BTreeMap<String, String>> {
    let skipped: std::collections::BTreeMap<String, String> =
        serde_json::from_value(value.cloned().unwrap_or_else(|| serde_json::json!({}))).ok()?;
    if skipped.len() > MAX_RECORD_PATHS
        || skipped.iter().any(|(name, reason)| {
            name.is_empty()
                || name.len() > 128
                || name.contains(['/', '\\', '\0'])
                || reason.len() > 256
        })
    {
        return None;
    }
    Some(skipped)
}

fn valid_saved_warning(warning: &SavedWarning) -> bool {
    if warning.text.len() > 4096
        || warning.missing.len() > SUFFIXES.len()
        || warning.whole.len() > SUFFIXES.len()
    {
        return false;
    }
    let mut seen = std::collections::BTreeSet::new();
    let missing = warning.missing.iter().all(|proof| {
        proof.index < SUFFIXES.len()
            && seen.insert(proof.index)
            && match (&proof.identity, &proof.proof) {
                (Some(identity), Some(content)) => {
                    valid_archive_identity(identity, content, proof.index)
                }
                (None, None) => true,
                _ => false,
            }
    });
    if !missing {
        return false;
    }
    if warning.whole.is_empty() {
        return true;
    }
    let mut seen = std::collections::BTreeSet::new();
    let valid = warning.whole.iter().all(|proof| {
        proof.index < SUFFIXES.len()
            && seen.insert(proof.index)
            && proof
                .checkpoint
                .as_ref()
                .is_none_or(|checkpoint| proof.index == 0 && valid_wal_proof(checkpoint))
            && proof.path_stamp.as_deref().is_none_or(|stamp| {
                proof.index == 1
                    && !proof.absent
                    && proof.identity.is_some()
                    && proof.proof.is_some()
                    && valid_stamp(stamp)
            })
            && if proof.absent {
                proof.identity.is_none() && proof.proof.is_none() && proof.checkpoint.is_none()
            } else {
                match (&proof.identity, &proof.proof) {
                    (Some(identity), Some(content)) => {
                        valid_archive_identity(identity, content, proof.index)
                    }
                    (None, None) => proof.checkpoint.is_none(),
                    _ => false,
                }
            }
    });
    valid
        && warning.whole.len() == SUFFIXES.len()
        && seen.len() == SUFFIXES.len()
        && warning
            .whole
            .iter()
            .enumerate()
            .all(|(position, member)| member.index == position)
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
    write_record(dir, &mut record)?;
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
    if record.phase != Phase::NoticePending || record.notice(dir, &current).generation != generation
    {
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
fn write_record(dir: &Path, record: &mut Record) -> Result<(), StateError> {
    groups::trim_record(record)?;
    publish_record(dir, record, None)
}

fn publish_record(
    dir: &Path,
    record: &Record,
    copies: Option<&mut staged::Copies>,
) -> Result<(), StateError> {
    let fail = |e: std::io::Error| {
        tracing::warn!(error = %e, dir = %dir.display(), "cannot write the quarantine record");
        StateError::Unavailable(format!(
            "the quarantine record {RECORD} could not be written"
        ))
    };
    let temporary = dir.join(format!("{RECORD}.tmp"));
    let mut kept = record.clone();
    groups::trim_record(&mut kept)?;
    let mut file = replace_private(&temporary).map_err(fail)?;
    file.write_all(kept.encode().as_bytes()).map_err(fail)?;
    file.sync_all().map_err(fail)?;
    drop(file);
    fs::rename(&temporary, dir.join(RECORD)).map_err(fail)?;
    if let Some(copies) = copies {
        copies.published(&kept);
    }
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
///
/// # Errors
/// Returns an error if the name is taken or the file cannot be created.
pub fn create_new_private(path: &Path) -> std::io::Result<fs::File> {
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
        // Moves elsewhere rename and leave no half-moved pair; the archived
        // journal compares identities itself.
        let _ = (a, b);
        false
    }
}

/// True when both names are verified to be the same physical file. An
/// identity that cannot be read is not the same file.
fn same_identity(a: &Path, b: &Path) -> bool {
    match (native_identity(a), native_identity(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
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
type DiagnosedHook = Box<dyn FnMut(&Path)>;

#[cfg(test)]
thread_local! {
    /// Replaces a move on this thread, including a failed unlink after linking.
    pub(super) static MOVE_HOOK: std::cell::RefCell<Option<MoveHook>> =
        const { std::cell::RefCell::new(None) };
    /// Replaces the folder flush on this thread, for tests.
    pub(super) static FLUSH_HOOK: std::cell::RefCell<Option<FlushHook>> =
        const { std::cell::RefCell::new(None) };
    /// Runs after every full diagnosis on this thread, for tests.
    pub(super) static DIAGNOSED_HOOK: std::cell::RefCell<Option<DiagnosedHook>> =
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
