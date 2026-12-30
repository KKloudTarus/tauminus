// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! One membership decision for moving, rebuilding, carrying and displaying
//! recovery groups. Callers may choose an operation, never invent a pairing.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::{
    ArchiveGroup, ArchiveGroups, ArchiveMember, ArchivePeer, DB, GroupProof, MissingProof, Phase,
    Record, SUFFIXES, SavedWarning, StateError, archive_proof, destination, lexists, main_path,
    matches_wal_digest, missing_warning_text, native_identity, recorded, same_file, short_name,
    suffix_index, target, valid_stamp,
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
    /// Finished archives that could not be verified, with their warning.
    failed: BTreeMap<String, String>,
    /// Groups that decide the recovery now; all others give warnings.
    strict_stamps: BTreeSet<String>,
    /// Archived WALs the journal did not name beside a listed database.
    unlisted_wals: Vec<(String, PathBuf)>,
    /// WAL members absorbed into a checkpointed database.
    retired: BTreeMap<String, BTreeSet<usize>>,
    /// Unlisted WALs that were left uncopied, with the reason.
    unlisted_skipped: BTreeMap<String, String>,
    /// The frozen group before partial-salvage mutations, for warning proofs.
    expected: ArchiveGroups,
    /// Stamps whose expected members came from the journal's frozen groups.
    recorded_stamps: BTreeSet<String>,
}

impl VerifiedGroups {
    pub(super) fn read(dir: &Path, record: &Record) -> Result<Self, StateError> {
        Self::resolve(dir, record, false, false)
    }

    pub(super) fn read_for_choice(dir: &Path, record: &Record) -> Result<Self, StateError> {
        Self::resolve(dir, record, true, false)
    }

    fn resolve(
        dir: &Path,
        record: &Record,
        chosen: bool,
        lenient: bool,
    ) -> Result<Self, StateError> {
        check_legacy_pair(dir, record)?;
        let strict_stamps: BTreeSet<String> = if !lenient
            && (record.phase == Phase::Renaming
                || (record.phase == Phase::Creating && !main_path(dir).exists()))
        {
            std::iter::once(record.stamp.clone())
                .chain(record.destinations.values().cloned())
                .collect()
        } else {
            BTreeSet::new()
        };
        let (mut members, mut failed, listed_missing) =
            recorded_groups(dir, record, &strict_stamps)?;
        if record.phase == Phase::Renaming && record.groups.is_empty() {
            let mut frozen = members.clone();
            match freeze_legacy_locations(dir, record, &mut frozen) {
                Ok(()) => members = frozen,
                Err(error) => {
                    if strict_stamps.contains(&record.stamp) {
                        return Err(error);
                    }
                    let group = frozen
                        .get(&record.stamp)
                        .cloned()
                        .unwrap_or([None, None, None]);
                    let warning = verification_warning(dir, &record.stamp, &group);
                    failed.entry(record.stamp.clone()).or_insert(warning);
                    members = frozen;
                }
            }
        }
        let mut verified = Self {
            members,
            chosen,
            unverified: BTreeSet::new(),
            missing: BTreeMap::new(),
            failed,
            strict_stamps,
            unlisted_wals: Vec::new(),
            retired: BTreeMap::new(),
            unlisted_skipped: record.unlisted_skipped.clone(),
            expected: BTreeMap::new(),
            recorded_stamps: record.groups.keys().cloned().collect(),
        };
        verified.mark_unlisted_wals(dir, record)?;
        verified.expected = verified.members.clone();
        verified.normalize_members(dir, record, chosen)?;
        if chosen {
            verified.separate_partial_groups(dir, record)?;
        }
        verified.release_unavailable_indexes(dir, record)?;
        verified.verify_sources(dir, record)?;
        verified.mark_expected_missing(dir, record);
        verified.apply_listed_missing(dir, record, listed_missing);
        verified.freeze_checkpoints(dir, record)?;
        verified.sync_expected_checkpoints();
        Ok(verified)
    }

    fn mark_unlisted_wals(&mut self, dir: &Path, record: &Record) -> Result<(), StateError> {
        if matches!(record.phase, Phase::Renaming | Phase::Creating) && record.groups.is_empty() {
            let stamps: Vec<String> = self.members.keys().cloned().collect();
            for stamp in &stamps {
                let db_listed = recorded(record, &target(dir, stamp, ""));
                let wal_listed = recorded(record, &target(dir, stamp, "-wal"));
                let group = self.members.get(stamp).cloned().unwrap();
                if !db_listed || wal_listed || group[0].is_none() || group[1].is_some() {
                    continue;
                }
                let archived_wal = target(dir, stamp, "-wal");
                let active_wal = dir.join(format!("{DB}-wal"));
                if lexists(&archived_wal) {
                    if let Err(error) = observe_archive_member(&archived_wal, 1)
                        && self.is_strict(stamp)
                    {
                        return Err(error);
                    }
                    let mut updated = group;
                    if let Some(database) = &mut updated[0] {
                        database.incomplete = Some(short_name(&archived_wal));
                    }
                    self.members.insert(stamp.clone(), updated);
                    self.unlisted_wals.push((stamp.clone(), archived_wal));
                } else if lexists(&active_wal) {
                    let mut updated = group;
                    if let Some(database) = &mut updated[0] {
                        database.incomplete = Some(short_name(&active_wal));
                    }
                    self.members.insert(stamp.clone(), updated);
                }
            }
        }
        let stamps: Vec<String> = self.members.keys().cloned().collect();
        for stamp in &stamps {
            let group = self.members.get(stamp).cloned().unwrap();
            if group[0].is_none() || group[1].is_some() {
                continue;
            }
            let Some(incomplete) = group[0]
                .as_ref()
                .and_then(|database| database.incomplete.as_ref())
            else {
                continue;
            };
            let archived_wal = target(dir, stamp, "-wal");
            if short_name(&archived_wal) == *incomplete
                && lexists(&archived_wal)
                && !self.unlisted_wals.iter().any(|(listed, _)| listed == stamp)
            {
                self.unlisted_wals.push((stamp.clone(), archived_wal));
            }
        }
        Ok(())
    }

    fn normalize_members(
        &mut self,
        dir: &Path,
        record: &Record,
        chosen: bool,
    ) -> Result<(), StateError> {
        let stamps: Vec<String> = self.members.keys().cloned().collect();
        for stamp in &stamps {
            if self.unverified.contains(stamp) {
                continue;
            }
            let group = self.members.get(stamp).cloned().unwrap();
            let legacy_missing = !record.groups.contains_key(stamp)
                && group[1].is_none()
                && recorded(record, &target(dir, stamp, "-wal"))
                && !lexists(&target(dir, stamp, "-wal"));
            if legacy_missing {
                // With no listed file left, nothing here needs protection
                // and a refusal would have no way out.
                let gone = record.phase == Phase::Creating
                    && SUFFIXES
                        .iter()
                        .take(2)
                        .all(|suffix| !lexists(&target(dir, stamp, suffix)));
                if self.is_strict(stamp)
                    && !gone
                    && (chosen || record.phase == Phase::Renaming || !main_path(dir).exists())
                {
                    return Err(conflict(
                        dir,
                        record,
                        "the legacy journal names a missing WAL without a checkpoint proof",
                    ));
                }
                self.unverified.insert(stamp.clone());
                continue;
            }
            let mut group = self.members.get(stamp).cloned().unwrap();
            if !self.is_strict(stamp)
                && record
                    .warnings
                    .get(stamp)
                    .is_some_and(|warning| !warning.whole.is_empty())
            {
                refresh_restored_copy_members(dir, stamp, &mut group);
            }
            let had_wal = group[1].is_some();
            let checkpoint = group[0]
                .as_ref()
                .is_some_and(|database| database.checkpoint.is_some());
            match normalize_standalone(dir, record, stamp, &mut group, chosen) {
                Ok(true) => {
                    self.unverified.insert(stamp.clone());
                    self.members.insert(stamp.clone(), group);
                }
                Ok(false) => {
                    if had_wal && checkpoint && group[1].is_none() {
                        self.retired
                            .entry(stamp.clone())
                            .or_default()
                            .extend([1, 2]);
                    }
                    self.members.insert(stamp.clone(), group);
                }
                Err(error) => {
                    if self.is_strict(stamp) {
                        return Err(error);
                    }
                    let warning = verification_warning(dir, stamp, &group);
                    self.failed.insert(stamp.clone(), warning);
                    self.members.insert(stamp.clone(), group);
                }
            }
        }
        Ok(())
    }

    fn verify_sources(&mut self, dir: &Path, record: &Record) -> Result<(), StateError> {
        let stamps: Vec<String> = self.members.keys().cloned().collect();
        for stamp in &stamps {
            if self.failed.contains_key(stamp) || !self.can_rebuild(stamp) {
                continue;
            }
            let group = self.members.get(stamp).cloned().unwrap();
            let mut failure = None;
            for index in 0..SUFFIXES.len() {
                if index == 2 {
                    continue;
                }
                if let Err(error) = self.source(dir, record, stamp, &group, index) {
                    failure = Some(error);
                    break;
                }
            }
            if let Some(error) = failure {
                if self.is_strict(stamp) {
                    return Err(error);
                }
                let warning = verification_warning(dir, stamp, &group);
                self.failed.insert(stamp.clone(), warning);
            }
        }
        Ok(())
    }

    fn apply_listed_missing(
        &mut self,
        dir: &Path,
        record: &Record,
        listed_missing: BTreeMap<String, Vec<String>>,
    ) {
        for (stamp, names) in listed_missing {
            let group = self.members.get(&stamp).cloned();
            for name in names {
                let index = SUFFIXES
                    .iter()
                    .position(|suffix| short_name(&target(dir, &stamp, suffix)) == name);
                let Some(index) = index else {
                    continue;
                };
                let absorbed = group.as_ref().is_some_and(|group| {
                    group[0]
                        .as_ref()
                        .and_then(|database| database.checkpoint.as_ref())
                        .is_some_and(|checkpoint| {
                            archive_proof(&target(dir, &stamp, ""), 0)
                                .is_ok_and(|proof| proof == *checkpoint)
                        })
                });
                if index != 0 && absorbed {
                    continue;
                }
                let incomplete = group.as_ref().is_some_and(|group| {
                    group[0]
                        .as_ref()
                        .is_some_and(|database| database.incomplete.is_some())
                });
                let recoverable = !incomplete
                    && group.as_ref().is_some_and(|group| {
                        self.source(dir, record, &stamp, group, index)
                            .ok()
                            .flatten()
                            .is_some()
                    });
                if recoverable {
                    continue;
                }
                let entry = self.missing.entry(stamp.clone()).or_default();
                if !entry.iter().any(|existing| existing == &name) {
                    entry.push(name);
                }
            }
        }
    }

    fn sync_expected_checkpoints(&mut self) {
        for (stamp, group) in &self.members {
            let Some(checkpoint) = group[0]
                .as_ref()
                .and_then(|database| database.checkpoint.clone())
            else {
                continue;
            };
            if let Some(database) = self
                .expected
                .get_mut(stamp)
                .and_then(|expected| expected[0].as_mut())
                && database.checkpoint.is_none()
            {
                database.checkpoint = Some(checkpoint);
            }
        }
    }

    fn expected_locations(
        dir: &Path,
        record: &Record,
        stamp: &str,
        index: usize,
        expected: &ArchiveMember,
    ) -> (bool, bool) {
        let suffix = SUFFIXES[index];
        let archived = target(dir, stamp, suffix);
        let mut matches = archive_member_matches(&archived, expected, index);
        let mut exists = lexists(&archived);
        if let Some(origin) = &expected.origin {
            let original = target(dir, &origin.stamp, suffix);
            let proof = ArchiveMember {
                identity: origin.identity.clone(),
                proof: origin.proof.clone(),
                origin: None,
                checkpoint: None,
                incomplete: None,
                missing_member: None,
            };
            matches |= archive_member_matches(&original, &proof, index);
            exists |= lexists(&original);
        }
        let active = dir.join(format!("{DB}{suffix}"));
        let unmoved = record.phase == Phase::Renaming
            && record.destinations.get(suffix).unwrap_or(&record.stamp) == stamp;
        matches |= unmoved && archive_member_matches(&active, expected, index);
        exists |= unmoved && lexists(&active);
        (matches, exists)
    }

    /// Expected members that are nowhere at their recorded locations are
    /// missing, even when the group was frozen without a listed path.
    fn mark_expected_missing(&mut self, dir: &Path, record: &Record) {
        let stamps: Vec<String> = self.expected.keys().cloned().collect();
        for stamp in stamps {
            if self.failed.contains_key(&stamp) {
                continue;
            }
            let Some(group) = self.expected.get(&stamp).cloned() else {
                continue;
            };
            let current = self.members.get(&stamp).cloned();
            for index in 0..=1 {
                let Some(expected) = &group[index] else {
                    continue;
                };
                if current.as_ref().is_some_and(|group| group[index].is_none()) {
                    continue;
                }
                let (matches, exists) =
                    Self::expected_locations(dir, record, &stamp, index, expected);
                if matches || exists {
                    continue;
                }
                let name = short_name(&target(dir, &stamp, SUFFIXES[index]));
                if name.is_empty() {
                    continue;
                }
                let entry = self.missing.entry(stamp.clone()).or_default();
                if !entry.iter().any(|existing| existing == &name) {
                    entry.push(name);
                }
            }
        }
    }

    fn group_proofs(&self, dir: &Path, stamp: &str, group: &ArchiveGroup) -> Vec<GroupProof> {
        let source = self.expected.get(stamp).unwrap_or(group);
        let missing = self.missing.get(stamp);
        let missing_wal = source[0].as_ref().and_then(|database| {
            let peer = database.missing_member.as_ref()?;
            let incomplete = database.incomplete.as_deref()?;
            let path_stamp = incomplete
                .strip_prefix("state.db.broken-")
                .and_then(|rest| rest.strip_suffix("-wal"))
                .filter(|stamp| valid_stamp(stamp))?
                .to_owned();
            Some((peer.clone(), path_stamp))
        });
        let mut proofs = Vec::new();
        for (index, suffix) in SUFFIXES.iter().enumerate() {
            let name = short_name(&target(dir, stamp, suffix));
            match &source[index] {
                Some(member) => proofs.push(GroupProof {
                    index,
                    absent: false,
                    identity: Some(member.identity.clone()),
                    proof: Some(member.proof.clone()),
                    checkpoint: (index == 0)
                        .then(|| member.checkpoint.clone())
                        .flatten()
                        .filter(|checkpoint| !checkpoint.is_empty()),
                    path_stamp: None,
                }),
                None if index == 1 && missing_wal.is_some() => {
                    let (peer, path_stamp) = missing_wal.as_ref().unwrap();
                    proofs.push(GroupProof {
                        index,
                        absent: false,
                        identity: Some(peer.identity.clone()),
                        proof: Some(peer.proof.clone()),
                        checkpoint: None,
                        path_stamp: Some(path_stamp.clone()),
                    });
                }
                None if missing.is_some_and(|names| names.contains(&name)) => {
                    proofs.push(GroupProof {
                        index,
                        absent: false,
                        identity: None,
                        proof: None,
                        checkpoint: None,
                        path_stamp: None,
                    });
                }
                None => proofs.push(GroupProof {
                    index,
                    absent: true,
                    identity: None,
                    proof: None,
                    checkpoint: None,
                    path_stamp: None,
                }),
            }
        }
        proofs
    }

    fn warning_with_proofs(
        &self,
        dir: &Path,
        stamp: &str,
        group: &ArchiveGroup,
        warning: SavedWarning,
    ) -> SavedWarning {
        if self.recorded_stamps.contains(stamp) {
            warning.with_whole(self.group_proofs(dir, stamp, group))
        } else {
            warning
        }
    }

    fn warning_entry(&self, dir: &Path, stamp: &str, group: &ArchiveGroup) -> SavedWarning {
        let text = self
            .failed
            .get(stamp)
            .cloned()
            .unwrap_or_else(|| verification_warning(dir, stamp, group));
        self.warning_with_proofs(dir, stamp, group, SavedWarning::other(text))
    }

    fn is_strict(&self, stamp: &str) -> bool {
        self.strict_stamps.contains(stamp)
    }

    pub(super) fn is_unlisted_skipped(&self, name: &str) -> bool {
        self.unlisted_skipped.contains_key(name)
    }

    pub(super) fn mark_unlisted_skipped(&mut self, name: &str, reason: &str) {
        self.unlisted_skipped
            .insert(name.to_owned(), reason.to_owned());
    }

    pub(super) fn missing_paths(&self, dir: &Path) -> Vec<String> {
        let mut paths = Vec::new();
        for names in self.missing.values() {
            for name in names {
                if !name.is_empty() {
                    paths.push(dir.join(name).display().to_string());
                }
            }
        }
        paths
    }

    pub(super) fn expected_group(&self, stamp: &str) -> Option<&ArchiveGroup> {
        self.expected.get(stamp)
    }

    pub(super) fn groups(&self) -> &ArchiveGroups {
        &self.members
    }

    pub(super) fn unlisted_wals(&self) -> &[(String, PathBuf)] {
        &self.unlisted_wals
    }

    pub(super) fn can_rebuild(&self, stamp: &str) -> bool {
        !self.unverified.contains(stamp)
            && !self.missing.contains_key(stamp)
            && !self.failed.contains_key(stamp)
    }

    /// The groups of a finished recovery that another one can carry on, and
    /// a warning for each of the others.
    pub(super) fn carried(dir: &Path, record: &Record) -> Result<Carried, StateError> {
        Ok(Self::resolve(dir, record, false, true)?.carry(dir))
    }

    fn carry(&self, dir: &Path) -> Carried {
        let mut carried = Carried {
            warnings: self.warning_map(dir),
            missing: self.missing.values().flatten().cloned().collect(),
            ..Carried::default()
        };
        for (_, path) in &self.unlisted_wals {
            if lexists(path) {
                carried.files.insert(short_name(path));
            }
        }
        for (stamp, group) in &self.members {
            for (index, suffix) in SUFFIXES.iter().enumerate() {
                let path = target(dir, stamp, suffix);
                if group[index].is_some() && lexists(&path) {
                    carried.files.insert(short_name(&path));
                }
            }
            if self.can_rebuild(stamp) && is_complete(dir, stamp, group) {
                carried.groups.insert(stamp.clone(), group.clone());
            } else {
                if !self.failed.contains_key(stamp) && !self.unverified.contains(stamp) {
                    let expected = self
                        .expected
                        .get(stamp)
                        .cloned()
                        .unwrap_or_else(|| group.clone());
                    if expected.iter().any(Option::is_some) {
                        carried.groups.insert(stamp.clone(), expected);
                    }
                }
                carried
                    .warnings
                    .entry(stamp.clone())
                    .or_insert_with(|| self.warning_entry(dir, stamp, group));
            }
        }
        carried
    }

    pub(super) fn warning_map(&self, dir: &Path) -> BTreeMap<String, SavedWarning> {
        self.members
            .iter()
            .filter_map(|(stamp, group)| {
                if let Some(names) = self.missing.get(stamp) {
                    let mut missing = Vec::new();
                    for name in names {
                        let Some(index) = SUFFIXES
                            .iter()
                            .position(|suffix| short_name(&target(dir, stamp, suffix)) == *name)
                        else {
                            continue;
                        };
                        let (identity, proof) = match self.expected.get(stamp) {
                            Some(expected) => match expected[index].as_ref() {
                                Some(member) => {
                                    (Some(member.identity.clone()), Some(member.proof.clone()))
                                }
                                None => (None, None),
                            },
                            None => match group[index].as_ref() {
                                Some(member) => {
                                    (Some(member.identity.clone()), Some(member.proof.clone()))
                                }
                                None => (None, None),
                            },
                        };
                        missing.push(MissingProof {
                            index,
                            identity,
                            proof,
                        });
                    }
                    let base = missing_warning_text(dir, stamp, &missing)?;
                    let warning = self.with_separate(dir, stamp, base);
                    let warning = self.with_skipped(stamp, group, warning);
                    return Some((
                        stamp.clone(),
                        self.warning_with_proofs(
                            dir,
                            stamp,
                            group,
                            SavedWarning::missing(warning, missing),
                        ),
                    ));
                }
                let warning = if let Some(warning) = self.failed.get(stamp) {
                    warning.clone()
                } else {
                    let missing = if self.unverified.contains(stamp) {
                        short_name(&target(dir, stamp, "-wal"))
                    } else {
                        group[0].as_ref()?.incomplete.clone()?
                    };
                    format!(
                        "Committed changes may be missing: {} could not be verified with {missing}. Keep the surviving files together for recovery.",
                        short_name(&target(dir, stamp, ""))
                    )
                };
                let warning = self.with_separate(dir, stamp, warning);
                let warning = self.with_skipped(stamp, group, warning);
                Some((
                    stamp.clone(),
                    self.warning_with_proofs(dir, stamp, group, SavedWarning::other(warning)),
                ))
            })
            .collect()
    }

    /// The WAL files kept apart from this archive, not those of another one.
    fn with_separate(&self, dir: &Path, stamp: &str, warning: String) -> String {
        if warning.contains("These WAL files were kept separately") {
            return warning;
        }
        let incomplete = self
            .members
            .get(stamp)
            .and_then(|group| group[0].as_ref())
            .and_then(|database| database.incomplete.as_ref());
        if incomplete.is_none() {
            return warning;
        }
        let partial: Vec<&String> = self
            .members
            .iter()
            .filter(|(_, group)| {
                group[0]
                    .as_ref()
                    .is_some_and(|database| database.incomplete.is_some())
            })
            .map(|(stamp, _)| stamp)
            .collect();
        let mut names = BTreeSet::new();
        for (wal_stamp, group) in &self.members {
            if group[0].is_some() || group[1].is_none() {
                continue;
            }
            let origin = group[1].as_ref().and_then(|member| member.origin.as_ref());
            let concerns = match origin {
                Some(origin) => {
                    let origin_wal = short_name(&target(dir, &origin.stamp, "-wal"));
                    origin.stamp == stamp || incomplete.is_some_and(|name| *name == origin_wal)
                }
                None => partial
                    .iter()
                    .filter(|candidate| candidate.as_str() <= wal_stamp.as_str())
                    .max()
                    .is_some_and(|candidate| candidate.as_str() == stamp),
            };
            if concerns && let Some(member) = &group[1] {
                names.insert(member_display_name(dir, wal_stamp, member, 1));
            }
        }
        for (listed, path) in &self.unlisted_wals {
            let name = short_name(path);
            let concerns =
                listed == stamp || incomplete.is_some_and(|incomplete| *incomplete == name);
            if concerns {
                names.insert(name);
            }
        }
        if names.is_empty() {
            return warning;
        }
        format!(
            "{warning} These WAL files were kept separately and were not paired with this database: {}.",
            names.into_iter().collect::<Vec<_>>().join(", ")
        )
    }

    /// Say when an unlisted WAL was not copied, naming the file.
    fn with_skipped(&self, stamp: &str, group: &ArchiveGroup, warning: String) -> String {
        if warning.contains("could not be copied") {
            return warning;
        }
        let mut names = BTreeSet::new();
        for (listed, path) in &self.unlisted_wals {
            if listed == stamp {
                let name = short_name(path);
                if self.unlisted_skipped.contains_key(&name) {
                    names.insert(name);
                }
            }
        }
        if let Some(name) = group[0]
            .as_ref()
            .and_then(|database| database.incomplete.as_ref())
            && self.unlisted_skipped.contains_key(name)
        {
            names.insert(name.clone());
        }
        let parts: Vec<String> = names
            .into_iter()
            .filter_map(|name| {
                self.unlisted_skipped.get(&name).map(|reason| {
                    format!(
                        "The WAL {name} was left at its path and could not be copied ({reason})."
                    )
                })
            })
            .collect();
        if parts.is_empty() {
            warning
        } else {
            format!("{warning} {}", parts.join(" "))
        }
    }

    /// What the notice warns of, and the expected names that are missing.
    /// Saved warnings stay beside those found now.
    pub(super) fn notice_state(
        dir: &Path,
        record: &Record,
    ) -> (Vec<String>, BTreeSet<String>, Vec<String>) {
        let mut saved = record.warnings.clone();
        super::merge_saved_warnings(dir, &mut saved, &BTreeMap::new(), false);
        let mut saved_missing = BTreeSet::new();
        for (stamp, warning) in &saved {
            for name in warning.missing_names(dir, stamp) {
                if !name.is_empty() {
                    saved_missing.insert(name);
                }
            }
        }
        let saved_stamps: BTreeSet<String> = saved.keys().cloned().collect();
        let mut warnings: Vec<String> = saved.into_values().map(|warning| warning.text).collect();
        match Self::carried(dir, record) {
            Ok(current) => {
                for (stamp, warning) in current.warnings {
                    if saved_stamps.contains(&stamp) || warnings.contains(&warning.text) {
                        continue;
                    }
                    warnings.push(warning.text);
                }
                let mut missing = current.missing;
                missing.extend(saved_missing);
                let mut files: Vec<String> = current.files.into_iter().collect();
                let (journal_warnings, journal_missing, _journal_unverified) =
                    super::journal_archive_observations(dir, record);
                for warning in journal_warnings {
                    if !warnings.contains(&warning) {
                        warnings.push(warning);
                    }
                }
                for name in journal_missing {
                    if !name.is_empty() {
                        missing.insert(name.clone());
                        if !files.contains(&name) {
                            files.push(name);
                        }
                    }
                }
                (warnings, missing, files)
            }
            Err(error) => {
                warnings.push(format!(
                    "Recovery files could not be verified; committed changes may be missing. {error}"
                ));
                let (journal_warnings, journal_missing, _journal_unverified) =
                    super::journal_archive_observations(dir, record);
                warnings.extend(journal_warnings);
                let mut missing = saved_missing;
                for name in journal_missing {
                    if !name.is_empty() {
                        missing.insert(name);
                    }
                }
                (warnings, missing, Vec::new())
            }
        }
    }

    fn fail_group(
        &mut self,
        dir: &Path,
        stamp: &str,
        group: &ArchiveGroup,
        error: StateError,
    ) -> Result<(), StateError> {
        if self.is_strict(stamp) {
            return Err(error);
        }
        let warning = verification_warning(dir, stamp, group);
        self.failed.entry(stamp.to_owned()).or_insert(warning);
        Ok(())
    }

    fn freeze_checkpoints(&mut self, dir: &Path, record: &Record) -> Result<(), StateError> {
        let stamps: Vec<String> = self.members.keys().cloned().collect();
        for stamp in stamps {
            if self.failed.contains_key(&stamp) || !self.can_rebuild(&stamp) {
                continue;
            }
            let group = self.members.get(&stamp).cloned().unwrap();
            if group[1].is_none()
                || group[0]
                    .as_ref()
                    .is_none_or(|member| member.checkpoint.is_some())
            {
                continue;
            }
            let image = (|| -> Result<Option<String>, StateError> {
                if let (Some(db), Some(wal)) = (
                    self.source(dir, record, &stamp, &group, 0)?,
                    self.source(dir, record, &stamp, &group, 1)?,
                ) {
                    Ok(Some(checkpoint_image(&db, &wal, &group)?))
                } else {
                    Ok(None)
                }
            })();
            match image {
                Ok(Some(proof)) => {
                    let unprovable = proof.is_empty();
                    if let Some(database) = self
                        .members
                        .get_mut(&stamp)
                        .and_then(|group| group[0].as_mut())
                    {
                        database.checkpoint = Some(proof);
                    }
                    if unprovable && !self.is_strict(&stamp) {
                        self.unverified.insert(stamp);
                    }
                }
                Ok(None) => {}
                Err(error) => self.fail_group(dir, &stamp, &group, error)?,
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
        let stamps: Vec<String> = self.members.keys().cloned().collect();
        for stamp in stamps {
            if self.failed.contains_key(&stamp) || !self.can_rebuild(&stamp) {
                continue;
            }
            let group = self.members.get(&stamp).cloned().unwrap();
            if group[0].is_none() || group[2].is_none() {
                continue;
            }
            let absent = (|| -> Result<bool, StateError> {
                Ok(self.source(dir, record, &stamp, &group, 0)?.is_some()
                    && (group[1].is_none()
                        || self.source(dir, record, &stamp, &group, 1)?.is_some())
                    && !matches!(self.source(dir, record, &stamp, &group, 2), Ok(Some(_))))
            })();
            match absent {
                Ok(true) => {
                    if let Some(group) = self.members.get_mut(&stamp) {
                        group[2] = None;
                    }
                }
                Ok(false) => {}
                Err(error) => self.fail_group(dir, &stamp, &group, error)?,
            }
        }
        Ok(())
    }

    /// A fresh choice may preserve a proven DB without claiming that its
    /// missing committed WAL survived. Every remaining sidecar gets a
    /// different basename; none can be opened as part of this partial DB.
    fn separate_partial_groups(&mut self, dir: &Path, record: &Record) -> Result<(), StateError> {
        let stamps: Vec<String> = self.members.keys().cloned().collect();
        for stamp in stamps {
            if self.failed.contains_key(&stamp) || !self.can_rebuild(&stamp) {
                continue;
            }
            let group = self.members.get(&stamp).cloned().unwrap();
            if group[0].is_none() || group[1].is_none() {
                continue;
            }
            let partial = (|| -> Result<bool, StateError> {
                Ok(self.source(dir, record, &stamp, &group, 0)?.is_some()
                    && self.source(dir, record, &stamp, &group, 1)?.is_none())
            })();
            let partial = match partial {
                Ok(partial) => partial,
                Err(error) => {
                    self.fail_group(dir, &stamp, &group, error)?;
                    continue;
                }
            };
            if !partial {
                continue;
            }
            let mut detached = Vec::new();
            let mut detached_error = None;
            for (index, suffix) in SUFFIXES.iter().enumerate().skip(1) {
                let archived = target(dir, &stamp, suffix);
                if lexists(&archived) {
                    match observe_archive_member(&archived, index) {
                        Ok(mut member) => {
                            member.origin = Some(super::ArchiveOrigin {
                                stamp: stamp.clone(),
                                identity: member.identity.clone(),
                                proof: member.proof.clone(),
                            });
                            detached.push((index, member));
                        }
                        Err(error) => {
                            detached_error = Some(error);
                            break;
                        }
                    }
                }
            }
            if let Some(error) = detached_error {
                self.fail_group(dir, &stamp, &group, error)?;
                continue;
            }
            let original_wal = self.expected.get(&stamp).and_then(|expected| {
                expected[1].as_ref().map(|wal| ArchivePeer {
                    identity: wal.identity.clone(),
                    proof: wal.proof.clone(),
                })
            });
            if let Some(group) = self.members.get_mut(&stamp) {
                if let Some(database) = &mut group[0] {
                    database.incomplete = Some(short_name(&target(dir, &stamp, "-wal")));
                    database.missing_member.clone_from(&original_wal);
                }
                group[1] = None;
                group[2] = None;
            }
            if let Some(database) = self
                .expected
                .get_mut(&stamp)
                .and_then(|expected| expected[0].as_mut())
            {
                database.missing_member = original_wal;
            }
            for (index, member) in detached {
                // A temporary metadata-only name directs source resolution
                // to the freshly observed origin. Retarget creates the real
                // independent copy under its own reserved name.
                let reserved = self.members.keys().cloned().collect();
                let independent = match super::free_stamp_avoiding(dir, 0, &reserved) {
                    Ok(independent) => independent,
                    Err(error) => {
                        self.fail_group(dir, &stamp, &group, error)?;
                        break;
                    }
                };
                let mut independent_group = [None, None, None];
                independent_group[index] = Some(member);
                self.members.insert(independent, independent_group);
            }
        }
        Ok(())
    }

    pub(super) fn record(&self, record: &Record) -> Record {
        let mut result = record.clone();
        for (stamp, group) in &self.members {
            if self.can_rebuild(stamp)
                || (!self.failed.contains_key(stamp)
                    && !self.unverified.contains(stamp)
                    && group[0].is_some())
            {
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
                missing_member: None,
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
                if self.is_strict(stamp) {
                    return Err(wal_conflict(dir, record, stamp));
                }
                return Ok(None);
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
    pub warnings: BTreeMap<String, SavedWarning>,
    /// Expected names that are no longer at their path.
    pub missing: BTreeSet<String>,
    /// Verified archive members that the journal did not list.
    pub files: BTreeSet<String>,
}

fn member_display_name(dir: &Path, stamp: &str, member: &ArchiveMember, index: usize) -> String {
    let own = target(dir, stamp, SUFFIXES[index]);
    let display = match &member.origin {
        Some(origin) => match std::fs::symlink_metadata(&own) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                target(dir, &origin.stamp, SUFFIXES[index])
            }
            Ok(_) | Err(_) => own,
        },
        None => own,
    };
    short_name(&display)
}

pub(super) fn verification_warning(dir: &Path, stamp: &str, group: &ArchiveGroup) -> String {
    // The index holds no committed data.
    let mut names: Vec<_> = (0..2)
        .filter_map(|index| {
            group[index]
                .as_ref()
                .map(|member| member_display_name(dir, stamp, member, index))
        })
        .collect();
    if names.is_empty() {
        // Name a WAL only when there is one.
        names.push(short_name(&target(dir, stamp, "")));
        let wal = target(dir, stamp, "-wal");
        if lexists(&wal) {
            names.push(short_name(&wal));
        }
    }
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

type RecordedGroups = (
    ArchiveGroups,
    BTreeMap<String, String>,
    BTreeMap<String, Vec<String>>,
);

fn recorded_groups(
    dir: &Path,
    record: &Record,
    strict_stamps: &BTreeSet<String>,
) -> Result<RecordedGroups, StateError> {
    let mut groups = record.groups.clone();
    let mut failed = BTreeMap::new();
    let mut missing = BTreeMap::new();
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
            let archived = target(dir, stamp, suffix);
            if !lexists(&archived) {
                if *suffix == "-shm" {
                    continue;
                }
                let names: &mut Vec<String> = missing.entry(stamp.to_owned()).or_default();
                if !names.iter().any(|existing| existing == name) {
                    names.push(name.to_owned());
                }
                groups.entry(stamp.to_owned()).or_insert([None, None, None]);
                continue;
            }
            if record.groups.contains_key(stamp) || record.warnings.contains_key(stamp) {
                continue;
            }
            match observe_archive_member(&archived, index) {
                Ok(member) => {
                    let group = groups.entry(stamp.to_owned()).or_insert([None, None, None]);
                    group[index] = Some(member);
                }
                Err(error) => {
                    if strict_stamps.contains(stamp) {
                        return Err(error);
                    }
                    let g = [None, None, None];
                    let warning = verification_warning(dir, stamp, &g);
                    failed.entry(stamp.to_owned()).or_insert(warning);
                    groups.entry(stamp.to_owned()).or_insert([None, None, None]);
                }
            }
        }
    }
    Ok((groups, failed, missing))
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

/// A saved whole-group warning may be restored as a copy with new native
/// identities when every member's content still matches its recorded proof.
fn refresh_restored_copy_members(dir: &Path, stamp: &str, group: &mut ArchiveGroup) {
    for index in 0..=1 {
        let Some(expected) = &group[index] else {
            continue;
        };
        if expected.proof.len() != 64 {
            continue;
        }
        let path = target(dir, stamp, SUFFIXES[index]);
        let Ok(mut current) = observe_archive_member(&path, index) else {
            continue;
        };
        if current.proof != expected.proof {
            continue;
        }
        current.origin.clone_from(&expected.origin);
        current.checkpoint.clone_from(&expected.checkpoint);
        current.incomplete.clone_from(&expected.incomplete);
        current.missing_member.clone_from(&expected.missing_member);
        group[index] = Some(current);
    }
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
    current.missing_member.clone_from(&expected.missing_member);
    let standalone =
        group[1].is_none() && group[2].is_none() && !lexists(&target(dir, stamp, "-shm"));
    let exact_content = current.proof == expected.proof && expected.proof.len() == 64;
    if standalone && exact_content {
        // Restoring a standalone backup changes its inode, not its contents.
        current.origin.clone_from(&expected.origin);
        group[0] = Some(current);
    } else if group[1].is_some()
        && expected
            .checkpoint
            .as_ref()
            .is_some_and(|proof| proof == &current.proof)
    {
        // This exact image contains the committed pages of the proven pair,
        // whether at the original identity or restored as a copy.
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
                    missing_member: None,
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
    let same_linked_wal = lexists(&wal) && lexists(&active_wal) && same_file(&wal, &active_wal);
    let competing_wal = if recorded(record, &wal) {
        lexists(&active_wal) && may_be_wal(&active_wal)
    } else {
        !recorded(record, &database) || (lexists(&active_wal) && may_be_wal(&active_wal))
    } && !same_linked_wal;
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
    // A finished archive whose files are all missing has a saved warning. An
    // empty group for it would reject the original file when it returns.
    let own: BTreeSet<String> = std::iter::once(record.stamp.clone())
        .chain(record.destinations.values().cloned())
        .collect();
    record.groups = groups
        .into_iter()
        .filter(|(stamp, group)| {
            group.iter().any(Option::is_some)
                || own.contains(stamp)
                || record.groups.contains_key(stamp)
        })
        .collect();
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
        missing_member: None,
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
            if verified.is_strict(stamp)
                && (!verified.missing.contains_key(stamp) || record.phase == Phase::Renaming)
            {
                return Err(conflict(
                    dir,
                    record,
                    "an unfinished operation cannot rely on an unverifiable legacy archive",
                ));
            }
            continue;
        }
        for (index, suffix) in SUFFIXES.iter().enumerate() {
            let archived = target(dir, stamp, suffix);
            let unlisted = *suffix == "-wal"
                && (verified
                    .unlisted_wals()
                    .iter()
                    .any(|(listed, _)| listed == stamp)
                    || group[0]
                        .as_ref()
                        .and_then(|database| database.incomplete.as_ref())
                        .is_some_and(|name| name == &short_name(&archived)));
            match &group[index] {
                None if lexists(&archived) && unlisted => {
                    if verified.is_strict(stamp) {
                        return Err(conflict(
                            dir,
                            record,
                            "Committed changes may be missing: an unlisted WAL appeared beside a verified archive",
                        ));
                    }
                }
                None if lexists(&archived) => {
                    if verified.is_strict(stamp) {
                        return Err(conflict(
                            dir,
                            record,
                            "an unexpected member appeared beside a verified archive",
                        ));
                    }
                }
                Some(member) if !archive_member_matches(&archived, member, index) => {
                    let active = dir.join(format!("{DB}{suffix}"));
                    let pending = record.phase == Phase::Renaming
                        && record.destinations.get(*suffix).unwrap_or(&record.stamp) == stamp
                        && !lexists(&archived)
                        && archive_member_matches(&active, member, index);
                    if !pending && verified.is_strict(stamp) {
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
    let mut stamps: BTreeSet<String> = record.groups.keys().cloned().collect();
    stamps.insert(record.stamp.clone());
    stamps.extend(record.destinations.values().cloned());
    for path in &record.paths {
        let Some(name) = Path::new(path).file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if let Some(stamp) = name
            .strip_prefix("state.db.quarantine.broken-")
            .filter(|stamp| valid_stamp(stamp))
        {
            stamps.insert(stamp.to_owned());
            continue;
        }
        let Some(rest) = name.strip_prefix("state.db.broken-") else {
            continue;
        };
        for suffix in SUFFIXES {
            if let Some(stamp) = rest.strip_suffix(suffix).filter(|stamp| valid_stamp(stamp)) {
                stamps.insert(stamp.to_owned());
            }
        }
    }
    for stamp in &stamps {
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
    // A warning is pending user acknowledgement even when its archive
    // cannot supply a verified group. Rotation must not acknowledge it.
    protected.extend(record.warnings.keys().cloned());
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
        } else if let Some(stamp) = record
            .warnings
            .keys()
            .min_by_key(|stamp| {
                record
                    .paths
                    .iter()
                    .position(|path| group_path(path, stamp))
                    .unwrap_or(usize::MAX)
            })
            .cloned()
        {
            record.warnings.remove(&stamp);
            record.groups.remove(&stamp);
            record.paths.retain(|path| !group_path(path, &stamp));
        } else {
            return Err(StateError::Unavailable("the unfinished recovery exceeds the bounded notice; all files and its journal were kept".into()));
        }
    }
    trim_skipped(&mut record.unlisted_skipped);
    // A warning goes with the last file it is about, which bounds them too.
    let Record {
        warnings,
        groups,
        paths,
        journal_proofs,
        ..
    } = record;
    trim_journal_proofs(paths, journal_proofs);
    trim_warnings(warnings, groups, paths);
    Ok(())
}

fn trim_warnings(
    warnings: &mut BTreeMap<String, SavedWarning>,
    groups: &ArchiveGroups,
    paths: &[String],
) {
    warnings.retain(|stamp, _| {
        groups.contains_key(stamp) || paths.iter().any(|path| group_path(path, stamp))
    });
    while warnings.len() > super::MAX_RECORD_PATHS {
        warnings.pop_first();
    }
    for warning in warnings.values_mut() {
        let text = &mut warning.text;
        let mut end = text.len().min(4096);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
}

/// Journal proofs follow only the archive paths still retained in the record.
fn trim_journal_proofs(paths: &[String], proofs: &mut BTreeMap<String, super::PathProof>) {
    let retained: BTreeSet<String> = paths
        .iter()
        .filter_map(|path| Path::new(path).file_name().and_then(|name| name.to_str()))
        .filter(|name| super::is_journal_archive_name(name).is_some())
        .map(str::to_owned)
        .collect();
    proofs.retain(|name, _| retained.contains(name));
}

fn trim_skipped(skipped: &mut BTreeMap<String, String>) {
    while skipped.len() > super::MAX_RECORD_PATHS {
        skipped.pop_first();
    }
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
                let database = short_name(&target(dir, &record.stamp, ""));
                return Err(StateError::Quarantine(format!(
                    "Committed changes may be missing: {} appeared after recovery began and must be kept separate from {database}",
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
        let unlisted_wal = suffix == "-wal"
            && record.groups.values().any(|group| {
                group[0]
                    .as_ref()
                    .and_then(|database| database.incomplete.as_ref())
                    .is_some_and(|name| name == &short_name(&to))
            });
        let unrecorded_sidecar = !suffix.is_empty() && !recorded(record, &to) && !unlisted_wal;
        let wrong_identity =
            record.planned.contains_key(suffix) && !recorded(record, &to) && !unlisted_wal;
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
