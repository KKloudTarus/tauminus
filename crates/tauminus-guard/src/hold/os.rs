// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The sockets of a holder and the one wait over all it serves: `poll` on
//! Unix, `WSAPoll` on Windows, where everything waited for is a socket.

use std::io;
use std::time::Duration;

#[cfg(unix)]
pub(super) use std::os::unix::net::{UnixListener as Listener, UnixStream as Stream};
#[cfg(windows)]
pub(super) use uds_windows::{UnixListener as Listener, UnixStream as Stream};

/// What a wait looks at.
#[cfg(unix)]
pub(super) type Source<'a> = std::os::fd::BorrowedFd<'a>;
#[cfg(windows)]
pub(super) type Source<'a> = std::os::windows::io::BorrowedSocket<'a>;

/// Something a holder waits for.
pub(super) trait AsSource {
    fn source(&self) -> Source<'_>;
}

#[cfg(unix)]
impl<T: std::os::fd::AsFd> AsSource for T {
    fn source(&self) -> Source<'_> {
        self.as_fd()
    }
}

#[cfg(windows)]
impl AsSource for Stream {
    fn source(&self) -> Source<'_> {
        std::os::windows::io::AsSocket::as_socket(self)
    }
}

#[cfg(windows)]
impl AsSource for Listener {
    fn source(&self) -> Source<'_> {
        // `uds_windows` gives no `AsSocket` for a listener.
        crate::winsys::borrow_socket(self)
    }
}

/// What a holder does to its program. Each system does what comes closest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Act {
    /// The terminal is gone.
    HangUp,
    /// Ctrl+C. On Windows the holder types it instead.
    #[cfg(unix)]
    Interrupt,
    /// Asked to end. On Windows that is Ctrl+C too.
    #[cfg(unix)]
    Terminate,
    /// Ended at once.
    Kill,
    /// A stopped program goes on.
    Continue,
}

/// Two connected sockets of this process.
#[cfg(all(unix, test))]
pub(super) fn pair() -> io::Result<(Stream, Stream)> {
    Stream::pair()
}

/// The holder's own folder, where it makes [`pair`]s. The app starts it
/// with no environment, so it has no folder for temporary files.
#[cfg(windows)]
static PAIRS: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// Makes [`pair`]s in `folder`, which only this account may enter.
#[cfg(windows)]
pub(super) fn pairs_in(folder: &std::path::Path) {
    let _ = PAIRS.set(folder.to_owned());
}

/// Two connected sockets of this process. The listener is in a folder of this
/// account only, and gone once they are connected.
#[cfg(windows)]
pub(super) fn pair() -> io::Result<(Stream, Stream)> {
    let mut salt = [0; 8];
    crate::sys::random(&mut salt)?;
    let name = crate::sys::hex(&salt);
    let (folder, path) = if let Some(folder) = PAIRS.get() {
        (None, folder.join(format!("{name}.pair")))
    } else {
        let folder = std::env::temp_dir().join(format!("tm-{name}"));
        crate::sys::create_private_dir(&folder)?;
        let path = folder.join("p");
        (Some(folder), path)
    };
    let connected = (|| {
        let listener = Listener::bind(&path)?;
        let near = Stream::connect(&path)?;
        let (far, _) = listener.accept()?;
        Ok::<_, io::Error>((near, far))
    })();
    let _ = std::fs::remove_file(&path);
    if let Some(folder) = folder {
        let _ = std::fs::remove_dir(&folder);
    }
    let (near, far) = connected?;
    if crate::winsys::peer_pid(&far)? != std::process::id() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "another process connected",
        ));
    }
    Ok((near, far))
}

/// One thing to wait for, and whether it is ready once the wait is over.
#[derive(Debug)]
pub(super) struct Entry<'a> {
    source: Source<'a>,
    read: bool,
    write: bool,
    ready: bool,
}

impl<'a> Entry<'a> {
    /// Waits for `source` to have something to read, or room to write.
    pub(super) fn new(source: Source<'a>, read: bool, write: bool) -> Self {
        Self {
            source,
            read,
            write,
            ready: false,
        }
    }

    /// Whether there is something to read, or the other end is gone.
    pub(super) fn ready(&self) -> bool {
        self.ready
    }
}

/// Waits until one of `entries` is ready or `timeout` passed. `None` waits
/// for ever. An interrupted wait returns `Ok(0)`.
pub(super) fn wait(entries: &mut [Entry<'_>], timeout: Option<Duration>) -> io::Result<usize> {
    let ms = timeout.map(|left| u32::try_from(left.as_millis()).unwrap_or(u32::MAX));
    imp::wait(entries, ms)
}

#[cfg(unix)]
mod imp {
    use super::Entry;
    use nix::errno::Errno;
    use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
    use std::io;

    pub(super) fn wait(entries: &mut [Entry<'_>], ms: Option<u32>) -> io::Result<usize> {
        let mut fds: Vec<PollFd<'_>> = entries
            .iter()
            .map(|entry| {
                let mut flags = PollFlags::empty();
                flags.set(PollFlags::POLLIN, entry.read);
                flags.set(PollFlags::POLLOUT, entry.write);
                PollFd::new(entry.source, flags)
            })
            .collect();
        let timeout = ms.map_or(PollTimeout::NONE, |ms| {
            PollTimeout::try_from(ms.min(1 << 30)).unwrap_or(PollTimeout::MAX)
        });
        let count = match poll(&mut fds, timeout) {
            Ok(count) => count,
            Err(Errno::EINTR | Errno::EAGAIN) => return Ok(0),
            Err(error) => return Err(error.into()),
        };
        let any = PollFlags::POLLIN | PollFlags::POLLHUP | PollFlags::POLLERR | PollFlags::POLLNVAL;
        for (entry, fd) in entries.iter_mut().zip(&fds) {
            entry.ready = fd.revents().is_some_and(|events| events.intersects(any));
        }
        Ok(usize::try_from(count).unwrap_or(0))
    }
}

#[cfg(windows)]
mod imp {
    use super::Entry;
    use crate::winsys;
    use std::cell::RefCell;
    use std::io;
    use std::os::windows::io::AsRawSocket as _;
    use windows_sys::Win32::Networking::WinSock::{
        POLLERR, POLLHUP, POLLNVAL, POLLRDNORM, POLLWRNORM, WSAPOLLFD,
    };

    thread_local! {
        /// The entries asked for, by their place, and what is given to
        /// `WSAPoll`: kept from one wait to the next, so a wait reuses them
        /// instead of making new ones. The caller's own list of entries is
        /// its own.
        static ASKED: RefCell<(Vec<usize>, Vec<WSAPOLLFD>)> = const {
            RefCell::new((Vec::new(), Vec::new()))
        };
    }

    pub(super) fn wait(entries: &mut [Entry<'_>], ms: Option<u32>) -> io::Result<usize> {
        ASKED.with_borrow_mut(|(places, fds)| {
            places.clear();
            fds.clear();
            // A socket that waits for nothing is left out: WSAPoll refuses one.
            for (index, entry) in entries.iter_mut().enumerate() {
                entry.ready = false;
                if !entry.read && !entry.write {
                    continue;
                }
                let mut events = 0;
                if entry.read {
                    events |= POLLRDNORM;
                }
                if entry.write {
                    events |= POLLWRNORM;
                }
                fds.push(winsys::poll_entry(entry.source.as_raw_socket(), events)?);
                places.push(index);
            }
            if fds.is_empty() {
                // Nothing to wait for but the time.
                if let Some(ms) = ms {
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "no async runtime in the helper"
                    )]
                    std::thread::sleep(std::time::Duration::from_millis(u64::from(ms)));
                }
                return Ok(0);
            }
            let count = match winsys::poll(fds, ms) {
                Ok(count) => count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => return Ok(0),
                Err(error) => return Err(error),
            };
            let any = POLLRDNORM | POLLHUP | POLLERR | POLLNVAL;
            for (&index, fd) in places.iter().zip(fds.iter()) {
                entries[index].ready = fd.revents & any != 0;
            }
            Ok(count)
        })
    }
}
