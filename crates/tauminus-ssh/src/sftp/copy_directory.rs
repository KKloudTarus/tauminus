// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::{
    Sftp,
    project_fs::stage_privacy::{framed_token, python_command},
};
use data_encoding::HEXLOWER;
use std::time::Duration;
use tauminus_app::ports::{RemoteCopyDirectory, SftpError};

use crate::connection::Patience;

const HELPER: &str = include_str!("copy_directory.py");

#[cfg(all(test, target_os = "linux"))]
#[test]
fn staging_reports_exhausted_storage_separately_from_a_denied_create() {
    use std::io::Write as _;
    use std::process::{Command, Stdio};
    let fixture = r"import errno, os, sys, tempfile
from unittest.mock import patch
helper = sys.stdin.read()
with tempfile.TemporaryDirectory() as target:
    path = os.fsencode(target + '/copy')
    sys.argv = ['helper', b'prepare'.hex(), path.hex()]
    for code in (errno.ENOSPC, errno.EDQUOT, errno.EACCES):
        with patch('ctypes.CDLL'), patch('os.mkdir', side_effect=OSError(code, os.strerror(code))):
            exec(helper, {})
";
    let mut python = Command::new("python3")
        .args(["-c", fixture])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    python
        .stdin
        .take()
        .unwrap()
        .write_all(HELPER.as_bytes())
        .unwrap();
    let output = python.wait_with_output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    let replies: Vec<_> = stdout
        .lines()
        .filter(|line| !line.starts_with("__"))
        .collect();
    assert_eq!(replies, ["DISK_FULL", "DISK_FULL", "DENIED"]);
}
#[cfg(all(test, target_os = "linux"))]
#[test]
fn native_file_moves_capture_publish_and_restore_without_replacing_a_name() {
    use std::io::Write as _;
    use std::process::{Command, Stdio};
    let fixture = r#"import os, pathlib, subprocess, sys, tempfile
helper = sys.stdin.read()
with tempfile.TemporaryDirectory() as folder:
    root = pathlib.Path(folder)
    nonce = "89ab" * 8
    (root / "marker").write_text(nonce)
    def move(source, to, marker_value=nonce):
        args = ["move-file", str(root / to), source, "marker", marker_value]
        outcome = subprocess.run([sys.executable, "-c", helper,
                                  *(os.fsencode(arg).hex() for arg in args)],
                                 check=True, capture_output=True, text=True)
        return outcome.stdout.splitlines()[1]
    (root / "target").write_bytes(b"original")
    (root / "stage").write_bytes(b"incoming")
    assert move("target", "aside", "0" * 32) == "CHANGED"
    assert move("stage", "target") == "EXISTS"
    assert (root / "stage").read_bytes() == b"incoming"
    assert move("target", "aside") == "OK"
    assert move("aside", "target") == "OK"
    assert (root / "target").read_bytes() == b"original"
    assert move("target", "aside") == "OK"
    assert move("stage", "target") == "OK"
    assert move("aside", "target") == "EXISTS"
    assert (root / "target").read_bytes() == b"incoming"
    assert (root / "aside").read_bytes() == b"original"
"#;
    let mut python = Command::new("python3")
        .args(["-c", fixture])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    python
        .stdin
        .take()
        .unwrap()
        .write_all(HELPER.as_bytes())
        .unwrap();
    assert!(python.wait().unwrap().success());
}

#[cfg(all(test, unix))]
#[test]
#[expect(clippy::too_many_lines, reason = "one script that tries the helper")]
fn a_digest_is_only_of_a_regular_file_that_stays_the_same_and_tells_of_writers() {
    use std::io::Write as _;
    use std::process::{Command, Stdio};
    let fixture = r#"import contextlib, ctypes, hashlib, io, itertools, os, pathlib, subprocess, sys, tempfile, time
helper = sys.stdin.read()
def said(path):
    sys.argv = ["helper", b"digest-file".hex(), os.fsencode(path).hex()]
    out = io.StringIO()
    with contextlib.redirect_stdout(out):
        exec(helper, {})
    return out.getvalue().splitlines()
def digest(path):
    return said(path)[-2]
with tempfile.TemporaryDirectory() as folder:
    kind = ""
    if sys.platform == "linux":
        kind = subprocess.check_output(["stat", "-f", "-c", "%T", folder], text=True).strip()
    told = kind in ("ext2/ext3", "xfs", "btrfs", "tmpfs")
    def found(contents, sole=told):
        return "DIGEST " + hashlib.sha256(contents).hexdigest() + (" SOLE" if sole else " OPEN")
    root = pathlib.Path(folder)
    old = root / "old"
    contents = bytes(range(256)) * 10240
    old.write_bytes(contents)
    assert digest(old) == found(contents)
    (root / "empty").write_bytes(b"")
    assert digest(root / "empty") == found(b"")
    (root / "link").symlink_to(old)
    assert not digest(root / "link").startswith("DIGEST")
    os.mkfifo(root / "pipe")
    assert digest(root / "pipe") == "CHANGED"
    assert digest(root) == "CHANGED"
    read, monotonic = os.read, time.monotonic
    def during(change):
        def once(fd, count):
            os.read = read
            change()
            return read(fd, count)
        os.read = once
        return digest(old)
    def edit():
        with old.open("r+b") as file:
            file.write(b"same size")
    os.utime(old, (1, 1))
    assert during(edit) == "CHANGED"
    old.write_bytes(contents)
    assert during(lambda: old.write_bytes(contents[:100])) == "CHANGED"
    old.write_bytes(contents)
    assert during(lambda: old.open("ab").write(b"more")) == "CHANGED"
    old.write_bytes(contents)
    def replace():
        old.unlink()
        old.write_bytes(contents)
    assert during(replace) == "CHANGED"
    # The file was opened before it was moved aside. What is read already is
    # written, and the time of the file set back.
    old.write_bytes(contents)
    # The time of a change may be as coarse as the system's clock tick. The
    # helper starts long after the move.
    time.sleep(0.05)
    writer = os.open(old, os.O_RDWR)
    def once(fd, count):
        os.read = read
        chunk = read(fd, count)
        assert 0 < len(chunk) < len(contents)
        time_before = os.fstat(writer).st_mtime_ns
        os.pwrite(writer, b"edit", 0)
        os.utime(old, ns=(time_before, time_before))
        assert os.fstat(writer).st_mtime_ns == time_before
        return chunk
    os.read = once
    assert digest(old) == "CHANGED"
    assert old.read_bytes()[:4] == b"edit"
    # A program that has it open can write to it later. One that only reads cannot.
    old.write_bytes(contents)
    assert digest(old) == found(contents, sole=False)
    os.close(writer)
    with old.open("rb"):
        assert digest(old) == found(contents)
    # Nor does the time of the file tell of a write to a page that was written
    # before, through a mapping. The file is on the disk with it. The mmap of Python
    # would keep a descriptor.
    old.write_bytes(b"A" * len(contents))
    libc = ctypes.CDLL(None)
    libc.mmap.restype = ctypes.c_void_p
    libc.mmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t, *[ctypes.c_int] * 3, ctypes.c_long]
    libc.msync.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int]
    libc.munmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t]
    file = os.open(old, os.O_RDWR)
    mapping = libc.mmap(None, len(contents), 3, 1, file, 0)
    os.close(file)
    if sys.platform == "linux":
        links = pathlib.Path("/proc/self/fd").iterdir()
        assert str(old) not in [os.readlink(link) for link in links if link.is_symlink()]
    def dirty(byte):
        ctypes.memset(mapping, ord(byte), 1)
        assert libc.msync(mapping, len(contents), 4 if sys.platform == "linux" else 16) == 0
    dirty("A")
    written = []
    def once(fd, count):
        os.read = read
        chunk = read(fd, count)
        assert 0 < len(chunk) < len(contents)
        dirty("B")
        written.append(old.read_bytes()[:1])
        return chunk
    os.read = once
    # Another system may notice it.
    assert digest(old) in ("CHANGED", found(b"A" * len(contents), sole=False))
    assert written == [b"B"]
    assert digest(old) == found(b"B" + b"A" * (len(contents) - 1), sole=False)
    assert libc.munmap(mapping, len(contents)) == 0
    # A program that comes to write meanwhile waits, and this does not rely on it.
    old.write_bytes(contents)
    def late():
        try:
            os.close(os.open(old, os.O_WRONLY | os.O_NONBLOCK))
        except BlockingIOError:
            assert sys.platform == "linux"
    assert during(late) == found(contents, sole=False)
    # A slow disk: each look at the clock is five seconds later.
    clock = itertools.count(step=5)
    time.monotonic = lambda: next(clock)
    old.write_bytes(contents)
    assert said(old)[:3] == ["reading", "reading", "reading"]
    assert digest(old) == found(contents)
"#;
    let mut python = Command::new("python3")
        .args(["-c", fixture])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    python
        .stdin
        .take()
        .unwrap()
        .write_all(HELPER.as_bytes())
        .unwrap();
    assert!(python.wait().unwrap().success());
}

/// The probe for Replace names no source file. The shell must still hand the
/// script five arguments, or the server looks unable to replace anything.
#[cfg(all(test, unix))]
#[test]
fn an_argument_without_text_still_reaches_the_remote_script() {
    let script = HEXLOWER.encode(b"import sys; print(sys.argv[1:])");
    let command = python_command(&script, &["70", "", "6d", ""]);
    #[expect(clippy::disallowed_methods, reason = "a test on its own thread")]
    let output = std::process::Command::new("sh")
        .args(["-c", &command])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim(),
        "['70', '', '6d', '']"
    );
}

const PROBE: &str = r#"import ctypes, sys
lib = ctypes.CDLL(None)
supported = (sys.platform.startswith("linux") and hasattr(lib, "renameat2")) or (sys.platform == "darwin" and hasattr(lib, "renameatx_np"))
print("__TAUMINUS_DIR_BEGIN__")
print("OK" if supported else "UNSUPPORTED")
print("__TAUMINUS_DIR_END__")"#;

/// How long one request to the helper may take, or be silent when it reads a
/// whole file.
const HELPER_TIME: Duration = Duration::from_secs(20);
/// What the helper says while it reads a file.
const READING: &str = "reading\n";

/// A channel may finish before its exit status or framed reply arrives.
fn directory_reply(
    capture: &crate::connection::ExecCapture,
    closed: impl FnOnce() -> bool,
) -> Result<&str, SftpError> {
    framed_token(capture, "__TAUMINUS_DIR_BEGIN__", "__TAUMINUS_DIR_END__")
        .map_err(|_| if closed() { SftpError::Closed } else { SftpError::Server("The server did not confirm the file operation. Check the destination before retrying.".into()) })
}

#[cfg(test)]
#[test]
fn an_incomplete_move_reply_reconnects_only_when_transport_closed() {
    let partial = crate::connection::ExecCapture {
        stdout: b"__TAUMINUS_DIR_BEGIN__\n".to_vec(),
        exit_status: None,
        signaled: false,
    };
    assert!(matches!(
        directory_reply(&partial, || true),
        Err(SftpError::Closed)
    ));
    assert!(matches!(
        directory_reply(&partial, || false),
        Err(SftpError::Server(_))
    ));
    let done = crate::connection::ExecCapture {
        stdout: b"__TAUMINUS_DIR_BEGIN__\nOK\n__TAUMINUS_DIR_END__\n".to_vec(),
        exit_status: Some(0),
        signaled: false,
    };
    assert!(matches!(directory_reply(&done, || true), Ok("OK")));
}

async fn cached_helper(
    cell: &tokio::sync::OnceCell<bool>,
    probe: impl Future<Output = Result<bool, String>>,
) -> bool {
    cell.get_or_try_init(|| probe)
        .await
        .copied()
        .unwrap_or(false)
}

#[cfg(test)]
#[tokio::test]
async fn a_helper_probe_timeout_is_retried_without_reconnecting() {
    let cell = tokio::sync::OnceCell::new();
    assert!(!cached_helper(&cell, async { Err("remote command timed out".into()) }).await);
    assert!(cell.get().is_none());
    assert!(cached_helper(&cell, async { Ok(true) }).await);
    assert!(
        cached_helper(&cell, async {
            panic!("confirmed capability was probed again")
        })
        .await
    );
}

impl Sftp {
    fn transfer_transport_closed(&self) -> bool {
        *self.closed_rx.borrow()
            || self
                .connection
                .as_ref()
                .is_some_and(|link| *link.closed_watch().borrow())
    }

    async fn has_directory_helper(&self) -> bool {
        cached_helper(&self.directory_helper, async {
            let Some(connection) = &self.connection else {
                return Ok(false);
            };
            let command = python_command(&HEXLOWER.encode(PROBE.as_bytes()), &[]);
            // Boxed, since the cell holds this future several times.
            let probe = connection.exec_capture(&command, Duration::from_secs(5), 2048);
            let result = Box::pin(probe).await?;
            Ok(framed_token(&result, "__TAUMINUS_DIR_BEGIN__", "__TAUMINUS_DIR_END__") == Ok("OK"))
        })
        .await
    }

    pub(super) async fn directory_request(
        &self,
        args: &[&str],
        stop: Option<&tokio::sync::watch::Receiver<()>>,
    ) -> Result<String, SftpError> {
        self.helper_request(args, stop, Patience::Total(HELPER_TIME))
            .await
    }

    async fn helper_request(
        &self,
        args: &[&str],
        stop: Option<&tokio::sync::watch::Receiver<()>>,
        patience: Patience,
    ) -> Result<String, SftpError> {
        let connection = self.connection.as_ref().ok_or(SftpError::Closed)?;
        let destination = args[1];
        let checking_move = matches!(args[0], "move-file" | "probe-file");
        let encoded: Vec<_> = args.iter().map(|s| HEXLOWER.encode(s.as_bytes())).collect();
        let args: Vec<_> = encoded.iter().map(String::as_str).collect();
        let command = python_command(&HEXLOWER.encode(HELPER.as_bytes()), &args);
        let result = connection
            .exec_capture_if(
                || {
                    if stop.is_some_and(|rx| rx.has_changed().unwrap_or(true)) {
                        None
                    } else {
                        Some(command.as_str())
                    }
                },
                patience,
                32 * 1024,
            )
            .await
            .map_err(|error| {
                if self.transfer_transport_closed() || error == "SSH connection closed" {
                    SftpError::Closed
                } else {
                    SftpError::Server(error)
                }
            })?
            .ok_or(SftpError::Cancelled)?;
        let reply = directory_reply(&result, || self.transfer_transport_closed())?;
        match reply {
            "HAS_CONTENTS" => Err(SftpError::Server(
                "Completed child files are still present".into(),
            )),
            "EXISTS" => Err(SftpError::Exists(destination.into())),
            "CHANGED" => Err(SftpError::Changed),
            "DISK_FULL" => Err(SftpError::Server(
                "The destination disk is full or its storage quota was reached".into(),
            )),
            "DENIED" => Err(SftpError::Server(
                "Permission denied when writing the destination".into(),
            )),
            "UNSUPPORTED" if checking_move => Ok(reply.into()),
            "UNSUPPORTED" => Err(SftpError::Server(
                "The server does not support an exclusive move at this destination".into(),
            )),
            "NO_STAGE" => Err(SftpError::Server(
                "No protected staging location on the destination filesystem".into(),
            )),
            "OK" => Ok(reply.into()),
            _ if reply.starts_with("READY ") || reply.starts_with("DIGEST ") => Ok(reply.into()),
            _ if reply
                .strip_prefix("IO ")
                .and_then(|n| n.parse::<i32>().ok())
                .is_some() =>
            {
                Err(SftpError::Server(format!(
                    "Remote file operation failed with OS error {}",
                    &reply[3..]
                )))
            }
            _ => Err(SftpError::Server(
                "The server could not prepare or publish the copied directory".into(),
            )),
        }
    }

    pub(super) async fn require_exclusive_move(&self) -> Result<(), SftpError> {
        if !self.has_directory_helper().await {
            if self.transfer_transport_closed() {
                return Err(SftpError::Closed);
            }
            return Err(SftpError::Server(
                "This server cannot move a file without replacing an existing name. Choose a destination that supports exclusive file moves.".into(),
            ));
        }
        Ok(())
    }

    /// Both names are beside a fresh SFTP marker. The helper verifies that
    /// marker through its pinned parent before calling the OS no-replace move.
    pub(super) async fn move_exclusive(&self, from: &str, to: &str) -> Result<(), SftpError> {
        if self.try_move_exclusive(from, to).await? {
            Ok(())
        } else {
            Err(SftpError::Server(
                "The server cannot move the file exclusively at this destination".into(),
            ))
        }
    }

    pub(super) async fn try_move_exclusive(&self, from: &str, to: &str) -> Result<bool, SftpError> {
        if !self.has_directory_helper().await {
            return if self.transfer_transport_closed() {
                Err(SftpError::Closed)
            } else {
                Ok(false)
            };
        }
        let source = from.rsplit('/').next().ok_or(SftpError::Changed)?;
        if tauminus_domain::remote_parent(from) != tauminus_domain::remote_parent(to)
            || !from.starts_with('/')
        {
            return Err(SftpError::Changed);
        }
        self.file_move_request("move-file", to, source).await
    }

    /// The SHA-256 of the file at `path`, which the host reads itself: its
    /// contents do not cross the connection. Also whether it is certain that no
    /// program has the file open for writing. [`SftpError::Changed`] when the
    /// file is not a regular one or changes meanwhile.
    pub(super) async fn digest_on_host(&self, path: &str) -> Result<([u8; 32], bool), SftpError> {
        let unread = |reason: &str| {
            tracing::warn!(%path, reason, "the server could not read a file to compare it");
            SftpError::Server("The server could not read the existing file to check it".into())
        };
        let reply = self
            .helper_request(
                &["digest-file", path],
                None,
                Patience::Silence(HELPER_TIME, READING),
            )
            .await
            .map_err(|error| match error {
                // Its text is about writing.
                SftpError::Server(reason) => unread(&reason),
                error => error,
            })?;
        reply
            .strip_prefix("DIGEST ")
            .and_then(|found| found.split_once(' '))
            .and_then(|(digest, writers)| {
                let digest = HEXLOWER.decode(digest.as_bytes()).ok()?;
                Some((digest.try_into().ok()?, writers == "SOLE"))
            })
            .ok_or_else(|| unread("no digest"))
    }

    pub(super) async fn can_replace_in(&self, parent: &str) -> bool {
        if !self.has_directory_helper().await {
            return false;
        }
        let target = tauminus_domain::remote_join(parent, ".tauminus-probe");
        self.file_move_request("probe-file", &target, "")
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(
                    ?error,
                    "could not check whether the server can replace a file"
                );
                false
            })
    }

    async fn file_move_request(
        &self,
        action: &str,
        to: &str,
        source: &str,
    ) -> Result<bool, SftpError> {
        use rand::RngExt;
        use russh_sftp::protocol::{FileAttributes, OpenFlags};
        use tauminus_domain::{remote_join, remote_parent};

        let parent = remote_parent(to).ok_or(SftpError::Changed)?;
        if !to.starts_with('/') {
            return Err(SftpError::Changed);
        }
        let marker_name = format!(".tauminus-move-{:032x}", rand::rng().random::<u128>());
        let marker = remote_join(parent, &marker_name);
        let nonce = format!("{:032x}", rand::rng().random::<u128>());
        let file = self
            .raw
            .open(
                marker.as_str(),
                OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE,
                FileAttributes {
                    permissions: Some(0o600),
                    ..FileAttributes::default()
                },
            )
            .await
            .map_err(super::server_error)?;
        let guard = super::transfer::OpenGuard::new(self, Some(&marker));
        guard.set_handle(&file.handle);
        self.raw
            .write(file.handle.as_str(), 0, nonce.as_bytes().to_vec())
            .await
            .map_err(super::server_error)?;
        self.raw
            .close(file.handle.as_str())
            .await
            .map_err(super::server_error)?;
        let result = self
            .directory_request(&[action, to, source, &marker_name, &nonce], None)
            .await;
        let cleanup = self.raw.remove(marker.as_str()).await;
        guard.disarm();
        if let Err(error) = cleanup {
            tracing::warn!(%marker, ?error, "could not remove the exclusive move marker");
        }
        match result?.as_str() {
            "OK" => Ok(true),
            "UNSUPPORTED" => Ok(false),
            _ => Err(SftpError::Changed),
        }
    }

    pub(super) async fn prepare_directory(
        &self,
        destination: &str,
        mode: u32,
        modified: Option<u64>,
        interactive: bool,
    ) -> Result<RemoteCopyDirectory, SftpError> {
        if !self.has_directory_helper().await {
            if interactive {
                if self.transfer_transport_closed() {
                    return Err(SftpError::Closed);
                }
                return Err(SftpError::Server("This server cannot publish a folder without replacing an existing name. Choose another destination or skip this folder.".into()));
            }
            return self
                .prepare_sftp_directory(destination, mode, modified)
                .await;
        }
        let result = self
            .directory_request(&["prepare", destination], None)
            .await?;
        let mut fields = result.split_ascii_whitespace();
        let malformed = || SftpError::Server("Invalid directory staging receipt".into());
        let (Some("READY"), Some(encoded), Some(identity), None) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            return Err(malformed());
        };
        let work_path = String::from_utf8(
            HEXLOWER
                .decode(encoded.as_bytes())
                .map_err(|_| malformed())?,
        )
        .map_err(|_| malformed())?;
        if !work_path.starts_with('/')
            || !work_path.ends_with("/contents")
            || work_path.len() > 4096
        {
            return Err(malformed());
        }
        // Refuse incompatible shell and SFTP namespaces before returning a path for child uploads.
        let receipt = RemoteCopyDirectory {
            interactive,
            destination: destination.into(),
            work_path,
            identity: tauminus_app::ports::DirectoryIdentity::Native(identity.into()),
            mode,
            modified,
        };
        if let Err(error) = self
            .raw
            .lstat(&receipt.work_path)
            .await
            .map_err(super::server_error)
            .and_then(|a| {
                if a.attrs.is_dir() {
                    Ok(())
                } else {
                    Err(SftpError::Changed)
                }
            })
        {
            use tauminus_app::ports::SftpPort;
            self.discard_empty_directory(&receipt).await?;
            return Err(error);
        }
        Ok(receipt)
    }

    pub(super) async fn finish_directory(
        &self,
        dir: &RemoteCopyDirectory,
        stop: Option<&tokio::sync::watch::Receiver<()>>,
    ) -> Result<(), SftpError> {
        let tauminus_app::ports::DirectoryIdentity::Native(identity) = &dir.identity else {
            return self.publish_sftp_directory(dir, stop).await;
        };
        let modified = dir.modified.map_or_else(|| "-".into(), |m| m.to_string());
        match self
            .directory_request(
                &[
                    "publish",
                    &dir.destination,
                    &dir.work_path,
                    identity,
                    &dir.mode.to_string(),
                    &modified,
                ],
                stop,
            )
            .await?
            .as_str()
        {
            "OK" => Ok(()),
            _ => Err(SftpError::Changed),
        }
    }
}
