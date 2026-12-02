// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Placing a discovered session in a project (spec 6.1 and 6.2, ADR 0044).
//!
//! The rules, in order:
//!
//! 1. A mapping the user confirmed wins, and a later `cd` never moves it.
//! 2. Otherwise each window's start directory is matched against the projects
//!    of the session's own host, never another host's.
//! 3. Paths compare on directory boundaries after normalising for the host's
//!    OS, with `~` resolved to the host's home. The deepest root wins.
//! 4. A project is suggested only when every window points to the same one.
//!
//! The Home project is not in the [`ProjectList`], so matching never returns
//! it. Only a confirmed mapping places a session there.

use std::collections::BTreeMap;
use std::fmt;

use crate::project::{HostPath, HostRef, OsFamily, PathError, Project, ProjectId, ProjectList};
use crate::runtime::SessionKey;

/// One window of a discovered session, as the runtime reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Window {
    pub index: u32,
    pub name: String,
    /// The directory the window started in, as the host wrote it. Matching
    /// uses this one (6.1-R3).
    pub start_dir: Option<String>,
    /// The foreground process's directory when the OS reports it. Shown in
    /// Assign session, never matched: a `cd` moves nothing.
    pub current_dir: Option<String>,
}

/// A tmux or Herdr session seen on a host before it is assigned (1-R7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredSession {
    pub key: SessionKey,
    pub name: String,
    /// How the session's host writes paths.
    pub os: OsFamily,
    /// The home folder of the account the runtime runs as, for `~`.
    pub home: Option<HostPath>,
    pub windows: Vec<Window>,
}

/// Why a session is Unassigned. [`fmt::Display`] is the text the group shows
/// under the host (6.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnassignedReason {
    NoWindows,
    NoDirectory { window: u32 },
    HomeUnknown { window: u32 },
    BadDirectory { window: u32, error: PathError },
    Outside { window: u32 },
    Span { projects: usize },
}

impl fmt::Display for UnassignedReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoWindows => f.write_str("The session has no windows"),
            Self::NoDirectory { window } => {
                write!(f, "Window {window} has no working directory")
            }
            Self::HomeUnknown { window } => {
                write!(
                    f,
                    "Window {window} starts in ~ and the home folder is unknown"
                )
            }
            Self::BadDirectory { window, error } => {
                write!(f, "Window {window} has an unusable directory: {error}")
            }
            Self::Outside { window } => write!(f, "Window {window} is outside every project"),
            Self::Span { projects } => write!(f, "Windows span {projects} projects"),
        }
    }
}

/// Where a session goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Placement {
    /// `confirmed` is true for a mapping the user made, false for a match the
    /// app suggests.
    Project {
        id: ProjectId,
        confirmed: bool,
    },
    Unassigned {
        reason: UnassignedReason,
    },
}

/// Resolves a directory the host wrote: `~` and `~/x` against `home`,
/// everything else as an absolute path. O(length).
fn resolve(
    os: OsFamily,
    home: Option<&HostPath>,
    window: u32,
    text: &str,
) -> Result<HostPath, UnassignedReason> {
    let rest = match text.strip_prefix('~') {
        Some("") => Some(""),
        Some(r) if r.starts_with('/') || (os == OsFamily::Windows && r.starts_with('\\')) => {
            Some(r)
        }
        _ => None,
    };
    let parsed = match rest {
        Some(rest) => {
            let Some(home) = home else {
                return Err(UnassignedReason::HomeUnknown { window });
            };
            HostPath::parse(os, &format!("{}{}{rest}", home.as_str(), sep(os)))
        }
        None => HostPath::parse(os, text),
    };
    parsed.map_err(|error| UnassignedReason::BadDirectory { window, error })
}

fn sep(os: OsFamily) -> char {
    match os {
        OsFamily::Posix => '/',
        OsFamily::Windows => '\\',
    }
}

/// The deepest of `roots` that contains `path`. Roots with one folder (two
/// devices added it) tie, and the lower id wins so the answer is stable.
fn deepest<'a>(roots: &[&'a Project], path: &HostPath) -> Option<&'a Project> {
    roots
        .iter()
        .copied()
        .filter(|p| path.within(&p.path))
        .max_by(|a, b| {
            a.path
                .depth()
                .cmp(&b.path.depth())
                .then_with(|| b.id.cmp(&a.id))
        })
}

/// Places `session`.
///
/// A mapping in `confirmed` wins when its project is the Home project of
/// This computer, or a listed project on the session's host. A mapping to a
/// project that is gone or on another host is ignored, and the session is
/// matched as if it had none.
///
/// Complexity: O(n) to pick the host's projects out of the list, then
/// O(W x P x D) for W windows, P projects on the host and D path depth.
/// With 512 projects per host and 50 windows that is about 25 600 path
/// comparisons, under 1 ms. No trie is needed at this size.
#[must_use]
pub fn place(
    session: &DiscoveredSession,
    projects: &ProjectList,
    confirmed: &BTreeMap<SessionKey, ProjectId>,
) -> Placement {
    if let Some(id) = confirmed.get(&session.key) {
        let valid = if id.is_home() {
            session.key.host == HostRef::Local
        } else {
            projects.get(id).is_some_and(|p| p.host == session.key.host)
        };
        if valid {
            return Placement::Project {
                id: id.clone(),
                confirmed: true,
            };
        }
    }
    let unassigned = |reason| Placement::Unassigned { reason };
    if session.windows.is_empty() {
        return unassigned(UnassignedReason::NoWindows);
    }
    let roots: Vec<&Project> = projects.on_host(&session.key.host).collect();
    let mut found: Vec<&ProjectId> = Vec::new();
    for w in &session.windows {
        let Some(dir) = w.start_dir.as_deref().filter(|d| !d.is_empty()) else {
            return unassigned(UnassignedReason::NoDirectory { window: w.index });
        };
        let path = match resolve(session.os, session.home.as_ref(), w.index, dir) {
            Ok(path) => path,
            Err(reason) => return unassigned(reason),
        };
        match deepest(&roots, &path) {
            Some(p) => {
                if !found.contains(&&p.id) {
                    found.push(&p.id);
                }
            }
            None => return unassigned(UnassignedReason::Outside { window: w.index }),
        }
    }
    match found.as_slice() {
        [one] => Placement::Project {
            id: (*one).clone(),
            confirmed: false,
        },
        many => unassigned(UnassignedReason::Span {
            projects: many.len(),
        }),
    }
}

#[cfg(test)]
mod tests;
