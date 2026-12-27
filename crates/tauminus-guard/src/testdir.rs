// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! A private folder for one test, short enough for a socket path, removed
//! on drop.

use std::fs;
use std::path::{Path, PathBuf};

use crate::sys;
#[cfg(windows)]
use tauminus_domain::hold::MAX_SOCKET_PATH;

pub(crate) struct TestDir(PathBuf);

impl TestDir {
    /// `/tmp/tg-<16 hex>`, mode 0700; on Windows in a folder short enough
    /// for `hold\<32 hex>.sock` below it, for this account only.
    pub(crate) fn new() -> Self {
        let mut name = [0_u8; 8];
        sys::random(&mut name).expect("random");
        let name = sys::hex(&name);
        #[cfg(windows)]
        let base =
            short_base(r"\tg-0123456789abcdef\hold\0123456789abcdef0123456789abcdef.sock".len());
        #[cfg(not(windows))]
        let base = PathBuf::from("/tmp");
        let path = base.join(format!("tg-{name}"));
        sys::create_private_dir(&path).expect("test folder");
        Self(path)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

#[cfg(windows)]
/// Where to make a test folder whose sockets have `extra` more bytes in their
/// paths: the temporary folder if they fit there, else the profile, else the
/// system drive. A test folder is private wherever it is.
fn short_base(extra: usize) -> PathBuf {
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

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
