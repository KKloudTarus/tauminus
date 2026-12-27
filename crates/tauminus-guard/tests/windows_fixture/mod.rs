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
