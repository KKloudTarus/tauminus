// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The guard helper (ADR 0045): its version, and where it is on a host. The app
//! and the helper share these values.

/// The version of the guard helper this app is built with. `tauminus-guard
/// version` prints it, with the protocol number, and the app runs a helper on a
/// host only when both are equal to these (ADR 0045, "Installing and checking
/// the version"). Bump this with the tauminus-guard package whenever a new
/// binary needs its own install directory. The real helper's version test
/// compares its package version with this desktop requirement.
pub const HELPER_VERSION: &str = "0.0.8";
/// The protocol number of the helper, which `version` prints.
pub const HELPER_PROTOCOL: u64 = 2;
/// Where the helper is installed, after the home folder of the host's user
/// and the version folder: `~/.local/share/tauminus/guard/<version>/` and then
/// this file name (ADR 0045, "Installing and checking the version").
pub const HELPER_FOLDER: &str = ".local/share/tauminus/guard";
/// The installed helper's file name.
pub const HELPER_FILE: &str = "tauminus";
