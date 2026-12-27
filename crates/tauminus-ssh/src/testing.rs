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
    /// The recovery of a cut file replacement has read the target back and is
    /// about to check it again.
    VerifyRead,
    /// A file replacement is recorded as published and is about to delete the
    /// file it moved aside.
    RemoveOriginal,
}

static HOOKS: Mutex<Option<HashMap<(Step, String), Hook>>> = Mutex::new(None);

/// Runs `hook` each time the recovery of a cut file replacement has read
/// the file at `path` back and is about to check it again, until the guard
/// is dropped. It runs on the async task, so it must be quick and must
/// not block on the server it is checked against.
#[must_use = "the hook is removed when the guard is dropped"]
pub fn after_verify_read(path: &str, hook: impl FnMut() + Send + 'static) -> HookGuard {
    register(Step::VerifyRead, path, hook)
}

/// Runs `hook` each time a replacement of the file at `path` is recorded as
/// published and is about to delete the original, until the guard is dropped.
/// The same limits hold as for [`after_verify_read`].
#[must_use = "the hook is removed when the guard is dropped"]
pub fn before_original_removed(path: &str, hook: impl FnMut() + Send + 'static) -> HookGuard {
    register(Step::RemoveOriginal, path, hook)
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
