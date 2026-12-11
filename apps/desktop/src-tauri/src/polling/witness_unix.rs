// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, IsTerminal, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use tauminus_app::ports::{LaunchError, TerminalStream};
use tauminus_domain::{LocalShell, TerminalSize};

const PLAN: &str = "TAUMINUS_POLL_SUPERVISED_ARGV";
const MODE: &str = "--supervise-polled-foreground";

// Only the native supervised planner constructs this handoff. The child
// rebuilds its fixed switches, so a provider label can only be one argument.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Invocation {
    program: String,
    session: String,
    prompt: String,
}

impl Invocation {
    fn from_plan(selected: &LocalShell) -> io::Result<Self> {
        let [permission, mode, session_flag, session, prompt] = selected.args.as_slice() else {
            return Err(io::Error::other("unexpected supervised polling arguments"));
        };
        if permission != "--permission-mode" || mode != "default" || session_flag != "--session-id"
        {
            return Err(io::Error::other("polling requires supervised permissions"));
        }
        let program = selected
            .program
            .clone()
            .ok_or_else(|| io::Error::other("polling executable unavailable"))?;
        Ok(Self {
            program,
            session: session.clone(),
            prompt: prompt.clone(),
        })
    }
}

pub(super) fn path(root: &Path, id: &str) -> io::Result<PathBuf> {
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(io::Error::other("invalid poll receipt ID"));
    }
    Ok(root.join(format!("poll-launch-{id}.receipt")))
}

pub(super) fn outcome(path: &Path) -> io::Result<Option<bool>> {
    Ok(read_receipt(path)?.0)
}

pub(super) fn abandoned(path: &Path) -> io::Result<bool> {
    Ok(matches!(read_receipt(path)?, (None, true)))
}

fn read_receipt(path: &Path) -> io::Result<(Option<bool>, bool)> {
    let file = File::open(path)?;
    // A second open has an independent lock. An unlocked initial marker means
    // neither the old desktop nor any forked supervisor can still dispatch.
    let idle = match file.try_lock() {
        Ok(()) => true,
        Err(TryLockError::WouldBlock) => false,
        Err(TryLockError::Error(e)) => return Err(e),
    };
    let mut state = Vec::new();
    file.take(4).read_to_end(&mut state)?;
    let started = match state.as_slice() {
        b"UB1" => Some(true),
        b"UB0" => Some(false),
        b"U" if idle => Some(false),
        b"U" | b"UB" => None,
        _ => return Err(io::Error::other("invalid Unix polling launch receipt")),
    };
    Ok((started, idle))
}

#[cfg(test)]
fn pause_interrupted_supervisor(phase: &str) -> io::Result<()> {
    if std::env::var("TAUMINUS_TEST_POLL_PHASE").as_deref() == Ok(phase) {
        let dir = std::env::var_os("TAUMINUS_TEST_POLL_INTERRUPTION_ROOT")
            .ok_or_else(|| io::Error::other("missing disposable profile"))?;
        std::fs::write(
            Path::new(&dir).join("supervisor-ready"),
            std::process::id().to_string(),
        )?;
        loop {
            std::thread::park();
        }
    }
    Ok(())
}

pub(crate) struct Witness {
    pub(crate) id: String,
    pub(crate) path: PathBuf,
    receipt: File,
}

impl Witness {
    pub(crate) fn arm(root: &Path) -> io::Result<Self> {
        let id = format!("{:032x}", rand::random::<u128>());
        let path = path(root, &id)?;
        let mut receipt = OpenOptions::new()
            .create_new(true)
            .read(true)
            .append(true)
            .mode(0o600)
            .open(&path)?;
        receipt.lock()?;
        receipt.write_all(b"U")?;
        receipt.sync_all()?;
        Ok(Self { id, path, receipt })
    }

    pub(crate) fn launch(
        &self,
        selected: &LocalShell,
        size: TerminalSize,
    ) -> Result<TerminalStream, LaunchError> {
        let invocation = Invocation::from_plan(selected)?;
        let mut supervisor = selected.clone();
        supervisor.program = Some(
            std::env::current_exe()?
                .into_os_string()
                .into_string()
                .map_err(|_| io::Error::other("invalid desktop executable path"))?,
        );
        #[cfg(not(test))]
        {
            supervisor.args = vec![MODE.into()];
        }
        #[cfg(test)]
        {
            supervisor.args = [
                "--exact",
                "polling::witness::tests::supervisor",
                "--ignored",
                "--nocapture",
            ]
            .map(String::from)
            .to_vec();
        }
        supervisor.env.push((
            PLAN.into(),
            serde_json::to_string(&invocation).map_err(io::Error::other)?,
        ));
        tauminus_pty::NativePtyLauncher.launch_poll_supervisor(&supervisor, size, &self.receipt)
    }

    pub(crate) fn finish(self) -> io::Result<bool> {
        drop(self.receipt);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(started) = outcome(&self.path)? {
                return Ok(started);
            }
            if Instant::now() >= deadline {
                return Err(io::Error::other("polling launch outcome is unconfirmed"));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

fn supervise() -> io::Result<i32> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(io::Error::other("polling supervisor needs its native PTY"));
    }
    let slave = io::stdout().as_fd().try_clone_to_owned()?;
    let mut receipt = File::from(io::stderr().as_fd().try_clone_to_owned()?);
    let mut state = [0; 1];
    receipt.read_exact_at(&mut state, 0)?;
    if !receipt.metadata()?.is_file() || receipt.metadata()?.len() != 1 || state != *b"U" {
        return Err(io::Error::other("unexpected polling receipt state"));
    }
    let raw = std::env::var(PLAN).map_err(io::Error::other)?;
    let invocation: Invocation = serde_json::from_str(&raw).map_err(io::Error::other)?;
    receipt.write_all(b"B")?;
    receipt.sync_all()?;
    #[cfg(test)]
    pause_interrupted_supervisor("unknown-before")?;
    let spawn = Command::new(invocation.program)
        .args(["--permission-mode", "default", "--session-id"])
        .arg(invocation.session)
        .arg(invocation.prompt)
        .env_remove(PLAN)
        .stdin(Stdio::from(slave.try_clone()?))
        .stdout(Stdio::from(slave.try_clone()?))
        .stderr(Stdio::from(slave))
        .spawn();
    #[cfg(test)]
    if spawn.is_ok() {
        pause_interrupted_supervisor("unknown-pending")?;
    }
    // The inherited master prevents desktop exit from hanging up the terminal
    // between exec and the durable result. The agent receives the slave on all three standard streams.
    receipt.write_all(if spawn.is_ok() { b"1" } else { b"0" })?;
    receipt.sync_all()?;
    drop(receipt);
    tauminus_pty::release_polling_stdio()?;
    let status = spawn?.wait()?;
    Ok(status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(1)))
}

pub(crate) fn requested() -> io::Result<bool> {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new(MODE)) {
        return Ok(false);
    }
    if args.next().is_some() {
        return Err(io::Error::other("unexpected supervisor arguments"));
    }
    std::process::exit(supervise()?)
}

#[cfg(test)]
mod tests {
    #[test]
    #[ignore = "private subprocess entry point for native polling tests"]
    fn supervisor() {
        std::process::exit(super::supervise().unwrap_or(1));
    }
}
