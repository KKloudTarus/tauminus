// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! A short-lived observer holds the kernel job across a desktop exit. Its only
//! output is the launch outcome. Only the desktop can assign a child to the job.
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::io::AsHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tauminus_pty::PollLaunchJob;

fn valid_id(id: &str) -> io::Result<()> {
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid polling receipt ID",
        ));
    }
    Ok(())
}

pub(super) fn path(root: &Path, id: &str) -> io::Result<PathBuf> {
    valid_id(id)?;
    Ok(root.join(format!("poll-launch-{id}.receipt")))
}

pub(super) fn outcome(path: &Path) -> io::Result<Option<bool>> {
    let mut bytes = Vec::new();
    File::open(path)?.take(3).read_to_end(&mut bytes)?;
    match bytes.as_slice() {
        b"A0" => Ok(Some(false)),
        b"A1" => Ok(Some(true)),
        b"A" | b"" => Ok(None),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid polling launch receipt",
        )),
    }
}

pub(crate) struct Witness {
    pub(crate) job: PollLaunchJob,
    pub(crate) id: String,
    pub(crate) path: PathBuf,
    observer: Child,
}

/// Denying shared write access succeeds only after the observer and every
/// duplicate of its writable receipt handle have closed.
pub(super) fn abandoned(path: &Path) -> io::Result<bool> {
    use std::os::windows::fs::OpenOptionsExt;
    let file = match OpenOptions::new().read(true).share_mode(1).open(path) {
        Ok(file) => file,
        Err(error) if error.raw_os_error() == Some(32) => return Ok(false),
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    file.take(3).read_to_end(&mut bytes)?;
    Ok(matches!(bytes.as_slice(), b"A" | b""))
}

impl Witness {
    pub(crate) fn arm(root: &Path) -> io::Result<Self> {
        let id = format!("{:032x}", rand::random::<u128>());
        let path = path(root, &id)?;
        let job = PollLaunchJob::create(&id)?;
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        let mut cmd = Command::new(std::env::current_exe()?);
        #[cfg(not(test))]
        cmd.args(["--observe-poll-launch", &id]);
        #[cfg(test)]
        cmd.args([
            "--exact",
            "polling::witness::tests::observer",
            "--ignored",
            "--nocapture",
        ])
        .env("TAUMINUS_TEST_POLL_OBSERVER", &id);
        let launched = cmd
            .creation_flags(0x08000000)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(file)
            .spawn();
        let mut child = match launched {
            Ok(child) => child,
            Err(e) => {
                let _ = std::fs::remove_file(&path);
                return Err(e);
            }
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        let ready = loop {
            if child.try_wait()?.is_some() {
                break false;
            }
            if std::fs::metadata(&path)?.len() == 1 {
                break true;
            }
            if Instant::now() >= deadline {
                break false;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        if !ready {
            drop(child.stdin.take());
            let _ = child.kill();
            let _ = child.wait();
            let _ = std::fs::remove_file(&path);
            return Err(io::Error::other("polling launch observer did not arm"));
        }
        Ok(Self {
            job,
            id,
            path,
            observer: child,
        })
    }

    pub(crate) fn finish(mut self) -> io::Result<bool> {
        drop(self.observer.stdin.take());
        if !self.observer.wait()?.success() {
            return Err(io::Error::other("polling launch outcome is unconfirmed"));
        }
        outcome(&self.path)?.ok_or_else(|| io::Error::other("polling launch receipt is incomplete"))
    }
}

fn observe(id: &str) -> io::Result<()> {
    valid_id(id)?;
    let job = PollLaunchJob::open_for_observation(id)?;
    let mut receipt = File::from(io::stderr().as_handle().try_clone_to_owned()?);
    receipt.write_all(b"A")?;
    receipt.sync_all()?;
    // EOF follows completion of spawn or termination of the desktop. The
    // target never inherits this pipe, and a fast target remains counted.
    if io::stdin().read(&mut [0])? != 0 {
        return Err(io::Error::other("unexpected observer input"));
    }
    let started = job.saw_process()?;
    receipt.write_all(if !started { b"0" } else { b"1" })?;
    receipt.sync_all()
}

pub(crate) fn requested() -> io::Result<bool> {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new("--observe-poll-launch")) {
        return Ok(false);
    }
    let id = args
        .next()
        .and_then(|v| v.into_string().ok())
        .ok_or_else(|| io::Error::other("missing polling receipt ID"))?;
    if args.next().is_some() {
        return Err(io::Error::other("unexpected observer arguments"));
    }
    observe(&id)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    #[test]
    #[ignore = "private subprocess entry point for native polling tests"]
    fn observer() {
        super::observe(&std::env::var("TAUMINUS_TEST_POLL_OBSERVER").unwrap()).unwrap();
    }
}
