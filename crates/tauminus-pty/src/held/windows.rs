// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Reaching a holder on Windows. Its socket is an `AF_UNIX` one, which tokio
//! does not open on Windows: two threads carry the bytes between it and an
//! in-memory stream the app reads as on Unix.
#![expect(
    unsafe_code,
    reason = "the process at the other end of a socket and its account have only Win32 handle APIs"
)]

use std::io::{self, Read as _, Write as _};
use std::net::Shutdown;
use std::os::windows::io::{AsRawSocket as _, FromRawHandle as _, OwnedHandle};
use std::path::Path;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{
    AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, DuplexStream, ReadBuf,
};
use uds_windows::UnixStream;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Networking::WinSock::{SIO_AF_UNIX_GETPEERPID, SOCKET_ERROR, WSAIoctl};
use windows_sys::Win32::Security::{
    EqualSid, GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};

/// What the bridge holds at most in each way. The holder paces its output
/// by what the app acknowledges, so this is only a buffer.
const BUFFER: usize = 64 * 1024;

/// Connects to the holder at `path`, and gives the stream and its process.
/// Refuses a process of another account.
pub(super) fn connect(path: &Path) -> io::Result<(UnixStream, u32)> {
    let stream = UnixStream::connect(path)?;
    let process = peer_pid(&stream)?;
    if !same_account(process)? {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok((stream, process))
}

/// The app's end of a bridge. Dropping it closes the socket at once, which
/// wakes both threads even while the holder takes nothing.
pub(super) struct Bridged {
    stream: DuplexStream,
    socket: UnixStream,
}

impl Drop for Bridged {
    fn drop(&mut self) {
        let _ = self.socket.shutdown(Shutdown::Both);
    }
}

impl AsyncRead for Bridged {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for Bridged {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().stream).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_shutdown(cx)
    }
}

/// The stream the app reads and writes, carried to and from `stream` by two
/// threads. They end when either side closes.
pub(super) fn bridge(stream: UnixStream, runtime: &tokio::runtime::Handle) -> io::Result<Bridged> {
    let (app, far) = tokio::io::duplex(BUFFER);
    let (mut from_app, mut to_app) = tokio::io::split(far);
    let socket = stream.try_clone()?;
    let mut incoming = stream.try_clone()?;
    let outgoing = stream;
    let reader = runtime.clone();
    std::thread::Builder::new()
        .name("held-read".into())
        .spawn(move || {
            let mut buffer = vec![0; BUFFER];
            while let Ok(n @ 1..) = incoming.read(&mut buffer) {
                let passed = reader.block_on(to_app.write_all(&buffer[..n]));
                if passed.is_err() {
                    break;
                }
            }
            // The app sees the end; the holder that the app is gone.
            let _ = reader.block_on(to_app.shutdown());
            let _ = incoming.shutdown(Shutdown::Read);
        })?;
    let writer = runtime.clone();
    std::thread::Builder::new()
        .name("held-write".into())
        .spawn(move || {
            let mut buffer = vec![0; BUFFER];
            let mut outgoing = outgoing;
            loop {
                match writer.block_on(from_app.read(&mut buffer)) {
                    Ok(n @ 1..) if outgoing.write_all(&buffer[..n]).is_ok() => {}
                    _ => break,
                }
            }
            // Also wakes the reader, which waits for the holder.
            let _ = outgoing.shutdown(Shutdown::Both);
        })?;
    Ok(Bridged {
        stream: app,
        socket,
    })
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
    use std::time::Duration;

    #[tokio::test]
    async fn bytes_cross_the_bridge_both_ways_and_an_end_is_seen() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("s");
        let listener = uds_windows::UnixListener::bind(&path).unwrap();
        let dialled = {
            let path = path.clone();
            tokio::task::spawn_blocking(move || connect(&path))
        };
        let (mut holder, _) = listener.accept().unwrap();
        let (stream, process) = dialled.await.unwrap().unwrap();
        assert_eq!(process, std::process::id());
        let mut app = bridge(stream, &tokio::runtime::Handle::current()).unwrap();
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

    /// A holder that takes no input, as when its program reads none, does
    /// not keep the bridge once the app leaves.
    #[tokio::test]
    async fn an_app_that_leaves_ends_the_bridge_while_the_holder_takes_nothing() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("s");
        let listener = uds_windows::UnixListener::bind(&path).unwrap();
        let dialled = {
            let path = path.clone();
            tokio::task::spawn_blocking(move || connect(&path))
        };
        let (mut holder, _) = listener.accept().unwrap();
        let (stream, _) = dialled.await.unwrap().unwrap();
        let mut app = bridge(stream, &tokio::runtime::Handle::current()).unwrap();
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
}
