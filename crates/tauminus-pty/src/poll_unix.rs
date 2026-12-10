// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

/// Restore the foreground supervisor's terminal streams after its launch
/// receipt is durable. The last temporary master reference can now close.
pub fn release_polling_stdio() -> std::io::Result<()> {
    nix::unistd::dup2(1, 0)?;
    nix::unistd::dup2(1, 2)?;
    Ok(())
}
