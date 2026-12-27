// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What the Windows tests of holders share: a place for test folders short
//! enough for the sockets in them, and `PowerShell` scripts that no quoting
//! changes.

use std::path::PathBuf;

use tauminus_domain::hold::MAX_SOCKET_PATH;

/// Where to make a test folder whose sockets have `extra` more bytes in their
/// paths: the temporary folder if they fit there, else the profile, else the
/// system drive. A test folder is private wherever it is.
pub(crate) fn short_base(extra: usize) -> PathBuf {
    let profile = std::env::var_os("USERPROFILE").map(PathBuf::from);
    let drive = std::env::var_os("SystemDrive").map(|drive| {
        let mut root = PathBuf::from(drive);
        root.push("\\");
        root
    });
    [Some(std::env::temp_dir()), profile, drive]
        .into_iter()
        .flatten()
        .find(|base| base.as_os_str().len() + extra <= MAX_SOCKET_PATH)
        .expect("no folder is short enough for a socket's path")
}

/// A process a test ends, by a handle opened once: while it is open Windows
/// gives its number to no other process, so ending it can never end another
/// program.
pub(crate) struct Opened {
    handle: std::os::windows::io::OwnedHandle,
}

impl Opened {
    /// The process `pid` if it runs and, when `start` is known, started then,
    /// as the holder notes it in its record.
    #[expect(unsafe_code, reason = "the process calls have no safe binding")]
    pub(crate) fn open(pid: u32, start: Option<u64>) -> Option<Self> {
        use std::os::windows::io::FromRawHandle as _;
        use windows_sys::Win32::Foundation::FILETIME;
        use windows_sys::Win32::System::Threading::{
            GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
            PROCESS_TERMINATE,
        };
        let rights = PROCESS_SYNCHRONIZE | PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION;
        // SAFETY: OpenProcess returns a new handle or null.
        let raw = unsafe { OpenProcess(rights, 0, pid) };
        if raw.is_null() {
            return None;
        }
        // SAFETY: a new handle that nothing else owns.
        let handle = unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(raw) };
        let opened = Self { handle };
        let zero = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut times = [zero; 4];
        let [created, exited, kernel, user] = &mut times;
        // SAFETY: the handle is live and the four outputs are writable.
        let read = unsafe { GetProcessTimes(raw, created, exited, kernel, user) };
        let started = u64::from(created.dwHighDateTime) << 32 | u64::from(created.dwLowDateTime);
        (read != 0 && opened.runs() && start.is_none_or(|start| start == started)).then_some(opened)
    }

    /// Whether it still runs, asked now.
    pub(crate) fn runs(&self) -> bool {
        self.wait(std::time::Duration::ZERO) == windows_sys::Win32::Foundation::WAIT_TIMEOUT
    }

    /// Whether it ends within `time`. Windows ends a process some time
    /// after it is told to.
    pub(crate) fn ends_within(&self, time: std::time::Duration) -> bool {
        self.wait(time) == windows_sys::Win32::Foundation::WAIT_OBJECT_0
    }

    #[expect(unsafe_code, reason = "the process calls have no safe binding")]
    fn wait(&self, time: std::time::Duration) -> u32 {
        use std::os::windows::io::AsRawHandle as _;
        use windows_sys::Win32::System::Threading::WaitForSingleObject;
        let millis = u32::try_from(time.as_millis()).unwrap_or(u32::MAX - 1);
        // SAFETY: the handle is open for as long as `self`.
        unsafe { WaitForSingleObject(self.handle.as_raw_handle(), millis) }
    }

    /// Ends it if it still runs. One that ended is left alone.
    #[expect(unsafe_code, reason = "the process calls have no safe binding")]
    pub(crate) fn end(&self) {
        use std::os::windows::io::AsRawHandle as _;
        use windows_sys::Win32::System::Threading::TerminateProcess;
        if self.runs() {
            // SAFETY: the handle is open for as long as `self`.
            unsafe { TerminateProcess(self.handle.as_raw_handle(), 1) };
        }
    }
}

/// Whether the process `pid` runs, asked of Windows at once: `tasklist`
/// takes long enough under load to miss a moment a test checks.
pub(crate) fn alive(pid: u32) -> bool {
    Opened::open(pid, None).is_some()
}

/// A record of a holder that had this number from another start: the
/// process that has it now is neither opened nor ended.
#[test]
fn a_process_with_the_number_and_another_start_is_not_opened() {
    let mut other = std::process::Command::new("cmd.exe")
        .args(["/d", "/c", "ping -n 60 127.0.0.1 > nul"])
        .spawn()
        .unwrap();
    let opened = Opened::open(other.id(), None).unwrap();
    for start in [1, u64::MAX] {
        assert!(Opened::open(other.id(), Some(start)).is_none());
    }
    assert!(other.try_wait().unwrap().is_none(), "it was ended");
    opened.end();
    assert_eq!(other.wait().unwrap().code(), Some(1));
    // One that ended is left alone.
    opened.end();
}

/// `script` as `PowerShell`'s `-EncodedCommand` takes it: `UTF-16LE` in
/// base64.
pub(crate) fn encoded_command(script: &str) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mut encoded = String::new();
    for chunk in bytes.chunks(3) {
        let word = chunk.iter().enumerate().fold(0_u32, |word, (at, &byte)| {
            word | u32::from(byte) << (16 - 8 * at)
        });
        for at in 0..4 {
            encoded.push(if at <= chunk.len() {
                char::from(DIGITS[(word >> (18 - 6 * at) & 63) as usize])
            } else {
                '='
            });
        }
    }
    encoded
}

#[test]
fn a_script_is_encoded_as_powershell_reads_it() {
    // [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes('dir'))
    assert_eq!(encoded_command("dir"), "ZABpAHIA");
    assert_eq!(encoded_command("ab"), "YQBiAA==");
}
