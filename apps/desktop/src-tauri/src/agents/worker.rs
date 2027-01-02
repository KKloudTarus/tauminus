// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Local worker launch resources, kept out of the IPC surface.

use std::pin::Pin;
use std::process::Stdio;
use std::task::{Context, Poll};

use tauminus_agents::adapter::ServerIo;
use tokio::io::{AsyncRead, ReadBuf};
use tokio::process::{ChildStdout, Command};
use tokio::sync::oneshot;

use super::program::{self, Program};

mod files;
pub(super) mod launcher;
pub(crate) use files::sweep_launch_files;
#[cfg(test)]
mod tests;

struct Output {
    pipe: ChildStdout,
    _stop: oneshot::Sender<()>,
}

impl AsyncRead for Output {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.pipe).poll_read(cx, buf)
    }
}

/// The caller supplies the same environment overrides as the local launch.
/// Recheck the complete pin at each spawn, including follow-up deliveries.
pub(super) fn starter(
    program: Program,
    env: Vec<(&'static str, String)>,
) -> impl Fn(&[String], &str) -> Result<ServerIo, String> + Send + Sync {
    move |args, cwd| {
        let (executable, prefix) = program.argv.split_first().ok_or("Missing Codex program")?;
        let mut cmd = Command::new(executable);
        if let Some(path) = tauminus_app::search_path::known() {
            cmd.env("PATH", path);
        }
        cmd.args(prefix)
            .args(args)
            .envs(program::env(&program))
            .envs(env.iter().map(|(key, value)| (*key, value)))
            .env("SSH_AUTH_SOCK", "")
            .env("SSH_AGENT_PID", "")
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        cmd.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
            .env("NoDefaultCurrentDirectoryInExePath", "1");
        let held = program.hold().ok_or("Codex program changed")?;
        let mut child = cmd
            .spawn()
            .map_err(|_| "Could not start Codex app-server")?;
        let stdin = child.stdin.take().ok_or("Missing Codex input pipe")?;
        let stdout = child.stdout.take().ok_or("Missing Codex output pipe")?;
        let (stop, closed) = oneshot::channel();
        tokio::spawn(async move {
            let _held = held;
            tokio::select! {
                _ = child.wait() => {},
                _ = closed => { let _ = child.kill().await; }
            }
        });
        Ok((
            Box::new(stdin),
            Box::new(Output {
                pipe: stdout,
                _stop: stop,
            }),
        ))
    }
}
