// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Reaching a holder on Windows. Its socket is an `AF_UNIX` one, which tokio
//! does not open on Windows: one shared thread carries the bytes for every
//! held socket and offers each to the app as an in-memory stream, as on Unix.
#![expect(
    unsafe_code,
    reason = "the process at the other end of a socket, its account, the shared wait and Toolhelp have only Win32 calls"
)]

use std::collections::{HashMap, VecDeque};
use std::fs::OpenOptions;
use std::io::{self, Read as _, Write as _};
use std::net::{Shutdown, UdpSocket};
use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::os::windows::io::{
    AsRawHandle as _, AsRawSocket as _, FromRawHandle as _, OwnedHandle, RawSocket,
};
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::task::{Context, Poll, Waker};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use uds_windows::UnixStream;
use windows_sys::Win32::Foundation::{HANDLE, LocalFree};
use windows_sys::Win32::Networking::WinSock::{
    POLLERR, POLLHUP, POLLNVAL, POLLRDNORM, POLLWRNORM, SIO_AF_UNIX_GETPEERPID, SOCKET_ERROR,
    WSAGetLastError, WSAIoctl, WSAPOLLFD, WSAPoll,
};
use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, DACL_SECURITY_INFORMATION, EqualSid, GetAce,
    GetSecurityDescriptorControl, GetTokenInformation, OWNER_SECURITY_INFORMATION,
    SE_DACL_PROTECTED, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ALL_ACCESS, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, READ_CONTROL,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};

/// What the bridge holds at most in each way. The holder paces its output
/// by what the app acknowledges, so this is only a buffer.
const BUFFER: usize = 64 * 1024;

/// Connects to the holder at `path`, and gives the stream and its process.
/// Refuses a socket in a folder that someone else may enter, and a process
/// of another account.
pub(super) fn connect(path: &Path) -> io::Result<(UnixStream, u32)> {
    let folder = path.parent().ok_or(io::ErrorKind::NotFound)?;
    check_folder(folder)?;
    let stream = UnixStream::connect(path)?;
    let process = peer_pid(&stream)?;
    if !same_account(process)? {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok((stream, process))
}

/// The app's end of a bridge. Dropping it closes the socket at once, which
/// wakes the shared thread even while the holder takes nothing. Shutting it
/// down first is done once what the app wrote has gone to the holder.
pub(super) struct Bridged {
    hub: Arc<Hub>,
    session: Arc<Session>,
}

impl Drop for Bridged {
    fn drop(&mut self) {
        self.session.dropped.store(true, Ordering::Release);
        {
            let mut state = self.session.lock();
            state.app_dropped = true;
            state.to_holder.clear();
            state.from_holder.clear();
            state.read_waker = None;
            state.write_waker = None;
            state.shutdown_waker = None;
        }
        let _ = self.session.socket.shutdown(Shutdown::Both);
        if let Err(error) = self.hub.wake() {
            self.hub.fail(&error);
        }
    }
}

impl AsyncRead for Bridged {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let this = self.get_mut();
        let wake_thread;
        {
            let mut state = this.session.lock();
            if !state.from_holder.is_empty() {
                let before = state.from_holder.len();
                let n = buf.remaining().min(before);
                {
                    let (first, second) = state.from_holder.as_slices();
                    let a = n.min(first.len());
                    buf.put_slice(&first[..a]);
                    if n > a {
                        buf.put_slice(&second[..n - a]);
                    }
                }
                state.from_holder.drain(..n);
                // Freeing a full buffer lets the shared thread read the socket again.
                wake_thread = n > 0 && before == BUFFER;
            } else if let Some(error) = &state.read_error {
                return Poll::Ready(Err(error.to_io()));
            } else if state.holder_eof {
                return Poll::Ready(Ok(()));
            } else {
                state.read_waker = Some(cx.waker().clone());
                return Poll::Pending;
            }
        }
        // The bytes are already in the caller's buffer; a wake failure waits
        // for the next read after the buffered data is gone.
        if wake_thread && let Err(error) = this.hub.wake() {
            this.hub.fail(&error);
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for Bridged {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let mut state = this.session.lock();
        if let Some(error) = &state.write_error {
            return Poll::Ready(Err(error.to_io()));
        }
        if state.shutdown != ShutdownState::None {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let old_len = state.to_holder.len();
        let free = BUFFER - old_len;
        if free == 0 {
            state.write_waker = Some(cx.waker().clone());
            return Poll::Pending;
        }
        let n = free.min(buf.len());
        state.to_holder.extend(&buf[..n]);
        if let Err(error) = this.hub.wake() {
            state.to_holder.truncate(old_len);
            drop(state);
            this.hub.fail(&error);
            return Poll::Ready(Err(error));
        }
        Poll::Ready(Ok(n))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let state = self.session.lock();
        if let Some(error) = &state.write_error {
            return Poll::Ready(Err(error.to_io()));
        }
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let started = {
            let mut state = this.session.lock();
            if let Some(error) = &state.write_error {
                return Poll::Ready(Err(error.to_io()));
            }
            if state.shutdown == ShutdownState::Done {
                return Poll::Ready(Ok(()));
            }
            let started = state.shutdown == ShutdownState::None;
            state.shutdown = ShutdownState::Requested;
            state.shutdown_waker = Some(cx.waker().clone());
            started
        };
        if started && let Err(error) = this.hub.wake() {
            this.hub.fail(&error);
            return Poll::Ready(Err(error));
        }
        Poll::Pending
    }
}

/// The stream the app reads and writes, carried to and from `stream` by the
/// shared bridge thread. It ends when either side closes.
pub(super) fn bridge(stream: UnixStream) -> io::Result<Bridged> {
    let hub = hub()?;
    Hub::open(hub, stream)
}

/// The one thread that serves every held socket.
static HUB: OnceLock<Result<Arc<Hub>, StoredError>> = OnceLock::new();

fn hub() -> io::Result<Arc<Hub>> {
    HUB.get_or_init(Hub::start)
        .as_ref()
        .map(Arc::clone)
        .map_err(StoredError::to_io)
}

/// A socket error kept so every session can be told about it.
#[derive(Clone)]
struct StoredError {
    kind: io::ErrorKind,
    raw: Option<i32>,
    message: String,
}

impl StoredError {
    fn capture(error: &io::Error) -> Self {
        Self {
            kind: error.kind(),
            raw: error.raw_os_error(),
            message: error.to_string(),
        }
    }

    fn to_io(&self) -> io::Error {
        if let Some(raw) = self.raw {
            return io::Error::from_raw_os_error(raw);
        }
        if self.message.is_empty() {
            io::Error::from(self.kind)
        } else {
            io::Error::new(self.kind, self.message.clone())
        }
    }
}

struct Hub {
    wake_tx: UdpSocket,
    wake_rx: UdpSocket,
    state: Mutex<HubState>,
    next: AtomicU64,
    #[cfg(test)]
    wake_failure: AtomicBool,
    #[cfg(test)]
    wake_gate: Gate,
}

#[cfg(test)]
struct Gate {
    state: Mutex<GateState>,
    cv: std::sync::Condvar,
}

#[cfg(test)]
#[derive(Default)]
struct GateState {
    armed: bool,
    entered: bool,
    release: Option<bool>,
}

#[cfg(test)]
impl Gate {
    fn new() -> Self {
        Self {
            state: Mutex::new(GateState::default()),
            cv: std::sync::Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn hold_next(&self) {
        let mut state = self.lock();
        state.armed = true;
        state.entered = false;
        state.release = None;
    }

    fn wait_entered(&self) {
        let mut state = self.lock();
        while !state.entered {
            let (guard, timeout) = self
                .cv
                .wait_timeout(state, std::time::Duration::from_secs(5))
                .unwrap_or_else(PoisonError::into_inner);
            state = guard;
            assert!(!timeout.timed_out(), "the code did not reach its gate");
        }
    }

    fn release(&self, fail: bool) {
        let mut state = self.lock();
        state.release = Some(fail);
        self.cv.notify_all();
    }

    fn check(&self) -> Option<bool> {
        let mut state = self.lock();
        if !state.armed {
            return None;
        }
        state.armed = false;
        state.entered = true;
        self.cv.notify_all();
        while state.release.is_none() {
            state = self.cv.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
        state.entered = false;
        state.release.take()
    }
}

struct HubState {
    failed: Option<StoredError>,
    sessions: HashMap<u64, Arc<Session>>,
}

impl Hub {
    fn open(hub: Arc<Self>, stream: UnixStream) -> io::Result<Bridged> {
        stream.set_nonblocking(true)?;
        let id = hub.next.fetch_add(1, Ordering::Relaxed);
        let session = Arc::new(Session {
            socket: stream,
            dropped: AtomicBool::new(false),
            state: Mutex::new(SessionState::default()),
            #[cfg(test)]
            send_gate: Gate::new(),
            #[cfg(test)]
            snapshot_try: AtomicBool::new(false),
        });
        {
            let mut state = hub.lock();
            if let Some(error) = &state.failed {
                return Err(error.to_io());
            }
            state.sessions.insert(id, Arc::clone(&session));
        }
        if let Err(error) = hub.wake() {
            hub.fail(&error);
            return Err(error);
        }
        Ok(Bridged { hub, session })
    }

    fn wake_sockets() -> io::Result<(UdpSocket, UdpSocket)> {
        let wake_rx = UdpSocket::bind("127.0.0.1:0")?;
        wake_rx.set_nonblocking(true)?;
        let wake_tx = UdpSocket::bind("127.0.0.1:0")?;
        wake_tx.set_nonblocking(true)?;
        wake_rx.connect(wake_tx.local_addr()?)?;
        wake_tx.connect(wake_rx.local_addr()?)?;
        Ok((wake_tx, wake_rx))
    }

    fn assemble(wake_tx: UdpSocket, wake_rx: UdpSocket) -> Arc<Self> {
        Arc::new(Hub {
            wake_tx,
            wake_rx,
            state: Mutex::new(HubState {
                failed: None,
                sessions: HashMap::new(),
            }),
            next: AtomicU64::new(0),
            #[cfg(test)]
            wake_failure: AtomicBool::new(false),
            #[cfg(test)]
            wake_gate: Gate::new(),
        })
    }

    fn start() -> Result<Arc<Hub>, StoredError> {
        let (wake_tx, wake_rx) =
            Self::wake_sockets().map_err(|error| StoredError::capture(&error))?;
        let hub = Self::assemble(wake_tx, wake_rx);
        let worker = Arc::clone(&hub);
        std::thread::Builder::new()
            .name("held-bridge".into())
            .spawn(move || {
                let _stopped = Stopped(Arc::clone(&worker));
                bridge_thread(&worker);
            })
            .map_err(|error| StoredError::capture(&error))?;
        Ok(hub)
    }

    /// An isolated hub without its thread, for failure tests.
    #[cfg(test)]
    fn start_without_thread() -> io::Result<Arc<Self>> {
        let (wake_tx, wake_rx) = Self::wake_sockets()?;
        Ok(Self::assemble(wake_tx, wake_rx))
    }

    #[cfg(test)]
    fn fail_wake(&self) {
        self.wake_failure.store(true, Ordering::Release);
    }

    fn lock(&self) -> MutexGuard<'_, HubState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wake(&self) -> io::Result<()> {
        #[cfg(test)]
        if let Some(fail) = self.wake_gate.check()
            && fail
        {
            return Err(io::Error::other("injected wake socket failure"));
        }
        #[cfg(test)]
        if self.wake_failure.load(Ordering::Acquire) {
            return Err(io::Error::other("injected wake socket failure"));
        }
        loop {
            match self.wake_tx.send(&[1]) {
                Ok(_) => return Ok(()),
                // A full wake socket already has a wake waiting.
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }

    fn is_failed(&self) -> bool {
        self.lock().failed.is_some()
    }

    fn take_sessions(&self) -> Vec<Arc<Session>> {
        let mut state = self.lock();
        if state.failed.is_some() {
            return Vec::new();
        }
        state
            .sessions
            .retain(|_, session| !session.dropped.load(Ordering::Acquire));
        state.sessions.values().cloned().collect()
    }

    /// Ends every session with `error`, once.
    fn fail(&self, error: &io::Error) {
        let stored = StoredError::capture(error);
        let sessions = {
            let mut state = self.lock();
            if state.failed.is_some() {
                return;
            }
            state.failed = Some(stored.clone());
            let sessions: Vec<_> = state.sessions.values().cloned().collect();
            state.sessions.clear();
            sessions
        };
        for session in sessions {
            session.fail(&stored);
        }
        let _ = self.wake();
    }
}

struct Session {
    socket: UnixStream,
    dropped: AtomicBool,
    state: Mutex<SessionState>,
    #[cfg(test)]
    send_gate: Gate,
    #[cfg(test)]
    snapshot_try: AtomicBool,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum ShutdownState {
    #[default]
    None,
    Requested,
    Done,
}

#[derive(Default)]
struct SessionState {
    to_holder: VecDeque<u8>,
    from_holder: VecDeque<u8>,
    read_waker: Option<Waker>,
    write_waker: Option<Waker>,
    shutdown_waker: Option<Waker>,
    read_error: Option<StoredError>,
    write_error: Option<StoredError>,
    holder_eof: bool,
    app_dropped: bool,
    shutdown: ShutdownState,
}

impl SessionState {
    fn wants_read(&self) -> bool {
        self.read_error.is_none()
            && !self.holder_eof
            && !self.app_dropped
            && self.from_holder.len() < BUFFER
    }

    fn wants_write(&self) -> bool {
        self.write_error.is_none()
            && !self.app_dropped
            && self.shutdown != ShutdownState::Done
            && !self.to_holder.is_empty()
    }
}

impl Session {
    fn lock(&self) -> MutexGuard<'_, SessionState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn fail(&self, error: &StoredError) {
        let (read, write, shutdown) = {
            let mut state = self.lock();
            if state.read_error.is_none() {
                state.read_error = Some(error.clone());
            }
            if state.write_error.is_none() {
                state.write_error = Some(error.clone());
            }
            state.to_holder.clear();
            state.holder_eof = true;
            (
                state.read_waker.take(),
                state.write_waker.take(),
                state.shutdown_waker.take(),
            )
        };
        if let Some(waker) = read {
            waker.wake();
        }
        if let Some(waker) = write {
            waker.wake();
        }
        if let Some(waker) = shutdown {
            waker.wake();
        }
    }

    fn read_socket(&self, scratch: &mut [u8]) {
        let space = {
            let state = self.lock();
            if !state.wants_read() {
                return;
            }
            BUFFER - state.from_holder.len()
        };
        let mut socket = &self.socket;
        let result = socket.read(&mut scratch[..space]);
        let mut waker = None;
        match result {
            Ok(0) => {
                let mut state = self.lock();
                if !state.app_dropped && state.read_error.is_none() {
                    state.holder_eof = true;
                    waker = state.read_waker.take();
                }
            }
            Ok(n) => {
                let mut state = self.lock();
                if !state.app_dropped && !state.holder_eof && state.read_error.is_none() {
                    state.from_holder.extend(&scratch[..n]);
                    waker = state.read_waker.take();
                }
            }
            Err(error) if would_block_or_interrupted(&error) => {}
            Err(error) => {
                let stored = StoredError::capture(&error);
                let mut state = self.lock();
                if !state.app_dropped {
                    if state.read_error.is_none() {
                        state.read_error = Some(stored);
                    }
                    state.holder_eof = true;
                    waker = state.read_waker.take();
                }
            }
        }
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    fn write_socket(&self, scratch: &mut [u8]) {
        let count = {
            #[cfg(test)]
            let state = if self.snapshot_try.swap(false, Ordering::AcqRel) {
                match self.state.try_lock() {
                    Ok(state) => state,
                    Err(std::sync::TryLockError::WouldBlock) => return,
                    Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
                }
            } else {
                self.lock()
            };
            #[cfg(not(test))]
            let state = self.lock();
            if !state.wants_write() {
                return;
            }
            let count = state.to_holder.len().min(scratch.len());
            {
                let (first, second) = state.to_holder.as_slices();
                let a = count.min(first.len());
                scratch[..a].copy_from_slice(&first[..a]);
                if count > a {
                    scratch[a..count].copy_from_slice(&second[..count - a]);
                }
            }
            count
        };
        #[cfg(test)]
        let _ = self.send_gate.check();
        let mut socket = &self.socket;
        match socket.write(&scratch[..count]) {
            Ok(0) => self.write_failed(StoredError::capture(&io::Error::from(
                io::ErrorKind::WriteZero,
            ))),
            Ok(written) => {
                let waker = {
                    let mut state = self.lock();
                    if state.app_dropped {
                        None
                    } else {
                        let drain = written.min(state.to_holder.len());
                        state.to_holder.drain(..drain);
                        state.write_waker.take()
                    }
                };
                if let Some(waker) = waker {
                    waker.wake();
                }
            }
            Err(error) if would_block_or_interrupted(&error) => {}
            Err(error) => self.write_failed(StoredError::capture(&error)),
        }
    }

    fn write_failed(&self, stored: StoredError) {
        let (write, shutdown) = {
            let mut state = self.lock();
            if state.app_dropped {
                (None, None)
            } else {
                if state.write_error.is_none() {
                    state.write_error = Some(stored);
                }
                state.to_holder.clear();
                (state.write_waker.take(), state.shutdown_waker.take())
            }
        };
        if let Some(waker) = write {
            waker.wake();
        }
        if let Some(waker) = shutdown {
            waker.wake();
        }
    }

    fn maybe_shutdown(&self) {
        let ready = {
            let state = self.lock();
            state.shutdown == ShutdownState::Requested
                && state.write_error.is_none()
                && !state.app_dropped
                && state.to_holder.is_empty()
        };
        if !ready {
            return;
        }
        match self.socket.shutdown(Shutdown::Write) {
            Ok(()) => {
                let waker = {
                    let mut state = self.lock();
                    if state.app_dropped {
                        None
                    } else {
                        state.shutdown = ShutdownState::Done;
                        state.shutdown_waker.take()
                    }
                };
                if let Some(waker) = waker {
                    waker.wake();
                }
            }
            Err(error) => self.write_failed(StoredError::capture(&error)),
        }
    }
}

fn would_block_or_interrupted(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

/// Ends all sessions if the shared thread stops without recording why.
struct Stopped(Arc<Hub>);

impl Drop for Stopped {
    fn drop(&mut self) {
        if !self.0.is_failed() {
            self.0
                .fail(&io::Error::other("the shared bridge thread stopped"));
        }
    }
}

fn bridge_thread(hub: &Hub) {
    let mut fds: Vec<WSAPOLLFD> = Vec::new();
    let mut plan: Vec<(Arc<Session>, bool, bool)> = Vec::new();
    let mut scratch = vec![0_u8; BUFFER];
    loop {
        if hub.is_failed() {
            return;
        }
        let sessions = hub.take_sessions();
        if hub.is_failed() {
            return;
        }
        for session in &sessions {
            session.maybe_shutdown();
        }
        fds.clear();
        plan.clear();
        match socket_entry(hub.wake_rx.as_raw_socket(), POLLRDNORM) {
            Ok(entry) => fds.push(entry),
            Err(error) => {
                hub.fail(&error);
                return;
            }
        }
        for session in sessions {
            let (read, write) = {
                let state = session.lock();
                (state.wants_read(), state.wants_write())
            };
            if !read && !write {
                continue;
            }
            let mut events = 0;
            if read {
                events |= POLLRDNORM;
            }
            if write {
                events |= POLLWRNORM;
            }
            match socket_entry(session.socket.as_raw_socket(), events) {
                Ok(entry) => fds.push(entry),
                Err(error) => {
                    hub.fail(&error);
                    return;
                }
            }
            plan.push((session, read, write));
        }
        if let Err(error) = wait_poll(&mut fds, -1) {
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            hub.fail(&error);
            return;
        }
        if fds[0].revents != 0
            && let Err(error) = drain_wake(&hub.wake_rx)
        {
            hub.fail(&error);
            return;
        }
        for (index, (session, read, write)) in plan.iter().enumerate() {
            let revents = fds[index + 1].revents;
            if revents == 0 {
                continue;
            }
            if *read && revents & (POLLRDNORM | POLLHUP | POLLERR | POLLNVAL) != 0 {
                session.read_socket(&mut scratch);
            }
            if *write && revents & (POLLWRNORM | POLLHUP | POLLERR | POLLNVAL) != 0 {
                session.write_socket(&mut scratch);
            }
        }
    }
}

fn socket_entry(socket: RawSocket, events: i16) -> io::Result<WSAPOLLFD> {
    Ok(WSAPOLLFD {
        fd: usize::try_from(socket).map_err(|_| io::Error::other("socket number is too large"))?,
        events,
        revents: 0,
    })
}

/// `WSAPoll` over `fds`, which says in each `revents` what came.
fn wait_poll(fds: &mut [WSAPOLLFD], timeout_ms: i32) -> io::Result<usize> {
    let count = u32::try_from(fds.len()).map_err(|_| io::Error::other("too many sockets"))?;
    // SAFETY: `fds` is a live array of `count` initialized entries.
    let ready = unsafe { WSAPoll(fds.as_mut_ptr(), count, timeout_ms) };
    if ready == SOCKET_ERROR {
        // SAFETY: reads the calling thread's Winsock error at once.
        return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
    }
    usize::try_from(ready).map_err(|_| io::Error::other("WSAPoll returned a negative count"))
}

fn drain_wake(rx: &UdpSocket) -> io::Result<()> {
    let mut buffer = [0_u8; 64];
    loop {
        match rx.recv(&mut buffer) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            // An oversized wake carries no bytes; the datagram is gone.
            Err(error)
                if error.raw_os_error()
                    == Some(windows_sys::Win32::Networking::WinSock::WSAEMSGSIZE) => {}
            Err(error) => return Err(error),
        }
    }
}

/// The rule the holder keeps for its folder: `folder` itself, not what a
/// link leads to, is owned by this account and has one entry, which others
/// cannot add to by inheritance, giving this account all access. A folder
/// that is not there is `NotFound`; any other is `PermissionDenied`.
fn check_folder(folder: &Path) -> io::Result<()> {
    let file = OpenOptions::new()
        .access_mode(READ_CONTROL)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(folder)?;
    let meta = file.metadata()?;
    let denied = || {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the holders' folder is not private",
        )
    };
    if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(denied());
    }
    // SAFETY: a query of the documented constant handle.
    let own = token_user(unsafe { GetCurrentProcess() })?;
    let mut owner = std::ptr::null_mut();
    let mut dacl = std::ptr::null_mut();
    let mut descriptor = std::ptr::null_mut();
    // SAFETY: the handle is open for this call; the pointers it sets point
    // into `descriptor`, which is freed below and read only before that.
    let read = unsafe {
        GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &raw mut owner,
            std::ptr::null_mut(),
            &raw mut dacl,
            std::ptr::null_mut(),
            &raw mut descriptor,
        )
    };
    if read != 0 {
        return Err(io::Error::from_raw_os_error(read.cast_signed()));
    }
    // SAFETY: `own` holds a TOKEN_USER at its start; owner, dacl and the
    // entry are checked for null and type before they are read, and all
    // point into `descriptor`, which lives until LocalFree.
    let private = unsafe {
        let sid = (*own.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        let (mut control, mut revision) = (0, 0);
        let mut ace = std::ptr::null_mut();
        let private = !owner.is_null()
            && EqualSid(owner, sid) != 0
            && !dacl.is_null()
            && (*dacl).AceCount == 1
            && GetSecurityDescriptorControl(descriptor, &raw mut control, &raw mut revision) != 0
            && control & SE_DACL_PROTECTED != 0
            && GetAce(dacl, 0, &raw mut ace) != 0
            // Allowed, inherited by files and folders in it.
            && (*ace.cast::<ACE_HEADER>()).AceType == 0
            && (*ace.cast::<ACE_HEADER>()).AceFlags == 3
            && (*ace.cast::<ACCESS_ALLOWED_ACE>()).Mask == FILE_ALL_ACCESS
            && EqualSid(
                std::ptr::addr_of_mut!((*ace.cast::<ACCESS_ALLOWED_ACE>()).SidStart).cast(),
                sid,
            ) != 0;
        LocalFree(descriptor);
        private
    };
    if private { Ok(()) } else { Err(denied()) }
}

/// The process at the other end of `stream`.
fn peer_pid(stream: &UnixStream) -> io::Result<u32> {
    let mut pid = 0_u32;
    let mut returned = 0_u32;
    let socket = usize::try_from(stream.as_raw_socket()).map_err(io::Error::other)?;
    // SAFETY: the socket is open for this call, and the output is a live u32
    // of the size given.
    let result = unsafe {
        WSAIoctl(
            socket,
            SIO_AF_UNIX_GETPEERPID,
            std::ptr::null(),
            0,
            (&raw mut pid).cast(),
            u32::try_from(size_of::<u32>()).map_err(io::Error::other)?,
            &raw mut returned,
            std::ptr::null_mut(),
            None,
        )
    };
    if result == SOCKET_ERROR || pid == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(pid)
}

fn token_user(process: HANDLE) -> io::Result<Vec<usize>> {
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: `process` is open for this call and `token` is a live handle slot.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &raw mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call succeeded, so `token` is a handle this owns.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let mut needed = 0_u32;
    // SAFETY: a size query, with no buffer.
    unsafe {
        GetTokenInformation(
            std::os::windows::io::AsRawHandle::as_raw_handle(&token),
            TokenUser,
            std::ptr::null_mut(),
            0,
            &raw mut needed,
        )
    };
    let words = usize::try_from(needed)
        .map_err(io::Error::other)?
        .div_ceil(size_of::<usize>());
    // Aligned for TOKEN_USER and its SID.
    let mut user = vec![0_usize; words.max(1)];
    // SAFETY: the buffer is live, aligned and `needed` bytes long.
    let read = unsafe {
        GetTokenInformation(
            std::os::windows::io::AsRawHandle::as_raw_handle(&token),
            TokenUser,
            user.as_mut_ptr().cast(),
            needed,
            &raw mut needed,
        )
    };
    if read == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(user)
}

/// Whether process `pid` runs as this process's account.
fn same_account(pid: u32) -> io::Result<bool> {
    // SAFETY: a query of the documented constant handle.
    let own = token_user(unsafe { GetCurrentProcess() })?;
    // SAFETY: opening a process by number; the result is checked.
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call succeeded, so the handle is this one's.
    let process = unsafe { OwnedHandle::from_raw_handle(raw) };
    let theirs = token_user(std::os::windows::io::AsRawHandle::as_raw_handle(&process))?;
    let sid = |user: &[usize]| {
        // SAFETY: GetTokenInformation wrote a TOKEN_USER at the start.
        unsafe { (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid }
    };
    // SAFETY: both SIDs point into buffers that live until the end of this.
    Ok(unsafe { EqualSid(sid(&own), sid(&theirs)) } != 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future as _;
    use std::sync::atomic::AtomicUsize;
    use std::task::Wake;
    use std::time::{Duration, Instant};

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
    };
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;

    /// A folder for holders in a temporary one, made as the holder makes
    /// its own, with `more` entries after this account's.
    fn holders_folder(more: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        use std::os::windows::ffi::OsStrExt as _;
        let outer = tempfile::tempdir().unwrap();
        let folder = outer.path().join("hold");
        // SAFETY: a query of the documented constant handle.
        let own = token_user(unsafe { GetCurrentProcess() }).unwrap();
        // SAFETY: `own` holds a TOKEN_USER; the strings and the descriptor
        // Windows allocates are read before they are freed.
        unsafe {
            let mut text = std::ptr::null_mut();
            let sid = (*own.as_ptr().cast::<TOKEN_USER>()).User.Sid;
            assert_ne!(ConvertSidToStringSidW(sid, &raw mut text), 0);
            let mut len = 0;
            while *text.add(len) != 0 {
                len += 1;
            }
            let sid = String::from_utf16(std::slice::from_raw_parts(text, len)).unwrap();
            LocalFree(text.cast());
            let sddl: Vec<u16> = format!("O:{sid}D:P(A;OICI;FA;;;{sid}){more}")
                .encode_utf16()
                .chain([0])
                .collect();
            let mut descriptor = std::ptr::null_mut();
            assert_ne!(
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl.as_ptr(),
                    1,
                    &raw mut descriptor,
                    std::ptr::null_mut(),
                ),
                0
            );
            let attributes = SECURITY_ATTRIBUTES {
                nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).unwrap(),
                lpSecurityDescriptor: descriptor,
                bInheritHandle: 0,
            };
            let wide: Vec<u16> = folder.as_os_str().encode_wide().chain([0]).collect();
            let made = CreateDirectoryW(wide.as_ptr(), &raw const attributes);
            LocalFree(descriptor);
            assert_ne!(made, 0, "{}", io::Error::last_os_error());
        }
        (outer, folder)
    }

    #[test]
    fn only_a_folder_this_account_alone_may_enter_is_dialled() {
        let (_outer, private) = holders_folder("");
        check_folder(&private).unwrap();
        // Everyone may read it: the same account's socket there is refused.
        let (_outer, widened) = holders_folder("(A;OICI;FR;;;WD)");
        let path = widened.join("s");
        let _listener = uds_windows::UnixListener::bind(&path).unwrap();
        let refused = connect(&path).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);
        // Nor one that takes entries from the folder above it.
        let ordinary = tempfile::tempdir().unwrap();
        let path = ordinary.path().join("s");
        let _listener = uds_windows::UnixListener::bind(&path).unwrap();
        assert_eq!(
            connect(&path).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        // A folder that is gone is told apart: its holder is gone too.
        let gone = ordinary.path().join("none").join("s");
        assert_eq!(connect(&gone).unwrap_err().kind(), io::ErrorKind::NotFound);
    }

    #[tokio::test]
    async fn bytes_cross_the_bridge_both_ways_and_an_end_is_seen() {
        let (_outer, folder) = holders_folder("");
        let path = folder.join("s");
        let listener = uds_windows::UnixListener::bind(&path).unwrap();
        let dialled = {
            let path = path.clone();
            tokio::task::spawn_blocking(move || connect(&path))
        };
        let (mut holder, _) = listener.accept().unwrap();
        let (stream, process) = dialled.await.unwrap().unwrap();
        assert_eq!(process, std::process::id());
        let mut app = bridge(stream).unwrap();
        app.write_all(b"hello").await.unwrap();
        let mut got = [0; 5];
        let mut holder = tokio::task::spawn_blocking(move || {
            holder.read_exact(&mut got).unwrap();
            assert_eq!(&got, b"hello");
            holder.write_all(b"back").unwrap();
            holder
        })
        .await
        .unwrap();
        let mut back = [0; 4];
        app.read_exact(&mut back).await.unwrap();
        assert_eq!(&back, b"back");
        // The app leaves: the holder reads the end.
        drop(app);
        let rest = tokio::task::spawn_blocking(move || {
            let mut rest = Vec::new();
            let _ = holder.read_to_end(&mut rest);
            rest
        })
        .await
        .unwrap();
        assert_eq!(rest, Vec::<u8>::new());
    }

    /// A shutdown is done once what the app wrote before it has gone to the
    /// holder: dropping the bridge right after loses none of it.
    #[tokio::test]
    async fn what_the_app_wrote_before_its_shutdown_all_comes() {
        let (_outer, folder) = holders_folder("");
        let path = folder.join("s");
        let listener = uds_windows::UnixListener::bind(&path).unwrap();
        let dialled = {
            let path = path.clone();
            tokio::task::spawn_blocking(move || connect(&path))
        };
        let (mut holder, _) = listener.accept().unwrap();
        let (stream, _) = dialled.await.unwrap().unwrap();
        let mut app = bridge(stream).unwrap();
        let sent = vec![7; 8 * BUFFER];
        // The holder takes it in small pieces, so some waits in the bridge.
        let holder = tokio::task::spawn_blocking(move || {
            let (mut got, mut piece) = (0, [0; 512]);
            while let Ok(n @ 1..) = holder.read(&mut piece) {
                got += n;
            }
            got
        });
        app.write_all(&sent).await.unwrap();
        app.shutdown().await.unwrap();
        drop(app);
        assert_eq!(holder.await.unwrap(), sent.len());
    }

    /// The app's end of writing is not its end of reading: what the holder
    /// sends after it, as its last output and its exit, still comes.
    #[tokio::test]
    async fn what_the_holder_sends_after_the_apps_last_write_still_comes() {
        let (_outer, folder) = holders_folder("");
        let path = folder.join("s");
        let listener = uds_windows::UnixListener::bind(&path).unwrap();
        let dialled = {
            let path = path.clone();
            tokio::task::spawn_blocking(move || connect(&path))
        };
        let (mut holder, _) = listener.accept().unwrap();
        let (stream, _) = dialled.await.unwrap().unwrap();
        let mut app = bridge(stream).unwrap();
        app.write_all(b"bye").await.unwrap();
        app.shutdown().await.unwrap();
        let holder = tokio::task::spawn_blocking(move || {
            let mut got = Vec::new();
            holder.read_to_end(&mut got).unwrap();
            assert_eq!(got, b"bye");
            holder.write_all(b"last words").unwrap();
        });
        let mut rest = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), app.read_to_end(&mut rest))
            .await
            .unwrap()
            .unwrap();
        holder.await.unwrap();
        assert_eq!(rest, b"last words");
    }

    /// A holder that takes no input, as when its program reads none, does
    /// not keep the bridge once the app leaves.
    #[tokio::test]
    async fn an_app_that_leaves_ends_the_bridge_while_the_holder_takes_nothing() {
        let (_outer, folder) = holders_folder("");
        let path = folder.join("s");
        let listener = uds_windows::UnixListener::bind(&path).unwrap();
        let dialled = {
            let path = path.clone();
            tokio::task::spawn_blocking(move || connect(&path))
        };
        let (mut holder, _) = listener.accept().unwrap();
        let (stream, _) = dialled.await.unwrap().unwrap();
        let mut app = bridge(stream).unwrap();
        // Until the socket and both buffers are full.
        let chunk = vec![b'x'; BUFFER];
        let mut sent = 0;
        while let Ok(written) =
            tokio::time::timeout(Duration::from_millis(300), app.write(&chunk)).await
        {
            sent += written.unwrap();
        }
        drop(app);
        // What the writer was sending when the app left is not sent on.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let received = tokio::task::spawn_blocking(move || {
            holder
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut rest = Vec::new();
            holder.read_to_end(&mut rest).map(|_| rest.len())
        })
        .await
        .unwrap()
        .unwrap();
        assert!(received < sent, "{received} of {sent}");
    }

    async fn make_bridge(folder: &Path, name: &str) -> (Bridged, UnixStream) {
        let path = folder.join(name);
        let listener = uds_windows::UnixListener::bind(&path).unwrap();
        let dialled = {
            let path = path.clone();
            tokio::task::spawn_blocking(move || connect(&path))
        };
        let (holder, _) = listener.accept().unwrap();
        let (stream, _) = dialled.await.unwrap().unwrap();
        (bridge(stream).unwrap(), holder)
    }

    /// Threads of this process, from one Toolhelp snapshot.
    fn threads_of_this_process() -> usize {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
        };

        // SAFETY: takes plain flags and returns a handle this function owns.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        assert!(!snapshot.is_null() && snapshot != INVALID_HANDLE_VALUE);
        let mut entry = THREADENTRY32 {
            dwSize: u32::try_from(size_of::<THREADENTRY32>()).unwrap(),
            ..THREADENTRY32::default()
        };
        let mut count = 0;
        // SAFETY: `snapshot` is valid and `entry` is a live entry with its size set.
        let mut more = unsafe { Thread32First(snapshot, &raw mut entry) } != 0;
        while more {
            if entry.th32OwnerProcessID == std::process::id() {
                count += 1;
            }
            // SAFETY: as for Thread32First.
            more = unsafe { Thread32Next(snapshot, &raw mut entry) } != 0;
        }
        // SAFETY: closes the handle opened above, once.
        unsafe { CloseHandle(snapshot) };
        count
    }

    /// Fifty bridges share one bridge thread, and each passes data both ways.
    #[tokio::test]
    async fn many_bridges_share_one_thread_and_all_pass_data_both_ways() {
        let (_outer, folder) = holders_folder("");
        let path = folder.join("s");
        let listener = uds_windows::UnixListener::bind(&path).unwrap();
        // Start the shared thread and warm the blocking pool before counting.
        drop(hub().unwrap());
        tokio::task::spawn_blocking(|| ()).await.unwrap();
        let before = threads_of_this_process();
        let mut apps = Vec::new();
        let mut holders = Vec::new();
        for _ in 0..50 {
            let (stream, _) = connect(&path).unwrap();
            let (holder, _) = listener.accept().unwrap();
            apps.push(bridge(stream).unwrap());
            holders.push(holder);
        }
        let after = threads_of_this_process();
        let payloads: Vec<Vec<u8>> = (0..50)
            .map(|i| {
                (0..1024)
                    .map(|j| u8::try_from((i * 17 + j * 13) % 251).unwrap())
                    .collect()
            })
            .collect();
        let replies: Vec<Vec<u8>> = (0..50)
            .map(|i| {
                (0..512)
                    .map(|j| u8::try_from((i * 29 + j * 7 + 3) % 251).unwrap())
                    .collect()
            })
            .collect();
        let holder_payloads = payloads.clone();
        let holder_replies = replies.clone();
        let holder_task = tokio::task::spawn_blocking(move || {
            for ((holder, payload), reply) in holders
                .iter_mut()
                .zip(&holder_payloads)
                .zip(&holder_replies)
            {
                let mut got = vec![0; payload.len()];
                holder.read_exact(&mut got).unwrap();
                assert_eq!(&got, payload);
                holder.write_all(reply).unwrap();
            }
            holders
        });
        let mut tasks = Vec::new();
        for ((app, payload), reply) in apps.into_iter().zip(payloads).zip(replies) {
            tasks.push(tokio::spawn(async move {
                let mut app = app;
                app.write_all(&payload).await.unwrap();
                let mut got = vec![0; reply.len()];
                app.read_exact(&mut got).await.unwrap();
                assert_eq!(got, reply);
                app
            }));
        }
        let mut kept = Vec::new();
        for task in tasks {
            kept.push(
                tokio::time::timeout(Duration::from_secs(20), task)
                    .await
                    .expect("a bridge was delayed")
                    .unwrap(),
            );
        }
        let holders = holder_task.await.unwrap();
        let grown = after.saturating_sub(before);
        // Room for the test runner's own threads only: one thread per bridge
        // would add 50 here.
        assert!(
            grown <= 12,
            "50 bridges added {grown} threads (from {before} to {after})"
        );
        drop(kept);
        drop(holders);
    }

    /// A session whose holder takes nothing, and one whose app reads nothing,
    /// do not delay a third session.
    #[tokio::test]
    async fn a_stalled_session_does_not_delay_another() {
        let (_outer, folder) = holders_folder("");
        let (stalled_write, _idle_holder) = make_bridge(&folder, "a").await;
        let mut stalled_write = stalled_write;
        let writer = tokio::spawn(async move {
            let chunk = vec![b'x'; BUFFER];
            loop {
                if stalled_write.write(&chunk).await.unwrap_or(0) == 0 {
                    break;
                }
            }
            stalled_write
        });
        let (no_reader, mut busy_holder) = make_bridge(&folder, "b").await;
        let busy = tokio::task::spawn_blocking(move || {
            let chunk = vec![b'y'; BUFFER];
            while busy_holder.write_all(&chunk).is_ok() {}
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        let (mut third_app, mut third_holder) = make_bridge(&folder, "c").await;
        let holder = tokio::task::spawn_blocking(move || {
            let mut got = [0; 4];
            third_holder.read_exact(&mut got).unwrap();
            assert_eq!(&got, b"ping");
            third_holder.write_all(b"pong").unwrap();
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            third_app.write_all(b"ping").await.unwrap();
            let mut back = [0; 4];
            third_app.read_exact(&mut back).await.unwrap();
            assert_eq!(&back, b"pong");
        })
        .await
        .expect("the third bridge was delayed");
        holder.await.unwrap();
        writer.abort();
        let _ = writer.await;
        drop(no_reader);
        let _ = tokio::time::timeout(Duration::from_secs(5), busy).await;
    }

    /// Shutdown waits for more than one buffer to reach the holder, and the
    /// holder's last output still arrives after it.
    #[tokio::test]
    async fn shutdown_waits_for_more_than_a_buffer_then_the_last_output_comes() {
        let (_outer, folder) = holders_folder("");
        let (mut app, mut holder) = make_bridge(&folder, "s").await;
        let sent = vec![9_u8; 8 * BUFFER];
        let sent_len = sent.len();
        let (release, waiting) = std::sync::mpsc::channel::<()>();
        let holder_task = tokio::task::spawn_blocking(move || {
            waiting.recv().unwrap();
            let mut got = 0;
            let mut piece = [0_u8; 512];
            loop {
                match holder.read(&mut piece) {
                    Ok(0) => break,
                    Ok(n) => got += n,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => panic!("{error}"),
                }
            }
            assert_eq!(got, sent_len);
            holder.write_all(b"last words").unwrap();
        });
        let mut writer = tokio::spawn(async move {
            app.write_all(&sent).await.unwrap();
            let ended = app.shutdown().await;
            (app, ended)
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(300), &mut writer)
                .await
                .is_err(),
            "the bridge took more than a buffer while the holder waited"
        );
        release.send(()).unwrap();
        let (mut app, ended) = tokio::time::timeout(Duration::from_secs(10), writer)
            .await
            .expect("shutdown waited forever")
            .unwrap();
        ended.unwrap();
        tokio::time::timeout(Duration::from_secs(10), holder_task)
            .await
            .expect("the holder did not see the app's end")
            .unwrap();
        let mut rest = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), app.read_to_end(&mut rest))
            .await
            .expect("the last output did not come")
            .unwrap();
        assert_eq!(rest, b"last words");
    }

    /// Dropping the bridge while the holder takes nothing closes it at once
    /// and the holder sees the end.
    #[tokio::test]
    async fn drop_closes_at_once_while_the_holder_takes_nothing() {
        let (_outer, folder) = holders_folder("");
        let (mut app, mut holder) = make_bridge(&folder, "s").await;
        let chunk = vec![b'z'; BUFFER];
        let mut sent = 0;
        while let Ok(written) =
            tokio::time::timeout(Duration::from_millis(300), app.write(&chunk)).await
        {
            sent += written.unwrap();
        }
        let started = Instant::now();
        drop(app);
        let received = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::task::spawn_blocking(move || {
                holder
                    .set_read_timeout(Some(Duration::from_secs(4)))
                    .unwrap();
                let mut rest = Vec::new();
                holder.read_to_end(&mut rest).map(|_| rest.len())
            }),
        )
        .await
        .expect("the holder did not see the end")
        .unwrap()
        .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "drop took {:?} to close the holder's end",
            started.elapsed()
        );
        assert!(received < sent, "{received} of {sent}");
    }

    /// The holder closes while its data is still pending: the app reads all of
    /// it, then the end.
    #[tokio::test]
    async fn a_closed_holder_leaves_all_its_data_then_the_end() {
        let (_outer, folder) = holders_folder("");
        let (mut app, mut holder) = make_bridge(&folder, "s").await;
        let data: Vec<u8> = (0..BUFFER + 512)
            .map(|i| u8::try_from(i % 251).unwrap())
            .collect();
        let expected = data.clone();
        let holder_task = tokio::task::spawn_blocking(move || {
            holder.write_all(&data).unwrap();
        });
        holder_task.await.unwrap();
        // Let the bridge buffer fill while the app reads nothing.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut got = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), app.read_to_end(&mut got))
            .await
            .expect("the app did not see the end")
            .unwrap();
        assert_eq!(got, expected);
    }

    /// An error on the socket reaches the write or the shutdown.
    #[tokio::test]
    async fn a_socket_error_reaches_the_write_or_the_shutdown() {
        let (_outer, folder) = holders_folder("");
        let (mut app, holder) = make_bridge(&folder, "s").await;
        drop(holder);
        let mut end = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), app.read_to_end(&mut end))
            .await
            .expect("the holder's close was not seen")
            .unwrap();
        assert_eq!(end, Vec::<u8>::new());
        let data = vec![1_u8; 16 * BUFFER];
        let written = tokio::time::timeout(Duration::from_secs(5), app.write_all(&data))
            .await
            .expect("writing after the holder closed hung");
        let failed = if written.is_ok() {
            let closed = tokio::time::timeout(Duration::from_secs(5), app.shutdown())
                .await
                .expect("shutting down after the holder closed hung");
            closed.is_err()
        } else {
            true
        };
        assert!(
            failed,
            "the socket error did not reach the write or the shutdown"
        );
    }

    /// An empty read has nothing to wait for.
    #[tokio::test]
    async fn reading_into_an_empty_buffer_finishes_without_waiting() {
        let (_outer, folder) = holders_folder("");
        let (mut app, _holder) = make_bridge(&folder, "s").await;
        let mut empty: [u8; 0] = [];
        let read = tokio::time::timeout(Duration::from_secs(1), app.read(&mut empty))
            .await
            .expect("an empty read waited for input");
        assert_eq!(read.unwrap(), 0);
    }

    fn wake_readable(rx: &UdpSocket, timeout_ms: i32) -> bool {
        let mut fd = [socket_entry(rx.as_raw_socket(), POLLRDNORM).unwrap()];
        wait_poll(&mut fd, timeout_ms).unwrap() > 0 && fd[0].revents != 0
    }

    /// Another local socket cannot put a datagram on the wake receiver, and an
    /// oversized one does not fail it.
    #[test]
    fn a_foreign_oversized_datagram_does_not_fail_the_wake_pair() {
        let hub = Hub::start_without_thread().unwrap();
        let foreign = UdpSocket::bind("127.0.0.1:0").unwrap();
        foreign
            .send_to(&[0_u8; 65], hub.wake_rx.local_addr().unwrap())
            .unwrap();
        // Wait for the packet to reach the receiver if it is admitted at all.
        let _ = wake_readable(&hub.wake_rx, 500);
        drain_wake(&hub.wake_rx).unwrap();
        assert!(!hub.is_failed());
        hub.wake().unwrap();
        assert!(
            wake_readable(&hub.wake_rx, 2000),
            "the paired wake did not arrive"
        );
        drain_wake(&hub.wake_rx).unwrap();
        assert!(!hub.is_failed());
        let (stream, _holder) = UnixStream::pair().unwrap();
        assert!(Hub::open(Arc::clone(&hub), stream).is_ok());
    }

    async fn buffered_read_progress_survives_a_wake_failure(read_size: usize) {
        let hub = Hub::start_without_thread().unwrap();
        let (stream, _holder) = UnixStream::pair().unwrap();
        let mut app = Hub::open(Arc::clone(&hub), stream).unwrap();
        let data: Vec<u8> = (0..BUFFER)
            .map(|i| u8::try_from(i % 251).unwrap())
            .collect();
        app.session.lock().from_holder.extend(&data);
        let (waiter_stream, _waiter_holder) = UnixStream::pair().unwrap();
        let mut waiter = Pending::new(
            Hub::open(Arc::clone(&hub), waiter_stream).unwrap(),
            Waiter::Read,
        );
        hub.fail_wake();
        let mut prefix = vec![0_u8; read_size];
        let read = tokio::time::timeout(Duration::from_secs(1), app.read(&mut prefix))
            .await
            .expect("a buffered read waited");
        let read = read.unwrap_or_else(|error| {
            panic!("a {read_size}-byte buffered read did not return its bytes: {error}")
        });
        assert_eq!(read, read_size);
        assert_eq!(&prefix[..read], &data[..read]);
        assert!(hub.is_failed());
        waiter.assert_failed_after_wake();
        let mut got = prefix[..read].to_vec();
        let mut chunk = [0_u8; 512];
        let error = loop {
            match app.read(&mut chunk).await {
                Ok(0) => panic!("the buffered data ended early"),
                Ok(n) => got.extend_from_slice(&chunk[..n]),
                Err(error) => break error,
            }
        };
        assert_eq!(got, data);
        assert!(error.to_string().contains("injected wake socket failure"));
        let (stream, _holder) = UnixStream::pair().unwrap();
        assert!(Hub::open(Arc::clone(&hub), stream).is_err());
    }

    /// Buffered bytes belong to the caller even when waking the thread fails.
    #[tokio::test]
    async fn a_short_buffered_read_survives_a_wake_failure() {
        buffered_read_progress_survives_a_wake_failure(17).await;
    }

    #[tokio::test]
    async fn a_full_buffered_read_survives_a_wake_failure() {
        buffered_read_progress_survives_a_wake_failure(BUFFER).await;
    }

    fn holder_bytes(holder: &mut UnixStream) -> Vec<u8> {
        holder.set_nonblocking(true).unwrap();
        let mut got = Vec::new();
        let mut chunk = [0_u8; 64];
        loop {
            match holder.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => got.extend_from_slice(&chunk[..n]),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => panic!("holder read failed: {error}"),
            }
        }
        got
    }

    fn observe_wake_lock(hub: &Arc<Hub>, session: &Arc<Session>) -> std::thread::JoinHandle<bool> {
        hub.wake_gate.hold_next();
        let hub = Arc::clone(hub);
        let session = Arc::clone(session);
        std::thread::spawn(move || {
            hub.wake_gate.wait_entered();
            let locked = matches!(
                session.state.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            );
            hub.wake_gate.release(true);
            locked
        })
    }

    /// A failed wake publishes no new bytes, even with older queued bytes or
    /// an older send already in flight.
    async fn admission_failed_write_with_old(send_old: usize) {
        let hub = Hub::start_without_thread().unwrap();
        let (stream, mut holder) = UnixStream::pair().unwrap();
        let app = Hub::open(Arc::clone(&hub), stream).unwrap();
        let session = Arc::clone(&app.session);
        let old = [1_u8, 2, 3, 4, 5, 6, 7];
        let new = [11_u8, 12, 13, 14, 15];
        app.session.lock().to_holder.extend(old);
        let (mut waiters, _holders) =
            pending_waiters(&hub, &[Waiter::Read, Waiter::Write, Waiter::Shutdown]);
        let sender = if send_old > 0 {
            session.send_gate.hold_next();
            let sender_session = Arc::clone(&session);
            let sender = std::thread::spawn(move || {
                let mut scratch = vec![0_u8; send_old];
                sender_session.write_socket(&mut scratch);
            });
            session.send_gate.wait_entered();
            Some(sender)
        } else {
            None
        };
        let coordinator = observe_wake_lock(&hub, &session);
        let woken = Arc::new(WakeCount(AtomicUsize::new(0)));
        let waker = Waker::from(woken);
        let mut cx = Context::from_waker(&waker);
        let mut app = app;
        let result = Pin::new(&mut app).poll_write(&mut cx, new.as_slice());
        let locked_during_wake = coordinator.join().unwrap();
        if let Some(sender) = sender {
            session.send_gate.release(false);
            sender.join().unwrap();
        }
        assert!(
            locked_during_wake,
            "the session lock was not held during the wake"
        );
        assert!(
            session.lock().to_holder.is_empty(),
            "failed bridge kept queued bytes"
        );
        match result {
            Poll::Ready(Err(error)) => assert!(
                error.to_string().contains("injected wake socket failure"),
                "unexpected write error: {error}"
            ),
            other => panic!("a failed write returned {other:?}"),
        }
        assert!(hub.is_failed());
        for waiter in &mut waiters {
            waiter.assert_failed_after_wake();
        }
        assert_eq!(
            holder_bytes(&mut holder),
            old[..send_old].to_vec(),
            "the holder got other bytes"
        );
        let write_after = tokio::time::timeout(Duration::from_secs(1), app.write(b"z"))
            .await
            .expect("a write after the failure waited");
        assert!(write_after.is_err());
        assert!(app.flush().await.is_err());
        assert!(app.shutdown().await.is_err());
        let (stream, _holder) = UnixStream::pair().unwrap();
        assert!(Hub::open(Arc::clone(&hub), stream).is_err());
    }

    #[tokio::test]
    async fn a_write_whose_wake_fails_before_any_new_byte_reports_no_progress() {
        admission_failed_write_with_old(0).await;
    }

    #[tokio::test]
    async fn a_write_whose_wake_fails_never_sends_a_partial_new_prefix() {
        admission_failed_write_with_old(3).await;
    }

    #[tokio::test]
    async fn a_write_whose_wake_fails_never_sends_all_new_bytes() {
        admission_failed_write_with_old(7).await;
    }

    /// A sender trying to snapshot while the second write waits on its wake
    /// cannot take the unadmitted suffix.
    #[tokio::test]
    async fn a_sender_cannot_snapshot_unadmitted_second_write_during_wake() {
        let hub = Hub::start_without_thread().unwrap();
        let (stream, mut holder) = UnixStream::pair().unwrap();
        let app = Hub::open(Arc::clone(&hub), stream).unwrap();
        let session = Arc::clone(&app.session);
        let first = [1_u8, 2, 3, 4, 5, 6, 7];
        let second = [21_u8, 22, 23, 24, 25];
        let (mut waiters, _holders) =
            pending_waiters(&hub, &[Waiter::Read, Waiter::Write, Waiter::Shutdown]);
        let woken = Arc::new(WakeCount(AtomicUsize::new(0)));
        let waker = Waker::from(woken);
        let mut cx = Context::from_waker(&waker);
        let mut app = app;
        let first_result = Pin::new(&mut app).poll_write(&mut cx, first.as_slice());
        assert!(
            matches!(first_result, Poll::Ready(Ok(n)) if n == first.len()),
            "the earlier write was not admitted: {first_result:?}"
        );
        hub.wake_gate.hold_next();
        let controller = {
            let hub = Arc::clone(&hub);
            let session = Arc::clone(&session);
            std::thread::spawn(move || {
                hub.wake_gate.wait_entered();
                let locked = matches!(
                    session.state.try_lock(),
                    Err(std::sync::TryLockError::WouldBlock)
                );
                session.snapshot_try.store(true, Ordering::Release);
                let sender_session = Arc::clone(&session);
                let sender = std::thread::spawn(move || {
                    let mut scratch = vec![0_u8; first.len() + second.len()];
                    sender_session.write_socket(&mut scratch);
                });
                sender.join().unwrap();
                hub.wake_gate.release(true);
                locked
            })
        };
        let second_result = Pin::new(&mut app).poll_write(&mut cx, second.as_slice());
        let locked_during_wake = controller.join().unwrap();
        let got = holder_bytes(&mut holder);
        assert!(
            !got.iter().any(|byte| second.contains(byte)),
            "the failed write sent unadmitted bytes: {got:?}"
        );
        assert!(
            got.iter().all(|byte| first.contains(byte)),
            "the holder got other bytes: {got:?}"
        );
        assert!(
            matches!(
                second_result,
                Poll::Ready(Err(ref error)) if error.to_string().contains("injected wake socket failure")
            ),
            "the second write returned {second_result:?}"
        );
        assert!(
            locked_during_wake,
            "the session lock was not held during the wake"
        );
        assert!(hub.is_failed());
        for waiter in &mut waiters {
            waiter.assert_failed_after_wake();
        }
        assert!(app.flush().await.is_err());
        assert!(app.shutdown().await.is_err());
        let (stream, _holder) = UnixStream::pair().unwrap();
        assert!(Hub::open(Arc::clone(&hub), stream).is_err());
    }

    /// Dropping a write future after a failed wake must not leave its new
    /// bytes observable to the holder.
    #[tokio::test]
    async fn a_canceled_write_does_not_send_its_new_bytes() {
        let hub = Hub::start_without_thread().unwrap();
        let (stream, mut holder) = UnixStream::pair().unwrap();
        let app = Hub::open(Arc::clone(&hub), stream).unwrap();
        let session = Arc::clone(&app.session);
        let old = [1_u8, 2, 3, 4, 5, 6, 7];
        let new = [11_u8, 12, 13, 14, 15];
        app.session.lock().to_holder.extend(old);
        let (mut waiters, _holders) =
            pending_waiters(&hub, &[Waiter::Read, Waiter::Write, Waiter::Shutdown]);
        session.send_gate.hold_next();
        let old_len = old.len();
        let sender_session = Arc::clone(&session);
        let sender = std::thread::spawn(move || {
            let mut scratch = vec![0_u8; old_len];
            sender_session.write_socket(&mut scratch);
        });
        session.send_gate.wait_entered();
        let coordinator = observe_wake_lock(&hub, &session);
        let woken = Arc::new(WakeCount(AtomicUsize::new(0)));
        let waker = Waker::from(woken);
        let mut cx = Context::from_waker(&waker);
        let mut app = app;
        let mut future = Box::pin(app.write(new.as_slice()));
        let first = future.as_mut().poll(&mut cx);
        drop(future);
        let locked_during_wake = coordinator.join().unwrap();
        session.send_gate.release(false);
        sender.join().unwrap();
        assert!(
            locked_during_wake,
            "the session lock was not held during the wake"
        );
        let got = holder_bytes(&mut holder);
        assert_eq!(got, old.to_vec(), "canceled write sent new bytes: {got:?}");
        assert!(
            matches!(first, Poll::Ready(Err(_))),
            "a failed write returned {first:?}"
        );
        assert!(hub.is_failed());
        for waiter in &mut waiters {
            waiter.assert_failed_after_wake();
        }
        assert!(app.flush().await.is_err());
        assert!(app.shutdown().await.is_err());
        let (stream, _holder) = UnixStream::pair().unwrap();
        assert!(Hub::open(Arc::clone(&hub), stream).is_err());
    }

    /// Reusing the canceled buffer allocation and length with new bytes must
    /// not report the canceled prefix as progress for the new write.
    #[tokio::test]
    async fn a_reused_buffer_after_cancel_reports_no_old_progress() {
        let hub = Hub::start_without_thread().unwrap();
        let (stream, mut holder) = UnixStream::pair().unwrap();
        let app = Hub::open(Arc::clone(&hub), stream).unwrap();
        let session = Arc::clone(&app.session);
        let old = [1_u8, 2, 3, 4, 5, 6, 7];
        let mut data = vec![11_u8, 12, 13, 14, 15];
        app.session.lock().to_holder.extend(old);
        let (mut waiters, _holders) =
            pending_waiters(&hub, &[Waiter::Read, Waiter::Write, Waiter::Shutdown]);
        session.send_gate.hold_next();
        let old_len = old.len();
        let sender_session = Arc::clone(&session);
        let sender = std::thread::spawn(move || {
            let mut scratch = vec![0_u8; old_len];
            sender_session.write_socket(&mut scratch);
        });
        session.send_gate.wait_entered();
        let coordinator = observe_wake_lock(&hub, &session);
        let woken = Arc::new(WakeCount(AtomicUsize::new(0)));
        let waker = Waker::from(woken);
        let mut cx = Context::from_waker(&waker);
        let mut app = app;
        let mut future = Box::pin(app.write(data.as_slice()));
        let first = future.as_mut().poll(&mut cx);
        drop(future);
        let locked_during_wake = coordinator.join().unwrap();
        session.send_gate.release(false);
        sender.join().unwrap();
        assert!(
            locked_during_wake,
            "the session lock was not held during the wake"
        );
        assert!(
            matches!(first, Poll::Ready(Err(_))),
            "first failed write returned {first:?}"
        );
        let addr = data.as_ptr() as usize;
        for byte in &mut data {
            *byte += 10;
        }
        assert_eq!(data.as_ptr() as usize, addr);
        let second = Pin::new(&mut app).poll_write(&mut cx, data.as_slice());
        let got = holder_bytes(&mut holder);
        assert!(
            matches!(second, Poll::Ready(Err(_))),
            "reused buffer reported progress: {second:?}"
        );
        assert_eq!(got, old.to_vec(), "canceled write sent old bytes: {got:?}");
        assert!(hub.is_failed());
        for waiter in &mut waiters {
            waiter.assert_failed_after_wake();
        }
        assert!(app.flush().await.is_err());
        assert!(app.shutdown().await.is_err());
        let (stream, _holder) = UnixStream::pair().unwrap();
        assert!(Hub::open(Arc::clone(&hub), stream).is_err());
    }

    struct ReentrantWake {
        app: Arc<Mutex<Option<Bridged>>>,
        result: Arc<Mutex<Option<Poll<io::Result<usize>>>>>,
        data: Arc<Vec<u8>>,
    }

    impl Wake for ReentrantWake {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            let mut app = self.app.lock().unwrap().take().expect("an app to poll");
            let woken = Arc::new(WakeCount(AtomicUsize::new(0)));
            let waker = Waker::from(woken);
            let mut cx = Context::from_waker(&waker);
            let result = Pin::new(&mut app).poll_write(&mut cx, self.data.as_slice());
            *self.result.lock().unwrap() = Some(result);
            *self.app.lock().unwrap() = Some(app);
        }
    }

    /// Hub failure wakes a synchronous custom waker that reenters `poll_write`
    /// on another session, without holding locks or deadlocking.
    #[tokio::test]
    async fn a_reentrant_waiter_gets_hub_failure_without_deadlock() {
        let hub = Hub::start_without_thread().unwrap();
        let (waiter_stream, _waiter_holder) = UnixStream::pair().unwrap();
        let mut waiter = Hub::open(Arc::clone(&hub), waiter_stream).unwrap();
        waiter.session.lock().to_holder.extend(vec![0_u8; BUFFER]);
        let slot = Arc::new(Mutex::new(None));
        let result = Arc::new(Mutex::new(None));
        let data = Arc::new(vec![b'z']);
        let waker = Waker::from(Arc::new(ReentrantWake {
            app: Arc::clone(&slot),
            result: Arc::clone(&result),
            data: Arc::clone(&data),
        }));
        let mut cx = Context::from_waker(&waker);
        let first = Pin::new(&mut waiter).poll_write(&mut cx, b"x");
        assert!(
            matches!(first, Poll::Pending),
            "a full waiter did not wait: {first:?}"
        );
        *slot.lock().unwrap() = Some(waiter);
        let (mut waiters, _holders) = pending_waiters(&hub, &[Waiter::Read, Waiter::Shutdown]);
        let (primary_stream, _primary_holder) = UnixStream::pair().unwrap();
        let mut primary = Hub::open(Arc::clone(&hub), primary_stream).unwrap();
        hub.fail_wake();
        let primary_woken = Arc::new(WakeCount(AtomicUsize::new(0)));
        let primary_waker = Waker::from(primary_woken);
        let mut primary_cx = Context::from_waker(&primary_waker);
        let primary_result = Pin::new(&mut primary).poll_write(&mut primary_cx, b"new");
        assert!(
            matches!(
                primary_result,
                Poll::Ready(Err(ref error)) if error.to_string().contains("injected wake socket failure")
            ),
            "primary write returned {primary_result:?}"
        );
        assert!(hub.is_failed());
        for waiter in &mut waiters {
            waiter.assert_failed_after_wake();
        }
        let reentered = result
            .lock()
            .unwrap()
            .take()
            .expect("the reentrant waiter was not woken");
        assert!(
            matches!(reentered, Poll::Ready(Err(_))),
            "the reentrant waiter got {reentered:?}"
        );
        assert!(slot.lock().unwrap().is_some());
        let (stream, _holder) = UnixStream::pair().unwrap();
        assert!(Hub::open(Arc::clone(&hub), stream).is_err());
    }

    /// An oversized packet from the paired sender carries no wake bytes and
    /// is discarded without failing the hub.
    #[test]
    fn an_oversized_wake_packet_is_discarded() {
        let hub = Hub::start_without_thread().unwrap();
        hub.wake_tx.send(&[0_u8; 65]).unwrap();
        assert!(
            wake_readable(&hub.wake_rx, 2000),
            "the oversized wake did not arrive"
        );
        drain_wake(&hub.wake_rx).unwrap();
        assert!(!hub.is_failed());
        hub.wake().unwrap();
        assert!(
            wake_readable(&hub.wake_rx, 2000),
            "the paired wake did not arrive"
        );
        drain_wake(&hub.wake_rx).unwrap();
        assert!(!hub.is_failed());
        let (stream, _holder) = UnixStream::pair().unwrap();
        assert!(Hub::open(Arc::clone(&hub), stream).is_ok());
    }

    struct WakeCount(AtomicUsize);

    impl Wake for WakeCount {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum Waiter {
        Read,
        Write,
        Shutdown,
    }

    struct Pending {
        app: Bridged,
        side: Waiter,
        woken: Arc<WakeCount>,
        waker: Waker,
    }

    impl Pending {
        fn new(mut app: Bridged, side: Waiter) -> Self {
            let woken = Arc::new(WakeCount(AtomicUsize::new(0)));
            let waker = Waker::from(Arc::clone(&woken));
            let mut cx = Context::from_waker(&waker);
            if matches!(side, Waiter::Write) {
                let fill = vec![0_u8; BUFFER];
                assert!(matches!(
                    Pin::new(&mut app).poll_write(&mut cx, &fill),
                    Poll::Ready(Ok(n)) if n == BUFFER
                ));
            }
            assert!(
                matches!(poll_side(&mut app, side, &mut cx), Poll::Pending),
                "{side:?} did not wait"
            );
            Self {
                app,
                side,
                woken,
                waker,
            }
        }

        fn assert_failed_after_wake(&mut self) {
            assert!(
                self.woken.0.load(Ordering::SeqCst) > 0,
                "{:?} waiter was not woken",
                self.side
            );
            let mut cx = Context::from_waker(&self.waker);
            match poll_side(&mut self.app, self.side, &mut cx) {
                Poll::Ready(Err(_)) => {}
                other => panic!("{:?} waiter did not get an error: {other:?}", self.side),
            }
        }
    }

    fn poll_side(app: &mut Bridged, side: Waiter, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match side {
            Waiter::Read => {
                let mut buf = [0_u8; 8];
                let mut read = ReadBuf::new(&mut buf);
                Pin::new(app).poll_read(cx, &mut read)
            }
            Waiter::Write => {
                let data = [1_u8; 8];
                match Pin::new(app).poll_write(cx, &data) {
                    Poll::Ready(result) => Poll::Ready(result.map(|_| ())),
                    Poll::Pending => Poll::Pending,
                }
            }
            Waiter::Shutdown => Pin::new(app).poll_shutdown(cx),
        }
    }

    fn pending_waiters(hub: &Arc<Hub>, sides: &[Waiter]) -> (Vec<Pending>, Vec<UnixStream>) {
        let mut waiters = Vec::new();
        let mut holders = Vec::new();
        for &side in sides {
            let (stream, holder) = UnixStream::pair().unwrap();
            let app = Hub::open(Arc::clone(hub), stream).unwrap();
            waiters.push(Pending::new(app, side));
            holders.push(holder);
        }
        (waiters, holders)
    }

    #[test]
    fn a_stopped_hub_fails_pending_waiters_and_new_sessions() {
        let hub = Hub::start_without_thread().unwrap();
        let sides = [
            Waiter::Read,
            Waiter::Read,
            Waiter::Write,
            Waiter::Write,
            Waiter::Shutdown,
            Waiter::Shutdown,
        ];
        let (mut waiters, _holders) = pending_waiters(&hub, &sides);
        drop(Stopped(Arc::clone(&hub)));
        assert!(hub.is_failed());
        for waiter in &mut waiters {
            waiter.assert_failed_after_wake();
        }
        let (stream, _holder) = UnixStream::pair().unwrap();
        assert!(Hub::open(Arc::clone(&hub), stream).is_err());
    }

    #[test]
    fn a_wake_socket_failure_fails_pending_waiters_and_new_sessions() {
        let hub = Hub::start_without_thread().unwrap();
        let sides = [
            Waiter::Read,
            Waiter::Read,
            Waiter::Write,
            Waiter::Write,
            Waiter::Shutdown,
            Waiter::Shutdown,
        ];
        let (mut waiters, _holders) = pending_waiters(&hub, &sides);
        let (stream, _trigger_holder) = UnixStream::pair().unwrap();
        let mut trigger = Hub::open(Arc::clone(&hub), stream).unwrap();
        hub.fail_wake();
        let woken = Arc::new(WakeCount(AtomicUsize::new(0)));
        let waker = Waker::from(Arc::clone(&woken));
        let mut cx = Context::from_waker(&waker);
        assert!(matches!(
            Pin::new(&mut trigger).poll_write(&mut cx, b"x"),
            Poll::Ready(Err(_))
        ));
        assert!(hub.is_failed());
        for waiter in &mut waiters {
            waiter.assert_failed_after_wake();
        }
        let (stream, _holder) = UnixStream::pair().unwrap();
        assert!(Hub::open(Arc::clone(&hub), stream).is_err());
    }
}
