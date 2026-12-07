// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Reporting what a guarded host has of the guard helper, and installing it
//! on the user's yes (ADR 0045, "Installing and checking the version", ADR 0043).
//!
//! Two parts:
//!
//! - [`Install`] is the install as a sequence of decisions with no I/O. The
//!   executor in [`HelperInstaller::install`] carries out each [`Step`] and
//!   reports what happened as an [`Event`], so every ordering of results is a
//!   function call, and the model in `tests/model.rs` runs all of them.
//! - [`HelperInstaller`] reads a host (`status`, read-only, safe in the
//!   background) and writes to it (`install`, only for a click).
//!
//! What the install holds to:
//!
//! 1. Nothing is written to the host until the consent record is stored. The
//!    record names the host, the version, the SHA-256 of the bundled helper, the
//!    account, the path and the steps shown. The steps shown are the ones the
//!    install takes, built by [`steps`] from the words and the constants the
//!    executor uses and the actions the file adapter says its staged write
//!    runs: each with its transport (SFTP or SSH exec), its request or command
//!    and path, and the case it runs in. They are in the offer's digest, so a
//!    change to them voids a confirmation.
//! 2. A background caller never writes: [`Install::new`] with
//!    [`Origin::Background`] ends at once.
//! 3. The file goes to `tauminus-guard.partial-<16 random hex>`, mode 0700 and
//!    created exclusively. It is read back and its SHA-256 compared with the
//!    bundled digest. A difference removes it and nothing is published.
//! 4. The verified partial is run once (`<partial> version`) before it is
//!    published: a home folder mounted `noexec` ends the install there, with
//!    nothing left on the host.
//! 5. The helper is published with `hardlink@openssh.com`, one `link(2)`
//!    that the server refuses while anything is at the target, so a file that
//!    arrives at any moment before it is never replaced; then the staged name
//!    is removed. A file is replaced only under the user's install, and only
//!    the file the offer named: a regular file of the account with no group
//!    or other write bit whose identity ([`FileId`]) is in the offer's digest.
//!    Right before, it is looked at again and its check run again under the
//!    install's fence; then whatever is at the target is moved with one
//!    `rename(2)` (`posix-rename@openssh.com`) to a new name in the same
//!    folder, `tauminus-guard.failed-<seconds>-<16 random hex>`, which nobody
//!    else writes, and looked at there: only the named file, failing its check
//!    there too, makes way for the link. Any other file is linked back while
//!    the target is empty, the same file, and its moved-aside name removed; a
//!    file that cannot go back stays at the moved-aside name, and the install
//!    names it ([`InstallOutcome::Aside`]). A file that passes its check now,
//!    another file, or a file where the offer saw none ends the install with
//!    that file kept ([`Rejected::TargetChanged`]). Every folder from the home down is checked with `lstat`
//!    (a link, another owner or a group or other write bit refuses the install),
//!    and is created only when missing. No link is followed.
//! 6. An older version's folder is never touched: a new version is a new folder.
//! 7. The helper is bundled with the app: nothing is downloaded on the host.
//! 8. One look at the host and one install each hold one open, authorized
//!    connection ([`InstallLink`]): every read, write and command goes over it,
//!    never over a connection looked up again by the host's id. Before each
//!    step that reaches the host, the host must still resolve to the login the
//!    offer was for.
//! 9. Before each step that reaches the host, the first write after the
//!    consent record included, the host's guard is read again (the policy and
//!    the name in one read): a revision other than the one the user confirmed
//!    under, or a typed name the guard asks for now and the confirmation did
//!    not carry, ends the install with nothing more written.
//!
//! One deviation from the ADR text: a folder this install creates gets the
//! host's default mode (the filesystem port has no `chmod` for a folder), and is
//! accepted when no group or other write bit is set, the rule `HelperLocator`
//! applies to every folder it trusts. The file itself is 0700.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use sha2::{Digest, Sha256};
use tauminus_domain::agent_journal::{HELPER_FILE, HELPER_FOLDER, HELPER_PROTOCOL};
use tauminus_domain::agent_launch::is_plain_path;
use tauminus_domain::{HostId, HostRef, OsFamily};

use super::Unavailable;
use super::ports::{
    Bundled, ConsentRecord, ExpectedHelper, GuardRecords, HelperSource, InstallLink, InstallLinks,
    RunOutcome, Target, Unsupported, expected, hex,
};
use crate::host_install::InstallGuard;
use crate::ports::{
    BoxFuture, Clock, EntryKind, ExecError, ExecRequest, FsError, FsStat, HelperLocator,
    HostAction, Located, ProjectFs, ProjectStage, QueueFence, Transport, Withheld,
};

/// The mode of the helper file.
const FILE_MODE: u32 = 0o700;
/// The mode of a folder this install makes.
const DIR_MODE: u32 = 0o700;
/// A partial file this old is the leftover of an install that did not end.
const PARTIAL_AGE_SECS: u64 = 3600;
/// Most entries of the version folder looked at by the sweep.
const SWEEP_LOOK: usize = 256;
/// Read-back chunk.
const CHUNK: u64 = 256 << 10;
/// A command on the host: `uname`, `id`, `<path> version`.
const COMMAND: Duration = Duration::from_secs(15);
const COMMAND_OUTPUT: usize = 1024;
/// Versions listed in a guard folder, at most.
const MAX_VERSIONS: usize = 64;
/// The command that reads the host's system and machine.
const UNAME: [&str; 2] = ["uname", "-sm"];
/// The command that reads the account's user id.
const ID: [&str; 2] = ["id", "-u"];
/// How the steps shown name this install's partial file, whose 16 random hex
/// digits are picked when it runs.
const NEW_PARTIAL: &str = "<16 random hex>";
/// How the steps shown name a partial file an earlier install left.
const OLD_PARTIAL: &str = "<16 hex>";
/// How the steps shown name the file a replacement moves aside, whose time
/// and 16 random hex digits are picked when it runs.
const NEW_ASIDE: &str = "<seconds since the epoch>-<16 random hex>";
/// How the steps shown name a file an earlier replacement moved aside.
const OLD_ASIDE: &str = "<seconds>-<16 hex>";
/// The random lower-case hex digits that end a partial file's name and a
/// moved-aside file's name: one random `u64`. The generators and the sweep's
/// matchers use it.
const PARTIAL_DIGITS: usize = 16;
const _: () = assert!(PARTIAL_DIGITS == 2 * size_of::<u64>());

/// `<path> version`: asks a helper file what it is.
const fn version_argv(path: &str) -> [&str; 2] {
    [path, "version"]
}

/// `rm -f -- <path>`: removes a partial file an earlier install left, or a
/// moved-aside name.
const fn sweep_argv(path: &str) -> [&str; 4] {
    ["rm", "-f", "--", path]
}

/// The name of a partial file with these 16 hex digits.
fn partial_name(digits: &str) -> String {
    format!("{HELPER_FILE}.partial-{digits}")
}

/// A new partial file's name: [`partial_name`] of [`PARTIAL_DIGITS`] random
/// lower-case hex digits.
#[must_use]
pub(crate) fn new_partial_name() -> String {
    partial_name(&random_hex())
}

/// The name of a file moved aside with this stamp.
fn aside_name(stamp: &str) -> String {
    format!("{HELPER_FILE}.failed-{stamp}")
}

/// A name to move the file at the helper's path aside to, at `now` (seconds
/// since the epoch): [`aside_name`] of `now` in decimal, a dash and
/// [`PARTIAL_DIGITS`] random lower-case hex digits. A rename keeps a file's
/// modification time, so the time it was moved is in the name.
#[must_use]
pub(crate) fn new_aside_name(now: u64) -> String {
    aside_name(&format!("{now}-{}", random_hex()))
}

/// The time in `name` when it is exactly a name [`new_aside_name`] makes:
/// the prefix, the seconds in decimal as it writes them, a dash, then
/// [`PARTIAL_DIGITS`] lower-case hex digits and nothing else. The sweep
/// removes only such files. O(length of the name).
#[must_use]
pub(crate) fn aside_time(name: &str) -> Option<u64> {
    let (seconds, digits) = name
        .strip_prefix(aside_name("").as_str())?
        .split_once('-')?;
    let time: u64 = seconds.parse().ok()?;
    (time.to_string() == seconds && is_random_hex(digits)).then_some(time)
}

/// [`PARTIAL_DIGITS`] lower-case hex digits and nothing else.
fn is_random_hex(digits: &str) -> bool {
    digits.len() == PARTIAL_DIGITS
        && digits
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Whether `name` is exactly a name [`new_partial_name`] makes: the partial
/// prefix, then [`PARTIAL_DIGITS`] lower-case hex digits, and nothing else.
/// The sweep removes only such files. O(length of the name).
#[must_use]
pub(crate) fn is_partial_name(name: &str) -> bool {
    name.strip_prefix(partial_name("").as_str())
        .is_some_and(is_random_hex)
}

/// Who asked for the install.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// A click on **Install helper** or **Update helper**.
    User,
    /// A connection, a reconnect, a launch or a status read.
    Background,
}

/// What an install is about, fixed before the first write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub host: HostId,
    pub account: String,
    pub version: String,
    pub sha256: String,
    pub size: u64,
    pub home: String,
    /// The folders below the home, outermost first: the last is the version's.
    pub folders: Vec<String>,
    pub path: String,
    pub partial: String,
    /// The login the host resolved to when this was read: its destination,
    /// account and route, as the app admits them. An offer is for this one, and
    /// a host whose address was changed after it is another host.
    pub binding: String,
    /// The file at `path` the install replaces, as one `lstat` saw it when
    /// the offer was made: a regular file of the account that failed its check.
    /// `None`: nothing is at `path`, and the install only creates it.
    pub replaces: Option<FileId>,
}

/// A file on a host as one `lstat` sees it: its size, modification time,
/// owner and permission bits. SFTP v3 carries no inode number, so this is the
/// identity the install can bind an offer to. O(1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileId {
    pub size: u64,
    /// Seconds since the epoch.
    pub modified: Option<u64>,
    pub uid: Option<u32>,
    pub mode: Option<u32>,
}

impl FileId {
    #[must_use]
    pub const fn of(stat: &FsStat) -> Self {
        Self {
            size: stat.entry.size,
            modified: stat.entry.modified,
            uid: stat.entry.uid,
            mode: stat.entry.mode,
        }
    }

    /// The identity as the steps show it and the digest holds it.
    #[must_use]
    pub fn describe(&self) -> String {
        let unknown = || "unknown".to_owned();
        format!(
            "{} bytes, modified at {}, owner uid {}, mode {}",
            self.size,
            self.modified.map_or_else(unknown, |seconds| format!(
                "{seconds} (seconds since the epoch)"
            )),
            self.uid.map_or_else(unknown, |uid| uid.to_string()),
            self.mode
                .map_or_else(unknown, |mode| format!("{:04o}", mode & 0o7777)),
        )
    }
}

/// What the executor does next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Store the consent record.
    Consent,
    /// Check this folder with `lstat`, create it when missing.
    Folder(String),
    /// Remove the partial files an earlier install left, when they are old.
    Sweep,
    /// Write the partial file and read it back.
    Upload,
    /// Look at the target file with `lstat`.
    Inspect,
    /// Run `<partial> version`.
    Exec,
    /// Move the file at the target aside to a new name, then look at it there.
    MoveAside,
    /// Link the partial to the target, only while nothing is there.
    Publish,
    /// Link the file moved aside back to the target, only while nothing is
    /// there.
    PutBack,
    /// Remove the moved-aside name.
    Clear,
    /// Remove the partial.
    Discard,
    /// Run `<path> version`.
    Final,
    Done(InstallOutcome),
}

/// What happened, for the machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Start,
    Consented(bool),
    FolderOk,
    FolderUnsafe,
    FolderFailed,
    /// The sweep of old partial files is over, whatever it found.
    Swept,
    /// The partial was written and read back: its SHA-256.
    Uploaded(String),
    /// The upload failed. `left`: the write's own cleanup failed too, so the
    /// staged file may remain at its path and no stage is held to remove it.
    UploadFailed {
        left: bool,
    },
    Target(TargetFile),
    Exec(ExecVerdict),
    /// The move aside to `to` is over, and this is what is there.
    MovedAside {
        to: String,
        found: Aside,
    },
    Published(Published),
    PutBack(PutBack),
    /// The moved-aside name was removed (`true`) or could not be.
    Cleared(bool),
    /// The partial was removed (`true`) or could not be.
    Discarded(bool),
    Final(ExecVerdict),
}

impl Event {
    /// The step consumed the stage and could not remove the staged file: it
    /// may remain at the partial path, and no stage is left for `settle` to
    /// remove. Whatever ends the install next has to name the file.
    #[must_use]
    pub const fn left_partial(&self) -> bool {
        matches!(
            self,
            Self::UploadFailed { left: true }
                | Self::Published(Published::Failed { left: true })
                | Self::Discarded(false)
        )
    }
}

/// How publishing the partial file came out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Published {
    Done,
    /// Something was at the target when the link ran, and it was left. `left`:
    /// the staged file may remain at its path.
    Taken {
        left: bool,
    },
    /// It failed. `left`: the adapter's own cleanup failed too, so the staged
    /// file may remain at its path.
    Failed {
        left: bool,
    },
}

/// What the move of the file at the target to its moved-aside name found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Aside {
    /// The file moved is the one the offer named: the same identity, a
    /// regular file of the account, and its check fails there too.
    Named,
    /// Another file was moved: it goes back.
    Other,
    /// Nothing was at the target, or the moved file is gone: nothing moved
    /// that can go back.
    Gone,
    /// The move was refused, and nothing is at the moved-aside name.
    Failed,
    /// What is at the moved-aside name could not be looked at.
    Unknown,
}

/// How linking the moved-aside file back to the target came out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PutBack {
    /// It is at the target again, the same file.
    Back,
    /// Something was at the target by then, and it was left.
    Taken,
    /// It failed otherwise: the file stays at the moved-aside name.
    Failed,
}

/// What the look at the target file right before the publish found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetFile {
    Absent,
    /// A regular file of the account with no group or other write bit, of
    /// this identity, whose check failed again just now, and whose identity
    /// was the same before and after that check.
    Failed(FileId),
    /// A regular file of the account that is not the one the user confirmed
    /// replacing, or that passes its check now, or whose check could not run.
    Changed,
    /// Anything else: a link, another owner, a folder.
    Unsafe,
}

/// What running `<path> version` came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecVerdict {
    Ok,
    /// The system refused to run the file.
    NoExec,
    /// It ran and said something else, or did not run.
    Bad,
}

/// Why an install was refused before it wrote anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rejected {
    /// What the user confirmed is not what this app would install now.
    Differs,
    /// The typed host name is not the host's.
    Name,
    /// Another install of the host is running.
    Busy,
    /// The install was not asked for by a click.
    NotAsked,
    /// The host's guard policy changed after the user confirmed.
    PolicyChanged,
    /// The file at the helper's path is not the one the user confirmed: a
    /// file appeared where none was, the failed helper was replaced or
    /// removed, or it passes its check now. Nothing was put in its place.
    TargetChanged,
    Unavailable(Unavailable),
}

/// Where an install failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailedAt {
    Record,
    Folder,
    Upload,
    Rename,
}

/// How an install ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallOutcome {
    Installed {
        path: String,
        version: String,
        /// The install's record was closed. A record left open reads as an
        /// install that did not end.
        recorded: bool,
    },
    Rejected(Rejected),
    /// The partial file could not be removed and may remain at `path`. `cause`
    /// is why the install ended.
    Left {
        path: String,
        cause: Box<InstallOutcome>,
    },
    /// A file moved aside from the helper's path remains at `path`: it could
    /// not be put back or removed. `cause` is how the install ended.
    Aside {
        path: String,
        cause: Box<InstallOutcome>,
    },
    /// The read-back differs from the bundled bytes: the partial was removed.
    Corrupted,
    /// The home folder does not allow running programs.
    NoExec,
    /// It was written and does not report this app's version and protocol.
    CheckFailed,
    /// A folder or the target is a link, another account's or open to others.
    Unsafe,
    Failed(FailedAt),
}

impl InstallOutcome {
    /// Fixed text for the dialog.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::Installed {
                version, recorded, ..
            } => {
                let mut text = format!("Guard helper {version} is installed.");
                if !recorded {
                    text.push_str(" The install record could not be closed.");
                }
                text
            }
            Self::Left { path, cause } => format!(
                "{} The partial file could not be removed and may remain at {path}.",
                cause.reason()
            ),
            Self::Aside { path, cause } => format!(
                "{} A file moved aside from the helper's path remains at {path}.",
                cause.reason()
            ),
            Self::Rejected(Rejected::Differs) => {
                "What you confirmed no longer matches. Review the install again.".to_owned()
            }
            Self::Rejected(Rejected::Name) => "The host name you typed does not match.".to_owned(),
            Self::Rejected(Rejected::Busy) => {
                "An install is already running on this host.".to_owned()
            }
            Self::Rejected(Rejected::NotAsked) => {
                "The helper is installed only when you ask for it.".to_owned()
            }
            Self::Rejected(Rejected::PolicyChanged) => {
                "The guard policy of this host changed after you confirmed. Review the install again."
                    .to_owned()
            }
            Self::Rejected(Rejected::TargetChanged) => {
                "The helper on this host changed after you confirmed, and it was left as it is. \
                 Review the install again."
                    .to_owned()
            }
            Self::Rejected(Rejected::Unavailable(why)) => why.message(),
            Self::Corrupted => format!("{} It was removed.", self.reason()),
            Self::NoExec => Unavailable::NoExec.message(),
            Self::CheckFailed => Unavailable::CheckFailed.message(),
            Self::Unsafe => Unavailable::UnsafeFolder.message(),
            Self::Failed(FailedAt::Record) => {
                "The install was not recorded, so nothing was written to the host.".to_owned()
            }
            Self::Failed(FailedAt::Folder) => {
                "A folder for the helper could not be made.".to_owned()
            }
            Self::Failed(FailedAt::Upload) => "The upload failed.".to_owned(),
            Self::Failed(FailedAt::Rename) => {
                format!("{} The partial file was removed.", self.reason())
            }
        }
    }

    /// Why the install ended, without a word about the partial file.
    fn reason(&self) -> String {
        match self {
            Self::Corrupted => {
                "The upload was corrupted: the file on the host differs from the helper in this app."
                    .to_owned()
            }
            Self::Failed(FailedAt::Rename) => "The helper could not be put in place.".to_owned(),
            other => other.message(),
        }
    }

    /// The helper is in place, whatever else is said.
    #[must_use]
    pub fn installed(&self) -> bool {
        match self {
            Self::Installed { .. } => true,
            Self::Aside { cause, .. } => cause.installed(),
            _ => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Stage {
    New,
    Consenting,
    Folders(usize),
    Sweeping,
    Uploading,
    Inspecting,
    Running,
    MovingAside,
    Publishing,
    /// The moved-aside file goes back to the target, then the install ends
    /// with `cause`. `named`: it is the failed file the offer named.
    PuttingBack {
        cause: Box<InstallOutcome>,
        named: bool,
    },
    /// The moved-aside name is removed, then the final check runs (`None`) or
    /// the install ends with this.
    Clearing(Option<Box<InstallOutcome>>),
    /// The partial is being removed, then the install ends with this.
    Discarding(Box<InstallOutcome>),
    Finishing,
    Over,
}

/// The decisions of an install. O(folders) in all.
#[derive(Debug, Clone)]
pub struct Install {
    plan: Plan,
    origin: Origin,
    stage: Stage,
    /// Where the file moved aside from the target is, from the move until
    /// its name is removed.
    aside: Option<String>,
    /// The partial is written and neither published nor discarded.
    staged: bool,
}

impl Install {
    #[must_use]
    pub const fn new(plan: Plan, origin: Origin) -> Self {
        Self {
            plan,
            origin,
            stage: Stage::New,
            aside: None,
            staged: false,
        }
    }

    /// Where a file moved aside from the target still is, if one is.
    #[must_use]
    pub fn aside(&self) -> Option<&str> {
        self.aside.as_deref()
    }

    /// Ends with `outcome`, naming a moved-aside file that remains.
    fn end(&mut self, outcome: InstallOutcome) -> Step {
        self.stage = Stage::Over;
        Step::Done(with_aside(self.aside.as_deref(), outcome))
    }

    /// Removes the moved-aside name, then ends with `outcome` (or runs the
    /// final check for `None`).
    fn clear_then(&mut self, outcome: Option<InstallOutcome>) -> Step {
        self.stage = Stage::Clearing(outcome.map(Box::new));
        Step::Clear
    }

    /// Links the moved-aside file back to the target, then ends with `cause`.
    fn put_back_then(&mut self, cause: InstallOutcome, named: bool) -> Step {
        self.stage = Stage::PuttingBack {
            cause: Box::new(cause),
            named,
        };
        Step::PutBack
    }

    /// `outcome`, naming the partial when `left`.
    fn partial_left(&self, left: bool, outcome: InstallOutcome) -> InstallOutcome {
        if left {
            InstallOutcome::Left {
                path: self.plan.partial.clone(),
                cause: Box::new(outcome),
            }
        } else {
            outcome
        }
    }

    /// Discards the partial and then ends with `outcome`.
    fn discard_then(&mut self, outcome: InstallOutcome) -> Step {
        self.staged = false;
        self.stage = Stage::Discarding(Box::new(outcome));
        Step::Discard
    }

    /// Ends with `outcome`, discarding the partial first if it is still held.
    fn stop(&mut self, outcome: InstallOutcome) -> Step {
        if self.staged {
            self.discard_then(outcome)
        } else {
            self.end(outcome)
        }
    }

    fn publish(&mut self) -> Step {
        self.staged = false;
        self.stage = Stage::Publishing;
        Step::Publish
    }

    fn folder_step(&mut self, index: usize) -> Step {
        if let Some(folder) = self.plan.folders.get(index) {
            self.stage = Stage::Folders(index);
            Step::Folder(folder.clone())
        } else {
            self.stage = Stage::Sweeping;
            Step::Sweep
        }
    }

    /// The next step for `event`. An event that does not belong to the step
    /// in flight ends the install as failed: a driver that reports out of
    /// order never gets a write out of it.
    pub fn next(&mut self, event: Event) -> Step {
        let stage = std::mem::replace(&mut self.stage, Stage::Over);
        match (stage, event) {
            (Stage::New, Event::Start) => {
                if self.origin == Origin::Background {
                    return self.end(InstallOutcome::Rejected(Rejected::NotAsked));
                }
                self.stage = Stage::Consenting;
                Step::Consent
            }
            (Stage::Consenting, Event::Consented(true)) => self.folder_step(0),
            (Stage::Consenting, Event::Consented(false)) => {
                self.end(InstallOutcome::Failed(FailedAt::Record))
            }
            (Stage::Folders(index), Event::FolderOk) => self.folder_step(index + 1),
            (Stage::Folders(_), Event::FolderUnsafe) => self.end(InstallOutcome::Unsafe),
            (Stage::Folders(_), Event::FolderFailed) => {
                self.end(InstallOutcome::Failed(FailedAt::Folder))
            }
            (Stage::Sweeping, Event::Swept) => {
                self.stage = Stage::Uploading;
                Step::Upload
            }
            (Stage::Uploading, Event::Uploaded(digest)) => {
                self.staged = true;
                if digest == self.plan.sha256 {
                    self.stage = Stage::Running;
                    Step::Exec
                } else {
                    self.discard_then(InstallOutcome::Corrupted)
                }
            }
            (Stage::Uploading, Event::UploadFailed { left }) => {
                let failed = InstallOutcome::Failed(FailedAt::Upload);
                self.end(if left {
                    InstallOutcome::Left {
                        path: self.plan.partial.clone(),
                        cause: Box::new(failed),
                    }
                } else {
                    failed
                })
            }
            (Stage::Running, Event::Exec(ExecVerdict::Ok)) => {
                self.stage = Stage::Inspecting;
                Step::Inspect
            }
            (Stage::Running, Event::Exec(ExecVerdict::NoExec)) => {
                self.discard_then(InstallOutcome::NoExec)
            }
            (Stage::Running, Event::Exec(ExecVerdict::Bad)) => {
                self.discard_then(InstallOutcome::CheckFailed)
            }
            (Stage::Inspecting, Event::Target(found)) => match found {
                // Created only where the offer saw nothing.
                TargetFile::Absent if self.plan.replaces.is_none() => self.publish(),
                // The user's own install replaces the file of the same version
                // the offer named as failed, while it is still that file and
                // still fails: nothing else ever does. It is moved aside first,
                // and looked at again where nobody else writes.
                TargetFile::Failed(id)
                    if self.origin == Origin::User && self.plan.replaces == Some(id) =>
                {
                    self.stage = Stage::MovingAside;
                    Step::MoveAside
                }
                TargetFile::Unsafe => self.discard_then(InstallOutcome::Unsafe),
                TargetFile::Absent | TargetFile::Failed(_) | TargetFile::Changed => {
                    self.discard_then(InstallOutcome::Rejected(Rejected::TargetChanged))
                }
            },
            (Stage::MovingAside, Event::MovedAside { to, found }) => {
                let changed = InstallOutcome::Rejected(Rejected::TargetChanged);
                match found {
                    Aside::Named => {
                        self.aside = Some(to);
                        self.publish()
                    }
                    // Another file, or one that could not be looked at: it was
                    // at the target, and it goes back while nothing is there.
                    Aside::Other => {
                        self.aside = Some(to);
                        self.put_back_then(changed, false)
                    }
                    Aside::Unknown => {
                        self.aside = Some(to);
                        self.put_back_then(InstallOutcome::Failed(FailedAt::Rename), false)
                    }
                    Aside::Gone => self.discard_then(changed),
                    Aside::Failed => self.discard_then(InstallOutcome::Failed(FailedAt::Rename)),
                }
            }
            (Stage::Publishing, Event::Published(Published::Done)) => {
                if self.aside.is_some() {
                    self.clear_then(None)
                } else {
                    self.stage = Stage::Finishing;
                    Step::Final
                }
            }
            (Stage::Publishing, Event::Published(Published::Taken { left })) => {
                // Another install published first: its file stays, and the
                // failed file moved aside is not needed any more.
                let changed =
                    self.partial_left(left, InstallOutcome::Rejected(Rejected::TargetChanged));
                if self.aside.is_some() {
                    self.clear_then(Some(changed))
                } else {
                    self.end(changed)
                }
            }
            (Stage::Publishing, Event::Published(Published::Failed { left })) => {
                // A failed publish removes the staged file itself and leaves
                // the target untouched (`ProjectStage::publish_*`), unless that
                // removal failed too: then the file is named. A failed file
                // moved aside goes back.
                let failed = self.partial_left(left, InstallOutcome::Failed(FailedAt::Rename));
                if self.aside.is_some() {
                    self.put_back_then(failed, true)
                } else {
                    self.end(failed)
                }
            }
            (Stage::PuttingBack { cause, named }, Event::PutBack(back)) => match back {
                PutBack::Back => self.clear_then(Some(*cause)),
                // The failed file is not needed where another file stands.
                PutBack::Taken if named => self.clear_then(Some(*cause)),
                // Another's file that cannot go back stays where it is, and
                // the end names it.
                PutBack::Taken | PutBack::Failed => self.stop(*cause),
            },
            (Stage::Clearing(next), Event::Cleared(removed)) => {
                if removed {
                    self.aside = None;
                }
                match next {
                    None => {
                        self.stage = Stage::Finishing;
                        Step::Final
                    }
                    Some(outcome) => self.stop(*outcome),
                }
            }
            (Stage::Discarding(outcome), Event::Discarded(true)) => self.end(*outcome),
            (Stage::Discarding(outcome), Event::Discarded(false)) => {
                self.end(InstallOutcome::Left {
                    path: self.plan.partial.clone(),
                    cause: outcome,
                })
            }
            (Stage::Finishing, Event::Final(ExecVerdict::Ok)) => {
                self.end(InstallOutcome::Installed {
                    path: self.plan.path.clone(),
                    version: self.plan.version.clone(),
                    recorded: true,
                })
            }
            (Stage::Finishing, Event::Final(_)) => self.end(InstallOutcome::CheckFailed),
            // Out of order: end without another write. A partial that may
            // exist is removed by the executor's guard.
            (_, _) => self.end(InstallOutcome::Failed(FailedAt::Upload)),
        }
    }
}

/// `outcome`, naming the file moved aside to `aside` when one remains.
#[must_use]
pub fn with_aside(aside: Option<&str>, outcome: InstallOutcome) -> InstallOutcome {
    match aside {
        Some(path) if !matches!(outcome, InstallOutcome::Aside { .. }) => InstallOutcome::Aside {
            path: path.to_owned(),
            cause: Box::new(outcome),
        },
        _ => outcome,
    }
}

/// What `<path> version` printed, as the app expects it.
#[must_use]
pub fn expected_version_line(version: &str) -> String {
    format!("tauminus-guard {version} protocol {HELPER_PROTOCOL}\n")
}

/// Whether the output of `<path> version` is the helper of this app. O(n).
#[must_use]
pub fn exec_verdict(version: &str, code: Option<i32>, stdout: &[u8], stderr: &[u8]) -> ExecVerdict {
    if code == Some(0) && stdout == expected_version_line(version).as_bytes() {
        return ExecVerdict::Ok;
    }
    let refused = |text: &[u8]| {
        let text = String::from_utf8_lossy(text).to_lowercase();
        text.contains("permission denied")
            || text.contains("operation not permitted")
            || text.contains("noexec")
    };
    // A file still open for writing is busy, not forbidden.
    if String::from_utf8_lossy(stderr)
        .to_lowercase()
        .contains("text file busy")
    {
        return ExecVerdict::Bad;
    }
    // 126 is the shell's "found, cannot execute".
    if code == Some(126) || refused(stderr) {
        return ExecVerdict::NoExec;
    }
    ExecVerdict::Bad
}

/// A version as three numbers, `None` for anything else: a folder name on a
/// host is hostile input, and only a parsed version is ever shown. O(n).
#[must_use]
pub fn parse_version(name: &str) -> Option<(u64, u64, u64)> {
    let mut parts = name.split('.');
    let mut next = || -> Option<u64> {
        let part = parts.next()?;
        (!part.is_empty() && part.len() <= 9 && part.bytes().all(|b| b.is_ascii_digit()))
            .then(|| part.parse().ok())
            .flatten()
    };
    let version = (next()?, next()?, next()?);
    parts.next().is_none().then_some(version)
}

/// What the version folders in the guard folder say, against `current`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Versions {
    /// No folder names a version.
    None,
    /// The newest older version.
    Older((u64, u64, u64)),
    /// Only versions that are not older than `current`, and none is it.
    Newer,
}

/// Classifies folder names. O(n).
#[must_use]
pub fn classify_versions<'a>(
    names: impl IntoIterator<Item = &'a str>,
    current: (u64, u64, u64),
) -> Versions {
    let mut older = None;
    let mut newer = false;
    for version in names.into_iter().filter_map(parse_version) {
        if version < current {
            older = older.max(Some(version));
        } else if version > current {
            newer = true;
        }
    }
    match older {
        Some(version) => Versions::Older(version),
        None if newer => Versions::Newer,
        None => Versions::None,
    }
}

fn show(version: (u64, u64, u64)) -> String {
    format!("{}.{}.{}", version.0, version.1, version.2)
}

/// What a click on **Install helper** shows and confirms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallOffer {
    pub host: HostId,
    pub version: String,
    pub sha256: String,
    pub size: u64,
    pub account: String,
    pub path: String,
    /// What the install does on the host, in the order it does it: every
    /// request that changes the host and every command, with the case each
    /// runs in.
    pub steps: Vec<HostAction>,
    /// The read-only lookups, before the offer and during the install, said
    /// in summary.
    pub lookups: Vec<HostAction>,
    /// The guard is on for the host: the install asks for its typed name. The
    /// name is not in the offer, so a caller has nothing to echo back; the
    /// backend compares what was typed with the host's own name.
    pub confirm_required: bool,
    /// SHA-256 of the offer's facts (host, version, bundled digest, size,
    /// account, path, folders, the host's policy revision, the identity of the
    /// failed file it replaces and the steps),
    /// which the install recomputes and compares before it writes anything.
    pub digest: String,
    /// An older version is on the host: the action is **Update helper**.
    pub update: bool,
}

/// What the user confirmed: the digest of the offer as it was shown, and the
/// host name typed when the offer asks for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallRequest {
    pub host: HostId,
    pub digest: String,
    pub confirm_name: Option<String>,
}

/// The digest of what an install would do on `plan.host` under policy
/// `revision`, taking `steps`, over the file it replaces (`plan.replaces`).
/// The random name of the partial file is not in it (the steps name it by
/// [`NEW_PARTIAL`]), so two reads of the same host give the same digest.
/// O(folders + length of the steps).
#[must_use]
pub fn offer_digest(plan: &Plan, revision: u64, steps: &[HostAction]) -> String {
    let mut text = String::from("tauminus-guard-install-offer-3");
    text.push('\n');
    text.push_str(&plan.replaces.map_or_else(
        || "creates".to_owned(),
        |id| format!("replaces {}", id.describe()),
    ));
    for part in [
        plan.host.as_str(),
        &plan.version,
        &plan.sha256,
        &plan.size.to_string(),
        &plan.account,
        &plan.path,
        &plan.binding,
        &revision.to_string(),
    ]
    .into_iter()
    .chain(plan.folders.iter().map(String::as_str))
    {
        text.push('\n');
        text.push_str(part);
    }
    for step in steps {
        text.push('\n');
        text.push_str(&step.line());
    }
    hex(&Sha256::digest(text.as_bytes()))
}

/// What a host has of the helper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HelperStatus {
    /// A verified helper of this app's version and protocol is installed.
    Installed { path: String, version: String },
    /// Not usable, with why and what the user can do: the offer, when the
    /// install is possible.
    Unavailable {
        why: Unavailable,
        offer: Option<Box<InstallOffer>>,
    },
}

/// A host's helper: status for any caller, install for a click.
pub struct HelperInstaller {
    version: String,
    links: Arc<dyn InstallLinks>,
    source: Arc<dyn HelperSource>,
    locator: Arc<dyn HelperLocator>,
    records: Arc<dyn GuardRecords>,
    guard: Arc<dyn InstallGuard>,
    clock: Arc<dyn Clock>,
    bindings: Arc<dyn crate::preflight::HostBindings>,
    busy: Arc<Mutex<HashSet<HostId>>>,
}

impl std::fmt::Debug for HelperInstaller {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HelperInstaller").finish_non_exhaustive()
    }
}

/// What `HelperInstaller` is built from.
pub struct InstallerDeps {
    /// The helper version of this app: the workspace version. A parameter so a
    /// test can name an older one; the app passes `HELPER_VERSION`.
    pub version: String,
    /// The host's open connection, which every step of a look or an install
    /// goes over.
    pub links: Arc<dyn InstallLinks>,
    pub source: Arc<dyn HelperSource>,
    pub locator: Arc<dyn HelperLocator>,
    pub records: Arc<dyn GuardRecords>,
    pub guard: Arc<dyn InstallGuard>,
    pub clock: Arc<dyn Clock>,
    /// The login a saved host resolves to now.
    pub bindings: Arc<dyn crate::preflight::HostBindings>,
}

impl std::fmt::Debug for InstallerDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InstallerDeps").finish_non_exhaustive()
    }
}

/// The one install of a host, held until it ends.
struct BusyGuard {
    busy: Arc<Mutex<HashSet<HostId>>>,
    host: HostId,
}

impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.busy
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.host);
    }
}

/// What the user confirmed an install under: the login the host resolved
/// to, the guard's revision and the host name typed. Checked again before each
/// step that reaches the host.
struct Confirmed {
    host: HostId,
    binding: String,
    revision: u64,
    typed: Option<String>,
}

/// A host seen over its live link: what the steps work on, and the one
/// connection they go over.
struct Seen {
    target: Target,
    bundled: Bundled,
    link: Arc<dyn InstallLink>,
    fs: Arc<dyn ProjectFs>,
    /// What every change `fs` and `link` make to the host goes out under.
    fence: Arc<ConsentFence>,
    plan: Plan,
}

/// The fence every change of one install goes out under: the guard's fence
/// over the revision the user confirmed under, once the install is confirmed.
/// Until then, and for a look that never installs, it withholds every change.
/// It remembers that it withheld one, so the install ends as a policy change
/// and not as the failure of the step.
#[derive(Default)]
struct ConsentFence {
    confirmed: OnceLock<Arc<dyn QueueFence>>,
    withheld: AtomicBool,
}

impl ConsentFence {
    /// Lets changes go out under `fence` from now on.
    fn confirm(&self, fence: Arc<dyn QueueFence>) {
        let _ = self.confirmed.set(fence);
    }

    /// Whether a change was withheld: the policy moved after the confirmation.
    fn withheld(&self) -> bool {
        self.withheld.load(Ordering::SeqCst)
    }
}

impl QueueFence for ConsentFence {
    fn hold(&self, queue: &mut dyn FnMut()) -> Result<(), Withheld> {
        let held = match self.confirmed.get() {
            Some(fence) => fence.hold(queue),
            None => Err(Withheld::Stale),
        };
        if held.is_err() {
            self.withheld.store(true, Ordering::SeqCst);
        }
        held
    }
}

impl HelperInstaller {
    #[must_use]
    pub fn new(deps: InstallerDeps) -> Self {
        Self {
            version: deps.version,
            links: deps.links,
            source: deps.source,
            locator: deps.locator,
            records: deps.records,
            guard: deps.guard,
            clock: deps.clock,
            bindings: deps.bindings,
            busy: Arc::default(),
        }
    }

    /// Runs `argv` over `link`, never over a connection looked up again.
    async fn run(
        link: &dyn InstallLink,
        argv: &[&str],
    ) -> Result<crate::ports::ExecOutput, ExecError> {
        let mut request = ExecRequest::new(argv.iter().map(|word| (*word).to_owned()).collect())
            .limited(COMMAND_OUTPUT, COMMAND)
            .with_stderr(COMMAND_OUTPUT);
        request.live_only = true;
        link.run(request).await
    }

    /// Runs `argv`, a command that changes the host or runs a file the install
    /// put there, over the install's link, queued under its fence.
    async fn run_fenced(seen: &Seen, argv: &[&str]) -> Result<crate::ports::ExecOutput, ExecError> {
        let mut request = ExecRequest::new(argv.iter().map(|word| (*word).to_owned()).collect())
            .limited(COMMAND_OUTPUT, COMMAND)
            .with_stderr(COMMAND_OUTPUT);
        request.live_only = true;
        seen.link
            .run_fenced(request, Arc::clone(&seen.fence) as Arc<dyn QueueFence>)
            .await
    }

    /// Whether `host` still resolves to the login the offer was for. A host
    /// that cannot be resolved does not.
    async fn on_target(&self, host: &HostId, binding: &str) -> bool {
        matches!(
            self.bindings.current(&HostRef::Saved(host.clone())).await,
            Ok(Some(now)) if now == binding
        )
    }

    /// Whether what the user confirmed still holds: the host resolves to the
    /// same login, and its guard (policy and name, one read) is at the same
    /// revision and asks for no typed name other than the one given. A guard
    /// that cannot be read refuses. O(1) reads.
    async fn still_confirmed(&self, confirmed: &Confirmed) -> Result<(), Rejected> {
        if !self.on_target(&confirmed.host, &confirmed.binding).await {
            return Err(Rejected::Differs);
        }
        let read = self
            .guard
            .read(&HostRef::Saved(confirmed.host.clone()))
            .await
            .map_err(|()| Rejected::Unavailable(Unavailable::NoPolicy))?;
        if read.revision != confirmed.revision {
            return Err(Rejected::PolicyChanged);
        }
        match &read.confirm_name {
            Some(name) if confirmed.typed.as_ref() != Some(name) => Err(Rejected::Name),
            _ => Ok(()),
        }
    }

    /// What the host is and what an install would write, read-only: the link
    /// must be up, and nothing is changed on the host.
    async fn see(&self, host: &HostId) -> Result<Seen, Unavailable> {
        // One connection for everything below, and for the install's steps.
        let link = self.links.link(host).await.ok_or(Unavailable::NoLink)?;
        if link.family() == OsFamily::Windows {
            return Err(Unavailable::WindowsHost);
        }
        let uname = Self::run(link.as_ref(), &UNAME)
            .await
            .map_err(|_| Unavailable::NoLink)?;
        let text = String::from_utf8_lossy(&uname.stdout).into_owned();
        let mut words = text.split_whitespace();
        let target = match (words.next(), words.next(), words.next(), uname.code) {
            (Some(system), Some(machine), None, Some(0)) => Target::from_uname(system, machine),
            _ => None,
        }
        .ok_or(Unavailable::UnsupportedTarget)?;
        let bundled = self
            .source
            .helper(target)
            .await
            .filter(|bundled| bundled.version() == self.version)
            .ok_or(Unavailable::NoBundledHelper)?;
        let id = Self::run(link.as_ref(), &ID)
            .await
            .map_err(|_| Unavailable::NoLink)?;
        let account = String::from_utf8_lossy(&id.stdout).trim().to_owned();
        if id.code != Some(0) || account.is_empty() || !account.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(Unavailable::NoLink);
        }
        // The login the connection was authorized for: the offer and the
        // install are for it, and the install checks before each step that the
        // host still resolves to it.
        let binding = link.binding().to_owned();
        let home = link.home().await.map_err(|_| Unavailable::NoLink)?;
        // Every change made through this session goes out under the fence,
        // which withholds them all until an install is confirmed.
        let fence = Arc::new(ConsentFence::default());
        let fs = link
            .files(Arc::clone(&fence) as Arc<dyn QueueFence>)
            .await
            .map_err(|error| map_open(&error))?;
        let fs = Arc::clone(&fs)
            .bind_root(home.as_str())
            .await
            .map_err(|error| map_open(&error))?;
        let home = fs
            .canonicalize(home.as_str())
            .await
            .map_err(|error| map_open(&error))?;
        let home = home.trim_end_matches('/').to_owned();
        let guard = format!("{home}/{HELPER_FOLDER}");
        let version = format!("{guard}/{}", self.version);
        let path = format!("{version}/{HELPER_FILE}");
        if !is_plain_path(&path) {
            return Err(Unavailable::PathNotPlain);
        }
        let mut chain = Vec::new();
        let mut at_path = home.clone();
        for part in HELPER_FOLDER.split('/').chain([self.version.as_str()]) {
            at_path = format!("{at_path}/{part}");
            chain.push(at_path.clone());
        }
        let partial = format!("{version}/{}", new_partial_name());
        let size = bundled.bytes().len() as u64;
        Ok(Seen {
            target,
            plan: Plan {
                host: host.clone(),
                account,
                version: self.version.clone(),
                sha256: bundled.sha256().to_owned(),
                size,
                home,
                folders: chain,
                path,
                partial,
                binding,
                replaces: None,
            },
            bundled,
            link,
            fs,
            fence,
        })
    }

    /// What the host has. Read-only, so a background caller may ask: it opens
    /// no channel to write, makes no folder and puts no file.
    pub async fn status(&self, host: &HostId) -> HelperStatus {
        let mut seen = match self.see(host).await {
            Ok(seen) => seen,
            Err(why) => return HelperStatus::Unavailable { why, offer: None },
        };
        match self.diagnose(&seen).await {
            Ok(path) => HelperStatus::Installed {
                path,
                version: seen.plan.version.clone(),
            },
            // An unsafe folder is the user's to fix, and a host whose files
            // could not be read says nothing yet: no install is offered. A
            // noexec home stays offered, since running it again is the retry.
            Err((why, _)) if matches!(why, Unavailable::UnsafeFolder | Unavailable::Unchecked) => {
                HelperStatus::Unavailable { why, offer: None }
            }
            // No verified helper is at the path: a file of the account there
            // failed its check, and the offer names it as the one replaced.
            Err((why, update)) => {
                seen.plan.replaces = Self::failed_file(&seen).await;
                HelperStatus::Unavailable {
                    offer: self.offer(&seen, update).await.map(Box::new),
                    why,
                }
            }
        }
    }

    /// The one diagnosis of a seen host, shared by `status` and the launch gate
    /// so both say the same: the verified helper's path, or why there is none
    /// and whether an older version is there. Read-only.
    ///
    /// What the host shows now comes first: an unsafe folder, a file that is
    /// not a private one of the account, and a look that failed
    /// ([`Unavailable::Unchecked`]) are said even when an earlier install found
    /// the home noexec. Only a file the server says is not there counts as
    /// absent. The noexec mark is honoured, for a missing helper and for a
    /// trusted file that did not verify, only for the login, account, version
    /// and path it was observed with.
    async fn diagnose(&self, seen: &Seen) -> Result<String, (Unavailable, bool)> {
        let plan = &seen.plan;
        match self
            .locator
            .locate(&HostRef::Saved(plan.host.clone()))
            .await
        {
            Located::Verified(path) if path == plan.path => return Ok(path),
            // The locator's look failed: a trusted file there says nothing about
            // whether it runs, so it is tried again and never parked.
            Located::Unknown => return Err((Unavailable::Unchecked, false)),
            Located::Verified(_) | Located::None => {}
        }
        let (why, update) = match self.why_not(seen).await {
            Look::Shown(why) => return Err((why, false)),
            Look::Unverified => (Unavailable::CheckFailed, false),
            Look::Missing(why, update) => (why, update),
        };
        if let Some(mark) = self.records.unsupported(&plan.host).await
            && mark == noexec_mark(plan)
        {
            return Err((Unavailable::NoExec, false));
        }
        Err((why, update))
    }

    /// The host is gone: what was kept of it goes too. The install records stay
    /// (ADR 0042, "guard helper records"); the noexec mark is a verdict about a
    /// host that no longer exists. Best effort: a failure is logged.
    pub async fn host_removed(&self, host: &HostId) {
        if self.records.clear_unsupported(host).await.is_err() {
            tracing::warn!("the noexec mark of a removed host could not be cleared");
        }
    }

    /// Why no verified helper is there, read-only. Only "no such file" from
    /// the server is absence: any other error of a look is
    /// [`Unavailable::Unchecked`], never "not installed" or "cannot be used".
    async fn why_not(&self, seen: &Seen) -> Look {
        let plan = &seen.plan;
        let mut parent_exists = true;
        for folder in std::iter::once(&plan.home).chain(&plan.folders) {
            match seen.fs.lstat(folder).await {
                Ok(stat) if folder_trusted(&stat, &plan.account) => {}
                Ok(_) => return Look::Shown(Unavailable::UnsafeFolder),
                Err(FsError::NotFound(_)) => {
                    parent_exists = false;
                    break;
                }
                Err(_) => return Look::Shown(Unavailable::Unchecked),
            }
        }
        if parent_exists {
            match seen.fs.lstat(&plan.path).await {
                Ok(stat)
                    if stat.entry.kind == EntryKind::File && file_trusted(&stat, &plan.account) =>
                {
                    return Look::Unverified;
                }
                Ok(_) => return Look::Shown(Unavailable::CheckFailed),
                Err(FsError::NotFound(_)) => {}
                Err(_) => return Look::Shown(Unavailable::Unchecked),
            }
        }
        let guard = plan
            .folders
            .get(HELPER_FOLDER.split('/').count() - 1)
            .cloned()
            .unwrap_or_default();
        let current = parse_version(&self.version).unwrap_or((0, 0, 0));
        let listed = match seen.fs.list(&guard).await {
            Ok(entries) => entries
                .into_iter()
                .filter(|entry| entry.kind == EntryKind::Dir)
                .take(MAX_VERSIONS)
                .map(|entry| entry.name)
                .collect::<Vec<_>>(),
            Err(FsError::NotFound(_)) => Vec::new(),
            Err(_) => return Look::Shown(Unavailable::Unchecked),
        };
        match classify_versions(listed.iter().map(String::as_str), current) {
            Versions::Older(have) => Look::Missing(
                Unavailable::TooOld {
                    have: show(have),
                    need: show(current),
                },
                true,
            ),
            Versions::None | Versions::Newer => Look::Missing(Unavailable::NotInstalled, false),
        }
    }

    async fn offer(&self, seen: &Seen, update: bool) -> Option<InstallOffer> {
        let plan = &seen.plan;
        let read = self
            .guard
            .read(&HostRef::Saved(plan.host.clone()))
            .await
            .ok()?;
        let steps = steps(seen);
        Some(InstallOffer {
            host: plan.host.clone(),
            version: plan.version.clone(),
            sha256: plan.sha256.clone(),
            size: plan.size,
            account: plan.account.clone(),
            path: plan.path.clone(),
            confirm_required: read.confirm_name.is_some(),
            digest: offer_digest(plan, read.revision, &steps),
            steps,
            lookups: lookups(plan),
            update,
        })
    }

    /// Installs the helper on `host`, for a click. Re-reads the host and
    /// compares it with what the user confirmed before the first write.
    pub async fn install(&self, request: InstallRequest, origin: Origin) -> InstallOutcome {
        let mut seen = match self.see(&request.host).await {
            Ok(seen) => seen,
            Err(why) => return InstallOutcome::Rejected(Rejected::Unavailable(why)),
        };
        // The file the offer named as replaced, looked at the way the offer
        // looked: a file that changed since the offer changes the digest.
        seen.plan.replaces = Self::failed_file(&seen).await;
        let at = HostRef::Saved(request.host.clone());
        let Ok(read) = self.guard.read(&at).await else {
            return InstallOutcome::Rejected(Rejected::Unavailable(Unavailable::NoPolicy));
        };
        let plan = seen.plan.clone();
        // What this install will do, as the offer showed it: the digest holds
        // it, and the consent record keeps it.
        let shown = steps(&seen);
        if request.digest != offer_digest(&plan, read.revision, &shown) {
            return InstallOutcome::Rejected(Rejected::Differs);
        }
        if let Some(name) = &read.confirm_name
            && request.confirm_name.as_ref() != Some(name)
        {
            return InstallOutcome::Rejected(Rejected::Name);
        }
        let confirmed = Confirmed {
            host: request.host.clone(),
            binding: plan.binding.clone(),
            revision: read.revision,
            typed: request.confirm_name.clone(),
        };
        // The connection was taken for this login; a host that resolves to
        // another one since gets no consent record.
        if let Err(why) = self.still_confirmed(&confirmed).await {
            return InstallOutcome::Rejected(why);
        }
        // From here every change the install makes is queued only while the
        // policy is at the confirmed revision, checked under the lock a policy
        // save moves the revision under: a save during a step's read withholds
        // the step's change instead of letting it out under the old consent.
        seen.fence
            .confirm(self.guard.fence(&request.host, confirmed.revision));
        let mut machine = Install::new(plan.clone(), origin);
        // One install per host.
        let _busy = {
            let mut busy = self.busy.lock().unwrap_or_else(PoisonError::into_inner);
            if !busy.insert(request.host.clone()) {
                return InstallOutcome::Rejected(Rejected::Busy);
            }
            BusyGuard {
                busy: Arc::clone(&self.busy),
                host: request.host.clone(),
            }
        };
        let mut stage: Option<Box<dyn ProjectStage>> = None;
        let mut record: Option<String> = None;
        let mut step = machine.next(Event::Start);
        let outcome = loop {
            // Every step goes over the connection `see` took. Before each one
            // that reaches the host, the host still resolves to the login the
            // offer was for and its guard is the one the user confirmed under:
            // a host retargeted meanwhile, or a policy saved while the consent
            // record was being stored, is refused, and nothing more is written.
            // Removing this install's own partial is not refused: it goes over
            // the same connection to the same host. Neither is putting back a
            // file this install moved aside, nor removing the name it moved a
            // file to: they undo its own change. Nor is the final run: the
            // helper is published by then, and the run writes nothing.
            let reaches_host = !matches!(
                step,
                Step::Done(_)
                    | Step::Consent
                    | Step::Discard
                    | Step::PutBack
                    | Step::Clear
                    | Step::Final
            );
            if reaches_host && let Err(why) = self.still_confirmed(&confirmed).await {
                break with_aside(machine.aside(), InstallOutcome::Rejected(why));
            }
            let event = match step {
                Step::Done(outcome) => break outcome,
                Step::Consent => Event::Consented(self.consent(&plan, &shown, &mut record).await),
                Step::Folder(folder) => self.folder(&seen, &folder).await,
                Step::Sweep => {
                    self.sweep(&seen, &confirmed).await;
                    Event::Swept
                }
                Step::Upload => self.upload(&seen, &mut stage).await,
                Step::Inspect => Event::Target(self.inspect(&seen).await),
                Step::Exec => Event::Exec(self.verdict(&seen, &plan.partial, true).await),
                Step::MoveAside => self.move_aside(&seen).await,
                Step::Publish => Event::Published(self.publish(&seen, &mut stage).await),
                Step::PutBack => {
                    Event::PutBack(Self::put_back(&seen, machine.aside().unwrap_or_default()).await)
                }
                Step::Clear => {
                    Event::Cleared(Self::clear(&seen, machine.aside().unwrap_or_default()).await)
                }
                Step::Discard => {
                    let removed = match stage.take() {
                        Some(stage) => stage.discard().await.is_ok(),
                        None => true,
                    };
                    Event::Discarded(removed)
                }
                Step::Final => Event::Final(self.verdict(&seen, &plan.path, false).await),
            };
            // A change the fence withheld: the policy was saved during the
            // step, and the withheld change did not reach the host. A step
            // that consumed the stage and could not take the file back still
            // says so: the policy change is the cause, and the file is named,
            // as is a file moved aside from the target that remains.
            if seen.fence.withheld() {
                let aside = match &event {
                    Event::MovedAside {
                        to,
                        found: Aside::Named | Aside::Other | Aside::Unknown,
                    } => Some(to.as_str()),
                    Event::Cleared(true) => None,
                    _ => machine.aside(),
                };
                break with_aside(
                    aside,
                    left_behind(
                        &event,
                        &plan.partial,
                        InstallOutcome::Rejected(Rejected::PolicyChanged),
                    ),
                );
            }
            step = machine.next(event);
        };
        self.settle(&plan, stage, record, outcome).await
    }

    /// After the steps: removes a partial still held, closes the consent
    /// record, and keeps or clears what is known of the host.
    async fn settle(
        &self,
        plan: &Plan,
        mut stage: Option<Box<dyn ProjectStage>>,
        record: Option<String>,
        mut outcome: InstallOutcome,
    ) -> InstallOutcome {
        let host = &plan.host;
        // Whatever ended the install, a partial still held is removed, and a
        // removal that fails is said.
        if let Some(stage) = stage.take()
            && stage.discard().await.is_err()
            && !outcome.installed()
            && !matches!(outcome, InstallOutcome::Left { .. })
        {
            outcome = InstallOutcome::Left {
                path: plan.partial.clone(),
                cause: Box::new(outcome),
            };
        }
        if let Some(id) = record {
            let run = if outcome.installed() {
                RunOutcome::Succeeded
            } else {
                RunOutcome::Failed
            };
            if self.records.finish(host, &id, run).await.is_err() {
                // The row stays open and reads as an install that did not end.
                tracing::warn!("a guard helper install record could not be closed");
                let installed = match &mut outcome {
                    InstallOutcome::Aside { cause, .. } => cause.as_mut(),
                    other => other,
                };
                if let InstallOutcome::Installed { recorded, .. } = installed {
                    *recorded = false;
                }
            }
        }
        if outcome.installed() {
            // A noexec home observed before is stale now.
            let _ = self.records.clear_unsupported(host).await;
        } else if (matches!(&outcome, InstallOutcome::NoExec)
            || matches!(&outcome, InstallOutcome::Left { cause, .. } if **cause == InstallOutcome::NoExec))
            && self
                .records
                .mark_unsupported(host, noexec_mark(plan))
                .await
                .is_err()
        {
            tracing::warn!("a noexec home could not be recorded");
        }
        // Whatever the install ended with, it changed or saw the host after any
        // verdict the locator kept: a helper verified before a noexec run here,
        // or "no helper" before one was published. The verdict is forgotten
        // after what was seen is recorded, and a look that began before is not
        // kept, so the next look asks the host and the record decides.
        self.locator.forget(&HostRef::Saved(host.clone()));
        outcome
    }

    async fn consent(
        &self,
        plan: &Plan,
        shown: &[HostAction],
        record: &mut Option<String>,
    ) -> bool {
        let steps: Vec<String> = shown.iter().map(HostAction::line).collect();
        let id = random_hex();
        let consent = ConsentRecord {
            id: id.clone(),
            host: plan.host.clone(),
            account: plan.account.clone(),
            version: plan.version.clone(),
            sha256: plan.sha256.clone(),
            path: plan.path.clone(),
            steps_digest: hex(&Sha256::digest(steps.join("\n").as_bytes())),
            steps,
            started_ms: self.clock.unix_ms(),
        };
        if self.records.begin(consent).await.is_ok() {
            *record = Some(id);
            true
        } else {
            false
        }
    }

    async fn folder(&self, seen: &Seen, folder: &str) -> Event {
        let plan = &seen.plan;
        // The home is checked too: everything below is only as safe as it.
        if let Ok(stat) = seen.fs.lstat(&plan.home).await {
            if !folder_trusted(&stat, &plan.account) {
                return Event::FolderUnsafe;
            }
        } else {
            return Event::FolderFailed;
        }
        match seen.fs.lstat(folder).await {
            Ok(stat) if folder_trusted(&stat, &plan.account) => Event::FolderOk,
            Ok(_) => Event::FolderUnsafe,
            Err(FsError::NotFound(_)) => match seen.fs.mkdir_with_mode(folder, DIR_MODE).await {
                // Made, or another install made it first: look at what is there.
                Ok(()) | Err(FsError::AlreadyExists(_)) => match seen.fs.lstat(folder).await {
                    Ok(stat) if folder_trusted(&stat, &plan.account) => Event::FolderOk,
                    Ok(_) => Event::FolderUnsafe,
                    Err(_) => Event::FolderFailed,
                },
                Err(_) => Event::FolderFailed,
            },
            Err(_) => Event::FolderFailed,
        }
    }

    /// Writes the partial (exclusive, 0700) and reads it back, hashing as it
    /// reads. The size is checked before and while: a read-back longer than
    /// the bundled bytes stops at one byte past them.
    async fn upload(&self, seen: &Seen, stage: &mut Option<Box<dyn ProjectStage>>) -> Event {
        let bytes = seen.bundled.bytes();
        if bytes.is_empty() || bytes.len() > super::ports::MAX_HELPER_BYTES {
            return Event::UploadFailed { left: false };
        }
        let written = match seen
            .fs
            .write_staged(&seen.plan.partial, bytes, Some(FILE_MODE))
            .await
        {
            Ok(written) => written,
            // The adapter says in its error when it could not remove what it
            // staged, and where it is.
            Err(error) => {
                return Event::UploadFailed {
                    left: may_remain(&error),
                };
            }
        };
        *stage = Some(written);
        // The stage is private until its permissions are applied, and a file
        // without an execute bit cannot be run to ask its version.
        if let Some(held) = stage.as_mut()
            && held.apply_permissions().await.is_err()
        {
            return Event::UploadFailed { left: false };
        }
        // And a file open for writing cannot be run (`ETXTBSY` on Linux): the
        // writer is flushed and closed before anything runs the file. A deferred
        // write failure the close reports is the upload's failure.
        if let Some(held) = stage.as_mut()
            && held.finish_writing().await.is_err()
        {
            return Event::UploadFailed { left: false };
        }
        let Ok(handle) = seen.fs.open_read(&seen.plan.partial).await else {
            return Event::UploadFailed { left: false };
        };
        let want = bytes.len() as u64;
        let mut hasher = Sha256::new();
        let mut offset = 0_u64;
        let read = async {
            while offset <= want {
                let chunk = handle
                    .read_at(offset, CHUNK.min(want + 1 - offset))
                    .await
                    .ok()?;
                if chunk.is_empty() {
                    break;
                }
                hasher.update(&chunk);
                offset += chunk.len() as u64;
            }
            Some(())
        }
        .await;
        let _ = handle.close().await;
        if read.is_none() {
            return Event::UploadFailed { left: false };
        }
        // A length that differs is a different digest: the machine compares.
        let digest = if offset == want {
            hex(&hasher.finalize())
        } else {
            format!("length {offset}")
        };
        Event::Uploaded(digest)
    }

    /// Removes the partial files and moved-aside files of earlier installs
    /// that are over an hour old, in the version folder: regular files of the
    /// account whose name is exactly a partial name ([`is_partial_name`]) or a
    /// moved-aside name ([`aside_time`], aged by the time in its name), each
    /// looked at with `lstat` first and never followed. A failure leaves the
    /// file for the next install. Best effort.
    async fn sweep(&self, seen: &Seen, confirmed: &Confirmed) {
        let plan = &seen.plan;
        let Some(version_dir) = plan.folders.last() else {
            return;
        };
        let Ok(entries) = seen.fs.list(version_dir).await else {
            return;
        };
        let now = self.clock.unix_ms() / 1000;
        for entry in entries.into_iter().take(SWEEP_LOOK) {
            // Only a name an install makes: no other file of the folder,
            // whatever it starts with. A moved-aside file is as old as the
            // time in its name, since a rename keeps the modification time.
            let aside = aside_time(&entry.name);
            if aside.is_none() && !is_partial_name(&entry.name) {
                continue;
            }
            let path = format!("{version_dir}/{}", entry.name);
            if !is_plain_path(&path) || path == plan.partial {
                continue;
            }
            let Ok(stat) = seen.fs.lstat(&path).await else {
                continue;
            };
            // A time ahead of now is never old.
            let old = aside
                .or(stat.entry.modified)
                .is_some_and(|since| now.saturating_sub(since) >= PARTIAL_AGE_SECS);
            // The removal goes over the connection the file was looked at on,
            // and only while what the user confirmed holds: the same login and
            // the same guard.
            if stat.entry.kind == EntryKind::File && file_owned(&stat, &plan.account) && old {
                if self.still_confirmed(confirmed).await.is_err() {
                    return;
                }
                let _ = Self::run_fenced(seen, &sweep_argv(&path)).await;
            }
        }
    }

    /// One `lstat` of the helper's path: `Ok(None)` when the server says
    /// nothing is there, `Ok(Some)` for a regular file of the account with no
    /// group or other write bit, `Err` for anything else (a link, another
    /// account's file, a folder, an error). O(1) requests.
    async fn look_target(seen: &Seen) -> Result<Option<FileId>, ()> {
        match seen.fs.lstat(&seen.plan.path).await {
            Ok(stat)
                if stat.entry.kind == EntryKind::File
                    && file_trusted(&stat, &seen.plan.account) =>
            {
                Ok(Some(FileId::of(&stat)))
            }
            Err(FsError::NotFound(_)) => Ok(None),
            Ok(_) | Err(_) => Err(()),
        }
    }

    /// The file an offer replaces: a trusted file at the path where no
    /// verified helper is. The offer and the install's digest both take it
    /// from here. Read-only.
    async fn failed_file(seen: &Seen) -> Option<FileId> {
        Self::look_target(seen).await.ok().flatten()
    }

    /// Looks at the target right before the publish. A file is replaced only
    /// while it is the one the offer named: the same identity, its check
    /// (`<path> version`, run under the install's fence) failing again now,
    /// and the same identity after that run. Anything else leaves it as it is.
    async fn inspect(&self, seen: &Seen) -> TargetFile {
        let found = match Self::look_target(seen).await {
            Ok(None) => return TargetFile::Absent,
            Ok(Some(found)) => found,
            Err(()) => return TargetFile::Unsafe,
        };
        if seen.plan.replaces != Some(found) || !self.fails_again(seen, &seen.plan.path).await {
            return TargetFile::Changed;
        }
        match Self::look_target(seen).await {
            Ok(Some(again)) if again == found => TargetFile::Failed(found),
            Ok(_) => TargetFile::Changed,
            Err(()) => TargetFile::Unsafe,
        }
    }

    /// Whether `<path> version` fails now, as the check that found it failed
    /// did: it ran, and did not print this app's version and protocol. A run
    /// that could not reach the host is not a failed check.
    async fn fails_again(&self, seen: &Seen, path: &str) -> bool {
        match Self::run_fenced(seen, &version_argv(path)).await {
            Ok(output) => {
                output.truncated
                    || exec_verdict(&self.version, output.code, &output.stdout, &output.stderr)
                        != ExecVerdict::Ok
            }
            Err(ExecError::Spawn(text)) => {
                exec_verdict(&self.version, None, b"", text.as_bytes()) != ExecVerdict::Ok
            }
            Err(_) => false,
        }
    }

    /// Runs `path version`. The staged file's run goes under the fence; the
    /// final run of the published helper writes nothing and does not.
    async fn verdict(&self, seen: &Seen, path: &str, fenced: bool) -> ExecVerdict {
        let ran = if fenced {
            Self::run_fenced(seen, &version_argv(path)).await
        } else {
            Self::run(seen.link.as_ref(), &version_argv(path)).await
        };
        match ran {
            Ok(output) if !output.truncated => {
                exec_verdict(&self.version, output.code, &output.stdout, &output.stderr)
            }
            Err(ExecError::Spawn(text)) => exec_verdict(&self.version, None, b"", text.as_bytes()),
            Ok(_) | Err(_) => ExecVerdict::Bad,
        }
    }

    /// Moves the file at the target to a new name in its folder with one
    /// `rename(2)`, then looks at what moved: only the failed file the offer
    /// named, still failing its check there, is replaced. Nobody else writes
    /// that name, so what is seen there stays what was moved. O(1) requests.
    async fn move_aside(&self, seen: &Seen) -> Event {
        let plan = &seen.plan;
        let version_dir = plan.folders.last().unwrap_or(&plan.home);
        let to = format!(
            "{version_dir}/{}",
            new_aside_name(self.clock.unix_ms() / 1000)
        );
        let found = match seen.fs.move_to_new(&plan.path, &to).await {
            Ok(()) => self.look_aside(seen, &to).await,
            Err(FsError::NotFound(_)) => Aside::Gone,
            // A reply lost after the server moved it leaves the file there.
            Err(_) => match seen.fs.lstat(&to).await {
                Err(FsError::NotFound(_)) => Aside::Failed,
                Ok(_) | Err(_) => Aside::Unknown,
            },
        };
        Event::MovedAside { to, found }
    }

    /// What the file moved aside to `at` is: the named failed file, or
    /// another. O(1) requests and one command.
    async fn look_aside(&self, seen: &Seen, at: &str) -> Aside {
        match seen.fs.lstat(at).await {
            Ok(stat)
                if stat.entry.kind == EntryKind::File
                    && file_trusted(&stat, &seen.plan.account)
                    && seen.plan.replaces == Some(FileId::of(&stat)) =>
            {
                if self.fails_again(seen, at).await {
                    Aside::Named
                } else {
                    Aside::Other
                }
            }
            Ok(_) => Aside::Other,
            Err(FsError::NotFound(_)) => Aside::Gone,
            Err(_) => Aside::Unknown,
        }
    }

    /// Links the partial to the target, which the server refuses while
    /// anything is there. O(1) requests.
    async fn publish(&self, seen: &Seen, stage: &mut Option<Box<dyn ProjectStage>>) -> Published {
        let Some(held) = stage.take() else {
            return Published::Failed { left: false };
        };
        match held.publish_linked(&seen.plan.path).await {
            Ok(removed) => {
                if !removed {
                    // A second name of the published helper: a later sweep
                    // removes it once it is old.
                    tracing::warn!("the staged name of a published guard helper remains");
                }
                Published::Done
            }
            // The adapter says in its error when it could not remove the
            // staged file, and where it is.
            Err(error @ FsError::AlreadyExists(_)) => Published::Taken {
                left: may_remain(&error),
            },
            Err(error) => Published::Failed {
                left: may_remain(&error),
            },
        }
    }

    /// Links the file moved aside to `aside` back to the target, which the
    /// server refuses while anything is there: a file that arrived meanwhile
    /// is never replaced. O(1) requests.
    async fn put_back(seen: &Seen, aside: &str) -> PutBack {
        match seen.fs.link_no_replace(aside, &seen.plan.path).await {
            Ok(()) => PutBack::Back,
            Err(FsError::AlreadyExists(_)) => PutBack::Taken,
            Err(_) => PutBack::Failed,
        }
    }

    /// Removes the moved-aside name `aside`, which only this install uses.
    /// The file stays where another name holds it. One command.
    async fn clear(seen: &Seen, aside: &str) -> bool {
        matches!(
            Self::run_fenced(seen, &sweep_argv(aside)).await,
            Ok(output) if output.code == Some(0)
        )
    }
}

/// The adapter's error says its own cleanup failed: the staged file may remain.
fn may_remain(error: &FsError) -> bool {
    error.to_string().contains(crate::ports::STAGE_MAY_REMAIN)
}

/// `outcome`, naming the partial when `event` says the step left it behind.
fn left_behind(event: &Event, partial: &str, outcome: InstallOutcome) -> InstallOutcome {
    if event.left_partial() {
        InstallOutcome::Left {
            path: partial.to_owned(),
            cause: Box::new(outcome),
        }
    } else {
        outcome
    }
}

/// The noexec mark of a plan: the login, account, version and path it holds.
fn noexec_mark(plan: &Plan) -> Unsupported {
    Unsupported {
        binding: plan.binding.clone(),
        account: plan.account.clone(),
        version: plan.version.clone(),
        path: plan.path.clone(),
    }
}

/// What the install does on the host, in the order it does it, as the dialog
/// lists it and the record keeps it: every request that changes the host and
/// every command, from the same words and constants the steps run, with the
/// staged write as the file adapter says it runs. The partial file is named by
/// [`NEW_PARTIAL`], and the moved-aside file by [`NEW_ASIDE`]. O(folders +
/// length of the paths).
fn steps(seen: &Seen) -> Vec<HostAction> {
    let plan = &seen.plan;
    let version_dir = plan.folders.last().unwrap_or(&plan.home);
    let partial = format!("{version_dir}/{}", partial_name(NEW_PARTIAL));
    let old = format!("{version_dir}/{}", partial_name(OLD_PARTIAL));
    let old_aside = format!("{version_dir}/{}", aside_name(OLD_ASIDE));
    let path = &plan.path;
    let mut steps: Vec<HostAction> = plan
        .folders
        .iter()
        .map(|folder| {
            HostAction::new(
                Transport::Sftp,
                format!("mkdir {folder}, mode {DIR_MODE:04o}"),
            )
            .when("only if it is missing")
        })
        .collect();
    steps.push(
        HostAction::new(Transport::Exec, sweep_argv(&old).join(" ")).when(format!(
            "for each file an earlier install left whose name is exactly that, with \
             {PARTIAL_DIGITS} lower-case hex digits and nothing after them, at least {} minutes \
             old, a regular file of the account, never a link",
            PARTIAL_AGE_SECS / 60
        )),
    );
    steps.push(
        HostAction::new(Transport::Exec, sweep_argv(&old_aside).join(" ")).when(format!(
            "for each file an earlier install moved aside whose name is exactly that, the \
             seconds in decimal and {PARTIAL_DIGITS} lower-case hex digits and nothing after \
             them, at least {} minutes after the time in its name, a regular file of the \
             account, never a link",
            PARTIAL_AGE_SECS / 60
        )),
    );
    steps.extend(
        seen.fs
            .staged_write_actions(&partial, plan.size, Some(FILE_MODE)),
    );
    steps.extend([
        HostAction::new(
            Transport::Sftp,
            format!("chmod {FILE_MODE:04o} {partial}, through its open handle"),
        ),
        HostAction::new(Transport::Sftp, format!("close {partial}")),
        HostAction::new(
            Transport::Sftp,
            format!(
                "read {partial} back and compare its SHA-256 with sha256:{}",
                plan.sha256
            ),
        ),
        HostAction::new(Transport::Exec, version_argv(&partial).join(" ")),
    ]);
    let link = |from: &str, why: String| {
        HostAction::new(
            Transport::Sftp,
            format!("hardlink@openssh.com {from} {path}"),
        )
        .when(why)
    };
    let unlink_partial = HostAction::new(Transport::Sftp, format!("remove {partial}")).when(
        format!("right after the link, while {partial} and {path} still show the same file"),
    );
    match plan.replaces {
        None => steps.extend([
            link(
                &partial,
                format!(
                    "only if nothing is at {path}: the server refuses the link if anything is \
                     there by then, and the install stops and leaves it"
                ),
            ),
            unlink_partial,
        ]),
        Some(id) => {
            let aside = format!("{version_dir}/{}", aside_name(NEW_ASIDE));
            let that = format!(
                "the file that failed its check ({}), a regular file of the account with no \
                 group or other write bit",
                id.describe()
            );
            steps.extend([
                HostAction::new(Transport::Exec, version_argv(path).join(" ")).when(format!(
                    "right before the move, only while {path} is still {that}"
                )),
                HostAction::new(
                    Transport::Sftp,
                    format!("posix-rename@openssh.com {path} {aside}"),
                )
                .when(format!(
                    "only if {path} is still {that} and its check failed again just before, \
                     and nothing is at {aside}; this moves whatever is at {path} when it runs"
                )),
                HostAction::new(Transport::Exec, version_argv(&aside).join(" "))
                    .when(format!("only if what moved is still {that}")),
                link(
                    &partial,
                    format!(
                        "only if what moved is {that} and its check failed again there: the \
                         server refuses the link if anything is at {path} by then, and the \
                         install stops and leaves it"
                    ),
                ),
                unlink_partial,
                link(
                    &aside,
                    format!(
                        "only if what moved is another file, or the link of {partial} failed: \
                         it goes back, the same file; the server refuses the link if anything \
                         is at {path} by then, and then another file stays at {aside} and the \
                         install names it"
                    ),
                ),
                HostAction::new(Transport::Exec, sweep_argv(&aside).join(" ")).when(format!(
                    "after the helper is linked, or after another install's file was found \
                     at {path}, or after what moved went back; a file another name holds stays"
                )),
            ]);
        }
    }
    steps.extend([
        HostAction::new(Transport::Exec, version_argv(path).join(" ")),
        HostAction::new(Transport::Sftp, format!("remove {partial}")).when(
            "only if the install stops after the file was created and the file is still there",
        ),
    ]);
    steps
}

/// The read-only lookups, in summary: what the offer and the install read
/// from the host and the locator runs, none of which changes it. O(folders).
fn lookups(plan: &Plan) -> Vec<HostAction> {
    let version_dir = plan.folders.last().unwrap_or(&plan.home);
    let guard = plan
        .folders
        .get(HELPER_FOLDER.split('/').count() - 1)
        .unwrap_or(&plan.home);
    let partial = format!("{version_dir}/{}", partial_name(NEW_PARTIAL));
    let path = &plan.path;
    let again = "before this dialog, and again when the install starts";
    vec![
        HostAction::new(Transport::Exec, UNAME.join(" ")).when(again),
        HostAction::new(Transport::Exec, ID.join(" ")).when(again),
        HostAction::new(
            Transport::Sftp,
            "realpath . and realpath of the home folder",
        )
        .when(again),
        HostAction::new(
            Transport::Sftp,
            format!(
                "lstat {} and each folder down to {version_dir}, and {path}",
                plan.home
            ),
        ),
        HostAction::new(
            Transport::Sftp,
            format!(
                "list {guard} for older versions, and {version_dir} for earlier partial and \
                 moved-aside files, each looked at with lstat"
            ),
        ),
        HostAction::new(
            Transport::Sftp,
            format!(
                "stat {partial} while it is written, lstat {path} before the link, and again \
                 after its check when the install replaces it, lstat {partial} and {path} after \
                 the link, and when the install replaces, lstat the moved-aside name before \
                 and after the move"
            ),
        ),
        HostAction::new(Transport::Exec, version_argv(path).join(" ")).when(format!(
            "before this dialog, only when a file of the account is at {path}"
        )),
    ]
}

fn map_open(error: &FsError) -> Unavailable {
    match error {
        FsError::Unsupported(_) => Unavailable::WindowsHost,
        _ => Unavailable::NoLink,
    }
}

/// What a read-only look at the host found where no verified helper is.
enum Look {
    /// What the host shows now, said before any kept mark: an unsafe folder,
    /// a file that is not a private one of the account, a look that failed.
    Shown(Unavailable),
    /// A private file of the account stands at the path and did not verify.
    Unverified,
    /// No file: why, and whether an older version is there.
    Missing(Unavailable, bool),
}

/// A real directory of the account with no group or other write bit. `lstat`
/// does not follow a link, so a link is not a directory here. O(1).
fn folder_trusted(stat: &FsStat, account: &str) -> bool {
    stat.entry.kind == EntryKind::Dir
        && stat.entry.uid.is_some_and(|uid| uid.to_string() == account)
        && stat.entry.mode.is_some_and(|mode| mode & 0o022 == 0)
}

/// A file of the account. O(1).
fn file_owned(stat: &FsStat, account: &str) -> bool {
    stat.entry.uid.is_some_and(|uid| uid.to_string() == account)
}

/// A file of the account with no group or other write bit. O(1).
fn file_trusted(stat: &FsStat, account: &str) -> bool {
    stat.entry.uid.is_some_and(|uid| uid.to_string() == account)
        && stat.entry.mode.is_some_and(|mode| mode & 0o022 == 0)
}

/// [`PARTIAL_DIGITS`] random lower-case hex digits.
fn random_hex() -> String {
    use rand::RngExt as _;
    format!(
        "{:0width$x}",
        rand::rng().random::<u64>(),
        width = PARTIAL_DIGITS
    )
}

impl ExpectedHelper for HelperInstaller {
    fn expected<'a>(
        &'a self,
        host: &'a HostId,
    ) -> BoxFuture<'a, Result<super::core::Expected, Unavailable>> {
        Box::pin(async move {
            // The launch gate says what `status` says: one diagnosis.
            let seen = self.see(host).await?;
            match self.diagnose(&seen).await {
                Ok(_) => Ok(expected(seen.target, &seen.bundled)),
                Err((why, _)) => Err(why),
            }
        })
    }
}
