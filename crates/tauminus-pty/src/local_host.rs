// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! This computer as a host: run an argv and look at folders, with no shell
//! and no PTY. A saved host is not reachable from here; its adapter runs the
//! same ports over an SSH exec channel.

use std::process::Stdio;

use tauminus_app::ports::{
    BoxFuture, ExecError, ExecOutput, ExecRequest, FolderProblem, HostExec, HostFolders,
};
use tauminus_domain::{HostPath, HostRef, OsFamily};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

/// The machine the app runs on.
#[derive(Debug, Default, Clone, Copy)]
pub struct LocalHost;

const REMOTE: &str = "saved hosts are not reachable by this adapter";

impl HostExec for LocalHost {
    fn run<'a>(
        &'a self,
        host: &'a HostRef,
        request: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecOutput, ExecError>> {
        Box::pin(async move {
            if *host != HostRef::Local {
                return Err(ExecError::Unreachable(REMOTE.to_owned()));
            }
            let timeout = request.timeout;
            tokio::time::timeout(timeout, run_local(request))
                .await
                // The child was dropped with the future, and `kill_on_drop`
                // ended it.
                .map_err(|_| ExecError::TimedOut)?
        })
    }
}

/// Spawns the program, keeps at most `max_output` bytes of stdout and kills
/// the child once more would come. stdin and stderr are closed: a program
/// that waits for input gets end of file.
async fn run_local(request: ExecRequest) -> Result<ExecOutput, ExecError> {
    let Some((program, args)) = request.argv.split_first() else {
        return Err(ExecError::Spawn("no command".to_owned()));
    };
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let mut child = command
        .spawn()
        .map_err(|e| ExecError::Spawn(format!("{program}: {e}")))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| ExecError::Spawn("no output pipe".to_owned()))?;
    let cap = request.max_output;
    let mut bytes = Vec::new();
    // One byte past the cap tells "exactly full" from "more to come".
    (&mut stdout)
        .take(cap as u64 + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|e| ExecError::Spawn(e.to_string()))?;
    let truncated = bytes.len() > cap;
    if truncated {
        bytes.truncate(cap);
        let _ = child.start_kill();
    }
    drop(stdout);
    let status = child
        .wait()
        .await
        .map_err(|e| ExecError::Spawn(e.to_string()))?;
    Ok(ExecOutput {
        code: status.code(),
        stdout: bytes,
        truncated,
    })
}

impl HostFolders for LocalHost {
    fn family<'a>(&'a self, host: &'a HostRef) -> BoxFuture<'a, Result<OsFamily, FolderProblem>> {
        Box::pin(async move {
            if *host != HostRef::Local {
                return Err(FolderProblem::Unreachable(REMOTE.to_owned()));
            }
            Ok(if cfg!(windows) {
                OsFamily::Windows
            } else {
                OsFamily::Posix
            })
        })
    }

    fn probe<'a>(
        &'a self,
        host: &'a HostRef,
        path: &'a HostPath,
    ) -> BoxFuture<'a, Result<(), FolderProblem>> {
        Box::pin(async move {
            if *host != HostRef::Local {
                return Err(FolderProblem::Unreachable(REMOTE.to_owned()));
            }
            let path = std::path::PathBuf::from(path.as_str());
            tokio::task::spawn_blocking(move || probe_dir(&path))
                .await
                .map_err(|e| FolderProblem::Unreachable(e.to_string()))?
        })
    }
}

/// Follows symlinks, as a shell opening the folder would.
fn probe_dir(path: &std::path::Path) -> Result<(), FolderProblem> {
    let meta = std::fs::metadata(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => FolderProblem::Missing,
        _ => FolderProblem::Unreadable(e.to_string()),
    })?;
    if !meta.is_dir() {
        return Err(FolderProblem::NotADirectory);
    }
    // Listing proves the read and search permissions that `metadata` skips.
    std::fs::read_dir(path)
        .map(drop)
        .map_err(|e| FolderProblem::Unreadable(e.to_string()))
}

#[cfg(all(test, unix))]
mod tests {
    use std::time::Duration;

    use super::*;

    fn run(argv: &[&str]) -> ExecRequest {
        ExecRequest::new(argv.iter().map(|a| (*a).to_owned()).collect())
    }

    #[tokio::test]
    async fn runs_an_argv_and_reports_the_status() {
        let out = LocalHost
            .run(&HostRef::Local, run(&["echo", "a  b;c"]))
            .await
            .unwrap();
        assert_eq!(out.stdout, b"a  b;c\n");
        assert_eq!(out.code, Some(0));
        assert!(!out.truncated);
        let out = LocalHost
            .run(&HostRef::Local, run(&["sh", "-c", "exit 3"]))
            .await
            .unwrap();
        assert_eq!(out.code, Some(3));
    }

    #[tokio::test]
    async fn an_argument_is_never_read_by_a_shell() {
        let out = LocalHost
            .run(&HostRef::Local, run(&["printf", "%s", "$(echo hacked)"]))
            .await
            .unwrap();
        assert_eq!(out.stdout, b"$(echo hacked)");
    }

    #[tokio::test]
    async fn output_is_capped_and_the_program_stopped() {
        let request =
            run(&["sh", "-c", "yes | head -c 1000000"]).limited(1000, Duration::from_secs(10));
        let out = LocalHost.run(&HostRef::Local, request).await.unwrap();
        assert!(out.truncated);
        assert_eq!(out.stdout.len(), 1000);
        // Exactly at the cap is not truncated.
        let request = run(&["sh", "-c", "printf 12345"]).limited(5, Duration::from_secs(10));
        let out = LocalHost.run(&HostRef::Local, request).await.unwrap();
        assert!(!out.truncated);
        assert_eq!(out.stdout, b"12345");
    }

    #[tokio::test]
    async fn a_slow_program_times_out_and_a_missing_one_is_a_spawn_error() {
        let request = run(&["sleep", "30"]).limited(10, Duration::from_millis(100));
        assert_eq!(
            LocalHost.run(&HostRef::Local, request).await,
            Err(ExecError::TimedOut)
        );
        let missing = LocalHost
            .run(&HostRef::Local, run(&["tauminus-no-such-program"]))
            .await;
        assert!(matches!(missing, Err(ExecError::Spawn(_))));
        let empty = LocalHost.run(&HostRef::Local, run(&[])).await;
        assert!(matches!(empty, Err(ExecError::Spawn(_))));
    }

    #[tokio::test]
    async fn a_saved_host_is_not_reachable_here() {
        let host = HostRef::Saved(tauminus_domain::HostId::parse("web").unwrap());
        assert!(matches!(
            LocalHost.run(&host, run(&["true"])).await,
            Err(ExecError::Unreachable(_))
        ));
        assert!(matches!(
            LocalHost.family(&host).await,
            Err(FolderProblem::Unreachable(_))
        ));
        let path = HostPath::parse(OsFamily::Posix, "/").unwrap();
        assert!(matches!(
            LocalHost.probe(&host, &path).await,
            Err(FolderProblem::Unreachable(_))
        ));
    }

    #[tokio::test]
    async fn folders_are_told_apart() {
        let dir = std::env::temp_dir().join(format!("tauminus-pty-probe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("file"), "x").unwrap();
        let probe = |p: &std::path::Path| {
            let path = HostPath::parse(OsFamily::Posix, p.to_str().unwrap()).unwrap();
            async move { LocalHost.probe(&HostRef::Local, &path).await }
        };
        assert_eq!(LocalHost.family(&HostRef::Local).await, Ok(OsFamily::Posix));
        assert_eq!(probe(&dir.join("sub")).await, Ok(()));
        assert_eq!(probe(&dir.join("nope")).await, Err(FolderProblem::Missing));
        assert_eq!(
            probe(&dir.join("file")).await,
            Err(FolderProblem::NotADirectory)
        );
        {
            use std::os::unix::fs::PermissionsExt;
            let locked = dir.join("locked");
            std::fs::create_dir(&locked).unwrap();
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
            // A root account reads it anyway, and then there is nothing to see.
            if std::fs::read_dir(&locked).is_err() {
                assert!(matches!(
                    probe(&locked).await,
                    Err(FolderProblem::Unreadable(_))
                ));
            }
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
