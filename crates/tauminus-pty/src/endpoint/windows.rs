// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! `\\.\pipe\tauminus-agent-<32 random hex digits>`, for this user and logon
//! alone and for no other computer. The first instance is made so that the
//! name cannot be someone else's, and one instance always waits, so it stays
//! taken.

#![expect(
    unsafe_code,
    reason = "the pipe's access list and random name come from Win32"
)]

use std::ffi::c_void;
use std::io;
use std::path::Path;
use std::ptr;

use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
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

pub(super) fn bind(_home: &Path, _data: &Path) -> io::Result<(String, Listener)> {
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
    let name = format!(
        r"\\.\pipe\tauminus-agent-{:032x}",
        u128::from_be_bytes(random)
    );
    listen_at(name)
}

/// Listens at `name`, unless someone has it already.
fn listen_at(name: String) -> io::Result<(String, Listener)> {
    let sddl = sddl()?;
    let waiting = instance(&name, &sddl, true)?;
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
        let (name, _listener) = bind(Path::new("unused"), Path::new("unused")).unwrap();
        let random = name.strip_prefix(r"\\.\pipe\tauminus-agent-").unwrap();
        assert!(random.len() == 32 && random.bytes().all(|b| b.is_ascii_hexdigit()));
        let (other, _second) = bind(Path::new("unused"), Path::new("unused")).unwrap();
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
        let (name, _listener) = bind(Path::new("unused"), Path::new("unused")).unwrap();
        assert!(open(&remote(&name)).is_err());
        assert!(open(&name).is_ok());
    }
}
