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
fn a_checked_move_hashes_before_capture_and_rejects_a_changed_identity() {
    use std::io::Write as _;
    use std::process::{Command, Stdio};
    let fixture = r#"import contextlib, io, os, pathlib, sys, tempfile
from unittest.mock import patch
helper = sys.stdin.read()
with tempfile.TemporaryDirectory() as folder:
    root = pathlib.Path(folder)
    target, aside = root / "target", root / "aside"
    nonce = "ab89" * 8
    (root / "marker").write_text(nonce)
    contents = b"approved bytes" * 100000
    target.write_bytes(contents)
    def call(action, path, *args):
        sys.argv = ["helper", *(os.fsencode(arg).hex() for arg in (action, str(path), *args))]
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            exec(helper, {})
        return out.getvalue().splitlines()[-2]
    original_read = os.read
    def read_named(fd, length):
        assert target.exists(), "hashing must leave the approved target at its name"
        return original_read(fd, length)
    with patch("os.read", side_effect=read_named):
        result = call("fingerprint-file", target)
    kind, digest, receipt = result.split()
    assert kind == "FINGERPRINT"
    import hashlib
    assert digest == hashlib.sha256(contents).hexdigest()
    # Replacing the inode with identical contents and timestamps is not approval.
    original = target.stat()
    target.rename(root / "old-inode")
    target.write_bytes(contents)
    os.utime(target, ns=(original.st_atime_ns, original.st_mtime_ns))
    assert call("move-file", aside, "target", "marker", nonce, receipt) == "CHANGED"
    assert target.read_bytes() == contents and not aside.exists()
    result = call("fingerprint-file", target)
    receipt = result.split()[2]
    assert call("move-file", aside, "target", "marker", nonce, receipt) == "OK"
    assert not target.exists() and aside.read_bytes() == contents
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
fn a_digest_is_only_of_a_regular_file_that_stays_the_same() {
    use std::io::Write as _;
    use std::process::{Command, Stdio};
    let fixture = r#"import contextlib, hashlib, io, itertools, os, pathlib, sys, tempfile, time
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
    def found(contents):
        return "DIGEST " + hashlib.sha256(contents).hexdigest()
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
    os.close(writer)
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

#[cfg(all(test, target_os = "linux"))]
#[test]
fn move_marker_cleanup_keeps_live_requests_and_unrelated_files() {
    use std::io::Write as _;
    use std::process::{Command, Stdio};
    let fixture = r#"import os, pathlib, select, subprocess, sys, tempfile
helper = sys.stdin.read()
magic = b"tauminus-move-v2\n"
with tempfile.TemporaryDirectory() as folder:
    root = pathlib.Path(folder)
    def marker(tag, content, mode=0o600):
        path = root / (".tauminus-move-v2-" + tag * 32)
        path.write_bytes(content)
        path.chmod(mode)
        return path
    stale = [marker("1", magic + b"a" * 32), marker("2", b""), marker("3", magic[:5])]
    foreign = [marker("4", b"user data"), marker("5", magic + b"c" * 32, 0o644)]
    legacy = root / (".tauminus-move-" + "6" * 32)
    legacy.write_bytes(b"d" * 32)
    legacy.chmod(0o600)
    stale.append(legacy)
    for tag, content in [("b", b""), ("c", b"123abc")]:
        partial = root / (".tauminus-move-" + tag * 32)
        partial.write_bytes(content)
        partial.chmod(0o600)
        stale.append(partial)
    legacy_data = root / (".tauminus-move-" + "a" * 32)
    legacy_data.write_bytes(b"user data")
    legacy_data.chmod(0o600)
    foreign.append(legacy_data)
    original = root / "target"
    original.write_bytes(b"original")
    link = root / (".tauminus-move-v2-" + "7" * 32)
    link.symlink_to(original)
    foreign.append(link)
    def start():
        return subprocess.Popen([sys.executable, "-c", helper, b"probe-file".hex(), os.fsencode(root / "unused").hex(), "", (b".tauminus-move-v2-" + b"0" * 32).hex(), (b"e" * 32).hex()], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    def ready(child):
        assert child.stdout.readline() == b"__TAUMINUS_MOVE_READY__\n", child.stderr.read()
    def finish(child):
        child.stdin.close()
        assert child.wait(timeout=10) == 0, child.stderr.read()
    first = start()
    try:
        ready(first)
        assert all(not path.exists() for path in stale)
        # An older client that has not verified its nonce must stop safely.
        args = [b"move-file", os.fsencode(root / "aside"), b"target", os.fsencode(legacy.name), b"d" * 32]
        old_request = subprocess.run([sys.executable, "-c", helper, *(arg.hex() for arg in args)], input=b"", capture_output=True, timeout=10)
        assert b"IO 2" in old_request.stdout, old_request.stdout
        assert original.read_bytes() == b"original" and not (root / "aside").exists()
        active = marker("8", magic + b"e" * 32)
        second = start()
        try:
            assert not select.select([second.stdout], [], [], 0.2)[0], "a concurrent client must wait before cleanup"
            assert active.exists(), "the live client's marker is protected"
            finish(first)
            ready(second)
            assert not active.exists()
        finally:
            finish(second)
    finally:
        if first.poll() is None:
            first.kill()
            first.wait()
    killed = start()
    ready(killed)
    abandoned = marker("9", magic + b"f" * 32)
    killed.kill()
    killed.wait()
    next_try = start()
    try:
        ready(next_try)
        assert not abandoned.exists(), "a killed client's marker is cleared on the next request"
        assert all(path.exists() for path in foreign)
        assert original.read_bytes() == b"original"
    finally:
        finish(next_try)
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
        let encoded: Vec<_> = args.iter().map(|s| HEXLOWER.encode(s.as_bytes())).collect();
        let encoded_args: Vec<_> = encoded.iter().map(String::as_str).collect();
        let command = python_command(&HEXLOWER.encode(HELPER.as_bytes()), &encoded_args);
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
        self.helper_reply(args, &result)
    }

    fn helper_reply(
        &self,
        args: &[&str],
        result: &crate::connection::ExecCapture,
    ) -> Result<String, SftpError> {
        let destination = args[1];
        let checking_move = matches!(args[0], "move-file" | "probe-file");
        let reply = directory_reply(result, || self.transfer_transport_closed())?;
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
            _ if reply.starts_with("READY ")
                || reply.starts_with("DIGEST ")
                || reply.starts_with("FINGERPRINT ") =>
            {
                Ok(reply.into())
            }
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
        self.file_move_request("move-file", to, source, None).await
    }

    /// Capture only the inode and metadata fingerprinted while still named.
    pub(super) async fn move_approved(
        &self,
        from: &str,
        to: &str,
        proof: &str,
    ) -> Result<(), SftpError> {
        let source = from.rsplit('/').next().ok_or(SftpError::Changed)?;
        if !from.starts_with('/')
            || tauminus_domain::remote_parent(from) != tauminus_domain::remote_parent(to)
        {
            return Err(SftpError::Changed);
        }
        if self
            .file_move_request("move-file", to, source, Some(proof))
            .await?
        {
            Ok(())
        } else {
            Err(SftpError::Changed)
        }
    }

    /// The SHA-256 of the file at `path`, which the host reads itself: its
    /// contents do not cross the connection. [`SftpError::Changed`] when the
    /// file is not a regular one or changes meanwhile.
    pub(super) async fn fingerprint_on_host(
        &self,
        path: &str,
    ) -> Result<([u8; 32], String), SftpError> {
        let unread = |reason: &str| {
            tracing::warn!(%path, reason, "the server could not read a file to compare it");
            SftpError::Server("The server could not read the existing file to check it".into())
        };
        let reply = self
            .helper_request(
                &["fingerprint-file", path],
                None,
                Patience::Silence(HELPER_TIME, READING),
            )
            .await
            .map_err(|error| match error {
                // Its text is about writing.
                SftpError::Server(reason) => unread(&reason),
                error => error,
            })?;
        let mut fields = reply.split_ascii_whitespace();
        let Some(("FINGERPRINT", digest, proof)) = fields
            .next()
            .zip(fields.next())
            .zip(fields.next())
            .map(|((kind, digest), proof)| (kind, digest, proof))
        else {
            return Err(unread("no fingerprint"));
        };
        if fields.next().is_some()
            || proof.len() > 1024
            || HEXLOWER.decode(proof.as_bytes()).is_err()
        {
            return Err(unread("invalid fingerprint receipt"));
        }
        let digest = HEXLOWER
            .decode(digest.as_bytes())
            .ok()
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or_else(|| unread("invalid digest"))?;
        Ok((digest, proof.to_owned()))
    }

    pub(super) async fn can_replace_in(&self, parent: &str) -> bool {
        if !self.has_directory_helper().await {
            return false;
        }
        let target = tauminus_domain::remote_join(parent, ".tauminus-probe");
        self.file_move_request("probe-file", &target, "", None)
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
        proof: Option<&str>,
    ) -> Result<bool, SftpError> {
        tokio::time::timeout(HELPER_TIME, self.run_file_move(action, to, source, proof))
            .await
            .map_err(|_| SftpError::Server("Timed out waiting for a file replacement".into()))?
    }

    /// The helper locks the parent before asking SFTP for its namespace proof.
    /// One command channel covers both the handshake and the exclusive move.
    async fn run_file_move(
        &self,
        action: &str,
        to: &str,
        source: &str,
        proof: Option<&str>,
    ) -> Result<bool, SftpError> {
        use rand::RngExt;
        use tauminus_domain::{remote_join, remote_parent};

        let parent = remote_parent(to).ok_or(SftpError::Changed)?;
        if !to.starts_with('/') {
            return Err(SftpError::Changed);
        }
        let marker_name = format!(".tauminus-move-v2-{:032x}", rand::rng().random::<u128>());
        let marker = remote_join(parent, &marker_name);
        let nonce = format!("{:032x}", rand::rng().random::<u128>());
        let mut args = vec![action, to, source, &marker_name, &nonce];
        if let Some(proof) = proof {
            args.push(proof);
        }
        let encoded: Vec<_> = args
            .iter()
            .map(|arg| HEXLOWER.encode(arg.as_bytes()))
            .collect();
        let encoded_args: Vec<_> = encoded.iter().map(String::as_str).collect();
        let command = python_command(&HEXLOWER.encode(HELPER.as_bytes()), &encoded_args);
        let connection = self.connection.as_ref().ok_or(SftpError::Closed)?;
        let permit = connection
            .acquire_exec_permit()
            .await
            .map_err(SftpError::Server)?;
        let mut stream = connection
            .interactive_exec(command, permit)
            .await
            .map_err(|error| {
                if self.transfer_transport_closed() {
                    SftpError::Closed
                } else {
                    SftpError::Server(error)
                }
            })?;
        let (capture, guard) = self.read_move_reply(&mut stream, &marker, &nonce).await?;
        let result = self.helper_reply(&args, &capture);
        #[cfg(feature = "testing")]
        if action == "move-file" && matches!(result.as_deref(), Ok("OK")) {
            crate::testing::reached(
                crate::testing::Step::MovedFile,
                &remote_join(parent, source),
            );
        }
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

    async fn read_move_reply(
        &self,
        stream: &mut tauminus_app::ports::TerminalStream,
        marker: &str,
        nonce: &str,
    ) -> Result<(crate::connection::ExecCapture, super::transfer::OpenGuard), SftpError> {
        use tauminus_app::ports::{TerminalEvent, TerminalInput};

        let mut capture = crate::connection::ExecCapture {
            stdout: Vec::new(),
            exit_status: None,
            signaled: false,
        };
        let mut guard = None;
        while let Some(event) = stream.events.recv().await {
            match event {
                TerminalEvent::Output(bytes) => {
                    if capture.stdout.len().saturating_add(bytes.len()) > 32 * 1024 {
                        return Err(SftpError::Server(
                            "File replacement reply is too large".into(),
                        ));
                    }
                    capture.stdout.extend(bytes);
                    if guard.is_none()
                        && capture
                            .stdout
                            .split(|byte| *byte == b'\n')
                            .any(|line| line == b"__TAUMINUS_MOVE_READY__")
                    {
                        guard = Some(self.write_move_marker(marker, nonce).await?);
                        stream
                            .input
                            .send(TerminalInput::Data(vec![b'1']))
                            .await
                            .map_err(|_| SftpError::Closed)?;
                    }
                }
                TerminalEvent::Exited { code } => {
                    capture.exit_status = code;
                    capture.signaled = code.is_none();
                    break;
                }
                TerminalEvent::Lost => return Err(SftpError::Closed),
                TerminalEvent::Closed => break,
                _ => {}
            }
        }
        let guard = guard.ok_or_else(|| {
            SftpError::Server("The server did not request a file replacement marker".into())
        })?;
        Ok((capture, guard))
    }

    async fn write_move_marker(
        &self,
        marker: &str,
        nonce: &str,
    ) -> Result<super::transfer::OpenGuard, SftpError> {
        use russh_sftp::protocol::{FileAttributes, OpenFlags};

        let file = self
            .raw
            .open(
                marker,
                OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE,
                FileAttributes {
                    permissions: Some(0o600),
                    ..FileAttributes::default()
                },
            )
            .await
            .map_err(super::server_error)?;
        let guard = super::transfer::OpenGuard::new(self, Some(marker));
        guard.set_handle(&file.handle);
        self.raw
            .write(
                file.handle.as_str(),
                0,
                format!("tauminus-move-v2\n{nonce}").into_bytes(),
            )
            .await
            .map_err(super::server_error)?;
        self.raw
            .close(file.handle.as_str())
            .await
            .map_err(super::server_error)?;
        // Only the marker remains ours: the server may reuse a closed handle.
        guard.disarm();
        Ok(super::transfer::OpenGuard::new(self, Some(marker)))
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
