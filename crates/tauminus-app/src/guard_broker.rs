// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The guard broker of a guarded host and the install of its helper
//! (ADR 0045, ADR 0043, ADR 0038; spec 27-R4, 27-R5, 4.5-R6, 25.7).
//!
//! # What is here
//!
//! - [`GuardBroker`] runs one exec channel per guarded host, holds the helper's
//!   broker on it, writes the policy snapshot and heartbeats, writes a new
//!   snapshot when the policy revision changes (which ends every held call),
//!   and turns the broker's `held` frames into a stream of [`Approval`]s for
//!   the view. A reply carries the request id and the revision.
//! - [`HelperInstaller`] reports what the host has (`status`) and, only on the
//!   user's yes, uploads the helper over SFTP (`install`).
//!
//! # State of one host
//!
//! ```text
//! helper:   no helper -> (user yes, consent recorded) installing -> installed
//!           no helper | installed (older version) -> helper too old
//!           installing --checksum differs--> no helper (partial removed, reported)
//!           installing --cannot run--> unsupported (noexec), partial removed
//!           Windows, other target, no bundled build -> unsupported
//! broker:   none -> starting -> live -> channel closed -> (backoff) -> starting
//!           live --policy revision up--> live (held calls denied)
//!           starting | live --helper mismatch, folder-unsafe--> needs attention
//!           any --stop | host removed | newer link incarnation--> none
//! ```
//!
//! Inputs and what each does:
//!
//! | Event | Effect |
//! |---|---|
//! | user consent | the record is written, then the upload may start |
//! | upload done | read back and compared with the bundled SHA-256 |
//! | checksum mismatch | the partial file is removed, nothing is renamed, the user is told |
//! | helper replaced on the host | the broker's `hello` digest differs from the bundled one: the run closes |
//! | link up | `start(host, incarnation)` opens a channel |
//! | link down | the channel ends; every held call is withdrawn, the table is empty |
//! | host removed, restored under the same id | the older incarnation is a no-op; the newer one replaces the run |
//! | guard turned on or off | a policy with `active` set accordingly, at the next revision |
//! | policy revision | a `policy` frame; held calls are withdrawn first |
//! | reply | written only if its id and revision match a held call of this run |
//! | heartbeat timeout | no frame in 15 s closes the run |
//!
//! # Invariants
//!
//! 1. A held approval is never honoured after a policy change or a channel
//!    close (`core::Core`, invariants 1 to 3).
//! 2. A reply is applied only if its id and revision match. An id names a run
//!    (`ApprovalId`), and a run number is never reused.
//! 3. A decision never survives a reconnect: a new channel starts with an empty
//!    table, the first policy and no registered agent, and nothing is replayed.
//! 4. Nothing is written to a host without a consent record, and nothing is
//!    written by a background path: only `HelperInstaller::install`, called for a
//!    click, writes (`install::Install`).
//! 5. The check is fail-closed: a host with no live broker is
//!    [`Availability::Unavailable`], and a run that ends at any step denies.
//! 6. Registries are keyed by the link incarnation of `HostLinks`: a smaller
//!    number is a no-op, a larger one replaces the run, and a task's end clears
//!    its entry only if it still is the entry's task (`hub::TaskEnd`).
//!
//! # Concurrency
//!
//! One std mutex ([`hub::Hub`]) guards the slots, the delivered approvals and
//! the subscribers. Nothing is awaited under it and nothing is spawned under
//! it: a task is reserved under the lock, spawned after it, and its abort handle
//! is attached under the lock again if the reservation is still current.
//! Items a replaced run produced are dropped under the same lock before they
//! are applied (`Hub::deliver` checks the slot's task and run).
//!
//! # What `M6-06` and `M6-07` use
//!
//! - [`GuardBroker::availability`] answers "is a verified helper and a live
//!   broker available for this guarded host". `Live` carries the run, the socket
//!   and the spool path the hook is written with (`--socket`, `--spool`).
//!   Anything else denies the launch with its reason.
//! - [`GuardBroker::start`] opens the channel for a link incarnation;
//!   [`GuardBroker::stop`] ends it when the last agent ended.
//! - [`GuardBroker::register`] and [`GuardBroker::unregister`] put an agent
//!   key with the broker before its launch and after its end.
//! - [`GuardBroker::subscribe`] is the stream of approvals;
//!   [`GuardBroker::reply`] answers one.
//!
//! The launch plan does not call any of this yet: the refusal of agents on
//! guarded hosts stays until `M6-06` wires it.

pub mod core;
pub mod held;
pub mod wire;

#[cfg(test)]
mod tests;

pub use self::core::{Approval, ApprovalId, Expected, Snapshot, Why};
