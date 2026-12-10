// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::ffi::c_void;
use std::io;
use std::os::windows::io::{
    AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle, RawHandle,
};

#[expect(
    unsafe_code,
    reason = "Win32 job object declarations are confined to this native adapter"
)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> RawHandle;
    fn OpenJobObjectW(access: u32, inherit: i32, name: *const u16) -> RawHandle;
    fn QueryInformationJobObject(
        job: RawHandle,
        class: i32,
        data: *mut c_void,
        len: u32,
        used: *mut u32,
    ) -> i32;
}

#[repr(C)]
#[derive(Default)]
struct Accounting {
    times: [i64; 4],
    faults: u32,
    processes: u32,
    active: u32,
    exited: u32,
}

fn name(id: &str) -> Vec<u16> {
    format!(r"Local\TauminusPoll-{id}")
        .encode_utf16()
        .chain([0])
        .collect()
}

/// Keeps kernel process accounting for one foreground polling attempt.
#[derive(Debug)]
pub struct PollLaunchJob(OwnedHandle);

impl AsHandle for PollLaunchJob {
    fn as_handle(&self) -> BorrowedHandle<'_> {
        self.0.as_handle()
    }
}

impl PollLaunchJob {
    #[expect(
        unsafe_code,
        reason = "create one owned job handle using a NUL-terminated name"
    )]
    pub fn create(id: &str) -> io::Result<Self> {
        let name = name(id);
        // SAFETY: the name is NUL-terminated and default security attributes
        // produce a non-inheritable handle.
        let raw = unsafe { CreateJobObjectW(std::ptr::null(), name.as_ptr()) };
        let error = io::Error::last_os_error();
        if raw.is_null() {
            return Err(error);
        }
        // SAFETY: the kernel returned a new owned handle, including on collision.
        let job = unsafe { OwnedHandle::from_raw_handle(raw) };
        if error.raw_os_error() == Some(183) {
            return Err(error);
        }
        Ok(Self(job))
    }
    #[expect(
        unsafe_code,
        reason = "open a query-only owned handle to the named job"
    )]
    pub fn open_for_observation(id: &str) -> io::Result<Self> {
        let name = name(id);
        // SAFETY: JOB_OBJECT_QUERY only. This process cannot create, assign, or
        // stop a target via this handle.
        let raw = unsafe { OpenJobObjectW(4, 0, name.as_ptr()) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: OpenJobObjectW returned a fresh owned handle.
        let job = unsafe { OwnedHandle::from_raw_handle(raw) };
        Ok(Self(job))
    }
    #[expect(
        unsafe_code,
        reason = "read fixed-size accounting data from this live job"
    )]
    pub fn saw_process(&self) -> io::Result<bool> {
        let mut info = Accounting::default();
        // SAFETY: class 1 takes JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, whose
        // fixed-width layout is reproduced above. The output lives through the call.
        let ok = unsafe {
            QueryInformationJobObject(
                self.0.as_raw_handle(),
                1,
                (&raw mut info).cast(),
                size_of::<Accounting>() as u32,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(info.processes != 0)
    }
}
