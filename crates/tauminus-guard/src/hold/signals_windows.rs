// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What the holder hears besides its sockets, on Windows: that its program
//! ended, and that someone asks it to stop. Threads that wait for these say
//! so on a socket the loop waits on.
//!
//! `hold-stop` asks by setting the event [`stop_event`] names, as SIGTERM
//! asks on Unix. Only processes of this account may set it. Its name has the
//! holder's start in it: any account may make a name in session 0 first, and
//! one made ahead for a number would keep every holder with that number from
//! starting.

use std::io::{self, Read as _, Write as _};
use std::sync::{Mutex, PoisonError};

use super::os::{self, AsSource as _, Source, Stream};
use crate::winsys::Event;

/// The end a waiting thread writes to.
static NOTIFY: Mutex<Option<Stream>> = Mutex::new(None);

/// What a waiting thread writes.
const CHILD: u8 = 1;
const STOP: u8 = 2;

/// The name of the event that asks holder `pid` to stop, while it runs.
pub(super) fn stop_event(pid: u32) -> Option<String> {
    Some(stop_event_of(pid, crate::sys::noted_start(pid)?))
}

/// The name of the event of the holder `pid` that started at `start`.
pub(super) fn stop_event_of(pid: u32, start: u64) -> String {
    format!("tauminus-hold-stop-{pid}-{start}")
}

/// What came since the last look.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Came {
    /// A child ended.
    pub(super) child: bool,
    /// The holder should end: its stop event was set.
    pub(super) terminate: bool,
}

#[derive(Debug)]
pub(super) struct Signals {
    wake: Stream,
}

impl Signals {
    pub(super) fn new() -> io::Result<Self> {
        let (wake, notify) = os::pair()?;
        wake.set_nonblocking(true)?;
        *NOTIFY.lock().unwrap_or_else(PoisonError::into_inner) = Some(notify);
        hear_stop()?;
        Ok(Self { wake })
    }

    pub(super) fn fd(&self) -> Source<'_> {
        self.wake.source()
    }

    pub(super) fn take(&self) -> Came {
        let mut buffer = [0; 64];
        let mut came = Came::default();
        while let Ok(n @ 1..) = (&self.wake).read(&mut buffer) {
            came.child |= buffer[..n].contains(&CHILD);
            came.terminate |= buffer[..n].contains(&STOP);
        }
        came
    }
}

/// Waits for `hold-stop`, once for this process, which has one holder.
fn hear_stop() -> io::Result<()> {
    static HEARS: Mutex<bool> = Mutex::new(false);
    let mut hears = HEARS.lock().unwrap_or_else(PoisonError::into_inner);
    if *hears {
        return Ok(());
    }
    let name = stop_event(std::process::id())
        .ok_or_else(|| io::Error::other("this process has no start time"))?;
    let stop = Event::create(&name)?;
    std::thread::Builder::new()
        .name("hold-stop".into())
        .spawn(move || {
            stop.wait();
            say(STOP);
        })?;
    *hears = true;
    Ok(())
}

/// Says that a child ended.
pub(super) fn notify() {
    say(CHILD);
}

fn say(what: u8) {
    if let Some(notify) = &*NOTIFY.lock().unwrap_or_else(PoisonError::into_inner) {
        let _ = (&*notify).write_all(&[what]);
    }
}
