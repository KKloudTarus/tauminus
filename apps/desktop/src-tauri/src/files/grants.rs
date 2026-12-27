// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Only the native picker, OS file drop, or an explicit native approval adds
//! a selection. Browsing a path and reading a journal confer no authority.
//! The dedicated benchmark feature also admits its two exact fixture paths;
//! that policy and state are absent from ordinary builds.
use super::{ChangeSpec, DirectoryWork, checked, invalid, sftp_failed};
use crate::ipc::{CommandError, ErrorCode};
use serde::{Deserialize, Serialize};
use specta::Type;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tauminus_app::Files;
use tauminus_app::ports::{BoxFuture, DirIdentity, EntryKind, ProjectFs, TransferLocalPath};
use tauminus_domain::project_files::sanitize_display_name;
use tauminus_pty::TransferDirectory;
use tauri::{Manager, State};

#[cfg(feature = "bench-mixed-profile")]
mod benchmark;

const MAX_SELECTIONS: usize = 1024;
const MAX_PROMPT_PATHS: usize = 16;
const FIRST_APPROVAL_ACK: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(Clone, Debug, Copy, PartialEq, Eq, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum TransferAccess {
    Read,
    Write,
}

#[derive(Clone)]
enum Local {
    Directory(TransferDirectory),
    File {
        parent: TransferDirectory,
        handle: Arc<File>,
        identity: DirIdentity,
    },
}

#[derive(Clone)]
enum Selection {
    Local {
        name: PathBuf,
        access: TransferAccess,
        selected: Local,
    },
    Remote {
        session: u32,
        name: String,
        access: TransferAccess,
        directory: bool,
    },
}

impl Selection {
    fn same_location(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Local { name, access, .. },
                Self::Local {
                    name: other_name,
                    access: other_access,
                    ..
                },
            ) => name == other_name && access == other_access,
            (
                Self::Remote {
                    session,
                    name,
                    access,
                    ..
                },
                Self::Remote {
                    session: other_session,
                    name: other_name,
                    access: other_access,
                    ..
                },
            ) => session == other_session && name == other_name && access == other_access,
            _ => false,
        }
    }
}

#[derive(Default)]
struct Plans {
    generation: u64,
    next: u32,
    picked: Vec<Arc<Selection>>,
    live: std::collections::HashMap<u32, Arc<TransferPlan>>,
    held: usize,
    // Dropping a sender stops its pending first-approval expiry task.
    unclaimed: std::collections::HashMap<u32, tokio::sync::oneshot::Sender<()>>,
}

pub(crate) struct TransferGrants {
    #[cfg(feature = "bench-mixed-profile")]
    benchmark: benchmark::FixtureGrants,
    acknowledgement_timeout: std::time::Duration,
    plans: Arc<Mutex<Plans>>,
    // One native question at a time, including when multiple panes are planning.
    prompt: tokio::sync::Mutex<()>,
}

impl Default for TransferGrants {
    fn default() -> Self {
        Self {
            #[cfg(feature = "bench-mixed-profile")]
            benchmark: benchmark::FixtureGrants::default(),
            acknowledgement_timeout: FIRST_APPROVAL_ACK,
            plans: Arc::default(),
            prompt: tokio::sync::Mutex::default(),
        }
    }
}

#[derive(Default)]
pub(super) struct TransferPlan {
    benchmark_download: Mutex<Option<(u32, String, Option<String>)>>,
    selections: Mutex<Vec<Arc<Selection>>>,
    receipts: Mutex<std::collections::HashMap<u32, Option<TransferReceipt>>>,
    stages: Mutex<Stages>,
}

#[derive(Default)]
struct Stages {
    retired: bool,
    files: std::sync::Weak<Files>,
    // Only unsealed rows owned by this plan can be cancelled on retirement.
    rows: std::collections::HashMap<u64, Option<std::sync::Weak<TransferDirectory>>>,
}

/// A completed mutation. Lookup failures remain errors of the receipt command.
#[derive(Debug, Clone, Serialize, Type)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(crate) enum TransferReceipt {
    File { id: u32 },
    Directory { work: DirectoryWork },
    Sealed,
    Failed { error: CommandError },
}

struct DestinationStage {
    row: u64,
    work: String,
    local: Option<Arc<TransferDirectory>>,
}

impl TransferPlan {
    fn bind_benchmark(
        &self,
        new_plan: bool,
        benchmark: Option<(Option<u32>, String)>,
        no_additions: bool,
        confirmed: bool,
    ) -> Result<(), CommandError> {
        let mut scope = self
            .benchmark_download
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match (scope.as_mut(), benchmark) {
            (Some(_), None) if confirmed => *scope = None,
            (None, Some((Some(session), path))) if new_plan => {
                *scope = Some((session, path, None));
            }
            (Some((_, _, destination)), Some((None, path))) if destination.is_none() => {
                *destination = Some(path);
            }
            (None, None) => {}
            (Some(_), None) if no_additions => {}
            _ => return Err(unavailable()),
        }
        Ok(())
    }

    fn benchmark_selections(&self) -> Option<Vec<Arc<Selection>>> {
        let selected = self
            .selections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.benchmark_download
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
            .then(|| selected.clone())
    }

    /// `None` keeps the basename and disables the queue's interactive conflict choices.
    pub(super) fn queue_choice<'a>(
        &self,
        name: &'a str,
        approval: Option<tauminus_app::FileVersion>,
    ) -> Option<(&'a str, Option<tauminus_app::FileVersion>)> {
        self.benchmark_download
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_none()
            .then_some((name, approval))
    }

    pub(super) fn check_existing(
        &self,
        id: Option<u32>,
        folder: &str,
        names: &[String],
    ) -> Result<(), CommandError> {
        let restricted = self
            .benchmark_download
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((_, _, destination)) = restricted.as_ref()
            && (id.is_some()
                || destination.as_deref() != Some(folder)
                || names.iter().any(|name| name != "payload.bin"))
        {
            return Err(unavailable());
        }
        Ok(())
    }

    pub(super) fn begin_enqueue(&self, operation: Option<u32>) -> Result<(), CommandError> {
        if self
            .benchmark_download
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
        {
            return Err(unavailable());
        }
        self.begin_receipt(operation)
    }

    pub(super) fn begin_file(
        &self,
        spec: &super::SftpCopySpec,
        operation: Option<u32>,
    ) -> Result<(), CommandError> {
        if !self.allows_file(spec) {
            return Err(unavailable());
        }
        self.begin_receipt(operation)
    }

    fn allows_file(&self, spec: &super::SftpCopySpec) -> bool {
        let restricted = self
            .benchmark_download
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((session, source, destination)) = restricted.as_ref()
            && (spec.from != Some(*session)
                || spec.to.is_some()
                || &spec.path != source
                || destination.as_ref() != Some(&spec.into)
                || spec.name != "payload.bin"
                || spec.replace.is_some())
        {
            return false;
        }
        true
    }

    fn begin_receipt(&self, operation: Option<u32>) -> Result<(), CommandError> {
        let Some(operation) = operation else {
            return Ok(());
        };
        let mut receipts = self
            .receipts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if operation == 0 || receipts.contains_key(&operation) {
            return Err(invalid("The transfer operation ID has already been used"));
        }
        if receipts.len() >= 256 {
            return Err(CommandError::new(
                ErrorCode::Busy,
                "Too many outstanding transfer receipts",
            ));
        }
        receipts.insert(operation, None);
        Ok(())
    }

    pub(super) fn begin_change(
        &self,
        change: &ChangeSpec,
        operation: Option<u32>,
    ) -> Result<(), CommandError> {
        if operation.is_some()
            && !matches!(
                change,
                ChangeSpec::TransferMkdir { .. } | ChangeSpec::SealDirectory { .. }
            )
        {
            return Err(invalid("This file change has no transfer receipt"));
        }
        self.begin_enqueue(operation)
    }

    fn finish<T>(
        &self,
        operation: Option<u32>,
        result: Result<T, CommandError>,
        success: impl FnOnce(&T) -> TransferReceipt,
    ) -> Result<T, CommandError> {
        if let Some(operation) = operation {
            let mut receipts = self
                .receipts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(held) = receipts.get_mut(&operation) {
                *held = Some(match &result {
                    Ok(value) => success(value),
                    Err(error) => {
                        let mut end = error.message.len().min(1024);
                        while !error.message.is_char_boundary(end) {
                            end -= 1;
                        }
                        TransferReceipt::Failed {
                            error: CommandError {
                                code: error.code,
                                class: error.class,
                                message: error.message[..end].to_owned(),
                            },
                        }
                    }
                });
            }
        }
        result
    }

    pub(super) fn finish_enqueue(
        &self,
        operation: Option<u32>,
        result: Result<u32, CommandError>,
    ) -> Result<u32, CommandError> {
        self.finish(operation, result, |&id| TransferReceipt::File { id })
    }

    pub(super) fn finish_change(
        &self,
        operation: Option<u32>,
        result: Result<Option<DirectoryWork>, CommandError>,
    ) -> Result<Option<DirectoryWork>, CommandError> {
        self.finish(operation, result, |value| match value {
            Some(work) => TransferReceipt::Directory { work: work.clone() },
            None => TransferReceipt::Sealed,
        })
    }

    pub(super) fn receipt(&self, operation: u32, acknowledge: bool) -> Option<TransferReceipt> {
        let mut receipts = self
            .receipts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if acknowledge {
            if receipts.get(&operation).is_some_and(Option::is_some) {
                receipts.remove(&operation);
            }
            return None;
        }
        receipts.get(&operation).cloned().flatten()
    }
}

/// Reads or acknowledges an existing enqueue receipt; this command never starts work.
#[tauri::command]
#[specta::specta]
#[expect(
    clippy::needless_pass_by_value,
    reason = "Tauri injects state into commands"
)]
pub(crate) fn transfer_receipt(
    grants: State<'_, TransferGrants>,
    plan: u32,
    operation: u32,
    acknowledge: bool,
) -> Result<Option<TransferReceipt>, CommandError> {
    // Enqueue IDs start at one. Acknowledging zero confirms delivery of the first
    // approval without submitting a command or asking the user a second time.
    let plan = grants.plan(plan)?;
    Ok(plan.receipt(operation, acknowledge))
}

fn unavailable() -> CommandError {
    CommandError::new(
        ErrorCode::InvalidArgument,
        "Choose this transfer location in the native dialog",
    )
}

fn local_path(path: &str) -> Result<PathBuf, CommandError> {
    let path = Path::new(checked(path)?);
    if !path.is_absolute() {
        return Err(unavailable());
    }
    #[cfg(windows)]
    {
        let path = super::local::windows_transfer_root(path.to_str().ok_or_else(unavailable)?)?;
        Ok(PathBuf::from(path.as_str()))
    }
    #[cfg(not(windows))]
    {
        Ok(path.components().collect())
    }
}

fn remote_path(path: &str) -> Result<&str, CommandError> {
    let path = checked(path)?;
    if !path.starts_with('/') || path.split('/').any(|part| part == ".") {
        return Err(unavailable());
    }
    Ok(path)
}

fn under(path: &str, root: &str) -> bool {
    path == root
        || (root == "/" && path.starts_with('/'))
        || path
            .strip_prefix(root)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn native_selection(path: &str, access: TransferAccess) -> Result<Selection, CommandError> {
    let name = local_path(path)?;
    let metadata = name.symlink_metadata().map_err(invalid)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        if metadata.file_attributes() & 0x400 != 0 {
            return Err(unavailable());
        }
    }
    let selected = if metadata.is_dir() && !metadata.file_type().is_symlink() {
        Local::Directory(TransferDirectory::open(&name).map_err(invalid)?)
    } else if metadata.is_file() && access == TransferAccess::Read {
        let parent =
            TransferDirectory::open(name.parent().ok_or_else(unavailable)?).map_err(invalid)?;
        let pinned = parent
            .io_path()
            .map_err(invalid)?
            .join(name.file_name().ok_or_else(unavailable)?);
        let (file, identity) = tauminus_pty::open_pinned_file(&pinned).map_err(invalid)?;
        Local::File {
            parent,
            handle: Arc::new(file),
            identity,
        }
    } else {
        return Err(unavailable());
    };
    Ok(Selection::Local {
        name,
        access,
        selected,
    })
}

impl TransferGrants {
    pub(super) fn observe_benchmark_at(
        &self,
        id: u32,
        login: &tauminus_app::Login,
        home: &str,
        generation: u64,
        live: Arc<std::sync::atomic::AtomicBool>,
    ) {
        let plans = self
            .plans
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if plans.generation == generation {
            #[cfg(feature = "bench-mixed-profile")]
            self.benchmark.observe_live(id, login, home, live);
            #[cfg(not(feature = "bench-mixed-profile"))]
            let _ = (id, login, home, live);
        }
    }

    #[cfg(all(test, not(feature = "bench-mixed-profile")))]
    pub(super) fn observe_benchmark(&self, id: u32, login: &tauminus_app::Login, home: &str) {
        #[cfg(feature = "bench-mixed-profile")]
        self.benchmark.observe(id, login, home);
        #[cfg(not(feature = "bench-mixed-profile"))]
        let _ = (self, id, login, home);
    }

    fn benchmark_approved(
        &self,
        id: Option<u32>,
        access: TransferAccess,
        paths: &[String],
    ) -> bool {
        #[cfg(feature = "bench-mixed-profile")]
        {
            self.benchmark.approves(id, access, paths)
        }
        #[cfg(not(feature = "bench-mixed-profile"))]
        {
            let _ = (self, id, access, paths);
            false
        }
    }

    #[cfg(feature = "bench-mixed-profile")]
    fn live_benchmark_session(&self, files: &Files) -> Option<u32> {
        let session = self.benchmark.session()?;
        if files.sftp(session.into()).is_err() {
            self.benchmark.clear(Some(session));
            return None;
        }
        Some(session)
    }

    fn generation(&self) -> u64 {
        self.plans
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .generation
    }

    pub(super) fn plan(&self, id: u32) -> Result<Arc<TransferPlan>, CommandError> {
        let mut plans = self
            .plans
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let plan = plans
            .live
            .get(&id)
            .cloned()
            .ok_or_else(|| invalid("This transfer selection has ended"))?;
        // An existing caller using the returned ID acknowledges delivery as well.
        plans.unclaimed.remove(&id);
        Ok(plan)
    }

    pub(crate) fn page_reloaded(&self) {
        let mut plans = self
            .plans
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        plans.generation = plans.generation.wrapping_add(1);
        #[cfg(feature = "bench-mixed-profile")]
        self.benchmark.clear(None);
        let retired = std::mem::take(&mut plans.live);
        plans.picked.clear();
        plans.unclaimed.clear();
        plans.held = 0;
        drop(plans);
        for plan in retired.into_values() {
            plan.retire();
        }
    }

    fn retain_selection(
        &self,
        generation: u64,
        plan: Option<u32>,
        retained: Vec<Arc<Selection>>,
        new: Vec<Selection>,
    ) -> Result<u32, CommandError> {
        self.retain_scoped_selection(generation, plan, retained, new, None, false)
    }

    fn retain_scoped_selection(
        &self,
        generation: u64,
        plan: Option<u32>,
        retained: Vec<Arc<Selection>>,
        new: Vec<Selection>,
        benchmark: Option<(Option<u32>, String)>,
        confirmed: bool,
    ) -> Result<u32, CommandError> {
        if let Some((Some(session), path)) = &benchmark
            && !matches!(new.as_slice(), [Selection::Remote { session: selected, name, access: TransferAccess::Read, directory: false }] if selected == session && name == path)
        {
            return Err(unavailable());
        }
        let mut plans = self
            .plans
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if plans.generation != generation {
            return Err(invalid("The transfer window changed"));
        }
        let (id, target) = if let Some(id) = plan {
            (
                id,
                plans
                    .live
                    .get(&id)
                    .cloned()
                    .ok_or_else(|| invalid("This transfer selection has ended"))?,
            )
        } else {
            if plans.live.len() >= 64 {
                return Err(CommandError::new(
                    ErrorCode::LimitReached,
                    "Too many active transfer selections",
                ));
            }
            (
                plans
                    .next
                    .checked_add(1)
                    .ok_or_else(|| invalid("Transfer selection IDs exhausted"))?,
                Arc::new(TransferPlan::default()),
            )
        };

        let mut held = target
            .selections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if confirmed
            && (retained.len() != held.len()
                || held
                    .iter()
                    .any(|one| !retained.iter().any(|known| Arc::ptr_eq(one, known))))
        {
            return Err(unavailable());
        }
        let mut additions = Vec::<Arc<Selection>>::new();
        for selected in retained {
            if !held
                .iter()
                .chain(&additions)
                .any(|old| Arc::ptr_eq(old, &selected))
            {
                additions.push(selected);
            }
        }
        for selected in new {
            if held
                .iter()
                .chain(&additions)
                .any(|old| old.same_location(&selected))
            {
                return Err(invalid(
                    "The transfer selection contains a duplicate location",
                ));
            }
            additions.push(Arc::new(selected));
        }
        if plans.held + additions.len() > MAX_SELECTIONS {
            return Err(CommandError::new(
                ErrorCode::LimitReached,
                "Finish the active transfer selection or select a folder",
            ));
        }
        // Validation is complete. Consume picker entries and install the entire batch together.
        target.bind_benchmark(plan.is_none(), benchmark, additions.is_empty(), confirmed)?;
        plans
            .picked
            .retain(|picked| !additions.iter().any(|entry| Arc::ptr_eq(entry, picked)));
        plans.held += additions.len();
        held.extend(additions);
        drop(held);
        if plan.is_none() {
            plans.next = id;
            plans.live.insert(id, target);
            let (claim, claimed) = tokio::sync::oneshot::channel();
            plans.unclaimed.insert(id, claim);
            let registry = Arc::downgrade(&self.plans);
            let deadline = tokio::time::Instant::now() + self.acknowledgement_timeout;
            tauri::async_runtime::spawn(async move {
                if tokio::time::timeout_at(deadline, claimed).await.is_err()
                    && let Some(registry) = registry.upgrade()
                {
                    Self::expire_unclaimed(&registry, id);
                }
            });
        }
        Ok(id)
    }

    pub(super) fn release_plan(&self, plan: Option<u32>) -> Result<u32, CommandError> {
        let id = plan.ok_or_else(|| invalid("Missing transfer selection"))?;
        let mut plans = self
            .plans
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // IDs are issued once per process. A lost release reply can be retried
        // even after a reload has retired the original selection.
        if id == 0 || id > plans.next {
            return Err(invalid("Unknown transfer selection"));
        }
        plans.unclaimed.remove(&id);
        let released = Self::take_plan(&mut plans, id);
        drop(plans);
        if let Some(released) = released {
            released.retire();
        }
        Ok(id)
    }

    fn take_plan(plans: &mut Plans, id: u32) -> Option<Arc<TransferPlan>> {
        let released = plans.live.remove(&id)?;
        plans.held -= released
            .selections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len();
        Some(released)
    }

    fn expire_unclaimed(registry: &Mutex<Plans>, id: u32) {
        let mut plans = registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if plans.unclaimed.remove(&id).is_some() {
            let released = Self::take_plan(&mut plans, id);
            drop(plans);
            if let Some(released) = released {
                released.retire();
            }
        }
    }

    pub(super) fn close(&self, session: u32) {
        #[cfg(feature = "bench-mixed-profile")]
        self.benchmark.clear(Some(session));
        let mut plans = self
            .plans
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut removed = 0;
        for plan in plans.live.values() {
            let mut selections = plan
                .selections
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let before = selections.len();
            selections.retain(|entry| !matches!(entry.as_ref(), Selection::Remote {session: id, ..} if *id == session));
            removed += before - selections.len();
        }
        plans.held -= removed;
    }

    #[cfg(test)]
    pub(crate) fn selected_plan(&self, source: &Path, into: &Path) -> u32 {
        let source = source.to_str().unwrap();
        self.picked(source).unwrap();
        let selected = self.picked_source(&local_path(source).unwrap()).unwrap();
        self.retain_selection(
            self.generation(),
            None,
            vec![selected],
            vec![native_selection(into.to_str().unwrap(), TransferAccess::Write).unwrap()],
        )
        .unwrap()
    }

    /// A plan that may read `source`, picked natively, and write into the
    /// remote folder `into` of SFTP session `session`, as approved there.
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn upload_plan(&self, source: &Path, session: u32, into: &Path) -> u32 {
        let source = source.to_str().unwrap();
        self.picked(source).unwrap();
        let selected = self.picked_source(&local_path(source).unwrap()).unwrap();
        self.retain_selection(
            self.generation(),
            None,
            vec![selected],
            vec![Selection::Remote {
                session,
                name: into.to_str().unwrap().to_owned(),
                access: TransferAccess::Write,
                directory: true,
            }],
        )
        .unwrap()
    }

    pub(crate) fn picker_generation(&self) -> u64 {
        self.generation()
    }

    pub(crate) fn picked_at(&self, path: &str, generation: u64) -> Result<(), CommandError> {
        let selection = native_selection(path, TransferAccess::Read)?;
        let mut plans = self
            .plans
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if plans.generation != generation {
            return Err(invalid("The transfer window changed"));
        }
        plans
            .picked
            .retain(|entry| !entry.same_location(&selection));
        if plans.picked.len() == MAX_SELECTIONS {
            plans.picked.remove(0);
        }
        plans.picked.push(Arc::new(selection));
        Ok(())
    }

    fn picked_source(&self, path: &Path) -> Option<Arc<Selection>> {
        let selected = matching_local(
            &self
                .plans
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .picked,
            path,
            TransferAccess::Read,
        )?;
        current_local(selected).ok()
    }

    pub(super) fn picked(&self, path: &str) -> Result<(), CommandError> {
        self.picked_at(path, self.generation())
    }

    pub(crate) fn dropped(&self, path: &str) -> bool {
        self.picked(path).is_ok()
    }
}

fn matching_local(
    known: &[Arc<Selection>],
    path: &Path,
    access: TransferAccess,
) -> Option<Arc<Selection>> {
    known
        .iter()
        .filter_map(|selection| {
            let Selection::Local {
                name,
                access: granted,
                selected,
            } = selection.as_ref()
            else {
                return None;
            };
            (*granted == access
                && (name == path
                    || (matches!(selected, Local::Directory(_)) && path.starts_with(name))))
            .then_some((name.components().count(), selection))
        })
        .max_by_key(|(depth, _)| *depth)
        .map(|(_, selection)| Arc::clone(selection))
}

fn current_local(selected: Arc<Selection>) -> Result<Arc<Selection>, CommandError> {
    let Selection::Local {
        name,
        selected: local,
        ..
    } = selected.as_ref()
    else {
        return Err(unavailable());
    };
    let current = match local {
        Local::Directory(folder) => folder.still_named(name),
        Local::File {
            parent, identity, ..
        } => {
            name.parent().is_some_and(|path| parent.still_named(path))
                && tauminus_pty::open_pinned_file(
                    &parent
                        .io_path()
                        .map_err(invalid)?
                        .join(name.file_name().ok_or_else(unavailable)?),
                )
                .is_ok_and(|(_, current)| current == *identity)
        }
    };
    if !current {
        return Err(unavailable());
    }
    Ok(selected)
}

impl TransferPlan {
    fn local_grant(
        &self,
        path: &Path,
        access: TransferAccess,
    ) -> Result<Arc<Selection>, CommandError> {
        let selection = matching_local(
            &self
                .selections
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            path,
            access,
        )
        .ok_or_else(unavailable)?;
        current_local(selection)
    }

    fn find_local(
        &self,
        path: &Path,
        access: TransferAccess,
    ) -> Result<(PathBuf, Local), CommandError> {
        match self.local_grant(path, access)?.as_ref() {
            Selection::Local { name, selected, .. } => Ok((name.clone(), selected.clone())),
            Selection::Remote { .. } => Err(unavailable()),
        }
    }

    pub(super) fn directory_work(
        &self,
        files: &Arc<Files>,
        row: u64,
        work_path: String,
        local: Option<&Arc<TransferDirectory>>,
    ) -> Result<DirectoryWork, CommandError> {
        // Only store paths the planner can use on its next bounded request.
        let id = checked(&work_path).and_then(|_| u32::try_from(row).map_err(invalid));
        let id = match id {
            Ok(id) => id,
            Err(error) => {
                files.cancel(row);
                return Err(error);
            }
        };
        let mut stages = self
            .stages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if stages.retired {
            // Preparation may finish after the document gave up its plan.
            drop(stages);
            files.cancel(row);
            return Err(unavailable());
        }
        if stages.rows.len() >= tauminus_app::MAX_QUEUED {
            stages.rows.retain(|&id, _| files.unsealed_directory(id));
        }
        stages.files = Arc::downgrade(files);
        stages.rows.insert(row, local.map(Arc::downgrade));
        Ok(DirectoryWork { id, work_path })
    }

    fn retire(&self) {
        let mut stages = self
            .stages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        stages.retired = true;
        let files = stages.files.upgrade();
        let rows = std::mem::take(&mut stages.rows);
        drop(stages);
        if let Some(files) = files
            && !rows.is_empty()
        {
            let abandoned =
                files.retire_directory_admissions(&rows.into_keys().collect::<Vec<_>>());
            // Reload runs on the GUI thread. Only cleanup needs the application runtime.
            tauri::async_runtime::spawn(async move {
                files.cancel_many(&abandoned);
            });
        }
    }

    pub(super) fn seal(&self, files: &Files, row: u32) -> Result<(), CommandError> {
        let row = u64::from(row);
        let mut stages = self
            .stages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !stages.rows.contains_key(&row) {
            return Err(unavailable());
        }
        files.seal_staged_directory(row)?;
        stages.rows.remove(&row);
        Ok(())
    }

    fn destination_stage(
        &self,
        files: &Files,
        session: u64,
        path: &str,
    ) -> Result<Option<DestinationStage>, CommandError> {
        let stages = self
            .stages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if stages.retired {
            return Err(unavailable());
        }
        let Some((row, work)) = files.transfer_stage(session, path) else {
            return Ok(None);
        };
        let local = stages
            .rows
            .get(&row)
            .ok_or_else(unavailable)?
            .as_ref()
            .and_then(std::sync::Weak::upgrade);
        Ok(Some(DestinationStage { row, work, local }))
    }

    pub(super) fn folder(
        &self,
        files: &Files,
        path: &str,
    ) -> Result<(TransferLocalPath, TransferDirectory, Option<u64>), CommandError> {
        let name = local_path(path)?;
        let (directory, name, row) = if let Some(stage) = self.destination_stage(files, 0, path)? {
            let root = stage.local.ok_or_else(unavailable)?;
            let relative = name
                .strip_prefix(local_path(&stage.work)?)
                .map_err(invalid)?;
            // The queue retains the native spelling, including a Win32 verbatim prefix.
            (
                root.descend(relative).map_err(invalid)?,
                Path::new(&stage.work).join(relative),
                Some(stage.row),
            )
        } else {
            let (root, Local::Directory(selected)) =
                self.find_local(&name, TransferAccess::Write)?
            else {
                return Err(unavailable());
            };
            (
                selected
                    .descend(name.strip_prefix(root).map_err(invalid)?)
                    .map_err(invalid)?,
                name,
                None,
            )
        };
        let io = directory.io_path().map_err(invalid)?;
        Ok((
            TransferLocalPath::held(name, io, Arc::new(directory.clone()), None),
            directory,
            row,
        ))
    }

    pub(super) fn source(
        &self,
        path: &str,
    ) -> Result<(TransferLocalPath, Arc<dyn ProjectFs>), CommandError> {
        let name = local_path(path)?;
        let (root, selected) = self.find_local(&name, TransferAccess::Read)?;
        let parent_path = name.parent().ok_or_else(unavailable)?;
        let leaf = name.file_name().ok_or_else(unavailable)?;
        let (parent, handle, identity) = match selected {
            Local::Directory(directory) => {
                let parent = directory
                    .descend(parent_path.strip_prefix(root).map_err(invalid)?)
                    .map_err(invalid)?;
                let (file, id) =
                    tauminus_pty::open_pinned_file(&parent.io_path().map_err(invalid)?.join(leaf))
                        .map_err(invalid)?;
                (parent, Arc::new(file), id)
            }
            Local::File {
                parent,
                handle,
                identity,
            } => (parent, handle, identity),
        };
        let io = parent.io_path().map_err(invalid)?.join(leaf);
        let (opened, current) = tauminus_pty::open_pinned_file(&io).map_err(invalid)?;
        if identity != current {
            return Err(unavailable());
        }
        // The independently opened handle has its own cursor for concurrent local copies.
        let reader = parent.project_file(name.clone(), opened);
        let lease = Arc::new((parent, handle));
        Ok((
            TransferLocalPath::held(name, io, lease, Some(identity)),
            reader,
        ))
    }

    fn remote_grant(
        &self,
        session: u32,
        path: &str,
        access: TransferAccess,
    ) -> Option<Arc<Selection>> {
        let known = self
            .selections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        known.iter().find(|entry| matches!(entry.as_ref(), Selection::Remote { session: id, name, access: granted, directory }
            if *id == session && *granted == access && (name == path || (*directory && under(path, name))))).cloned()
    }

    pub(super) async fn remote(
        &self,
        files: &Files,
        session: u32,
        path: &str,
        access: TransferAccess,
    ) -> Result<Option<u64>, CommandError> {
        let path = remote_path(path)?;
        let stage = self
            .destination_stage(files, session.into(), path)?
            .map(|stage| stage.row);
        if stage.is_some() {
            if access != TransferAccess::Write {
                return Err(unavailable());
            }
        } else if self.remote_grant(session, path, access).is_none() {
            return Err(unavailable());
        }
        let sftp = files.sftp(session.into())?;
        if sftp.canonicalize(path).await.map_err(sftp_failed)? != path {
            return Err(unavailable());
        }
        Ok(stage)
    }
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn transfer_authorize<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    files: State<'_, Arc<Files>>,
    id: Option<u32>,
    paths: Vec<String>,
    access: TransferAccess,
    plan: Option<u32>,
) -> Result<u32, CommandError> {
    let grants = app.state::<TransferGrants>();
    if paths.is_empty() {
        if id.is_some() {
            return Err(invalid("Release the transfer selection without a host"));
        }
        return grants.release_plan(plan);
    }
    if let Some(id) = id {
        files.sftp(id.into())?;
    }
    if paths.len() > MAX_PROMPT_PATHS {
        return Err(invalid("Select one to sixteen transfer locations"));
    }
    let generation = grants.generation();
    let active = plan.map(|id| grants.plan(id)).transpose()?;
    let _prompt = grants
        .prompt
        .try_lock()
        .map_err(|_| invalid("Finish the open transfer approval first"))?;
    let mut pending = Vec::new();
    let mut retained = Vec::new();
    for path in paths {
        checked(&path)?;
        if path.chars().any(|c| c.is_control() || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')) {
            return Err(invalid("The transfer location contains a control character"));
        }
        let known = if let Some(session) = id {
            let path = remote_path(&path)?;
            active
                .as_ref()
                .and_then(|plan| plan.remote_grant(session, path, access))
        } else {
            let path = local_path(&path)?;
            active
                .as_ref()
                .and_then(|plan| plan.local_grant(&path, access).ok())
                .or_else(|| {
                    if access == TransferAccess::Read {
                        grants.picked_source(&path)
                    } else {
                        None
                    }
                })
        };
        if let Some(known) = known {
            retained.push(known);
        } else {
            pending.push(path);
        }
    }
    if pending.is_empty() {
        return grants.retain_selection(generation, plan, retained, Vec::new());
    }
    let benchmark_approved =
        benchmark_authorized(&grants, &files, id, access, &pending, active.as_deref()).await?;
    let mut confirmed = false;
    if !benchmark_approved {
        if let Some(selected) = active.as_ref().and_then(|plan| plan.benchmark_selections()) {
            confirm_selections(app.clone(), &files, &selected).await?;
            retained = selected;
            confirmed = true;
        }
        confirm_transfer(app.clone(), &files, id, access, &pending).await?;
    }
    if let Some(id) = id {
        files.sftp(id.into())?;
    }
    let mut selected_locations = Vec::new();
    let benchmark_path = benchmark_approved.then(|| pending[0].clone());
    for path in pending {
        let selected = approved_selection(&files, id, &path, access).await?;
        if benchmark_approved
            && matches!(
                &selected,
                Selection::Remote {
                    directory: true,
                    ..
                }
            )
        {
            return Err(unavailable());
        }
        selected_locations.push(selected);
    }
    #[cfg(feature = "bench-mixed-profile")]
    if benchmark_approved && grants.live_benchmark_session(&files).is_none() {
        return Err(unavailable());
    }
    grants.retain_scoped_selection(
        generation,
        plan,
        retained,
        selected_locations,
        benchmark_path.map(|path| (id, path)),
        confirmed,
    )
}

pub(super) async fn file_plan<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    registry: &TransferGrants,
    files: &Files,
    id: u32,
    spec: &super::SftpCopySpec,
) -> Result<Arc<TransferPlan>, CommandError> {
    let generation = registry.generation();
    let plan = registry.plan(id)?;
    if !plan.allows_file(spec)
        && let Some(selected) = plan.benchmark_selections()
    {
        let _prompt = registry
            .prompt
            .try_lock()
            .map_err(|_| invalid("Finish the open transfer approval first"))?;
        confirm_selections(app, files, &selected).await?;
        registry.retain_scoped_selection(generation, Some(id), selected, Vec::new(), None, true)?;
    }
    Ok(plan)
}

async fn confirm_selections<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    files: &Files,
    selected: &[Arc<Selection>],
) -> Result<(), CommandError> {
    for selected in selected {
        let (id, path, access) = match &**selected {
            Selection::Remote {
                session,
                name,
                access,
                ..
            } => (Some(*session), name.clone(), *access),
            Selection::Local { name, access, .. } => (
                None,
                name.to_str().ok_or_else(unavailable)?.to_owned(),
                *access,
            ),
        };
        confirm_transfer(app.clone(), files, id, access, &[path]).await?;
    }
    Ok(())
}

async fn benchmark_authorized(
    grants: &TransferGrants,
    files: &Files,
    id: Option<u32>,
    access: TransferAccess,
    pending: &[String],
    active: Option<&TransferPlan>,
) -> Result<bool, CommandError> {
    if !grants.benchmark_approved(id, access, pending) {
        return Ok(false);
    }
    if id.is_none()
        && !active.is_some_and(|plan| {
            plan.benchmark_download
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some()
        })
    {
        return Ok(false);
    }
    #[cfg(feature = "bench-mixed-profile")]
    if !grants.live_benchmark_session(files).is_some_and(|session| {
        active.is_none_or(|plan| {
            plan.benchmark_download
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                .is_some_and(|(source, _, _)| *source == session)
        })
    }) {
        return Ok(false);
    }
    if let Some(session) = id {
        return Ok(matches!(
            approved_selection(files, Some(session), &pending[0], access).await?,
            Selection::Remote {
                directory: false,
                ..
            }
        ));
    }
    Ok(true)
}

/// How the question names a host: as the user did, and always with its
/// address. The label is quoted like the paths, so one that looks like an
/// address or an answer stays a name. A host deleted meanwhile has only the
/// address.
fn named_endpoint(label: Option<&str>, address: &str) -> String {
    match label.filter(|label| !label.is_empty()) {
        Some(label) => format!("{label:?} ({address})"),
        None => address.to_owned(),
    }
}

async fn confirm_transfer<R: tauri::Runtime>(
    dialog: tauri::AppHandle<R>,
    files: &Files,
    id: Option<u32>,
    access: TransferAccess,
    paths: &[String],
) -> Result<(), CommandError> {
    // Display inert text first. Opening an unapproved path could itself
    // contact a network filesystem such as a Windows UNC share.
    let names: Vec<_> = paths.iter().map(|path| format!("{path:?}")).collect();
    let endpoint = match id {
        Some(id) => {
            let (host, address) = files.transfer_endpoint(id.into())?;
            let hosts = dialog.try_state::<crate::hosts::Hosts>();
            let label = hosts
                .and_then(|hosts| hosts.book().ok().and_then(|book| book.label(&host)))
                .map(|label| sanitize_display_name(label.as_str()));
            named_endpoint(label.as_deref(), &address)
        }
        None => "This computer".into(),
    };
    let action = match access {
        TransferAccess::Read => "read the selected files and folder contents",
        TransferAccess::Write => "create, change or delete files in the selected folders",
    };
    let message = format!(
        "Allow Tauminus to {action} on {endpoint}?\n\nAccess to the locations below lasts until Tauminus releases this selection, the main window reloads, or the app quits. Hiding the window in the tray keeps this access active.\n\n{}",
        names.join("\n")
    );

    let approved = if let Some(consent) = dialog.try_state::<TransferConsent>() {
        consent.0.approve(message).await
    } else {
        tauri::async_runtime::spawn_blocking(move || {
            use tauri_plugin_dialog::{DialogExt, MessageDialogButtons};
            dialog
                .dialog()
                .message(message)
                .title("Allow transfer access")
                .buttons(MessageDialogButtons::OkCancelCustom(
                    "Allow".into(),
                    "Cancel".into(),
                ))
                .blocking_show()
        })
        .await
        .map_err(invalid)?
    };
    if !approved {
        return Err(CommandError::new(
            ErrorCode::Cancelled,
            "Transfer access cancelled",
        ));
    }
    Ok(())
}

/// Asks before a new transfer selection is retained.
pub(crate) trait ApproveTransfer: Send + Sync + 'static {
    fn approve(&self, question: String) -> BoxFuture<'_, bool>;
}

pub(crate) struct TransferConsent(pub(crate) Arc<dyn ApproveTransfer>);

async fn approved_selection(
    files: &Files,
    id: Option<u32>,
    path: &str,
    access: TransferAccess,
) -> Result<Selection, CommandError> {
    if let Some(session) = id {
        let sftp = files.sftp(session.into())?;
        let canonical = sftp.canonicalize(path).await.map_err(sftp_failed)?;
        if canonical != path {
            return Err(unavailable());
        }
        let kind = sftp
            .snapshot_metadata(path)
            .await
            .map_err(sftp_failed)?
            .ok_or_else(unavailable)?
            .kind;
        let directory = kind == EntryKind::Dir;
        if !directory && (kind != EntryKind::File || access == TransferAccess::Write) {
            return Err(unavailable());
        }
        Ok(Selection::Remote {
            session,
            name: canonical,
            access,
            directory,
        })
    } else {
        let selected = native_selection(path, access)?;
        let Selection::Local {
            name,
            selected: local,
            ..
        } = &selected
        else {
            return Err(unavailable());
        };
        let canonical = match local {
            Local::Directory(dir) => dir.canonical().to_owned(),
            Local::File { parent, .. } => parent
                .canonical()
                .join(name.file_name().ok_or_else(unavailable)?),
        };
        if local_path(canonical.to_str().ok_or_else(unavailable)?)? != *name {
            return Err(invalid(
                "The selected path resolves to a different location. Choose its canonical path or use the native picker.",
            ));
        }
        Ok(selected)
    }
}

#[cfg(test)]
fn fixture_login(host: &str, address: &str) -> tauminus_app::Login {
    use tauminus_domain::{AuthOptions, Endpoint, HostName, Route, SshTarget, UserName};
    let endpoint = Endpoint::new(
        UserName::parse("bench").unwrap(),
        HostName::parse(address).unwrap(),
        2222,
    )
    .unwrap();
    tauminus_app::Login::new(
        tauminus_domain::HostId::parse(host).unwrap(),
        SshTarget::new(endpoint, vec![], Route::Direct, AuthOptions::default()).unwrap(),
        None,
        Arc::default(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_directory_at_the_benchmark_payload_path_cannot_get_a_file_grant() {
        let grants = TransferGrants::default();
        let path = "/fixture/source/payload.bin";
        assert!(
            grants
                .retain_scoped_selection(
                    grants.generation(),
                    None,
                    Vec::new(),
                    vec![Selection::Remote {
                        session: 7,
                        name: path.into(),
                        access: TransferAccess::Read,
                        directory: true,
                    }],
                    Some((Some(7), path.into())),
                    false
                )
                .is_err()
        );
        assert!(grants.plans.lock().unwrap().live.is_empty());
    }

    #[test]
    fn benchmark_plans_only_allow_the_bound_download() {
        let plan = TransferPlan::default();
        *plan.benchmark_download.lock().unwrap() = Some((
            7,
            "/fixture/source/payload.bin".into(),
            Some("received".into()),
        ));
        assert!(plan.begin_enqueue(None).is_err());
        assert!(plan.queue_choice("payload.bin", None).is_none());
        assert!(
            plan.check_existing(None, "received", &["payload.bin".into()])
                .is_ok()
        );
        assert!(
            plan.check_existing(None, "received", &["secret".into()])
                .is_err()
        );
        assert!(
            plan.check_existing(Some(7), "received", &["payload.bin".into()])
                .is_err()
        );
        assert!(
            plan.check_existing(None, "elsewhere", &["payload.bin".into()])
                .is_err()
        );
        let mut spec = super::super::SftpCopySpec {
            from: Some(7),
            path: "/fixture/source/payload.bin".into(),
            to: None,
            into: "received".into(),
            name: "payload.bin".into(),
            replace: None,
        };
        assert!(plan.begin_file(&spec, None).is_ok());
        spec.name = "other".into();
        assert!(plan.begin_file(&spec, None).is_err());
        spec.name = "payload.bin".into();
        spec.from = Some(8);
        assert!(plan.begin_file(&spec, None).is_err());
        spec.from = Some(7);
        spec.path.push_str("/child");
        assert!(plan.begin_file(&spec, None).is_err());
    }

    #[tokio::test]
    async fn explicit_consent_can_upgrade_the_entire_unchanged_benchmark_selection() {
        let grants = TransferGrants::default();
        let source = "/fixture/source/payload.bin";
        let id = grants
            .retain_scoped_selection(
                grants.generation(),
                None,
                Vec::new(),
                vec![Selection::Remote {
                    session: 7,
                    name: source.into(),
                    access: TransferAccess::Read,
                    directory: false,
                }],
                Some((Some(7), source.into())),
                false,
            )
            .unwrap();
        let plan = grants.plan(id).unwrap();
        let selected = plan.benchmark_selections().unwrap();
        assert!(
            grants
                .retain_scoped_selection(
                    grants.generation(),
                    Some(id),
                    selected.clone(),
                    vec![Selection::Remote {
                        session: 8,
                        name: "/other".into(),
                        access: TransferAccess::Write,
                        directory: true,
                    }],
                    None,
                    false
                )
                .is_err()
        );
        assert!(
            grants
                .retain_scoped_selection(
                    grants.generation(),
                    Some(id),
                    Vec::new(),
                    Vec::new(),
                    None,
                    true
                )
                .is_err()
        );
        assert!(plan.queue_choice("renamed.bin", None).is_none());
        grants
            .retain_scoped_selection(
                grants.generation(),
                Some(id),
                selected,
                vec![Selection::Remote {
                    session: 8,
                    name: "/other".into(),
                    access: TransferAccess::Write,
                    directory: true,
                }],
                None,
                true,
            )
            .unwrap();
        assert!(plan.benchmark_selections().is_none());
        assert!(plan.queue_choice("renamed.bin", None).is_some());
        assert!(
            plan.begin_file(
                &super::super::SftpCopySpec {
                    from: Some(7),
                    path: source.into(),
                    to: Some(8),
                    into: "/other".into(),
                    name: "renamed.bin".into(),
                    replace: None,
                },
                None
            )
            .is_ok()
        );
    }

    #[test]
    fn changing_a_restricted_copy_requires_consent_for_every_implicit_selection() {
        struct Decide {
            allow: bool,
            questions: Mutex<Vec<String>>,
        }
        impl ApproveTransfer for Decide {
            fn approve(&self, question: String) -> BoxFuture<'_, bool> {
                self.questions.lock().unwrap().push(question);
                Box::pin(async { self.allow })
            }
        }
        for allow in [false, true] {
            let consent = Arc::new(Decide {
                allow,
                questions: Mutex::default(),
            });
            let (app, _scratch) = crate::ipc_tests::app_with_builder(
                if allow {
                    "consented-copy-upgrade"
                } else {
                    "refused-copy-upgrade"
                },
                |_| {},
                tauri::test::mock_builder().manage(TransferConsent(consent.clone())),
            );
            let home = app.state::<super::super::Home>().0.clone().unwrap();
            let source = home.join("payload.bin");
            let destination = home.join("received");
            std::fs::write(&source, b"fixture").unwrap();
            std::fs::create_dir_all(&destination).unwrap();
            let registry = app.state::<TransferGrants>();
            let id = tauri::async_runtime::block_on(async {
                registry.selected_plan(&source, &destination)
            });
            let plan = registry.plan(id).unwrap();
            // Exercise the upgrade boundary with real pinned local selections;
            // registration of the remote fixture is covered separately.
            *plan.benchmark_download.lock().unwrap() = Some((
                7,
                "/fixture/source/payload.bin".into(),
                Some(destination.display().to_string()),
            ));
            let result = crate::ipc_tests::call(
                &app,
                "transfer_sftp_file",
                serde_json::json!({
                    "spec": {"from": null, "to": null, "path": source, "into": destination, "name": "renamed.bin", "replace": null},
                    "plan": id, "operation": 1
                }),
            );
            if allow {
                assert!(result.unwrap().is_number());
                assert!(plan.benchmark_selections().is_none());
                tauri::async_runtime::block_on(async {
                    tokio::time::timeout(std::time::Duration::from_secs(5), async {
                        while !destination.join("renamed.bin").exists() {
                            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                        }
                    })
                    .await
                    .unwrap();
                });
                assert_eq!(
                    std::fs::read(destination.join("renamed.bin")).unwrap(),
                    b"fixture"
                );
                assert_eq!(consent.questions.lock().unwrap().len(), 2);
            } else {
                assert_eq!(result.unwrap_err()["code"], "cancelled");
                assert!(plan.benchmark_selections().is_some());
                assert!(!destination.join("renamed.bin").exists());
                assert_eq!(consent.questions.lock().unwrap().len(), 1);
            }
        }
    }

    #[cfg(feature = "bench-mixed-profile")]
    #[test]
    fn an_open_from_the_previous_page_cannot_register_the_fixture() {
        let root = std::env::temp_dir().join("tauminus-mixed-generation-test");
        let grants = TransferGrants {
            benchmark: benchmark::FixtureGrants::for_profile(Some(&root)),
            ..Default::default()
        };
        let generation = grants.generation();
        grants.page_reloaded();
        let login = fixture_login("mixed-sftp", "127.0.0.1");
        let live = Arc::new(std::sync::atomic::AtomicBool::new(true));
        grants.observe_benchmark_at(7, &login, "/fixture", generation, live.clone());
        assert!(grants.benchmark.session().is_none());
        grants.observe_benchmark_at(8, &login, "/fixture", grants.generation(), live.clone());
        assert_eq!(grants.benchmark.session(), Some(8));
        let (app, _scratch) = crate::ipc_tests::app("missing-benchmark-browse-session");
        assert!(
            grants
                .live_benchmark_session(&app.state::<Arc<Files>>())
                .is_none()
        );
        assert!(grants.benchmark.session().is_none());
        grants.observe_benchmark_at(8, &login, "/fixture", grants.generation(), live.clone());
        live.store(false, std::sync::atomic::Ordering::Release);
        assert!(grants.benchmark.session().is_none());
        assert!(!grants.benchmark_approved(
            None,
            TransferAccess::Write,
            &[root.join("home/received").display().to_string()]
        ));
    }

    #[cfg(not(feature = "bench-mixed-profile"))]
    #[tokio::test]
    async fn an_ordinary_build_always_requires_transfer_consent() {
        // Exercise a valid benchmark environment without changing the
        // environment shared by the other tests in this process.
        if std::env::var("TAUMINUS_TEST_ORDINARY_CONSENT")
            .ok()
            .as_deref()
            != Some("child")
        {
            let profile = std::env::temp_dir().join(format!(
                "tauminus-mixed-consent-test-{}",
                std::process::id()
            ));
            let output = tokio::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "files::grants::tests::an_ordinary_build_always_requires_transfer_consent",
                ])
                .env("TAUMINUS_TEST_ORDINARY_CONSENT", "child")
                .env("TAUMINUS_BENCH_PROFILE", profile)
                .output()
                .await
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success() && stdout.contains("test result: ok. 1 passed;"),
                "{stdout}\n{stderr}"
            );
            return;
        }
        let profile = PathBuf::from(std::env::var_os("TAUMINUS_BENCH_PROFILE").unwrap());
        assert!(profile.is_absolute());
        assert!(
            profile
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("tauminus-mixed-")
        );
        let grants = TransferGrants::default();
        let login = fixture_login("mixed-sftp", "127.0.0.1");
        grants.observe_benchmark(7, &login, "/fixture");
        assert!(!grants.benchmark_approved(
            Some(7),
            TransferAccess::Read,
            &["/fixture/source/payload.bin".into()]
        ));
        assert!(!grants.benchmark_approved(
            None,
            TransferAccess::Write,
            &[profile.join("home/received").display().to_string()]
        ));
        tokio::task::spawn_blocking(move || {
            struct Refuse(std::sync::atomic::AtomicUsize);
            impl ApproveTransfer for Refuse {
                fn approve(&self, question: String) -> BoxFuture<'_, bool> {
                    assert!(question.contains("create, change or delete"));
                    self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    Box::pin(async { false })
                }
            }
            let consent = Arc::new(Refuse(std::sync::atomic::AtomicUsize::new(0)));
            let (app, _scratch) = crate::ipc_tests::app_with_builder(
                "ordinary-benchmark-consent",
                |_| {},
                tauri::test::mock_builder().manage(TransferConsent(consent.clone())),
            );
            let error = crate::ipc_tests::call(&app, "transfer_authorize", serde_json::json!({
            "id": null, "paths": [profile.join("home/received")], "access": "write", "plan": null
        })).unwrap_err();
            assert_eq!(error["code"], "cancelled");
            assert_eq!(consent.0.load(std::sync::atomic::Ordering::Relaxed), 1);
            assert!(
                app.state::<TransferGrants>()
                    .plans
                    .lock()
                    .unwrap()
                    .live
                    .is_empty()
            );
        })
        .await
        .unwrap();
    }

    #[test]
    fn the_transfer_question_names_a_host_as_the_user_did() {
        assert_eq!(
            named_endpoint(Some("Build box"), "ops@10.0.0.4:22"),
            "\"Build box\" (ops@10.0.0.4:22)"
        );
        // A label from an imported file may imitate the rest of the question.
        assert_eq!(
            named_endpoint(Some("prod (ops@10.0.0.4:22)?"), "eve@192.0.2.7:22"),
            "\"prod (ops@10.0.0.4:22)?\" (eve@192.0.2.7:22)"
        );
        assert_eq!(
            named_endpoint(Some("a\" (b"), "ops@10.0.0.4:22"),
            "\"a\\\" (b\" (ops@10.0.0.4:22)"
        );
        // Deleted meanwhile, or a label of nothing that can be shown.
        assert_eq!(named_endpoint(None, "ops@10.0.0.4:22"), "ops@10.0.0.4:22");
        assert_eq!(
            named_endpoint(Some(""), "ops@10.0.0.4:22"),
            "ops@10.0.0.4:22"
        );
    }

    #[test]
    fn enqueue_receipts_belong_to_one_plan_and_remain_bounded() {
        let first = TransferPlan::default();
        let other = TransferPlan::default();
        first.begin_enqueue(Some(1)).unwrap();
        assert!(first.begin_enqueue(Some(1)).is_err());
        assert!(first.receipt(1, true).is_none());
        assert_eq!(first.finish_enqueue(Some(1), Ok(42)).unwrap(), 42);
        assert!(matches!(
            first.receipt(1, false),
            Some(TransferReceipt::File { id: 42 })
        ));
        assert!(other.receipt(1, false).is_none());
        for id in 2..=256 {
            first.begin_enqueue(Some(id)).unwrap();
        }
        assert!(first.begin_enqueue(Some(257)).is_err());
        assert!(first.receipt(1, true).is_none());
        assert!(first.receipt(1, false).is_none());
        first.begin_enqueue(Some(257)).unwrap();
        let failure = CommandError::new(ErrorCode::Busy, "fixture refused");
        assert!(first.finish_enqueue(Some(257), Err(failure)).is_err());
        assert!(
            matches!(first.receipt(257, false), Some(TransferReceipt::Failed { error })
            if error.code == ErrorCode::Busy && error.message == "fixture refused")
        );
    }
    fn notes(name: &str, access: TransferAccess) -> Selection {
        Selection::Remote {
            session: 1,
            name: name.into(),
            access,
            directory: true,
        }
    }

    #[test]
    fn simultaneous_plans_only_resolve_their_own_remote_locations_until_release() {
        let grants = TransferGrants::default();
        let add = |path, access| {
            grants
                .retain_selection(
                    grants.generation(),
                    None,
                    Vec::new(),
                    vec![notes(path, access)],
                )
                .unwrap()
        };
        let left = add("/notes", TransferAccess::Read);
        let right = add("/delivery", TransferAccess::Write);
        let resolve = |id, path, access| {
            grants
                .plan(id)
                .ok()
                .and_then(|plan| plan.remote_grant(1, path, access))
        };
        assert!(resolve(left, "/notes/file.txt", TransferAccess::Read).is_some());
        assert!(resolve(left, "/delivery", TransferAccess::Write).is_none());
        assert!(resolve(right, "/notes", TransferAccess::Read).is_none());
        let another = add("/notes", TransferAccess::Read);
        assert_eq!(grants.release_plan(Some(left)).unwrap(), left);
        assert_eq!(grants.release_plan(Some(left)).unwrap(), left);
        assert!(grants.release_plan(Some(u32::MAX)).is_err());
        assert!(resolve(left, "/notes", TransferAccess::Read).is_none());
        assert!(resolve(another, "/notes", TransferAccess::Read).is_some());
        assert!(resolve(right, "/delivery", TransferAccess::Write).is_some());
        grants.close(1);
        assert!(resolve(another, "/notes", TransferAccess::Read).is_none());
        assert!(resolve(right, "/delivery", TransferAccess::Write).is_none());
    }

    #[test]
    fn an_unacknowledged_first_approval_expires_without_a_reload_or_another_prompt() {
        let grants = TransferGrants::default();
        let add = || {
            grants
                .retain_selection(
                    grants.generation(),
                    None,
                    Vec::new(),
                    vec![notes("/notes", TransferAccess::Read)],
                )
                .unwrap()
        };
        let lost: Vec<_> = (0..64).map(|_| add()).collect();
        let old = lost[0];
        let pin = Arc::downgrade(
            &grants.plans.lock().unwrap().live[&old]
                .selections
                .lock()
                .unwrap()[0],
        );
        for id in lost {
            TransferGrants::expire_unclaimed(&grants.plans, id);
        }
        assert!(pin.upgrade().is_none());
        assert!(grants.plan(old).is_err());
        assert_eq!(grants.plans.lock().unwrap().held, 0);
        let claimed = add();
        assert!(grants.plan(claimed).is_ok());
        TransferGrants::expire_unclaimed(&grants.plans, claimed);
        assert!(grants.plan(claimed).is_ok());
        assert!(grants.release_plan(Some(claimed)).is_ok());
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "a plain test thread, not a runtime worker: blocking stalls nothing"
    )]
    fn missing_first_reply_drops_the_picked_file_handle_while_the_window_is_idle() {
        let registry = TransferGrants {
            acknowledgement_timeout: std::time::Duration::from_millis(300),
            ..Default::default()
        };
        let (app, _scratch) = crate::ipc_tests::app_with_builder(
            "unclaimed-transfer-file",
            |_| {},
            tauri::test::mock_builder().manage(registry),
        );
        let grants = app.state::<TransferGrants>();
        let path = app
            .state::<super::super::Home>()
            .0
            .as_ref()
            .unwrap()
            .join("held.txt");
        std::fs::write(&path, "fixture").unwrap();
        grants.picked(path.to_str().unwrap()).unwrap();
        let selected = grants
            .picked_source(&local_path(path.to_str().unwrap()).unwrap())
            .unwrap();
        let pin = Arc::downgrade(&selected);
        drop(selected);
        // A picker already approved this source. Simulate losing the first native reply:
        // no acknowledgement, extension, file operation, or navigation reaches the app.
        let approval = || {
            crate::ipc_tests::call(
                &app,
                "transfer_authorize",
                serde_json::json!({
                    "id": null, "paths": [&path], "access": "read", "plan": null
                }),
            )
            .unwrap()
            .as_u64()
            .unwrap()
        };
        let lost = u32::try_from(approval()).unwrap();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while pin.upgrade().is_some() {
            assert!(
                std::time::Instant::now() < until,
                "unacknowledged source is still pinned"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(grants.plan(lost).is_err());
        assert_eq!(grants.plans.lock().unwrap().held, 0);
        grants.picked(path.to_str().unwrap()).unwrap();
        let fresh = u32::try_from(approval()).unwrap();
        crate::ipc_tests::call(
            &app,
            "transfer_receipt",
            serde_json::json!({
                "plan": fresh, "operation": 0, "acknowledge": true
            }),
        )
        .unwrap();
        TransferGrants::expire_unclaimed(&grants.plans, fresh);
        assert!(grants.plan(fresh).is_ok());
        assert!(grants.release_plan(Some(fresh)).is_ok());
    }

    #[test]
    fn failed_extension_preserves_the_plan_and_installs_no_selections() {
        let grants = TransferGrants::default();
        let generation = grants.generation();
        let plan = grants
            .retain_selection(
                generation,
                None,
                Vec::new(),
                vec![notes("/original", TransferAccess::Read)],
            )
            .unwrap();
        let location = notes("/notes", TransferAccess::Write);
        assert!(
            grants
                .retain_selection(
                    generation,
                    Some(plan),
                    Vec::new(),
                    vec![location.clone(), location.clone()]
                )
                .is_err()
        );
        let active = grants.plan(plan).unwrap();
        assert!(
            active
                .remote_grant(1, "/notes", TransferAccess::Write)
                .is_none()
        );
        let full = (0..MAX_SELECTIONS)
            .map(|i| notes(&format!("/dir-{i}"), TransferAccess::Read))
            .collect();
        assert!(
            grants
                .retain_selection(generation, Some(plan), Vec::new(), full)
                .is_err()
        );
        assert!(
            active
                .remote_grant(1, "/dir-0", TransferAccess::Read)
                .is_none()
        );
        assert!(
            active
                .remote_grant(1, "/original", TransferAccess::Read)
                .is_some()
        );
        grants
            .retain_selection(generation, Some(plan), Vec::new(), vec![location])
            .unwrap();
        assert!(
            active
                .remote_grant(1, "/notes", TransferAccess::Write)
                .is_some()
        );
    }

    #[test]
    fn a_reloaded_window_drops_plans_and_cannot_inherit_a_pending_approval() {
        let grants = TransferGrants::default();
        let generation = grants.generation();
        let selection = notes("/notes", TransferAccess::Read);
        let plan = grants
            .retain_selection(generation, None, Vec::new(), vec![selection.clone()])
            .unwrap();
        grants.page_reloaded();
        assert_eq!(grants.release_plan(Some(plan)).unwrap(), plan);
        assert!(
            grants
                .retain_selection(generation, None, Vec::new(), vec![selection])
                .is_err()
        );
        assert!(grants.plan(plan).is_err());
    }

    #[test]
    fn native_selections_separate_source_destination_and_unselected_siblings() {
        let (app, _scratch) = crate::ipc_tests::app("transfer-native-selection");
        let files = app.state::<Arc<Files>>();
        let grants = app.state::<TransferGrants>();
        let work = app
            .state::<super::super::Home>()
            .0
            .as_ref()
            .unwrap()
            .join("work");
        let to = work.join("delivery");
        let elsewhere = work.join("notes");
        std::fs::create_dir_all(&to).unwrap();
        std::fs::create_dir(&elsewhere).unwrap();
        let first = work.join("first.txt");
        let second = work.join("second.txt");
        std::fs::write(&first, "tea").unwrap();
        std::fs::write(&second, "coffee").unwrap();
        let text = |p: &Path| p.to_str().unwrap().to_owned();
        grants.picked(&text(&first)).unwrap();
        let picked = grants.picked_source(&first).unwrap();
        let folder = native_selection(&text(&to), TransferAccess::Write).unwrap();
        assert!(
            grants
                .retain_selection(
                    grants.generation(),
                    None,
                    vec![picked],
                    vec![folder.clone(), folder]
                )
                .is_err()
        );
        assert!(grants.picked_source(&first).is_some());
        let unrelated = grants
            .retain_selection(
                grants.generation(),
                None,
                Vec::new(),
                vec![notes("/remote", TransferAccess::Read)],
            )
            .unwrap();
        let unrelated = grants.plan(unrelated).unwrap();
        assert!(unrelated.folder(&files, &text(&to)).is_err());
        assert!(unrelated.source(&text(&first)).is_err());
        let picked = grants.picked_source(&first).unwrap();
        let id = grants
            .retain_selection(
                grants.generation(),
                None,
                vec![picked],
                vec![native_selection(&text(&to), TransferAccess::Write).unwrap()],
            )
            .unwrap();
        let plan = grants.plan(id).unwrap();
        assert!(grants.picked_source(&first).is_none());
        let denied = crate::ipc_tests::call(
            &app,
            "transfer_sftp_file",
            serde_json::json!({
                "plan": id, "spec":{"from":null,"path":text(&second),"to":null,"into":text(&to),"name":"copy.txt","replace":null}
            }),
        )
        .unwrap_err();
        assert_eq!(denied["code"], "invalid_argument");
        let unauthorized = text(&elsewhere);
        for (command, mut body) in [
            (
                "transfer_sftp_file",
                serde_json::json!({"spec":{"from":1,"path":"/meeting.txt","to":null,"into":unauthorized,"name":"meeting.txt","replace":null}}),
            ),
            (
                "transfer_sftp_file",
                serde_json::json!({"spec":{"from":null,"path":text(&second),"to":1,"into":"/delivery","name":"copy.txt","replace":null}}),
            ),
            (
                "transfer_sftp_file",
                serde_json::json!({"spec": {"from": null, "path": text(&first), "to": null, "into": unauthorized, "name": "copy.txt", "replace": null}}),
            ),
            (
                "transfer_existing_entries",
                serde_json::json!({"id": null, "folder": unauthorized, "names": ["summary.txt"], "fingerprint": true}),
            ),
            (
                "local_change",
                serde_json::json!({"change": {"kind":"mkdir", "path": text(&elsewhere.join("work"))}}),
            ),
        ] {
            body["plan"] = serde_json::json!(id);
            let denied = crate::ipc_tests::call(&app, command, body).unwrap_err();
            assert_eq!(denied["code"], "invalid_argument", "{command}: {denied}");
        }
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
        assert_eq!(files.transfers(), Vec::<tauminus_app::TransferState>::new());
        let (source, _) = plan.source(&text(&first)).unwrap();
        assert_eq!(std::fs::read(&source).unwrap(), b"tea");
        assert!(plan.source(&text(&second)).is_err());
        assert!(plan.folder(&files, &text(&elsewhere)).is_err());
        let (folder, _, _) = plan.folder(&files, &text(&to)).unwrap();
        std::fs::write(folder.child("report.txt"), "report").unwrap();
        assert_eq!(std::fs::read(to.join("report.txt")).unwrap(), b"report");
        assert!(plan.source(&text(&to.join("report.txt"))).is_err());
    }
}
