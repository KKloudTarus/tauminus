// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The Win32 calls of the Windows modes: owner-only folders, the process at
//! the other end of a socket, processes known by number and start, and the
//! pseudoconsole of a session holder, from the system or from a `conpty.dll`
//! (ADR 0045, ADR 0053).
#![allow(
    unsafe_code,
    reason = "security descriptors, socket peers, processes, jobs and pseudoconsoles have only Win32 handle APIs"
)]

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::windows::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::windows::io::{
    AsRawHandle as _, AsRawSocket as _, FromRawHandle as _, OwnedHandle, RawSocket,
};
use std::path::Path;
use std::ptr;
use std::sync::OnceLock;

use uds_windows::UnixStream;
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, FILETIME, GetLastError, HANDLE, HANDLE_FLAG_INHERIT,
        INVALID_HANDLE_VALUE, LocalFree, SetHandleInformation, WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    Networking::WinSock::{
        SIO_AF_UNIX_GETPEERPID, SOCKET_ERROR, WSAGetLastError, WSAIoctl, WSAPOLLFD, WSAPoll,
    },
    Security::{self as security, Authorization as auth},
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CreateDirectoryW, FILE_ALL_ACCESS, GetFileInformationByHandle,
    },
    System::{
        Console::{
            COORD, ClosePseudoConsole, CreatePseudoConsole, GetStdHandle, HPCON,
            ResizePseudoConsole, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
            SetConsoleCtrlHandler, SetStdHandle,
        },
        JobObjects as jobs,
        LibraryLoader::{
            GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
            LoadLibraryExW,
        },
        Pipes::CreatePipe,
        SystemInformation::{GetSystemDirectoryW, GetSystemWindowsDirectoryW, GetTickCount64},
        Threading::{
            self as threads, CreateEventW, EVENT_MODIFY_STATE, GetCurrentProcess,
            GetExitCodeProcess, GetProcessTimes, OpenEventW, OpenProcess, OpenProcessToken,
            ResumeThread, SetEvent, TerminateProcess, WaitForSingleObject,
        },
    },
};

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

fn wide(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain([0]).collect()
}

/// Takes ownership of a handle a Win32 call returned, or its error.
fn owned(raw: HANDLE) -> io::Result<OwnedHandle> {
    if raw.is_null() || raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the caller passes a handle that a Win32 call just opened for it.
    Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
}

pub(crate) fn peer_pid(socket: &UnixStream) -> io::Result<u32> {
    let mut pid = 0u32;
    let mut returned = 0;
    let raw_socket = usize::try_from(socket.as_raw_socket()).map_err(|_| invalid())?;
    // SAFETY: the socket stays live and the four-byte output buffer is writable.
    let rc = unsafe {
        WSAIoctl(
            raw_socket,
            SIO_AF_UNIX_GETPEERPID,
            ptr::null(),
            0,
            ptr::from_mut(&mut pid).cast(),
            4,
            &raw mut returned,
            ptr::null_mut(),
            None,
        )
    };
    if rc == SOCKET_ERROR {
        // SAFETY: reads the calling thread's Winsock error immediately after WSAIoctl failed.
        return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
    }
    // The Windows AF_UNIX provider can return the PID with a zero byte count.
    // A zero-initialized PID must still be populated, and the caller matches its child.
    if !matches!(returned, 0 | 4) || pid == 0 {
        return Err(invalid());
    }
    Ok(pid)
}

pub(crate) struct LocalAllocation(*mut std::ffi::c_void);
impl Drop for LocalAllocation {
    fn drop(&mut self) {
        // SAFETY: each allocation is returned by a Win32 API that transfers LocalFree ownership.
        unsafe {
            LocalFree(self.0);
        }
    }
}

pub(crate) fn user_token() -> io::Result<Vec<usize>> {
    // SAFETY: OpenProcessToken returns a new owned handle. TOKEN_USER contains
    // an interior SID pointer and requires aligned storage through the ACL operations.
    unsafe {
        let mut token = ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), security::TOKEN_QUERY, &raw mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let _handle = OwnedHandle::from_raw_handle(token);
        let mut size = 0;
        security::GetTokenInformation(
            token,
            security::TokenUser,
            ptr::null_mut(),
            0,
            &raw mut size,
        );
        if size == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut user = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
        if security::GetTokenInformation(
            token,
            security::TokenUser,
            user.as_mut_ptr().cast(),
            size,
            &raw mut size,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(user)
    }
}

pub(crate) fn create_directory(path: &Path, user: &[usize]) -> io::Result<()> {
    // SAFETY: user is the aligned live GetTokenInformation buffer. Both
    // Win32-allocated strings/descriptors are freed after CreateDirectoryW.
    unsafe {
        let sid = (*user.as_ptr().cast::<security::TOKEN_USER>()).User.Sid;
        let mut text = ptr::null_mut();
        if auth::ConvertSidToStringSidW(sid, &raw mut text) == 0 {
            return Err(io::Error::last_os_error());
        }
        let _sid_text = LocalAllocation(text.cast());
        let mut len = 0;
        while *text.add(len) != 0 {
            len += 1;
        }
        let sid =
            String::from_utf16(std::slice::from_raw_parts(text, len)).map_err(|_| invalid())?;
        let sddl: Vec<u16> = format!("O:{sid}D:P(A;OICI;FA;;;{sid})")
            .encode_utf16()
            .chain([0])
            .collect();
        let mut security = ptr::null_mut();
        if auth::ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            1,
            &raw mut security,
            ptr::null_mut(),
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let _security = LocalAllocation(security);
        let attr = security::SECURITY_ATTRIBUTES {
            nLength: u32::try_from(size_of::<security::SECURITY_ATTRIBUTES>())
                .map_err(|_| invalid())?,
            lpSecurityDescriptor: security,
            bInheritHandle: 0,
        };
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        if CreateDirectoryW(wide.as_ptr(), &raw const attr) == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

pub(crate) fn verify_directory(file: &File, user: &[usize]) -> io::Result<()> {
    // SAFETY: GetSecurityInfo returns pointers into the owned descriptor;
    // inspect the ACE only after checking its type and the owner against TOKEN_USER.
    unsafe {
        let mut owner = ptr::null_mut();
        let mut dacl = ptr::null_mut();
        let mut sd = ptr::null_mut();
        let rc = auth::GetSecurityInfo(
            file.as_raw_handle(),
            auth::SE_FILE_OBJECT,
            security::OWNER_SECURITY_INFORMATION | security::DACL_SECURITY_INFORMATION,
            &raw mut owner,
            ptr::null_mut(),
            &raw mut dacl,
            ptr::null_mut(),
            &raw mut sd,
        );
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc.cast_signed()));
        }
        let _sd = LocalAllocation(sd);
        let sid = (*user.as_ptr().cast::<security::TOKEN_USER>()).User.Sid;
        let mut flags = 0;
        let mut rev = 0;
        let mut ace = ptr::null_mut();
        let ok = !owner.is_null()
            && security::EqualSid(owner, sid) != 0
            && !dacl.is_null()
            && (*dacl).AceCount == 1
            && security::GetSecurityDescriptorControl(sd, &raw mut flags, &raw mut rev) != 0
            && flags & security::SE_DACL_PROTECTED != 0
            && security::GetAce(dacl, 0, &raw mut ace) != 0
            && (*ace.cast::<security::ACE_HEADER>()).AceType == 0
            && (*ace.cast::<security::ACE_HEADER>()).AceFlags == 3
            && (*ace.cast::<security::ACCESS_ALLOWED_ACE>()).Mask == FILE_ALL_ACCESS
            && security::EqualSid(
                ptr::addr_of_mut!((*ace.cast::<security::ACCESS_ALLOWED_ACE>()).SidStart).cast(),
                sid,
            ) != 0;
        if !ok {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    Ok(())
}

/// Whether the pipe behind `file` belongs to this user.
pub(crate) fn owns_pipe(file: &File) -> io::Result<bool> {
    let user = user_token()?;
    let mut owner = ptr::null_mut();
    let mut sd = ptr::null_mut();
    // SAFETY: the handle is open for the call, and `owner` points into the
    // descriptor, which lives until the end of this function.
    unsafe {
        let rc = auth::GetSecurityInfo(
            file.as_raw_handle(),
            auth::SE_KERNEL_OBJECT,
            security::OWNER_SECURITY_INFORMATION,
            &raw mut owner,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &raw mut sd,
        );
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc.cast_signed()));
        }
        let _sd = LocalAllocation(sd);
        let sid = (*user.as_ptr().cast::<security::TOKEN_USER>()).User.Sid;
        Ok(!owner.is_null() && security::EqualSid(owner, sid) != 0)
    }
}

/// The security identifier of a token's user, as bytes that compare equal for
/// the same account.
fn sid_bytes(user: &[usize]) -> io::Result<Vec<u8>> {
    // SAFETY: user is a live TOKEN_USER buffer from GetTokenInformation, and
    // GetLengthSid reads only the SID it points to.
    unsafe {
        let sid = (*user.as_ptr().cast::<security::TOKEN_USER>()).User.Sid;
        if security::IsValidSid(sid) == 0 {
            return Err(invalid());
        }
        let len = security::GetLengthSid(sid) as usize;
        Ok(std::slice::from_raw_parts(sid.cast::<u8>(), len).to_vec())
    }
}

/// The account this process runs as.
pub(crate) fn own_user() -> io::Result<Vec<u8>> {
    sid_bytes(&user_token()?)
}

/// A process by its number, opened to look at it and to wait for it.
#[derive(Debug)]
pub(crate) struct Process(OwnedHandle);

impl Process {
    /// Opens `pid`. With `terminate`, also to end it.
    pub(crate) fn open(pid: u32, terminate: bool) -> io::Result<Self> {
        let mut rights = threads::PROCESS_QUERY_LIMITED_INFORMATION | threads::PROCESS_SYNCHRONIZE;
        if terminate {
            rights |= threads::PROCESS_TERMINATE;
        }
        // SAFETY: OpenProcess returns a new handle or null.
        owned(unsafe { OpenProcess(rights, 0, pid) }).map(Self)
    }

    pub(crate) fn from_handle(handle: OwnedHandle) -> Self {
        Self(handle)
    }

    /// When it started, in 100 ns since 1601. Its number may be given to
    /// another process once it ended; this tells them apart.
    pub(crate) fn started(&self) -> io::Result<u64> {
        let mut times = [FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        }; 4];
        let [created, exited, kernel, user] = &mut times;
        // SAFETY: the handle is live and the four outputs are writable.
        let ok = unsafe { GetProcessTimes(self.0.as_raw_handle(), created, exited, kernel, user) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(u64::from(created.dwHighDateTime) << 32 | u64::from(created.dwLowDateTime))
    }

    /// Whether it still runs.
    pub(crate) fn running(&self) -> bool {
        // SAFETY: the handle is live and opened with SYNCHRONIZE.
        unsafe { WaitForSingleObject(self.0.as_raw_handle(), 0) == WAIT_TIMEOUT }
    }

    /// Waits until it ended.
    pub(crate) fn wait(&self) {
        // SAFETY: the handle is live and opened with SYNCHRONIZE.
        unsafe { WaitForSingleObject(self.0.as_raw_handle(), threads::INFINITE) };
    }

    /// How it ended, once it did.
    pub(crate) fn exit_code(&self) -> Option<u32> {
        // SAFETY: the handle is live and opened with SYNCHRONIZE.
        if unsafe { WaitForSingleObject(self.0.as_raw_handle(), 0) } != WAIT_OBJECT_0 {
            return None;
        }
        let mut code = 0;
        // SAFETY: the handle is live and the output is writable.
        let ok = unsafe { GetExitCodeProcess(self.0.as_raw_handle(), &raw mut code) };
        (ok != 0).then_some(code)
    }

    pub(crate) fn terminate(&self, code: u32) -> io::Result<()> {
        // SAFETY: the handle is live; a process that already ended stays ended.
        if unsafe { TerminateProcess(self.0.as_raw_handle(), code) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// The account it runs as.
    pub(crate) fn user(&self) -> io::Result<Vec<u8>> {
        // SAFETY: OpenProcessToken returns a new owned token handle; the
        // buffer is sized by the first call and aligned for TOKEN_USER.
        unsafe {
            let mut token = ptr::null_mut();
            if OpenProcessToken(
                self.0.as_raw_handle(),
                security::TOKEN_QUERY,
                &raw mut token,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let token = OwnedHandle::from_raw_handle(token);
            let mut size = 0;
            security::GetTokenInformation(
                token.as_raw_handle(),
                security::TokenUser,
                ptr::null_mut(),
                0,
                &raw mut size,
            );
            if size == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut user = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
            if security::GetTokenInformation(
                token.as_raw_handle(),
                security::TokenUser,
                user.as_mut_ptr().cast(),
                size,
                &raw mut size,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            sid_bytes(&user)
        }
    }
}

/// Which file an open handle is: its volume and its index there.
pub(crate) fn file_id(file: &File) -> io::Result<(u32, u64)> {
    // SAFETY: the handle is live and the output structure is writable.
    unsafe {
        let mut info: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
        if GetFileInformationByHandle(file.as_raw_handle(), &raw mut info) == 0 {
            return Err(io::Error::last_os_error());
        }
        let index = u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow);
        Ok((info.dwVolumeSerialNumber, index))
    }
}

/// Keeps a handle from the processes this one starts.
pub(crate) fn not_inherited(handle: &impl std::os::windows::io::AsRawHandle) -> io::Result<()> {
    // SAFETY: the handle is live for the duration of the call.
    if unsafe { SetHandleInformation(handle.as_raw_handle(), HANDLE_FLAG_INHERIT, 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Closes standard input, output and error, and puts `NUL` in their place.
pub(crate) fn leave_std_handles() -> io::Result<()> {
    let null = File::options().read(true).write(true).open("NUL")?;
    // Two of them may be one handle, which is closed once.
    let mut old: Vec<HANDLE> = Vec::with_capacity(3);
    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: reads and sets this process's own standard handle; `null`
        // is open for as long as this runs.
        let handle = unsafe {
            let handle = GetStdHandle(which);
            if SetStdHandle(which, null.as_raw_handle()) == 0 {
                return Err(io::Error::last_os_error());
            }
            handle
        };
        if !handle.is_null() && handle != INVALID_HANDLE_VALUE && !old.contains(&handle) {
            old.push(handle);
        }
    }
    for handle in old {
        // SAFETY: a handle this process owned, which nothing names any more.
        unsafe { CloseHandle(handle) };
    }
    // The three now refer to it, and it stays open for as long as they do.
    std::mem::forget(null);
    Ok(())
}

/// Milliseconds since the machine started.
pub(crate) fn uptime_ms() -> u64 {
    // SAFETY: no arguments.
    unsafe { GetTickCount64() }
}

/// Borrows the socket of `owner` for as long as `owner` is borrowed.
pub(crate) fn borrow_socket<T: std::os::windows::io::AsRawSocket>(
    owner: &T,
) -> std::os::windows::io::BorrowedSocket<'_> {
    // SAFETY: the socket belongs to `owner`, which outlives the borrow.
    unsafe { std::os::windows::io::BorrowedSocket::borrow_raw(owner.as_raw_socket()) }
}

/// What [`poll`] waits for on `socket`.
pub(crate) fn poll_entry(socket: RawSocket, events: i16) -> io::Result<WSAPOLLFD> {
    Ok(WSAPOLLFD {
        fd: usize::try_from(socket).map_err(|_| invalid())?,
        events,
        revents: 0,
    })
}

/// `WSAPoll` over sockets, which says in each `revents` what came. `None`
/// waits for ever.
pub(crate) fn poll(fds: &mut [WSAPOLLFD], timeout_ms: Option<u32>) -> io::Result<usize> {
    let timeout = timeout_ms.map_or(-1, |ms| i32::try_from(ms).unwrap_or(i32::MAX));
    let count = u32::try_from(fds.len()).map_err(|_| invalid())?;
    // SAFETY: fds is a live array of `count` initialized entries.
    let ready = unsafe { WSAPoll(fds.as_mut_ptr(), count, timeout) };
    if ready == SOCKET_ERROR {
        // SAFETY: reads the calling thread's Winsock error at once.
        return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
    }
    Ok(usize::try_from(ready).unwrap_or(0))
}

/// An anonymous pipe that no process this one starts inherits.
pub(crate) fn pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
    let (mut read, mut write) = (ptr::null_mut(), ptr::null_mut());
    // SAFETY: both outputs are writable; null attributes make the handles
    // not inheritable.
    if unsafe { CreatePipe(&raw mut read, &raw mut write, ptr::null(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((owned(read)?, owned(write)?))
}

type CreateConsole = unsafe extern "system" fn(COORD, HANDLE, HANDLE, u32, *mut HPCON) -> i32;
type ResizeConsole = unsafe extern "system" fn(HPCON, COORD) -> i32;
type CloseConsole = unsafe extern "system" fn(HPCON);

/// The calls of one console host.
#[derive(Debug)]
struct ConsoleApi {
    create: CreateConsole,
    resize: ResizeConsole,
    close: CloseConsole,
}

/// The console host built into Windows.
static SYSTEM_HOST: ConsoleApi = ConsoleApi {
    create: CreatePseudoConsole,
    resize: ResizePseudoConsole,
    close: ClosePseudoConsole,
};
/// The one [`use_console_library`] loaded.
static LOADED_HOST: OnceLock<ConsoleApi> = OnceLock::new();

/// Makes the later pseudoconsoles of this process come from the `conpty.dll` at
/// `library`, an absolute path, instead of the system. It starts the
/// `OpenConsole.exe` beside it, so the caller vouches for both files and keeps
/// them from being changed.
pub(crate) fn use_console_library(library: &Path) -> io::Result<()> {
    // A bare or relative name would be looked for on a search path.
    if !library.is_absolute() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let name = wide(library.as_os_str());
    // SAFETY: `name` is NUL-terminated and lives across the call. The flags
    // look for what the library imports in its folder and in System32 only.
    let module = unsafe {
        LoadLibraryExW(
            name.as_ptr(),
            ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    };
    if module.is_null() {
        return Err(io::Error::last_os_error());
    }
    let export = |name: &std::ffi::CStr| {
        // SAFETY: the module stays loaded for the life of the process, and
        // `name` is NUL-terminated.
        unsafe { GetProcAddress(module, name.as_ptr().cast()) }.ok_or_else(io::Error::last_os_error)
    };
    let (create, resize, close) = (
        export(c"CreatePseudoConsole")?,
        export(c"ResizePseudoConsole")?,
        export(c"ClosePseudoConsole")?,
    );
    // SAFETY: conpty.dll exports these names with the signatures of the system's
    // functions of the same names, which the types here are.
    let api = unsafe {
        type Export = unsafe extern "system" fn() -> isize;
        ConsoleApi {
            create: std::mem::transmute::<Export, CreateConsole>(create),
            resize: std::mem::transmute::<Export, ResizeConsole>(resize),
            close: std::mem::transmute::<Export, CloseConsole>(close),
        }
    };
    LOADED_HOST
        .set(api)
        .map_err(|_| io::ErrorKind::AlreadyExists.into())
}

/// A pseudoconsole, and the console host that made it.
#[derive(Debug)]
pub(crate) struct PseudoConsole(HPCON, &'static ConsoleApi);

// SAFETY: an HPCON may be used and closed from any thread.
unsafe impl Send for PseudoConsole {}
// SAFETY: ResizePseudoConsole may be called from several threads.
unsafe impl Sync for PseudoConsole {}

fn coord(cols: u16, rows: u16) -> COORD {
    COORD {
        X: i16::try_from(cols).unwrap_or(i16::MAX),
        Y: i16::try_from(rows).unwrap_or(i16::MAX),
    }
}

impl PseudoConsole {
    /// Reads what is typed from `input` and writes what the programs show to
    /// `output`. Both stay with the console, which keeps its own copies.
    pub(crate) fn new(
        cols: u16,
        rows: u16,
        input: &OwnedHandle,
        output: &OwnedHandle,
    ) -> io::Result<Self> {
        let mut console: HPCON = 0;
        let host = LOADED_HOST.get().unwrap_or(&SYSTEM_HOST);
        // SAFETY: both pipe ends are live; the console duplicates them.
        let result = unsafe {
            (host.create)(
                coord(cols, rows),
                input.as_raw_handle(),
                output.as_raw_handle(),
                0,
                &raw mut console,
            )
        };
        if result < 0 {
            return Err(io::Error::from_raw_os_error(result));
        }
        Ok(Self(console, host))
    }

    pub(crate) fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        // SAFETY: the console is live until this value is dropped.
        let result = unsafe { (self.1.resize)(self.0, coord(cols, rows)) };
        if result < 0 {
            return Err(io::Error::from_raw_os_error(result));
        }
        Ok(())
    }
}

impl Drop for PseudoConsole {
    fn drop(&mut self) {
        // SAFETY: the console was created by this value and is closed once.
        // It tells the programs attached to it to close.
        unsafe { (self.1.close)(self.0) };
    }
}

/// A job whose processes end when its last handle closes.
#[derive(Debug)]
pub(crate) struct Job(OwnedHandle);

impl Job {
    pub(crate) fn new() -> io::Result<Self> {
        // SAFETY: an unnamed job that is not inherited, and an initialized
        // limits structure of the size that is passed.
        unsafe {
            let job = owned(jobs::CreateJobObjectW(ptr::null(), ptr::null()))?;
            let mut limits: jobs::JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            limits.BasicLimitInformation.LimitFlags = jobs::JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if jobs::SetInformationJobObject(
                job.as_raw_handle(),
                jobs::JobObjectExtendedLimitInformation,
                ptr::from_ref(&limits).cast(),
                u32::try_from(size_of_val(&limits)).map_err(|_| invalid())?,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(job))
        }
    }

    /// Ends every process in it.
    pub(crate) fn terminate(&self, code: u32) -> io::Result<()> {
        // SAFETY: the job handle is live.
        if unsafe { jobs::TerminateJobObject(self.0.as_raw_handle(), code) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// A process that was started: suspended, so nothing of it runs before
/// [`Started::resume`], if [`start_in_console`] started it; running if
/// [`start_with_handles`] did.
#[derive(Debug)]
pub(crate) struct Started {
    pub(crate) process: OwnedHandle,
    thread: OwnedHandle,
    pub(crate) pid: u32,
}

impl Started {
    pub(crate) fn resume(&self) -> io::Result<()> {
        // SAFETY: the thread handle is live.
        if unsafe { ResumeThread(self.thread.as_raw_handle()) } == u32::MAX {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// The attribute list of one start, freed when it is dropped.
struct Attributes {
    buffer: Vec<usize>,
}

impl Attributes {
    fn new(count: u32) -> io::Result<Self> {
        let mut size = 0;
        // SAFETY: the first call only asks for the size.
        unsafe {
            threads::InitializeProcThreadAttributeList(ptr::null_mut(), count, 0, &raw mut size)
        };
        let mut buffer = vec![0usize; size.div_ceil(size_of::<usize>())];
        // SAFETY: the buffer has the size the system asked for.
        if unsafe {
            threads::InitializeProcThreadAttributeList(
                buffer.as_mut_ptr().cast(),
                count,
                0,
                &raw mut size,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { buffer })
    }

    fn list(&mut self) -> threads::LPPROC_THREAD_ATTRIBUTE_LIST {
        self.buffer.as_mut_ptr().cast()
    }

    /// Sets `attribute` to `value`, which must outlive the start.
    fn set<T>(&mut self, attribute: u32, value: *const T, size: usize) -> io::Result<()> {
        // SAFETY: the list is initialized and `value` stays live while it is used.
        if unsafe {
            threads::UpdateProcThreadAttribute(
                self.list(),
                0,
                attribute as usize,
                value.cast(),
                size,
                ptr::null_mut(),
                ptr::null(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: the list was initialized and is deleted once.
        unsafe { threads::DeleteProcThreadAttributeList(self.list()) };
    }
}

/// What a process starts with.
pub(crate) struct Start<'a> {
    /// The program, or `None` to find it from the command line.
    pub(crate) application: Option<&'a OsStr>,
    pub(crate) command_line: &'a OsStr,
    /// `NAME=value` pairs; `None` for this process's own.
    pub(crate) env: Option<&'a [(std::ffi::OsString, std::ffi::OsString)]>,
    pub(crate) cwd: Option<&'a Path>,
    pub(crate) flags: u32,
}

fn environment(pairs: &[(std::ffi::OsString, std::ffi::OsString)]) -> Vec<u16> {
    let mut block = Vec::new();
    for (name, value) in pairs {
        block.extend(name.encode_wide());
        block.push(u16::from(b'='));
        block.extend(value.encode_wide());
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    block
}

fn create(
    start: &Start<'_>,
    attributes: &mut Attributes,
    inherit: bool,
    std_handles: Option<[HANDLE; 3]>,
    suspended: bool,
) -> io::Result<Started> {
    let application = start.application.map(wide);
    let mut command_line = wide(start.command_line);
    let env = start.env.map(environment);
    let cwd = start.cwd.map(|cwd| wide(cwd.as_os_str()));
    // SAFETY: every pointer passed is to a live, NUL-terminated buffer or an
    // initialized structure that outlives the call.
    unsafe {
        let mut info: threads::STARTUPINFOEXW = std::mem::zeroed();
        info.StartupInfo.cb =
            u32::try_from(size_of::<threads::STARTUPINFOEXW>()).map_err(|_| invalid())?;
        info.StartupInfo.dwFlags = threads::STARTF_USESTDHANDLES;
        let [input, output, error] = std_handles.unwrap_or([INVALID_HANDLE_VALUE; 3]);
        info.StartupInfo.hStdInput = input;
        info.StartupInfo.hStdOutput = output;
        info.StartupInfo.hStdError = error;
        info.lpAttributeList = attributes.list();
        let mut process: threads::PROCESS_INFORMATION = std::mem::zeroed();
        let mut flags = start.flags
            | threads::EXTENDED_STARTUPINFO_PRESENT
            | threads::CREATE_UNICODE_ENVIRONMENT;
        if suspended {
            flags |= threads::CREATE_SUSPENDED;
        }
        if threads::CreateProcessW(
            application.as_ref().map_or(ptr::null(), Vec::as_ptr),
            command_line.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            i32::from(inherit),
            flags,
            env.as_ref().map_or(ptr::null(), |env| env.as_ptr().cast()),
            cwd.as_ref().map_or(ptr::null(), Vec::as_ptr),
            &raw const info.StartupInfo,
            &raw mut process,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Started {
            process: OwnedHandle::from_raw_handle(process.hProcess),
            thread: OwnedHandle::from_raw_handle(process.hThread),
            pid: process.dwProcessId,
        })
    }
}

/// Identify an execution alias by its reparse tag, or an installed package
/// by the path Windows registers for its full name.
fn packaged(program: &OsStr) -> bool {
    use std::os::windows::fs::OpenOptionsExt as _;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_OPEN_REPARSE_POINT, FileAttributeTagInfo,
        GetFileInformationByHandleEx,
    };
    use windows_sys::Win32::System::SystemServices::IO_REPARSE_TAG_APPEXECLINK;

    let path = Path::new(program);
    if !path.is_absolute()
        || !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
    {
        return false;
    }
    if within_package(path) {
        return true;
    }
    let Ok(file) = File::options()
        .access_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
    else {
        return false;
    };
    let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
    let Ok(size) = u32::try_from(size_of::<FILE_ATTRIBUTE_TAG_INFO>()) else {
        return false;
    };
    // SAFETY: the file is live and the buffer matches the information class.
    let read = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileAttributeTagInfo,
            (&raw mut info).cast(),
            size,
        )
    };
    read != 0 && info.ReparseTag == IO_REPARSE_TAG_APPEXECLINK
}

fn within_package(path: &Path) -> bool {
    !path
        .components()
        .any(|part| part == std::path::Component::ParentDir)
        && path.ancestors().skip(1).any(registered_package)
}

fn registered_package(parent: &Path) -> bool {
    use windows_sys::Win32::Storage::Packaging::Appx::GetPackagePathByFullName;

    let Some(name) = parent.file_name() else {
        return false;
    };
    // Full names have five fields separated by underscores. Ordinary
    // folders need no package manager lookup.
    if name.to_str().is_none_or(|n| n.split('_').nth(4).is_none()) {
        return false;
    }
    let name = wide(name);
    let mut registered = vec![0; parent.as_os_str().encode_wide().count() + 1];
    let Ok(mut len) = u32::try_from(registered.len()) else {
        return false;
    };
    // SAFETY: name is terminated and len counts writable UTF-16 units.
    let result =
        unsafe { GetPackagePathByFullName(name.as_ptr(), &raw mut len, registered.as_mut_ptr()) };
    result == 0
        && registered
            .strip_suffix(&[0])
            .is_some_and(|path| same_name(&std::ffi::OsString::from_wide(path), parent.as_os_str()))
}

/// Starts a program attached to `console`, suspended. It inherits nothing.
pub(crate) fn start_in_console(
    console: &PseudoConsole,
    job: &Job,
    start: &Start<'_>,
) -> io::Result<Started> {
    let with_console = |count| {
        let mut attributes = Attributes::new(count)?;
        attributes.set(
            threads::PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
            console.0 as *const std::ffi::c_void,
            size_of::<HPCON>(),
        )?;
        Ok::<_, io::Error>(attributes)
    };
    if !start.application.is_some_and(packaged) {
        let jobs = [job.0.as_raw_handle()];
        let mut attributes = with_console(2)?;
        attributes.set(
            threads::PROC_THREAD_ATTRIBUTE_JOB_LIST,
            jobs.as_ptr(),
            size_of_val(&jobs),
        )?;
        return create(start, &mut attributes, false, None, true);
    }
    // Packaged processes can escape inherited jobs. During creation only,
    // Windows' default debugger kill-on-exit covers the gap until assignment.
    // No user code runs until after detach and the holder records the PID.
    let protected = Start {
        flags: start.flags | threads::DEBUG_ONLY_THIS_PROCESS,
        ..*start
    };
    let started = create(&protected, &mut with_console(1)?, false, None, true)?;
    assign_before_resume(job, &started)?;
    Ok(started)
}

fn assign_before_resume(job: &Job, started: &Started) -> io::Result<()> {
    use windows_sys::Win32::System::Diagnostics::Debug::DebugActiveProcessStop;

    // SAFETY: the job and suspended process are live. Only this thread
    // created this child, and detaches before the child is resumed.
    unsafe {
        if jobs::AssignProcessToJobObject(job.0.as_raw_handle(), started.process.as_raw_handle())
            == 0
            || DebugActiveProcessStop(started.pid) == 0
        {
            let error = io::Error::last_os_error();
            if TerminateProcess(started.process.as_raw_handle(), 1) != 0 {
                DebugActiveProcessStop(started.pid);
            }
            return Err(error);
        }
    }
    Ok(())
}

/// Starts a program, running at once, that inherits exactly the three
/// standard handles given and nothing else this process has open.
pub(crate) fn start_with_handles(
    start: &Start<'_>,
    input: &OwnedHandle,
    output: &OwnedHandle,
    error: &OwnedHandle,
) -> io::Result<Started> {
    let handles: Vec<HANDLE> = [input, output, error]
        .iter()
        .map(|handle| handle.as_raw_handle())
        .collect();
    let mut unique = handles.clone();
    unique.sort_unstable();
    unique.dedup();
    let mut attributes = Attributes::new(1)?;
    attributes.set(
        threads::PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
        unique.as_ptr(),
        size_of_val(unique.as_slice()),
    )?;
    let std_handles = [handles[0], handles[1], handles[2]];
    for handle in [input, output, error] {
        // SAFETY: the handle is live; only a handle in the list above is
        // inherited, and only by this start.
        if unsafe {
            SetHandleInformation(
                handle.as_raw_handle(),
                HANDLE_FLAG_INHERIT,
                HANDLE_FLAG_INHERIT,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    let started = create(start, &mut attributes, true, Some(std_handles), false);
    for handle in [input, output, error] {
        let _ = not_inherited(handle);
    }
    started
}

/// Lets the programs this process starts hear Ctrl+C. A process started in a
/// new group, or by one that ignores it, ignores it too, and so would every
/// program in a held terminal.
pub(crate) fn hear_ctrl_c() -> io::Result<()> {
    // SAFETY: no handler is given; this only clears the inherited flag.
    if unsafe { SetConsoleCtrlHandler(None, 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// An event that other processes of this account find by its name.
#[derive(Debug)]
pub(crate) struct Event(OwnedHandle);

fn event_name(name: &str) -> Vec<u16> {
    wide(OsStr::new(&format!("Local\\{name}")))
}

impl Event {
    /// A new event, never one that someone made first under that name.
    pub(crate) fn create(name: &str) -> io::Result<Self> {
        let name = event_name(name);
        // SAFETY: the name is NUL-terminated and outlives the call; the
        // default security gives this account and the system access only.
        let raw = unsafe { CreateEventW(ptr::null(), 1, 0, name.as_ptr()) };
        // SAFETY: read at once, before another call can change it.
        let existed = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        let event = Self(owned(raw)?);
        if existed {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        Ok(event)
    }

    /// The event someone made under `name`, to set it.
    pub(crate) fn open(name: &str) -> io::Result<Self> {
        let name = event_name(name);
        // SAFETY: as in `create`.
        let raw = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr()) };
        Ok(Self(owned(raw)?))
    }

    pub(crate) fn set(&self) -> io::Result<()> {
        // SAFETY: the handle is open for as long as `self`.
        if unsafe { SetEvent(self.0.as_raw_handle()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Waits until it is set.
    pub(crate) fn wait(&self) {
        // SAFETY: the handle is open for as long as `self`.
        unsafe { WaitForSingleObject(self.0.as_raw_handle(), u32::MAX) };
    }

    #[cfg(test)]
    pub(crate) fn is_set(&self) -> bool {
        // SAFETY: the handle is open for as long as `self`.
        unsafe { WaitForSingleObject(self.0.as_raw_handle(), 0) == WAIT_OBJECT_0 }
    }
}

/// The system's own cmd.exe, which runs batch files. Not `ComSpec`, which
/// names whatever the environment says.
pub(crate) fn system_cmd() -> io::Result<std::path::PathBuf> {
    let mut folder = [0_u16; 261];
    let length = u32::try_from(folder.len()).unwrap_or(u32::MAX);
    // SAFETY: the buffer is live and `length` units long.
    let written = unsafe { GetSystemDirectoryW(folder.as_mut_ptr(), length) };
    let folder = usize::try_from(written)
        .ok()
        .and_then(|n| folder.get(..n))
        .filter(|folder| !folder.is_empty())
        .ok_or_else(io::Error::last_os_error)?;
    Ok(std::path::PathBuf::from(std::ffi::OsString::from_wide(folder)).join("cmd.exe"))
}

/// Whether Windows reads `a` and `b` as the same name of a variable: case
/// does not matter, by the system's own table, one character for one.
pub(crate) fn same_name(a: &OsStr, b: &OsStr) -> bool {
    use windows_sys::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};
    let (a, b): (Vec<u16>, Vec<u16>) = (a.encode_wide().collect(), b.encode_wide().collect());
    let (Ok(a_len), Ok(b_len)) = (i32::try_from(a.len()), i32::try_from(b.len())) else {
        return false;
    };
    // SAFETY: both buffers are live and as long as the counts given.
    unsafe { CompareStringOrdinal(a.as_ptr(), a_len, b.as_ptr(), b_len, 1) == CSTR_EQUAL }
}

/// Sets `SystemRoot` when the caller cleared it, as the app does. Without it
/// Windows sockets do not start, and every socket call fails.
///
/// Call it first, while this is the only thread.
pub(crate) fn keep_system_root() {
    if std::env::var_os("SystemRoot").is_some() {
        return;
    }
    let mut folder = [0_u16; 261];
    let length = u32::try_from(folder.len()).unwrap_or(u32::MAX);
    // SAFETY: the buffer is live and `length` units long.
    let written = unsafe { GetSystemWindowsDirectoryW(folder.as_mut_ptr(), length) };
    let Some(folder) = usize::try_from(written).ok().and_then(|n| folder.get(..n)) else {
        return;
    };
    if folder.is_empty() {
        return;
    }
    let folder = std::ffi::OsString::from_wide(folder);
    // SAFETY: the caller runs this before it starts any thread, so nothing
    // reads the environment meanwhile.
    unsafe { std::env::set_var("SystemRoot", folder) };
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::fs::File;
    use std::os::windows::io::{AsRawHandle as _, OwnedHandle};

    use super::{Start, start_with_handles};

    #[test]
    fn a_regular_program_is_not_a_store_alias() {
        let exe = std::env::current_exe().unwrap();
        assert!(!super::packaged(exe.as_os_str()));
        assert!(!super::packaged(OsStr::new("pwsh.exe")));
        let dir = tempfile::tempdir().unwrap();
        let ordinary = dir.path().join("pwsh.exe");
        File::create(&ordinary).unwrap();
        assert!(!super::packaged(ordinary.as_os_str()));
    }

    #[test]
    #[ignore = "requires TAUMINUS_TEST_PACKAGE_ROOT pointing to a registered MSIX package"]
    fn an_executable_in_a_package_subfolder_is_packaged() {
        let root =
            std::path::PathBuf::from(std::env::var_os("TAUMINUS_TEST_PACKAGE_ROOT").unwrap());
        assert!(super::within_package(&root.join("bin").join("tool.exe")));
        let temp = tempfile::tempdir().unwrap();
        let lookalike = temp
            .path()
            .join(root.file_name().unwrap())
            .join("bin/tool.exe");
        assert!(!super::within_package(&lookalike));
    }

    fn check_failed_start(job: &super::Job, flags: u32) {
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        let cmd = std::env::var_os("ComSpec").unwrap();
        let child = super::create(
            &Start {
                application: Some(&cmd),
                command_line: OsStr::new("cmd.exe /d /c exit 9"),
                env: None,
                cwd: None,
                flags: CREATE_NO_WINDOW | flags,
            },
            &mut super::Attributes::new(1).unwrap(),
            false,
            None,
            true,
        )
        .unwrap();
        assert!(super::assign_before_resume(job, &child).is_err());
        // SAFETY: the process handle stays open while we wait.
        let ended = unsafe { super::WaitForSingleObject(child.process.as_raw_handle(), 5000) };
        assert_eq!(ended, super::WAIT_OBJECT_0);
    }

    #[test]
    fn failed_assignment_ends_the_suspended_child() {
        // A live non-job handle makes Windows reject the assignment.
        let invalid = super::Job(File::open("NUL").unwrap().into());
        check_failed_start(&invalid, super::threads::DEBUG_ONLY_THIS_PROCESS);
    }

    #[test]
    fn failed_detach_ends_the_suspended_child() {
        // Nothing is attached, so assigning succeeds but detaching fails.
        check_failed_start(&super::Job::new().unwrap(), 0);
    }

    /// The holder is started this way: if its launcher ends right after, it
    /// must not stay suspended with what it inherited.
    #[test]
    fn a_program_given_its_handles_runs_without_being_resumed() {
        let cmd = std::env::var_os("ComSpec").unwrap();
        let null = || -> OwnedHandle {
            File::options()
                .read(true)
                .write(true)
                .open("NUL")
                .unwrap()
                .into()
        };
        let (input, output, error) = (null(), null(), null());
        let line = OsStr::new("cmd.exe /d /c exit 7");
        let started = start_with_handles(
            &Start {
                application: Some(&cmd),
                command_line: line,
                env: None,
                cwd: None,
                flags: windows_sys::Win32::System::Threading::CREATE_NO_WINDOW,
            },
            &input,
            &output,
            &error,
        )
        .unwrap();
        // SAFETY: the process handle is live for these calls.
        unsafe {
            let waited = windows_sys::Win32::System::Threading::WaitForSingleObject(
                started.process.as_raw_handle(),
                10_000,
            );
            assert_eq!(
                waited,
                windows_sys::Win32::Foundation::WAIT_OBJECT_0,
                "it never ran"
            );
            let mut code = 0;
            windows_sys::Win32::System::Threading::GetExitCodeProcess(
                started.process.as_raw_handle(),
                &raw mut code,
            );
            assert_eq!(code, 7);
        }
    }
}
