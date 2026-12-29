// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! One membership decision for moving, rebuilding, carrying and displaying
//! recovery groups. Callers may choose an operation, never invent a pairing.

use std::collections::{BTreeMap, BTreeSet};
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
    /// Legacy checkpoints cannot authorize a move, but must not disable an
    /// already installed workspace merely because somebody read an archive.
    unverified: BTreeSet<String>,
    /// Expected archive members that are no longer present at their path.
    missing: BTreeMap<String, Vec<String>>,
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
        let mut unverified = BTreeSet::new();
        for (stamp, group) in &mut members {
            let legacy_missing = !record.groups.contains_key(stamp)
                && group[1].is_none()
                && recorded(record, &target(dir, stamp, "-wal"))
                && !lexists(&target(dir, stamp, "-wal"));
            if legacy_missing {
                if chosen || record.phase == Phase::Renaming || !main_path(dir).exists() {
                    return Err(conflict(
                        dir,
                        record,
                        "the legacy journal names a missing WAL without a checkpoint proof",
                    ));
                }
                unverified.insert(stamp.clone());
            } else if normalize_standalone(dir, record, stamp, group, chosen)? {
                unverified.insert(stamp.clone());
            }
        }
        let mut verified = Self {
            members,
            chosen,
            unverified,
            missing: BTreeMap::new(),
        };
        if chosen {
            verified.separate_partial_groups(dir, record)?;
        }
        verified.release_unavailable_indexes(dir, record)?;
        // Resolve every member before a caller creates even the first copy.
        // An error in a later group must not partially change an earlier one.
        let mut missing = BTreeMap::new();
        for (stamp, group) in &verified.members {
            if !verified.can_rebuild(stamp) {
                continue;
            }
            let mut names = Vec::new();
            for index in 0..SUFFIXES.len() {
                let source = verified.source(dir, record, stamp, group, index)?;
                if group[index].is_some() && source.is_none() {
                    names.push(short_name(&target(dir, stamp, SUFFIXES[index])));
                }
            }
            if record.phase == Phase::NoticePending && !names.is_empty() {
                missing.insert(stamp.clone(), names);
            }
        }
        verified.missing = missing;
        verified.freeze_checkpoints(dir, record)?;
        Ok(verified)
    }

    pub(super) fn groups(&self) -> &ArchiveGroups {
        &self.members
    }

    pub(super) fn can_rebuild(&self, stamp: &str) -> bool {
        !self.unverified.contains(stamp) && !self.missing.contains_key(stamp)
    }

    /// The groups of a finished recovery that another one can carry on, and
    /// a warning for each of the others.
    pub(super) fn carried(dir: &Path, record: &Record) -> Result<Carried, StateError> {
        match Self::read(dir, record) {
            Ok(verified) => Ok(verified.carry(dir)),
            Err(StateError::Quarantine(_)) if record.phase == Phase::NoticePending => {
                Self::carried_alone(dir, record)
            }
            Err(error) => Err(error),
        }
    }

    fn carry(&self, dir: &Path) -> Carried {
        let mut carried = Carried {
            warnings: self.warning_map(dir),
            missing: self.missing.values().flatten().cloned().collect(),
            ..Carried::default()
        };
        for (stamp, group) in &self.members {
            if self.can_rebuild(stamp) && is_complete(dir, stamp, group) {
                carried.groups.insert(stamp.clone(), group.clone());
            } else {
                carried
                    .warnings
                    .entry(stamp.clone())
                    .or_insert_with(|| unverified_warning(dir, stamp, group));
            }
        }
        carried
    }

    /// Judges each group alone, so one changed archive neither blocks nor
    /// hides the others.
    fn carried_alone(dir: &Path, record: &Record) -> Result<Carried, StateError> {
        let mut carried = Carried::default();
        for (stamp, group) in recorded_groups(dir, record)? {
            let mut alone = record.clone();
            alone.groups.retain(|other, _| *other == stamp);
            alone.paths.retain(|path| group_path(path, &stamp));
            match Self::read(dir, &alone) {
                Ok(verified) => {
                    let one = verified.carry(dir);
                    carried.groups.extend(one.groups);
                    carried.warnings.extend(one.warnings);
                    carried.missing.extend(one.missing);
                }
                Err(StateError::Quarantine(_)) => {
                    let warning = unverified_warning(dir, &stamp, &group);
                    carried.warnings.insert(stamp, warning);
                }
                Err(error) => return Err(error),
            }
        }
        Ok(carried)
    }

    pub(super) fn warning_map(&self, dir: &Path) -> BTreeMap<String, String> {
        let separate: Vec<_> = self
            .members
            .iter()
            .filter(|(_, group)| group[0].is_none() && group[1].is_some())
            .map(|(stamp, _)| short_name(&target(dir, stamp, "-wal")))
            .collect();
        let separate = if separate.is_empty() {
            String::new()
        } else {
            format!(
                " These WAL files were kept separately and were not paired with this database: {}.",
                separate.join(", ")
            )
        };
        self.members.iter().filter_map(|(stamp, group)| {
            if let Some(names) = self.missing.get(stamp) {
                return Some((
                    stamp.clone(),
                    format!(
                        "The preserved file {} is missing at this path. Keep the surviving files together for recovery.",
                        names.join(" and ")
                    ),
                ));
            }
            let missing = if self.unverified.contains(stamp) {
                short_name(&target(dir, stamp, "-wal"))
            } else {
                group[0].as_ref()?.incomplete.clone()?
            };
            Some((stamp.clone(), format!("Committed changes may be missing: {} could not be verified with {missing}. Keep the surviving files together for recovery.{separate}", short_name(&target(dir, stamp, "")))))
        }).collect()
    }

    /// What the notice warns of, and the expected names that are missing.
    /// Saved warnings stay beside those found now.
    pub(super) fn notice_state(dir: &Path, record: &Record) -> (Vec<String>, BTreeSet<String>) {
        let mut warnings: Vec<String> = record.warnings.values().cloned().collect();
        match Self::carried(dir, record) {
            Ok(current) => {
                for warning in current.warnings.into_values() {
                    if !warnings.contains(&warning) {
                        warnings.push(warning);
                    }
                }
                (warnings, current.missing)
            }
            Err(error) => {
                warnings.push(format!(
                    "Recovery files could not be verified; committed changes may be missing. {error}"
                ));
                (warnings, BTreeSet::new())
            }
        }
    }

    fn freeze_checkpoints(&mut self, dir: &Path, record: &Record) -> Result<(), StateError> {
        let mut images = Vec::new();
        for (stamp, group) in &self.members {
            if !self.can_rebuild(stamp)
                || group[1].is_none()
                || group[0]
                    .as_ref()
                    .is_none_or(|member| member.checkpoint.is_some())
            {
                continue;
            }
            if let (Some(db), Some(wal)) = (
                self.source(dir, record, stamp, group, 0)?,
                self.source(dir, record, stamp, group, 1)?,
            ) {
                images.push((stamp.clone(), checkpoint_image(&db, &wal, group)?));
            }
        }
        for (stamp, proof) in images {
            if let Some(database) = self
                .members
                .get_mut(&stamp)
                .and_then(|group| group[0].as_mut())
            {
                database.checkpoint = Some(proof);
            }
        }
        Ok(())
    }

    /// SHM indexes contain no committed data. Only a proven database and
    /// its WAL authorize rebuilding an unavailable index; foreign indexes
    /// remain untouched and force an independent archive basename.
    fn release_unavailable_indexes(
        &mut self,
        dir: &Path,
        record: &Record,
    ) -> Result<(), StateError> {
        let mut absent = Vec::new();
        for (stamp, group) in &self.members {
            if !self.can_rebuild(stamp) || group[0].is_none() || group[2].is_none() {
                continue;
            }
            if self.source(dir, record, stamp, group, 0)?.is_some()
                && (group[1].is_none() || self.source(dir, record, stamp, group, 1)?.is_some())
                && !matches!(self.source(dir, record, stamp, group, 2), Ok(Some(_)))
            {
                absent.push(stamp.clone());
            }
        }
        for stamp in absent {
            if let Some(group) = self.members.get_mut(&stamp) {
                group[2] = None;
            }
        }
        Ok(())
    }

    /// A fresh choice may preserve a proven DB without claiming that its
    /// missing committed WAL survived. Every remaining sidecar gets a
    /// different basename; none can be opened as part of this partial DB.
    fn separate_partial_groups(&mut self, dir: &Path, record: &Record) -> Result<(), StateError> {
        let mut partial = Vec::new();
        for (stamp, group) in &self.members {
            if group[0].is_some()
                && group[1].is_some()
                && self.source(dir, record, stamp, group, 0)?.is_some()
                && self.source(dir, record, stamp, group, 1)?.is_none()
            {
                partial.push(stamp.clone());
            }
        }
        for stamp in partial {
            let mut detached = Vec::new();
            for (index, suffix) in SUFFIXES.iter().enumerate().skip(1) {
                let archived = target(dir, &stamp, suffix);
                if lexists(&archived) {
                    let mut member = observe_archive_member(&archived, index)?;
                    member.origin = Some(super::ArchiveOrigin {
                        stamp: stamp.clone(),
                        identity: member.identity.clone(),
                        proof: member.proof.clone(),
                    });
                    detached.push((index, member));
                }
            }
            if let Some(group) = self.members.get_mut(&stamp) {
                if let Some(database) = &mut group[0] {
                    database.incomplete = Some(short_name(&target(dir, &stamp, "-wal")));
                }
                group[1] = None;
                group[2] = None;
            }
            for (index, member) in detached {
                // A temporary metadata-only name directs source resolution
                // to the freshly observed origin. Retarget creates the real
                // independent copy under its own reserved name.
                let reserved = self.members.keys().cloned().collect();
                let independent = super::free_stamp_avoiding(dir, 0, &reserved)?;
                let mut group = [None, None, None];
                group[index] = Some(member);
                self.members.insert(independent, group);
            }
        }
        Ok(())
    }

    pub(super) fn record(&self, record: &Record) -> Record {
        let mut result = record.clone();
        for (stamp, group) in &self.members {
            if self.can_rebuild(stamp) {
                result.groups.insert(stamp.clone(), group.clone());
            }
        }
        clear_absent_plans(&mut result);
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
        if !self.can_rebuild(stamp) {
            return Err(conflict(
                dir,
                record,
                "the legacy archive has no verified complete source",
            ));
        }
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
                checkpoint: None,
                incomplete: None,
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
        // Every recorded location has now been checked. This permits only
        // an explicitly observed partial salvage, never an inferred pair.
        if self.chosen && index == 1 && self.source(dir, record, stamp, group, 0)?.is_some() {
            return Ok(None);
        }
        if lexists(&archived)
            || expected
                .origin
                .as_ref()
                .is_some_and(|origin| lexists(&target(dir, &origin.stamp, suffix)))
        {
            if index == 1 && group[0].is_some() {
                return Err(wal_conflict(dir, record, stamp));
            }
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
            if index == 1 {
                return Err(wal_conflict(dir, record, stamp));
            }
            return Err(conflict(
                dir,
                record,
                "Committed changes may be missing: the affected database is missing a verified sidecar. Any replacement WAL must be kept separately",
            ));
        }
        Ok(None)
    }
}

/// What a notice says and a later recovery carries on of finished groups.
#[derive(Default)]
pub(super) struct Carried {
    pub groups: ArchiveGroups,
    pub warnings: BTreeMap<String, String>,
    /// Expected names that are no longer at their path.
    pub missing: BTreeSet<String>,
}

fn unverified_warning(dir: &Path, stamp: &str, group: &ArchiveGroup) -> String {
    // The index holds no committed data.
    let names: Vec<_> = (0..2)
        .filter(|index| group[*index].is_some())
        .map(|index| short_name(&target(dir, stamp, SUFFIXES[index])))
        .collect();
    format!(
        "Committed changes may be missing: {} could not be verified. Keep the surviving files together for recovery.",
        names.join(" with ")
    )
}

fn wal_conflict(dir: &Path, record: &Record, stamp: &str) -> StateError {
    let archived = target(dir, stamp, "-wal");
    let active = dir.join(format!("{DB}-wal"));
    let mut replacement = Vec::new();
    if lexists(&archived) {
        replacement.push(short_name(&archived));
    }
    if active != archived && lexists(&active) {
        replacement.push(short_name(&active));
    }
    let replacement = if replacement.is_empty() {
        String::new()
    } else {
        format!(
            ". Any replacement WAL must be kept separately ({})",
            replacement.join(" and ")
        )
    };
    conflict(
        dir,
        record,
        &format!(
            "Committed changes may be missing from {}: its original WAL {} could not be verified{replacement}",
            short_name(&target(dir, stamp, "")),
            short_name(&archived),
        ),
    )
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
            if record.groups.contains_key(stamp) || record.warnings.contains_key(stamp) {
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
    record: &Record,
    stamp: &str,
    group: &mut ArchiveGroup,
    chosen: bool,
) -> Result<bool, StateError> {
    if lexists(&target(dir, stamp, "-wal")) {
        return Ok(false);
    }
    if group[1].is_some()
        && group[0]
            .as_ref()
            .is_some_and(|member| member.checkpoint.is_none())
        && !chosen
        && record.phase != Phase::Renaming
        && main_path(dir).exists()
        && !verified_origin_pair(dir, group)
    {
        return Ok(true);
    }
    let Some(expected) = &group[0] else {
        return Ok(false);
    };
    let database = target(dir, stamp, "");
    // A link at the name is a collision, which the membership check reports.
    if !std::fs::symlink_metadata(&database).is_ok_and(|meta| meta.is_file()) {
        return Ok(false);
    }
    let mut current = observe_archive_member(&database, 0)?;
    current.origin.clone_from(&expected.origin);
    current.checkpoint.clone_from(&expected.checkpoint);
    current.incomplete.clone_from(&expected.incomplete);
    let standalone =
        group[1].is_none() && group[2].is_none() && !lexists(&target(dir, stamp, "-shm"));
    let exact_content = current.proof == expected.proof && expected.proof.len() == 64;
    if standalone && exact_content {
        // Restoring a standalone backup changes its inode, not its contents.
        current.origin.clone_from(&expected.origin);
        group[0] = Some(current);
    } else if group[1].is_some()
        && current.identity == expected.identity
        && expected
            .checkpoint
            .as_ref()
            .is_some_and(|proof| proof == &current.proof)
    {
        // This image contains the committed pages of the proven pair, not
        // merely different bytes written to the same file identity.
        group[0] = Some(current);
        group[1] = None;
        group[2] = None;
    }
    Ok(false)
}

fn verified_origin_pair(dir: &Path, group: &ArchiveGroup) -> bool {
    [0, 1].into_iter().all(|index| {
        group[index]
            .as_ref()
            .and_then(|member| member.origin.as_ref())
            .is_some_and(|origin| {
                let expected = ArchiveMember {
                    identity: origin.identity.clone(),
                    proof: origin.proof.clone(),
                    origin: None,
                    checkpoint: None,
                    incomplete: None,
                };
                archive_member_matches(
                    &target(dir, &origin.stamp, SUFFIXES[index]),
                    &expected,
                    index,
                )
            })
    })
}

/// Compute on a bounded private copy. Opening SQLite never touches either
/// original. An unreadable/corrupt pair gets an explicit unprovable value.
fn checkpoint_image(db: &Path, wal: &Path, group: &ArchiveGroup) -> Result<String, StateError> {
    let Some(database) = &group[0] else {
        return Ok(String::new());
    };
    let Some(log) = &group[1] else {
        return Ok(String::new());
    };
    if database.proof.len() != 64 || log.proof.len() != 64 {
        return Ok(String::new());
    }
    let unchanged =
        || archive_member_matches(db, database, 0) && archive_member_matches(wal, log, 1);
    if !unchanged() {
        return Err(StateError::Unavailable(
            "the DB/WAL pair changed before its checkpoint proof could be made".into(),
        ));
    }
    let scratch = super::Scratch::new()?;
    let copy = scratch.0.join(DB);
    super::copy_bounded(db, &copy, super::MAX_COPY_DB_BYTES)?;
    super::copy_bounded(
        wal,
        &scratch.0.join("state.db-wal"),
        super::MAX_COPY_WAL_BYTES,
    )?;
    let checked = (|| -> rusqlite::Result<bool> {
        let mut connection = rusqlite::Connection::open_with_flags(
            &copy,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
        )?;
        connection.set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA,
            false,
        )?;
        connection.set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
        let started = std::time::Instant::now();
        connection.progress_handler(
            1000,
            Some(move || started.elapsed() > super::DIAGNOSE_BUDGET),
        )?;
        let page_size: i64 = connection.pragma_query_value(None, "page_size", |row| row.get(0))?;
        connection.pragma_update(
            None,
            "max_page_count",
            i64::try_from(super::MAX_COPY_DB_BYTES).unwrap_or(i64::MAX) / page_size.max(1),
        )?;
        if super::integrity(&connection)?.is_some() {
            return Ok(false);
        }
        let busy: i64 =
            connection.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))?;
        connection.close().map_err(|(_, error)| error)?;
        Ok(busy == 0)
    })();
    if !unchanged() {
        return Err(StateError::Unavailable(
            "the DB/WAL pair changed while its checkpoint proof was made".into(),
        ));
    }
    if !matches!(checked, Ok(true)) {
        return Ok(String::new());
    }
    super::content_digest_bounded(&copy, super::MAX_COPY_DB_BYTES)
        .map_err(|_| StateError::Unavailable("the checkpoint image could not be verified".into()))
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
    // Two WAL headers without recorded ownership are ambiguous in every case,
    // including when the journal names the archived database.
    let competing_wal = if recorded(record, &wal) {
        lexists(&active_wal) && may_be_wal(&active_wal)
    } else {
        !recorded(record, &database) || (lexists(&active_wal) && may_be_wal(&active_wal))
    };
    let ambiguous_wal = database_aside && lexists(&wal) && may_be_wal(&wal) && competing_wal;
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
    check_sources(dir, record).map_err(|error| {
        if matches!(error, StateError::Quarantine(_)) {
            VerifiedGroups::read(dir, record).err().unwrap_or(error)
        } else {
            error
        }
    })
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
    clear_absent_plans(record);
    Ok(changed)
}

/// Retiring checkpointed sidecars also retires their planned active names.
/// A returning old identity cannot override a newly recorded absence.
fn clear_absent_plans(record: &mut Record) {
    for suffix in ["-wal", "-shm"] {
        let stamp = record.destinations.get(suffix).unwrap_or(&record.stamp);
        if record
            .groups
            .get(stamp)
            .is_some_and(|group| group[suffix_index(suffix)].is_none())
        {
            record.planned.remove(suffix);
            if suffix == "-wal" {
                record.wal_digest = None;
            }
        }
    }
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
        checkpoint: None,
        incomplete: None,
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
    if members[0].is_some() && members[1].is_some() {
        let proof = checkpoint_image(&dir.join(DB), &dir.join("state.db-wal"), &members)?;
        if let Some(database) = &mut members[0] {
            database.checkpoint = Some(proof);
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
        if !verified.can_rebuild(stamp) {
            return Err(conflict(
                dir,
                record,
                "an unfinished operation cannot rely on an unverifiable legacy archive",
            ));
        }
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
    protected.extend(record.groups.iter().filter_map(|(stamp, group)| {
        group[0]
            .as_ref()
            .and_then(|member| member.incomplete.as_ref())
            .map(|_| stamp.clone())
    }));
    if !protected.is_empty() {
        protected.extend(
            record
                .groups
                .iter()
                .filter(|(_, group)| group[0].is_none() && group[1].is_some())
                .map(|(stamp, _)| stamp.clone()),
        );
    }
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
        let loose = record.paths.iter().position(|path| {
            !record.groups.keys().any(|stamp| group_path(path, stamp))
                && !protected.iter().any(|stamp| group_path(path, stamp))
        });
        let grouped_position = oldest.as_ref().map_or(usize::MAX, |stamp| {
            record
                .paths
                .iter()
                .position(|path| group_path(path, stamp))
                .unwrap_or(0)
        });
        if let Some(index) = loose.filter(|index| *index <= grouped_position) {
            record.paths.remove(index);
        } else if let Some(stamp) = oldest {
            record.groups.remove(&stamp);
            record.paths.retain(|path| !group_path(path, &stamp));
        } else {
            return Err(StateError::Unavailable("the unfinished recovery exceeds the bounded notice; all files and its journal were kept".into()));
        }
    }
    // A warning goes with the last file it is about, which bounds them too.
    let Record {
        warnings,
        groups,
        paths,
        ..
    } = record;
    warnings.retain(|stamp, _| {
        groups.contains_key(stamp) || paths.iter().any(|path| group_path(path, stamp))
    });
    while warnings.len() > super::MAX_RECORD_PATHS {
        warnings.pop_first();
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
