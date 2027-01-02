// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! `\\.\pipe\tauminus-agent-<32 random hex digits>`, for this user and logon
//! alone and for no other computer. The digits are drawn once and kept in the
//! data folder, so terminals that outlive the app find it again. The first
//! instance is made so that the name cannot be someone else's, and one
//! instance always waits, so it stays taken.

#![expect(
    unsafe_code,
    reason = "the pipe's access list and random name come from Win32"
)]

use std::ffi::c_void;
use std::fs;
use std::io;
use std::path::Path;
use std::ptr;

use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use tracing::warn;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, PSID, SECURITY_ATTRIBUTES, TOKEN_GROUPS, TOKEN_INFORMATION_CLASS,
    TOKEN_QUERY, TOKEN_USER, TokenLogonSid, TokenUser,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

pub(super) struct Listener {
    name: String,
    sddl: String,
    waiting: NamedPipeServer,
}

/// The file in the data folder with the digits of the pipe's name.
const NAME_FILE: &str = "agent-pipe";

pub(super) fn bind(_home: &Path, data: &Path) -> io::Result<(String, Listener)> {
    listen_at(format!(r"\\.\pipe\tauminus-agent-{}", digits(data)?))
}

/// The digits this installation keeps, drawn when there are none yet.
fn digits(data: &Path) -> io::Result<String> {
    let path = data.join(NAME_FILE);
    let is_ours = |text: &String| {
        text.len() == 32 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    };
    if let Some(kept) = fs::read_to_string(&path).ok().filter(is_ours) {
        return Ok(kept);
    }
    let new = random_digits()?;
    if let Err(error) = fs::write(&path, &new) {
        warn!(%error, "terminals will not find tauminus again after a restart");
    }
    Ok(new)
}

fn random_digits() -> io::Result<String> {
    let mut random = [0_u8; 16];
    // SAFETY: the buffer is writable for the length given.
    let status = unsafe {
        BCryptGenRandom(
            ptr::null_mut(),
            random.as_mut_ptr(),
            16,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status != 0 {
        return Err(io::Error::other("no random bytes for a pipe name"));
    }
    Ok(format!("{:032x}", u128::from_be_bytes(random)))
}

/// Listens at `name`, unless someone has it already.
fn listen_at(name: String) -> io::Result<(String, Listener)> {
    let sddl = sddl()?;
    let waiting = instance(&name, &sddl, true).map_err(|error| {
        // What the system says of a first instance that is not the first.
        if error.kind() == io::ErrorKind::PermissionDenied {
            io::Error::new(io::ErrorKind::AddrInUse, error)
        } else {
            error
        }
    })?;
    let listener = Listener {
        name: name.clone(),
        sddl,
        waiting,
    };
    Ok((name, listener))
}

/// Owner and full access for the user, and full access for this logon.
fn sddl() -> io::Result<String> {
    let user = token_sid(TokenUser)?;
    let logon = token_sid(TokenLogonSid)?;
    Ok(format!("O:{user}D:P(A;;FA;;;{user})(A;;FA;;;{logon})"))
}

/// A security descriptor the system allocated.
struct Descriptor(*mut c_void);

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: the pointer came from a conversion that allocates with LocalAlloc.
        unsafe {
            LocalFree(self.0);
        }
    }
}

fn instance(name: &str, sddl: &str, first: bool) -> io::Result<NamedPipeServer> {
    let wide: Vec<u16> = sddl.encode_utf16().chain([0]).collect();
    let mut descriptor = ptr::null_mut();
    // SAFETY: `wide` ends in NUL and `descriptor` receives an allocation.
    let made = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide.as_ptr(),
            SDDL_REVISION_1,
            &raw mut descriptor,
            ptr::null_mut(),
        )
    };
    if made == 0 {
        return Err(io::Error::last_os_error());
    }
    let descriptor = Descriptor(descriptor);
    let mut attributes = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).map_err(io::Error::other)?,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: 0,
    };
    let mut options = ServerOptions::new();
    options
        .first_pipe_instance(first)
        .reject_remote_clients(true);
    // SAFETY: `attributes` and the descriptor it names live through the call.
    unsafe { options.create_with_security_attributes_raw(name, (&raw mut attributes).cast()) }
}

/// The SID of this process's token as text: its user's or its logon's.
fn token_sid(class: TOKEN_INFORMATION_CLASS) -> io::Result<String> {
    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: the pseudo handle is always valid and `token` receives a handle.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut needed = 0;
    // SAFETY: a null buffer of no length only sets `needed`.
    unsafe {
        GetTokenInformation(token, class, ptr::null_mut(), 0, &raw mut needed);
    }
    let mut buffer = vec![0_u64; (needed as usize).div_ceil(8).max(8)];
    // SAFETY: the buffer is aligned and holds at least `needed` bytes.
    let read = unsafe {
        let read = GetTokenInformation(
            token,
            class,
            buffer.as_mut_ptr().cast(),
            needed,
            &raw mut needed,
        );
        CloseHandle(token);
        read
    };
    if read == 0 {
        return Err(io::Error::last_os_error());
    }
    let sid: PSID = if class == TokenUser {
        // SAFETY: the system filled the buffer for this class.
        unsafe { (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid }
    } else {
        // SAFETY: the system filled the buffer for this class.
        unsafe {
            let groups = &*buffer.as_ptr().cast::<TOKEN_GROUPS>();
            if groups.GroupCount == 0 {
                return Err(io::Error::other("this process has no logon SID"));
            }
            groups.Groups[0].Sid
        }
    };
    let mut wide = ptr::null_mut();
    // SAFETY: `sid` points into `buffer`, which lives through the call.
    if unsafe { ConvertSidToStringSidW(sid, &raw mut wide) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let allocation = Descriptor(wide.cast());
    let mut length = 0;
    // SAFETY: the system returned a NUL-terminated string.
    let text = unsafe {
        while *wide.add(length) != 0 {
            length += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(wide, length))
    };
    drop(allocation);
    Ok(text)
}

/// Gives up a write the caller never took. Without this the pipe and the reply
/// would stay until it did.
pub(super) fn hang_up(stream: &NamedPipeServer) {
    let _ = stream.disconnect();
}

impl Listener {
    pub(super) async fn accept(&mut self) -> io::Result<NamedPipeServer> {
        if let Err(error) = self.waiting.connect().await {
            // A caller that left before it was taken up.
            let _ = self.waiting.disconnect();
            return Err(error);
        }
        // Before this one is served, so that the name is never free.
        let next = instance(&self.name, &self.sddl, false)?;
        Ok(std::mem::replace(&mut self.waiting, next))
    }
}

#[cfg(test)]
mod tests {
    use std::fs::OpenOptions;
    use std::io::Write as _;
    use std::os::windows::io::AsRawHandle as _;

    use windows_sys::Win32::Security::Authorization::{
        ConvertSecurityDescriptorToStringSecurityDescriptorW, GetSecurityInfo, SE_KERNEL_OBJECT,
    };
    use windows_sys::Win32::Security::{DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION};

    use super::*;

    /// The owner and access list of `descriptor` as the system writes them.
    fn written(descriptor: *mut c_void) -> String {
        let mut wide = ptr::null_mut();
        // SAFETY: `descriptor` is a valid security descriptor and `wide`
        // receives an allocation that ends in NUL.
        unsafe {
            assert_ne!(
                ConvertSecurityDescriptorToStringSecurityDescriptorW(
                    descriptor,
                    SDDL_REVISION_1,
                    OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                    &raw mut wide,
                    ptr::null_mut(),
                ),
                0
            );
            let _allocation = Descriptor(wide.cast());
            let mut length = 0;
            while *wide.add(length) != 0 {
                length += 1;
            }
            String::from_utf16_lossy(std::slice::from_raw_parts(wide, length))
        }
    }

    #[tokio::test]
    async fn the_pipe_is_this_users_and_logons_alone_and_its_name_is_taken() {
        let (one, two) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (name, _listener) = bind(Path::new("unused"), one.path()).unwrap();
        let random = name.strip_prefix(r"\\.\pipe\tauminus-agent-").unwrap();
        assert!(random.len() == 32 && random.bytes().all(|b| b.is_ascii_hexdigit()));
        let (other, _second) = bind(Path::new("unused"), two.path()).unwrap();
        assert_ne!(name, other);
        let client = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&name)
            .unwrap();
        let mut held = ptr::null_mut();
        // SAFETY: the handle is open and `held` receives an allocation.
        let status = unsafe {
            GetSecurityInfo(
                client.as_raw_handle(),
                SE_KERNEL_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                &raw mut held,
            )
        };
        assert_eq!(status, 0);
        let held = Descriptor(held);
        // The same text the system gives for the access list asked for.
        let user = token_sid(TokenUser).unwrap();
        let logon = token_sid(TokenLogonSid).unwrap();
        assert!(logon.starts_with("S-1-5-5-"), "{logon}");
        let wanted: Vec<u16> = format!("O:{user}D:P(A;;FA;;;{user})(A;;FA;;;{logon})")
            .encode_utf16()
            .chain([0])
            .collect();
        let mut wanted_descriptor = ptr::null_mut();
        // SAFETY: `wanted` ends in NUL.
        unsafe {
            assert_ne!(
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    wanted.as_ptr(),
                    SDDL_REVISION_1,
                    &raw mut wanted_descriptor,
                    ptr::null_mut(),
                ),
                0
            );
        }
        let wanted = Descriptor(wanted_descriptor);
        assert_eq!(written(held.0), written(wanted.0));
    }

    #[tokio::test]
    async fn the_name_stays_across_restarts_and_nobody_else_can_have_it() {
        let data = tempfile::tempdir().unwrap();
        let start = || bind(Path::new("unused"), data.path());
        let (name, running) = start().unwrap();
        let taken = start().map(drop).unwrap_err();
        assert_eq!(taken.kind(), io::ErrorKind::AddrInUse);
        drop(running);
        let (again, running) = start().unwrap();
        assert_eq!(again, name);
        drop(running);
        let squatter = ServerOptions::new().create(&name).unwrap();
        assert!(start().is_err());
        drop(squatter);
        // What is no name is never used as one.
        let file = data.path().join("agent-pipe");
        for broken in ["", "x", &"A".repeat(32), r"..\pipe"] {
            fs::write(&file, broken).unwrap();
            let (new, _listener) = start().unwrap();
            assert_ne!(new, name);
            assert!(new.ends_with(&fs::read_to_string(&file).unwrap()));
        }
    }

    #[tokio::test]
    async fn a_name_someone_else_has_is_refused() {
        let name = format!(r"\\.\pipe\tauminus-test-squat-{}", std::process::id());
        let _squatter = ServerOptions::new().create(&name).unwrap();
        assert!(listen_at(name).is_err());
    }

    #[tokio::test]
    async fn a_caller_from_the_network_is_turned_away() {
        let open = |name: &str| OpenOptions::new().read(true).write(true).open(name);
        let remote = |name: &str| name.replacen(r"\\.\", r"\\127.0.0.1\", 1);
        // A pipe that takes network callers shows that this computer's file
        // server would carry one here; without it nothing can be shown.
        let control = format!(r"\\.\pipe\tauminus-test-{}", std::process::id());
        let _control = ServerOptions::new()
            .reject_remote_clients(false)
            .create(&control)
            .unwrap();
        if let Err(error) = open(&remote(&control)) {
            let _ = writeln!(
                io::stderr(),
                "not checked: no network path to a pipe here: {error}"
            );
            return;
        }
        let data = tempfile::tempdir().unwrap();
        let (name, _listener) = bind(Path::new("unused"), data.path()).unwrap();
        assert!(open(&remote(&name)).is_err());
        assert!(open(&name).is_ok());
    }
}
