// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The programs a local terminal runs in front of its shell, so the view can
//! show the mark of an agent CLI started by hand in a plain shell (`claude`
//! typed at a prompt). Read only when the view asks; nothing here polls.
//!
//! - Windows: every process below the shell, from one Toolhelp snapshot.
//! - Linux: the terminal's foreground process group leader, from `/proc`,
//!   unless that is the shell itself.
//! - Other systems: nothing yet.
//!
//! Names are file names without a directory or `.exe`, lower case on
//! Windows, where names ignore case. A name is only ever compared with
//! the names of known CLIs; no argument beyond the program is returned.

use std::collections::{HashMap, HashSet, VecDeque};

/// The programs under `shell` on Windows, nearest first. O(p) in the
/// number of processes on the system.
#[cfg(windows)]
pub(crate) fn below(shell: u32) -> Vec<String> {
    descendants(&processes(), shell)
}

/// The foreground group's program on Linux, `leader` being the terminal's
/// foreground process group and `shell` the shell's pid. O(1) file reads.
#[cfg(target_os = "linux")]
pub(crate) fn in_front(leader: Option<i32>, shell: Option<i32>) -> Vec<String> {
    let Some(leader) = leader.filter(|&leader| leader > 0 && Some(leader) != shell) else {
        return Vec::new();
    };
    let cmdline = std::fs::read(format!("/proc/{leader}/cmdline")).unwrap_or_default();
    let comm = std::fs::read_to_string(format!("/proc/{leader}/comm")).unwrap_or_default();
    from_cmdline(&cmdline, comm.trim())
}

/// Names a Linux process goes by: its `comm`, then the file names of its
/// first two arguments, since an interpreter (`node`) runs a CLI's script
/// as its first argument. Each name once, in that order.
#[cfg_attr(
    not(any(test, target_os = "linux")),
    expect(dead_code, reason = "read on Linux only")
)]
fn from_cmdline(cmdline: &[u8], comm: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let words = cmdline
        .split(|&byte| byte == 0)
        .filter(|word| !word.is_empty())
        .take(2)
        .map(|word| file_name(&String::from_utf8_lossy(word)));
    for name in std::iter::once(comm.to_owned()).chain(words) {
        if !name.is_empty() && !name.starts_with('-') && !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

/// The processes below `root`, by `(pid, parent pid, file name)`, nearest
/// first. A pid listed twice, or a parent loop from a reused pid, is
/// visited once. O(p) for p processes.
#[cfg_attr(
    not(any(test, windows)),
    expect(dead_code, reason = "read on Windows only")
)]
fn descendants(processes: &[(u32, u32, String)], root: u32) -> Vec<String> {
    let mut children: HashMap<u32, Vec<usize>> = HashMap::new();
    for (at, &(pid, parent, _)) in processes.iter().enumerate() {
        if pid != parent {
            children.entry(parent).or_default().push(at);
        }
    }
    let mut seen = HashSet::from([root]);
    let mut queue = VecDeque::from([root]);
    let mut names = Vec::new();
    while let Some(pid) = queue.pop_front() {
        for &at in children.get(&pid).map_or(&[][..], Vec::as_slice) {
            let (child, _, name) = &processes[at];
            if seen.insert(*child) {
                let name = file_name(name).to_ascii_lowercase();
                // The console host every console program gets is not the user's.
                if name != "conhost" && !names.contains(&name) {
                    names.push(name);
                }
                queue.push_back(*child);
            }
        }
    }
    names
}

/// `C:\x\claude.exe` and `/usr/bin/claude` both name `claude`.
fn file_name(path: &str) -> String {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    match name.len().checked_sub(4) {
        Some(stem) if name.is_char_boundary(stem) && name[stem..].eq_ignore_ascii_case(".exe") => {
            name[..stem].to_owned()
        }
        _ => name.to_owned(),
    }
}

/// Every process on the system, from one Toolhelp snapshot.
#[cfg(windows)]
#[expect(
    unsafe_code,
    reason = "Toolhelp has no safe binding in the dependency tree; the calls take a fresh entry and the snapshot's own handle"
)]
fn processes() -> Vec<(u32, u32, String)> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };

    // SAFETY: takes plain flags and returns a handle this function owns.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot.is_null() || snapshot == INVALID_HANDLE_VALUE {
        return Vec::new();
    }
    let mut entry = PROCESSENTRY32W {
        dwSize: u32::try_from(size_of::<PROCESSENTRY32W>()).unwrap_or(u32::MAX),
        ..PROCESSENTRY32W::default()
    };
    let mut found = Vec::new();
    // SAFETY: `snapshot` is valid and `entry` is a live entry with its size set.
    let mut more = unsafe { Process32FirstW(snapshot, &raw mut entry) } != 0;
    while more {
        let len = entry
            .szExeFile
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(entry.szExeFile.len());
        found.push((
            entry.th32ProcessID,
            entry.th32ParentProcessID,
            String::from_utf16_lossy(&entry.szExeFile[..len]),
        ));
        // SAFETY: as for Process32FirstW.
        more = unsafe { Process32NextW(snapshot, &raw mut entry) } != 0;
    }
    // SAFETY: closes the handle opened above, once.
    unsafe { CloseHandle(snapshot) };
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(entries: &[(u32, u32, &str)]) -> Vec<(u32, u32, String)> {
        entries
            .iter()
            .map(|&(pid, parent, name)| (pid, parent, name.to_owned()))
            .collect()
    }

    #[test]
    fn lists_what_runs_below_the_shell_nearest_first() {
        let processes = tree(&[
            (1, 0, "explorer.exe"),
            (10, 1, "pwsh.exe"),
            (11, 10, "conhost.exe"),
            (12, 10, "node.exe"),
            (13, 12, "Codex.exe"),
            (20, 1, "claude.exe"),
        ]);
        assert_eq!(descendants(&processes, 10), ["node", "codex"]);
        // A shell with nothing running lists nothing.
        assert_eq!(descendants(&processes, 20), Vec::<String>::new());
    }

    #[test]
    fn a_parent_loop_from_a_reused_pid_ends() {
        let processes = tree(&[
            (10, 12, "pwsh.exe"),
            (12, 10, "claude.exe"),
            (12, 10, "x.exe"),
        ]);
        assert_eq!(descendants(&processes, 10), ["claude"]);
    }

    #[test]
    fn names_a_linux_cli_by_its_command_or_its_script() {
        assert_eq!(from_cmdline(b"claude\0--resume\0", "claude"), ["claude"]);
        assert_eq!(
            from_cmdline(b"node\0/usr/lib/node_modules/.bin/codex\0exec\0", "node"),
            ["node", "codex"]
        );
        assert_eq!(from_cmdline(b"-bash\0", "bash"), ["bash"]);
        assert_eq!(from_cmdline(b"", ""), Vec::<String>::new());
    }

    #[test]
    fn file_names_drop_the_folder_and_exe() {
        assert_eq!(file_name(r"C:\Users\me\.local\bin\claude.exe"), "claude");
        assert_eq!(file_name("/opt/bin/opencode"), "opencode");
        assert_eq!(file_name("Claude.EXE"), "Claude");
    }
}
