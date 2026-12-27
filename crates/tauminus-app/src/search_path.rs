// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The `PATH` that programs on This computer are found with (ADR 0054).
//!
//! It is the app's own, except on a Mac when the app was opened from Finder,
//! the Dock or Launchpad: macOS then gives it four system folders, and the
//! `PATH` the user has in a terminal is read once from their login shell. The
//! adapter that reads it calls [`begin`]; whoever starts or looks for a
//! program asks here instead of reading the variable.

use std::ffi::OsString;
use std::sync::LazyLock;
use std::time::Duration;

use tauminus_domain::HostRef;
use tokio::sync::watch;
use tokio::time::Instant;

#[derive(Debug, PartialEq, Eq)]
enum State {
    /// The app's own `PATH` is the one to use.
    Own,
    /// Being read. Nobody waits longer than this.
    Reading(Instant),
    Read(OsString),
}

#[derive(Debug)]
struct SearchPath(watch::Sender<State>);

static THIS_COMPUTER: LazyLock<SearchPath> = LazyLock::new(SearchPath::new);

impl SearchPath {
    fn new() -> Self {
        Self(watch::Sender::new(State::Own))
    }

    fn begin(&self, limit: Duration) -> Reading<'_> {
        self.0.send_replace(State::Reading(Instant::now() + limit));
        Reading(self)
    }

    fn known(&self) -> Option<OsString> {
        match &*self.0.borrow() {
            State::Read(path) => Some(path.clone()),
            State::Own | State::Reading(_) => None,
        }
    }

    async fn settled(&self) -> Option<OsString> {
        let mut state = self.0.subscribe();
        let until = match &*state.borrow_and_update() {
            State::Reading(until) => Some(*until),
            State::Own | State::Read(_) => None,
        };
        if let Some(until) = until {
            let over = state.wait_for(|state| !matches!(state, State::Reading(_)));
            let _ = tokio::time::timeout_at(until, over).await;
        }
        self.known()
    }
}

/// The time during which [`settled`] waits. Dropping it without a result
/// leaves the app with its own `PATH`.
#[derive(Debug)]
#[must_use = "dropping it ends the wait with no result"]
pub struct Reading<'a>(&'a SearchPath);

impl Reading<'_> {
    pub fn found(self, path: OsString) {
        self.0.0.send_replace(State::Read(path));
    }
}

impl Drop for Reading<'_> {
    fn drop(&mut self) {
        self.0.0.send_if_modified(|state| {
            let unfinished = matches!(state, State::Reading(_));
            if unfinished {
                *state = State::Own;
            }
            unfinished
        });
    }
}

/// Says that the user's `PATH` is being read. Commands wait for the end of it,
/// or for `limit` when it does not end. A result that comes later still counts
/// for the commands after it.
pub fn begin(limit: Duration) -> Reading<'static> {
    THIS_COMPUTER.begin(limit)
}

/// The `PATH` to set for a program the app starts, once reading it is over.
/// `None` when the program should inherit the app's own. Whoever gives a
/// command a time limit of its own waits for [`ready`] first.
pub async fn settled() -> Option<OsString> {
    THIS_COMPUTER.settled().await
}

/// Waits until a command on `host` would start at once, so that the wait does
/// not count against its time.
pub async fn ready(host: &HostRef) {
    if *host == HostRef::Local {
        settled().await;
    }
}

/// The same as [`settled`] without the wait, for a caller that cannot: `None` also while it
/// is being read. For a caller that waited before, or need not.
#[must_use]
pub fn known() -> Option<OsString> {
    THIS_COMPUTER.known()
}

/// The `PATH` to look for a program in, without a wait.
#[must_use]
pub fn current() -> Option<OsString> {
    known().or_else(|| std::env::var_os("PATH"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn commands_wait_for_the_reading_and_get_what_it_found() {
        let search = SearchPath::new();
        assert_eq!(search.settled().await, None);

        let reading = search.begin(Duration::from_secs(600));
        assert_eq!(search.known(), None);
        let (path, ()) = tokio::join!(search.settled(), async {
            tokio::task::yield_now().await;
            reading.found("/opt/homebrew/bin:/bin".into());
        });
        assert_eq!(path.as_deref(), Some("/opt/homebrew/bin:/bin".as_ref()));
        assert_eq!(search.known(), path);
    }

    #[tokio::test]
    async fn a_reading_that_fails_lets_commands_go_on_with_the_own_path() {
        let search = SearchPath::new();
        let reading = search.begin(Duration::from_secs(600));
        let (path, ()) = tokio::join!(search.settled(), async {
            tokio::task::yield_now().await;
            drop(reading);
        });
        assert_eq!(path, None);
    }

    #[tokio::test(start_paused = true)]
    async fn nobody_waits_longer_than_the_limit_and_a_late_result_counts() {
        let search = SearchPath::new();
        let start = Instant::now();
        let reading = search.begin(Duration::from_secs(13));
        assert_eq!(search.settled().await, None);
        assert_eq!(start.elapsed(), Duration::from_secs(13));
        assert_eq!(search.settled().await, None);
        assert_eq!(start.elapsed(), Duration::from_secs(13));
        reading.found("/late".into());
        assert_eq!(search.settled().await.as_deref(), Some("/late".as_ref()));
    }
}
