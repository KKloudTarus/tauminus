// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Seams for the integration tests, which reach the crate only through its
//! public API. Built only with the `testing` feature, which the integration
//! tests enable through a dev-dependency on this crate.
//!
//! A registered hook is keyed by a step and a remote path and runs only for
//! them, so tests that run at once do not see each other's hooks. With
//! none registered, a call is one lock of an empty map.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

type Hook = Box<dyn FnMut() + Send>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Step {
    /// The new file is in place of another one, which is still aside and is
    /// about to be deleted or, when the user chose to replace it, left there.
    EndSwap,
    /// An exclusive move finished, before its SFTP namespace marker is removed.
    MovedFile,
    /// The approved content fingerprint is ready; capture has not started.
    BeforeApprovedMove,
    /// The helper confirmed an operation; its SFTP marker is still present.
    BeforeMarkerCleanup,
    BeforeMarkerOpen,
    AfterMarkerOpen,
    BeforeFileMoveCapability,
    /// The stage is complete; its resume record is still in place.
    BeforePublication,
    /// No move happened; the stage is about to be opened to be copied.
    BeforeFreeCopy,
    /// The outcome is known; no local or remote cleanup has started.
    AfterPublication,
}

static HOOKS: Mutex<Option<HashMap<(Step, String), Hook>>> = Mutex::new(None);

/// Runs `hook` each time a new file is in place at `path` and the one it
/// replaced is about to be deleted or left aside, until the guard is dropped.
/// It runs on the async task, so it must be quick and must not block on the
/// server the file is on.
#[must_use = "the hook is removed when the guard is dropped"]
pub fn before_swap_ends(path: &str, hook: impl FnMut() + Send + 'static) -> HookGuard {
    register(Step::EndSwap, path, hook)
}

/// Runs after an exclusive file move, before removing its namespace marker.
/// `path` is the source name before the move. The callback must not block.
#[must_use = "the hook is removed when the guard is dropped"]
pub fn after_file_moved(path: &str, hook: impl FnMut() + Send + 'static) -> HookGuard {
    register(Step::MovedFile, path, hook)
}

/// Runs after comparing the approved bytes and before the checked native move.
#[must_use = "the hook is removed when the guard is dropped"]
pub fn before_approved_move(path: &str, hook: impl FnMut() + Send + 'static) -> HookGuard {
    register(Step::BeforeApprovedMove, path, hook)
}

/// Runs after a probe or move is confirmed and before removing its marker.
/// `path` is the destination name passed to the helper.
#[must_use = "the hook is removed when the guard is dropped"]
pub fn before_file_marker_cleanup(path: &str, hook: impl FnMut() + Send + 'static) -> HookGuard {
    register(Step::BeforeMarkerCleanup, path, hook)
}

/// Runs just before SFTP OPEN of a move marker in `parent`.
#[must_use = "the hook is removed when the guard is dropped"]
pub fn before_file_marker_open(parent: &str, hook: impl FnMut() + Send + 'static) -> HookGuard {
    register(Step::BeforeMarkerOpen, parent, hook)
}

/// Runs after SFTP answers that OPEN, including an ordinary refusal.
#[must_use = "the hook is removed when the guard is dropped"]
pub fn after_file_marker_open(parent: &str, hook: impl FnMut() + Send + 'static) -> HookGuard {
    register(Step::AfterMarkerOpen, parent, hook)
}

/// Runs before a free-name publication checks helper capabilities for `target`.
#[must_use = "the hook is removed when the guard is dropped"]
pub fn before_file_move_capability(target: &str, hook: impl FnMut() + Send + 'static) -> HookGuard {
    register(Step::BeforeFileMoveCapability, target, hook)
}

/// Runs before a completed stage is given the free name `target`.
#[must_use = "the hook is removed when the guard is dropped"]
pub fn before_publication(target: &str, hook: impl FnMut() + Send + 'static) -> HookGuard {
    register(Step::BeforePublication, target, hook)
}

/// Runs before a stage that was not moved to `target` is copied there.
#[must_use = "the hook is removed when the guard is dropped"]
pub fn before_free_copy(target: &str, hook: impl FnMut() + Send + 'static) -> HookGuard {
    register(Step::BeforeFreeCopy, target, hook)
}

/// Runs once the publication at `target` ended, before anything is cleaned.
#[must_use = "the hook is removed when the guard is dropped"]
pub fn after_publication(target: &str, hook: impl FnMut() + Send + 'static) -> HookGuard {
    register(Step::AfterPublication, target, hook)
}

fn register(step: Step, path: &str, hook: impl FnMut() + Send + 'static) -> HookGuard {
    let key = (step, path.to_owned());
    HOOKS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_or_insert_with(HashMap::new)
        .insert(key.clone(), Box::new(hook));
    HookGuard(key)
}

/// Removes the hook it was returned for when dropped.
#[derive(Debug)]
pub struct HookGuard((Step, String));

impl Drop for HookGuard {
    fn drop(&mut self) {
        if let Some(hooks) = HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
        {
            hooks.remove(&self.0);
        }
    }
}

pub(crate) fn reached(step: Step, path: &str) {
    let mut hooks = HOOKS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(hook) = hooks
        .as_mut()
        .and_then(|hooks| hooks.get_mut(&(step, path.to_owned())))
    {
        hook();
    }
}
