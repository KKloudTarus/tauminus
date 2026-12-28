// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! One membership decision for moving, rebuilding, carrying and displaying
//! recovery groups. Callers may choose an operation, never invent a pairing.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use super::{
    ArchiveGroup, ArchiveGroups, ArchiveMember, DB, Phase, Record, SUFFIXES, StateError,
    archive_proof, destination, lexists, main_path, matches_wal_digest, native_identity, recorded,
    same_file, short_name, suffix_index, target, valid_stamp,
};

#[derive(Debug)]
pub(super) struct VerifiedGroups {
    members: ArchiveGroups,
    /// The user chose to start empty after the refusal said that committed
    /// data cannot be verified. A sidecar that another file replaced before
    /// it was moved is then left out of its group, and that file gets its own.
    chosen: bool,
}

impl VerifiedGroups {
    pub(super) fn read(dir: &Path, record: &Record) -> Result<Self, StateError> {
        Self::resolve(dir, record, false)
    }

    pub(super) fn read_for_choice(dir: &Path, record: &Record) -> Result<Self, StateError> {
        Self::resolve(dir, record, true)
    }

    fn resolve(dir: &Path, record: &Record, chosen: bool) -> Result<Self, StateError> {
        check_legacy_pair(dir, record)?;
        let mut members = recorded_groups(dir, record)?;
        if record.phase == Phase::Renaming && record.groups.is_empty() {
            freeze_legacy_locations(dir, record, &mut members)?;
        }
        for (stamp, group) in &mut members {
            normalize_standalone(dir, stamp, group)?;
        }
        let verified = Self { members, chosen };
        // Resolve every member before a caller creates even the first copy.
        // An error in a later group must not partially change an earlier one.
        for (stamp, group) in &verified.members {
            for index in 0..SUFFIXES.len() {
                verified.source(dir, record, stamp, group, index)?;
            }
        }
        Ok(verified)
    }

    pub(super) fn groups(&self) -> &ArchiveGroups {
        &self.members
    }

    pub(super) fn record(&self, record: &Record) -> Record {
        let mut result = record.clone();
        result.groups.clone_from(&self.members);
        result
    }

    pub(super) fn source_for(
        &self,
        dir: &Path,
        record: &Record,
        stamp: &str,
        suffix: &str,
    ) -> Result<Option<PathBuf>, StateError> {
        let Some(group) = self.members.get(stamp) else {
            return Ok(None);
        };
        self.source(dir, record, stamp, group, suffix_index(suffix))
    }

    fn source(
        &self,
        dir: &Path,
        record: &Record,
        stamp: &str,
        group: &ArchiveGroup,
        index: usize,
    ) -> Result<Option<PathBuf>, StateError> {
        let Some(expected) = &group[index] else {
            return Ok(None);
        };
        let suffix = SUFFIXES[index];
        let archived = target(dir, stamp, suffix);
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
        let unmoved = record.phase == Phase::Renaming
            && record.destinations.get(suffix).unwrap_or(&record.stamp) == stamp;
        if unmoved && archive_member_matches(&active, expected, index) {
            return Ok(Some(active));
        }
        if lexists(&archived)
            || expected
                .origin
                .as_ref()
                .is_some_and(|origin| lexists(&target(dir, &origin.stamp, suffix)))
        {
            return Err(conflict(
                dir,
                record,
                "a recovery member no longer matches its identity and content proof",
            ));
        }
        // Missing both DB locations can be salvaged as separate remaining
        // members on a fresh choice. Missing committed WAL data beside a DB
        // cannot silently turn that DB into a complete standalone archive.
        let replaced = unmoved && expected.origin.is_none() && lexists(&active);
        if index != 0
            && !(self.chosen && replaced)
            && self.source(dir, record, stamp, group, 0)?.is_some()
        {
            return Err(conflict(
                dir,
                record,
                "a recovery database is missing a recorded sidecar; committed data cannot be verified",
            ));
        }
        Ok(None)
    }
}

fn recorded_groups(dir: &Path, record: &Record) -> Result<ArchiveGroups, StateError> {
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
            let group = groups.entry(stamp.into()).or_insert([None, None, None]);
            let path = target(dir, stamp, suffix);
            if lexists(&path) {
                group[index] = Some(observe_archive_member(&path, index)?);
            }
        }
    }
    Ok(groups)
}

fn freeze_legacy_locations(
    dir: &Path,
    record: &Record,
    groups: &mut ArchiveGroups,
) -> Result<(), StateError> {
    let declared: BTreeSet<_> = groups.keys().cloned().collect();
    // A journal can name a WAL that is still at its old place. The moves are
    // then unfinished, and the sidecars there belong to the named database.
    let named_wal = destination(dir, record, "-wal");
    let sidecars_unmoved = recorded(record, &named_wal) && !lexists(&named_wal);
    for (index, suffix) in SUFFIXES.iter().enumerate() {
        let stamp = record.destinations.get(*suffix).unwrap_or(&record.stamp);
        let archived = target(dir, stamp, suffix);
        let active = dir.join(format!("{DB}{suffix}"));
        let group = groups.entry(stamp.clone()).or_insert([None, None, None]);
        if group[index].is_some() {
            continue;
        }
        let source = if lexists(&archived)
            && (recorded(record, &archived) || (index == 0 && !main_path(dir).exists()))
        {
            Some(&archived)
        } else if lexists(&active)
            && (!declared.contains(stamp) || (index != 0 && sidecars_unmoved))
        {
            Some(&active)
        } else {
            None
        };
        let Some(source) = source else {
            continue;
        };
        let observed = observe_archive_member(source, index)?;
        if record
            .planned
            .get(*suffix)
            .is_some_and(|identity| identity != &observed.identity)
            || !matches_wal_digest(source, suffix, record)
        {
            return Err(conflict(
                dir,
                record,
                "an interrupted source changed before its complete group could be frozen",
            ));
        }
        group[index] = Some(observed);
    }
    Ok(())
}

fn normalize_standalone(
    dir: &Path,
    stamp: &str,
    group: &mut ArchiveGroup,
) -> Result<(), StateError> {
    if lexists(&target(dir, stamp, "-wal")) || lexists(&target(dir, stamp, "-shm")) {
        return Ok(());
    }
    let Some(expected) = &group[0] else {
        return Ok(());
    };
    let database = target(dir, stamp, "");
    // A link at the name is a collision, which the membership check reports.
    if !std::fs::symlink_metadata(&database).is_ok_and(|meta| meta.is_file()) {
        return Ok(());
    }
    let mut current = observe_archive_member(&database, 0)?;
    let standalone = group[1].is_none() && group[2].is_none();
    let exact_content = current.proof == expected.proof && expected.proof.len() == 64;
    if standalone && exact_content {
        // Restoring a standalone backup changes its inode, not its contents.
        current.origin.clone_from(&expected.origin);
        group[0] = Some(current);
    } else if group[1].is_some()
        && current.identity == expected.identity
        && current.proof != expected.proof
    {
        // Preserve ADR 0042's existing same-identity checkpoint allowance.
        // An unchanged DB with a missing WAL never enters this transition.
        // The policy for old journals without a checkpoint-image proof is
        // explicitly under review in PR comment 8165663250.
        group[0] = Some(current);
        group[1] = None;
        group[2] = None;
    }
    Ok(())
}

/// True when all three names hold exactly what the group recorded.
pub(super) fn is_complete(dir: &Path, stamp: &str, members: &ArchiveGroup) -> bool {
    SUFFIXES.iter().enumerate().all(|(index, suffix)| {
        let path = target(dir, stamp, suffix);
        match &members[index] {
            Some(member) => archive_member_matches(&path, member, index),
            None => !lexists(&path),
        }
    })
}

pub(in crate::state) fn validate_notice_archives(
    dir: &Path,
    record: &Record,
) -> Result<(), StateError> {
    let verified = VerifiedGroups::read(dir, record)?;
    for (stamp, members) in &verified.members {
        if !is_complete(dir, stamp, members) {
            return Err(conflict(
                dir,
                record,
                "a displayed archive does not have its verified complete membership",
            ));
        }
    }
    Ok(())
}

/// A journal from main names no files and holds no identities or digests. Its
/// database moves first and the WAL second, so one database and one WAL can
/// be told apart from their places. With more candidates nothing on disk
/// proves which belong together, and a wrong pair would change both.
fn check_legacy_pair(dir: &Path, record: &Record) -> Result<(), StateError> {
    if record.frozen
        || !record.planned.is_empty()
        || !record.groups.is_empty()
        || record.phase != Phase::Renaming
    {
        return Ok(());
    }
    let database = target(dir, &record.stamp, "");
    let wal = target(dir, &record.stamp, "-wal");
    let active_wal = dir.join(format!("{DB}-wal"));
    let database_aside = lexists(&database) && !same_file(&database, &main_path(dir));
    let competing_database = database_aside
        && !recorded(record, &database)
        && lexists(&main_path(dir))
        && (lexists(&wal) || lexists(&active_wal));
    // SQLite ignores a file without the WAL header, so such a file at the
    // archive name does not compete with the WAL that is still to be moved.
    let one_wal = lexists(&active_wal) && !may_be_wal(&wal);
    let ambiguous_wal = database_aside
        && lexists(&wal)
        && !one_wal
        && if recorded(record, &wal) {
            lexists(&active_wal) && may_be_wal(&active_wal)
        } else {
            !recorded(record, &database)
        };
    if ambiguous_wal || competing_database {
        return Err(conflict(
            dir,
            record,
            "the legacy journal cannot prove which database and WAL form the interrupted workspace",
        ));
    }
    Ok(())
}

/// False only for a regular file that was read and lacks the WAL header.
fn may_be_wal(path: &Path) -> bool {
    use std::io::Read as _;
    let mut header = [0_u8; 4];
    match std::fs::File::open(path).and_then(|mut file| file.read_exact(&mut header)) {
        Ok(()) => matches!(u32::from_be_bytes(header), 0x377f_0682 | 0x377f_0683),
        Err(error) => error.kind() != std::io::ErrorKind::UnexpectedEof,
    }
}

pub(super) fn check_active_binding(dir: &Path, record: &Record) -> Result<(), StateError> {
    if !record.frozen
        && record.groups.is_empty()
        && lexists(&target(dir, &record.stamp, ""))
        && lexists(&main_path(dir))
        && !same_file(&main_path(dir), &target(dir, &record.stamp, ""))
    {
        return Err(conflict(
            dir,
            record,
            "an active replacement cannot inherit the WAL of a legacy partial move",
        ));
    }
    check_sources(dir, record)
}

pub(super) fn freeze_pending_groups(dir: &Path, record: &mut Record) -> Result<bool, StateError> {
    let groups = VerifiedGroups::read(dir, record)?.members;
    let mut changed = record.groups != groups;
    for (stamp, group) in &groups {
        for (index, suffix) in SUFFIXES.iter().enumerate() {
            if record.destinations.get(*suffix).unwrap_or(&record.stamp) != stamp {
                continue;
            }
            if let Some(member) = &group[index] {
                if !record.planned.contains_key(*suffix) {
                    record
                        .planned
                        .insert((*suffix).into(), member.identity.clone());
                    changed = true;
                }
                if *suffix == "-wal" && record.wal_digest.is_none() {
                    record.wal_digest = Some(member.proof.clone());
                    changed = true;
                }
            }
        }
    }
    record.groups = groups;
    Ok(changed)
}

pub(super) fn observe_archive_member(
    path: &Path,
    index: usize,
) -> Result<ArchiveMember, StateError> {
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

pub(super) fn archive_member_matches(path: &Path, member: &ArchiveMember, index: usize) -> bool {
    native_identity(path).is_ok_and(|identity| identity == member.identity)
        && archive_proof(path, index).is_ok_and(|proof| proof == member.proof)
        && native_identity(path).is_ok_and(|identity| identity == member.identity)
}

pub(super) fn observe_active_group(dir: &Path) -> Result<ArchiveGroup, StateError> {
    let mut members = [None, None, None];
    for (index, suffix) in SUFFIXES.iter().enumerate() {
        let path = dir.join(format!("{DB}{suffix}"));
        if lexists(&path) {
            members[index] = Some(observe_archive_member(&path, index)?);
        }
    }
    Ok(members)
}

/// Check every name of every group, including copied-only groups and the
/// names that must stay absent.
pub(in crate::state) fn check_archive_groups(
    dir: &Path,
    record: &Record,
) -> Result<(), StateError> {
    let verified = VerifiedGroups::read(dir, record)?;
    for (stamp, group) in &verified.members {
        for (index, suffix) in SUFFIXES.iter().enumerate() {
            let archived = target(dir, stamp, suffix);
            match &group[index] {
                None if lexists(&archived) => {
                    return Err(conflict(
                        dir,
                        record,
                        "an unexpected member appeared beside a verified archive",
                    ));
                }
                Some(member) if !archive_member_matches(&archived, member, index) => {
                    let active = dir.join(format!("{DB}{suffix}"));
                    let pending = record.phase == Phase::Renaming
                        && record.destinations.get(*suffix).unwrap_or(&record.stamp) == stamp
                        && !lexists(&archived)
                        && archive_member_matches(&active, member, index);
                    if !pending {
                        if lexists(&archived) && lexists(&active) && !same_file(&archived, &active)
                        {
                            return Err(conflict(
                                dir,
                                record,
                                &format!(
                                    "{} and {} both exist",
                                    short_name(&active),
                                    short_name(&archived)
                                ),
                            ));
                        }
                        if !lexists(&archived) && lexists(&active) {
                            check_sources(dir, record)?;
                        }
                        return Err(conflict(
                            dir,
                            record,
                            "an archived member no longer matches its complete recovery group",
                        ));
                    }
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn conflict(dir: &Path, record: &Record, reason: &str) -> StateError {
    let mut candidates = BTreeSet::new();
    for suffix in SUFFIXES {
        candidates.insert(short_name(&dir.join(format!("{DB}{suffix}"))));
    }
    for stamp in record.groups.keys().chain(std::iter::once(&record.stamp)) {
        for suffix in SUFFIXES {
            candidates.insert(short_name(&target(dir, stamp, suffix)));
        }
    }
    for group in record.groups.values() {
        for (index, member) in group.iter().enumerate() {
            if let Some(origin) = member.as_ref().and_then(|member| member.origin.as_ref()) {
                candidates.insert(short_name(&target(dir, &origin.stamp, SUFFIXES[index])));
            }
        }
    }
    StateError::Quarantine(format!(
        "{reason}: {} were left unchanged. Keep each original database and WAL together in another folder, then restart Tauminus",
        candidates.into_iter().collect::<Vec<_>>().join(" and ")
    ))
}

/// Bound metadata and displayed paths together. Removing a group from a
/// notice never removes its files. Unfinished destinations remain protected.
pub(super) fn trim_record(record: &mut Record) -> Result<(), StateError> {
    let mut protected = BTreeSet::new();
    if record.phase == Phase::Renaming {
        protected.extend(record.destinations.values().cloned());
        if record.destinations.is_empty()
            || record
                .planned
                .keys()
                .any(|suffix| !record.destinations.contains_key(suffix))
        {
            protected.insert(record.stamp.clone());
        }
    }
    while record.paths.len() > super::MAX_RECORD_PATHS
        || record.groups.len() > super::MAX_RECORD_PATHS
    {
        let oldest = record
            .groups
            .keys()
            .filter(|stamp| !protected.contains(*stamp))
            .min_by_key(|stamp| {
                record
                    .paths
                    .iter()
                    .position(|path| group_path(path, stamp))
                    .unwrap_or(0)
            })
            .cloned();
        if let Some(stamp) = oldest {
            record.groups.remove(&stamp);
            record.paths.retain(|path| !group_path(path, &stamp));
        } else if let Some(index) = record
            .paths
            .iter()
            .position(|path| !protected.iter().any(|stamp| group_path(path, stamp)))
        {
            record.paths.remove(index);
        } else {
            return Err(StateError::Unavailable("the unfinished recovery exceeds the bounded notice; all files and its journal were kept".into()));
        }
    }
    Ok(())
}

fn group_path(path: &str, stamp: &str) -> bool {
    Path::new(path).file_name().is_some_and(|name| {
        SUFFIXES
            .iter()
            .any(|suffix| name == format!("{DB}.broken-{stamp}{suffix}").as_str())
    })
}

/// Establish source membership before SQLite can combine an active database
/// with a sidecar left behind by the interrupted move of another one.
pub(in crate::state) fn check_sources(dir: &Path, record: &Record) -> Result<(), StateError> {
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
pub(in crate::state) fn check_destinations(dir: &Path, record: &Record) -> Result<(), StateError> {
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
