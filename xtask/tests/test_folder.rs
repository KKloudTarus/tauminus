// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

#![cfg(target_os = "linux")]

use std::io::Write as _;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

fn executable_memory() -> std::io::Result<bool> {
    Ok(std::fs::read_to_string("/proc/mounts")?
        .lines()
        .filter_map(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            (fields.get(1) == Some(&"/dev/shm")).then_some(fields)
        })
        .next_back()
        .is_some_and(|fields| {
            fields[2] == "tmpfs" && !fields[3].split(',').any(|option| option == "noexec")
        }))
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "a synchronous CLI regression captures its child process output"
)]
fn restrictive_masks_leave_a_usable_private_folder_and_cleanup_on_both_outcomes() {
    let executable = match executable_memory() {
        Ok(executable) => executable,
        Err(error) => {
            let _ = writeln!(
                std::io::stderr(),
                "skipped: cannot read /proc/mounts as UTF-8: {error}; restrictive-mask cases did not run"
            );
            return;
        }
    };
    if !executable {
        let _ = writeln!(
            std::io::stderr(),
            "skipped: /dev/shm is not an executable tmpfs; restrictive-mask cases did not run"
        );
        return;
    }
    // The mount can permit execution without letting this user create a
    // directory. Probe that independently of the runner's fallback behavior.
    let probe = Path::new("/dev/shm").join(format!(
        "xtask-mask-probe-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    if let Err(error) = std::fs::create_dir(&probe) {
        let _ = writeln!(
            std::io::stderr(),
            "skipped: cannot create {}: {error}; restrictive-mask cases did not run",
            probe.display()
        );
        return;
    }
    std::fs::remove_dir(&probe).expect("the fresh test probe must be removable");
    for mask in ["0111", "0777", "0022", "0077"] {
        for exit in ["0", "7"] {
            let output = Command::new("sh")
                .args(["-c", "umask \"$1\"; shift; exec \"$@\"", "mask", mask])
                .arg(env!("CARGO_BIN_EXE_xtask"))
                .args([
                    "with-test-folder",
                    "sh",
                    "-c",
                    // Report before entering: even a failure must leave enough
                    // evidence to check removal of the runner-owned directory.
                    "printf '%s\\n' \"$TMPDIR\"; test -n \"$TMPDIR\" && test \"$(stat -c %a \"$TMPDIR\")\" = 700 && cd \"$TMPDIR\" && printf test > written && printf '#!/bin/sh\\nexit 0\\n' > executable && chmod 700 executable && ./executable && exit \"$1\"",
                    "child",
                    exit,
                ])
                .env_remove("TMPDIR")
                .output()
                .unwrap();
            let folder = std::str::from_utf8(&output.stdout).unwrap();
            let folder = Path::new(folder.trim());
            assert_eq!(folder.parent(), Some(Path::new("/dev/shm")));
            assert!(
                folder
                    .file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .starts_with("tauminus-"),
                "{folder:?}"
            );
            assert!(!folder.exists(), "mask {mask}, exit {exit}: {folder:?}");
            assert_eq!(
                output.status.success(),
                exit == "0",
                "mask {mask}, exit {exit}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            if exit == "7" {
                assert!(
                    String::from_utf8_lossy(&output.stderr).contains("exit status: 7"),
                    "the child must finish its writes before its intended failure: {output:?}"
                );
            }
            assert!(
                !String::from_utf8_lossy(&output.stderr).contains("Permission denied"),
                "mask {mask}, exit {exit}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "a synchronous CLI regression captures its child process output"
)]
fn an_explicit_tmpdir_is_used_and_retained() {
    let folder = std::env::temp_dir().join(format!("xtask-explicit-{}", std::process::id()));
    std::fs::create_dir(&folder).unwrap();
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args([
            "with-test-folder",
            "sh",
            "-c",
            "cd \"$TMPDIR\" && printf test > explicit && chmod 600 explicit",
        ])
        .env("TMPDIR", &folder)
        .output()
        .unwrap();
    let written = std::fs::read(folder.join("explicit"));
    std::fs::remove_dir_all(&folder).unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(written.unwrap(), b"test");
}
