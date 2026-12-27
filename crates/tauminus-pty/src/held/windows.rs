// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Reaching a holder on Windows. Its socket is an `AF_UNIX` one, which tokio
//! does not open on Windows: two threads carry the bytes between it and an
//! in-memory stream the app reads as on Unix.
#![expect(
    unsafe_code,
    reason = "the process at the other end of a socket and its account have only Win32 handle APIs"
)]

use std::fs::OpenOptions;
use std::io::{self, Read as _, Write as _};
use std::net::Shutdown;
use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::os::windows::io::{AsRawHandle as _, AsRawSocket as _, FromRawHandle as _, OwnedHandle};
use std::path::Path;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{
    AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, DuplexStream, ReadBuf,
};
use uds_windows::UnixStream;
use windows_sys::Win32::Foundation::{HANDLE, LocalFree};
use windows_sys::Win32::Networking::WinSock::{SIO_AF_UNIX_GETPEERPID, SOCKET_ERROR, WSAIoctl};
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
/// wakes both threads even while the holder takes nothing. Shutting it down
/// first is done once what the app wrote has gone to the holder.
pub(super) struct Bridged {
    stream: DuplexStream,
    socket: UnixStream,
    /// How the writing thread ended, once it has.
    sent: Option<tokio::sync::oneshot::Receiver<io::Result<()>>>,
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
        let this = self.get_mut();
        std::task::ready!(Pin::new(&mut this.stream).poll_shutdown(cx))?;
        let Some(sent) = this.sent.as_mut() else {
            return Poll::Ready(Ok(()));
        };
        let sent = std::task::ready!(Pin::new(sent).poll(cx));
        this.sent = None;
        // A thread that ended without a word did not send it all.
        Poll::Ready(sent.unwrap_or_else(|_| Err(io::ErrorKind::BrokenPipe.into())))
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
    let (told, sent) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("held-write".into())
        .spawn(move || {
            let mut buffer = vec![0; BUFFER];
            let mut outgoing = outgoing;
            let ended = loop {
                match writer.block_on(from_app.read(&mut buffer)) {
                    Ok(0) => break Ok(()),
                    Ok(n) => {
                        if let Err(error) = outgoing.write_all(&buffer[..n]) {
                            break Err(error);
                        }
                    }
                    Err(error) => break Err(error),
                }
            };
            // The holder sees the app's end of writing. Its reading goes on:
            // what the holder sends after, as its last output and its exit,
            // still comes. Dropping the app's side closes the rest.
            let _ = outgoing.shutdown(Shutdown::Write);
            let _ = told.send(ended);
        })?;
    Ok(Bridged {
        stream: app,
        socket,
        sent: Some(sent),
    })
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
    use std::time::Duration;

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
        let mut app = bridge(stream, &tokio::runtime::Handle::current()).unwrap();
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
        let mut app = bridge(stream, &tokio::runtime::Handle::current()).unwrap();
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
