// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::{
    Sftp,
    project_fs::stage_privacy::{framed_token, python_command},
};
use data_encoding::HEXLOWER;
use std::time::Duration;
use tauminus_app::ports::{RemoteCopyDirectory, SftpError, SftpMoveMarkers};

use crate::connection::Patience;

const HELPER: &str = include_str!("copy_directory.py");

#[cfg(all(test, unix))]
#[test]
fn an_unreadable_original_can_be_restored_by_identity_without_reading_contents() {
    use std::io::Write as _;
    use std::process::{Command, Stdio};
    let fixture = r#"import os,sys,json,tempfile,pathlib,subprocess
helper_text=sys.stdin.read()
with tempfile.TemporaryDirectory() as directory:
 root=pathlib.Path(directory);helper=root/"helper.py";helper.write_text(helper_text)
 old=root/"original";old.write_bytes(b"original")
 info=old.stat();proof=json.dumps(["%x:%x"%(info.st_dev,info.st_ino),info.st_mode,info.st_size,info.st_mtime_ns,info.st_ctime_ns],separators=(",",":")).encode().hex()
 old.chmod(0);nonce="a"*32;(root/"marker").write_text(nonce)
 args=["restore-file",str(root/"target"),"original","marker",nonce,proof]
 try:
  r=subprocess.run([sys.executable,str(helper),*[a.encode().hex() for a in args]],input=b"1",stdout=subprocess.PIPE,stderr=subprocess.PIPE)
  print(r.stdout.decode(),flush=True);print(r.stderr.decode(),flush=True)
  assert b"\nOK\n" in r.stdout, "restore needs rename authority, not content-read permission"
  assert not old.exists() and (root/"target").stat().st_ino==info.st_ino
 finally:
  for candidate in (old,root/"target"):
   if candidate.exists():candidate.chmod(0o600)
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
fn unreadable_markers_are_kept_and_a_fingerprint_symlink_is_a_conflict() {
    use std::io::Write as _;
    use std::process::{Command, Stdio};
    let fixture = r#"import errno, os, pathlib, sys, tempfile
from contextlib import ExitStack
from unittest.mock import patch
scope = {}
exec(sys.stdin.read().replace("\r\n", "\n").rsplit("\ntry:\n    result = run()", 1)[0], scope)
with tempfile.TemporaryDirectory() as folder:
    root = pathlib.Path(folder)
    blocked = ".tauminus-move-v2-" + "a" * 32
    following = ".tauminus-move-v2-" + "b" * 32
    for name in (blocked, following):
        (root / name).write_bytes(scope["MOVE_MAGIC"] + b"c" * 32)
        (root / name).chmod(0o600)
    parent = os.open(root, os.O_RDONLY | os.O_DIRECTORY)
    original_open = os.open
    def open_candidate(name, *args, **kwargs):
        if os.fsdecode(name) == blocked:
            raise PermissionError(errno.EACCES, "marker is unreadable")
        return original_open(name, *args, **kwargs)
    try:
        with patch("os.open", side_effect=open_candidate):
            cleared = scope["clear_abandoned_moves"](parent, [[name, "c" * 32] for name in (blocked, following)])
        assert cleared == [following]
        assert (root / blocked).exists() and not (root / following).exists()
        with ExitStack() as stack:
            assert scope["digest"](stack, parent, b"missing-target", True) == "CHANGED"
        (root / "readable").write_bytes(b"original")
        with patch("os.stat", side_effect=FileNotFoundError(errno.ENOENT, "target disappeared")), ExitStack() as stack:
            assert scope["digest"](stack, parent, b"readable", True) == "CHANGED"
        (root / "kept").write_bytes(b"original")
        (root / "target").symlink_to("kept")
        with ExitStack() as stack:
            assert scope["digest"](stack, parent, b"target", True) == "CHANGED"
        assert (root / "target").is_symlink() and (root / "kept").read_bytes() == b"original"
    finally:
        os.close(parent)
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
fn move_marker_cleanup_tolerates_removal_by_the_previous_client() {
    use std::io::Write as _;
    use std::process::{Command, Stdio};
    let fixture = r#"import os, pathlib, sys, tempfile
helper = sys.stdin.read().replace("\r\n", "\n")
scope = {}
exec(helper.rsplit("\ntry:\n    result = run()", 1)[0], scope)
for step in ("stat", "unlink"):
    with tempfile.TemporaryDirectory() as folder:
        root = pathlib.Path(folder)
        name = scope["MOVE_PREFIX"] + b"a" * 32
        following = scope["MOVE_PREFIX"] + b"c" * 32
        for marker in (name, following):
            path = root / os.fsdecode(marker)
            path.write_bytes(scope["MOVE_MAGIC"] + b"b" * 32)
            path.chmod(0o600)
        parent = os.open(root, os.O_RDONLY | os.O_DIRECTORY)
        original = getattr(os, step)
        unlink = os.unlink
        def removed(marker, *args, **kwargs):
            if os.fsencode(marker) == name:
                unlink(marker, dir_fd=kwargs.get("dir_fd"))
            return original(marker, *args, **kwargs)
        setattr(os, step, removed)
        try:
            scope["clear_abandoned_moves"](parent, [[os.fsdecode(marker), "b" * 32] for marker in (name, following)])
        finally:
            setattr(os, step, original)
            os.close(parent)
        assert not (root / os.fsdecode(name)).exists(), step
        assert not (root / os.fsdecode(following)).exists(), step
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
fn a_metadata_error_after_capture_never_reports_an_unsupported_move() {
    use std::io::Write as _;
    use std::process::{Command, Stdio};
    let fixture = r#"import contextlib, errno, io, os, pathlib, sys, tempfile
from unittest.mock import patch
helper = sys.stdin.read()
for failure in (errno.EINVAL, errno.ENOTSUP):
    with tempfile.TemporaryDirectory() as folder:
        root = pathlib.Path(folder)
        target, aside = root / "target", root / "aside"
        target.write_bytes(b"approved bytes")
        (root / "marker").write_bytes(b"a"*32)
        def call(action, path, *args):
            sys.argv = ["helper", *(os.fsencode(arg).hex() for arg in (action, str(path), *args))]
            output = io.StringIO()
            with contextlib.redirect_stdout(output):
                exec(helper, {})
            return output.getvalue().splitlines()[-2]
        proof = call("fingerprint-file", target).split()[2]
        fstat = os.fstat
        def fail_after_move(fd):
            if not target.exists() and aside.exists():
                raise OSError(failure, "injected metadata failure after the native rename")
            return fstat(fd)
        with patch.object(os, "fstat", fail_after_move):
            result = call("move-file", aside, "target", "marker", "a"*32, proof)
        assert result == "IO %s" % errno.ESTALE, result
        assert not target.exists() and aside.read_bytes() == b"approved bytes"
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
fn a_capability_probe_and_another_replace_preserve_an_ambiguous_legacy_marker() {
    use std::io::Write as _;
    use std::process::{Command, Stdio};
    let fixture = r#"import os, pathlib, subprocess, sys, tempfile
helper = sys.stdin.read()
with tempfile.TemporaryDirectory() as folder:
    root = pathlib.Path(folder)
    unrelated = root / (".tauminus-move-" + "a1b2" * 8)
    unrelated.write_bytes(b"cafe")
    unrelated.chmod(0o600)
    original = root / "target"
    original.write_bytes(b"original")
    for action, consent in [(b"probe-file", False), (b"probe-file", True), (b"move-file", True)]:
        marker = root / (".tauminus-move-v2-" + "0" * 32)
        args = [action, os.fsencode(root / "aside"), b"target", os.fsencode(marker.name), b"e" * 32]
        child = subprocess.Popen([sys.executable, "-c", helper, *(arg.hex() for arg in args)], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        try:
            assert child.stdout.readline() == b"__TAUMINUS_MOVE_READY__\n"
            if consent:
                marker.write_bytes(b"tauminus-move-v2\n" + b"e" * 32)
                marker.chmod(0o600)
            stdout, stderr = child.communicate(b"1" if consent else b"", timeout=10)
            assert child.returncode == 0, stderr
            assert unrelated.exists() and unrelated.read_bytes() == b"cafe", (action, consent, stdout, stderr)
            if action == b"probe-file":
                assert original.read_bytes() == b"original", "a probe followed by Skip preserves the target"
            else:
                assert not original.exists() and (root / "aside").read_bytes() == b"original"
        finally:
            if child.poll() is None:
                child.kill()
                child.wait()
            marker.unlink(missing_ok=True)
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
fn move_marker_cleanup_requires_receipts_and_a_verified_namespace() {
    use std::io::Write as _;
    use std::process::{Command, Stdio};
    let fixture = r#"import json, os, pathlib, subprocess, sys, tempfile
helper = sys.stdin.read().replace("\r\n", "\n")
magic = b"tauminus-move-v2\n"
with tempfile.TemporaryDirectory() as folder:
    root = pathlib.Path(folder)
    receipts = []
    def marker(tag, nonce, content, recorded=True, mode=0o600, legacy=False):
        prefix = ".tauminus-move-" if legacy else ".tauminus-move-v2-"
        path = root / (prefix + tag * 32)
        path.write_bytes(content)
        path.chmod(mode)
        if recorded:
            receipts.append([path.name, nonce])
        return path
    stale = [marker("1", "a"*32, magic+b"a"*32),
             marker("2", "b"*32, b""),
             marker("3", "c"*32, magic[:5]),
             marker("6", "d"*32, b"d"*32, legacy=True),
             marker("b", "cafe"*8, b"ca", legacy=True)]
    foreign = [marker("4", "a"*32, b"user data", recorded=False),
               marker("5", "c"*32, magic+b"c"*32, mode=0o644),
               marker("a", "f"*32, b"cafe", recorded=False, legacy=True),
               marker("9", "f"*32, magic+b"f"*32, recorded=False)]
    original = root / "target"
    original.write_bytes(b"original")
    link = root / (".tauminus-move-v2-" + "7"*32)
    link.symlink_to(original)
    foreign.append(link)
    receipts.append([link.name, "a"*32])
    # No request can clean a marker before the fresh namespace is proved.
    fingerprint = subprocess.run([sys.executable, "-c", helper, b"fingerprint-file".hex(), os.fsencode(original).hex()], capture_output=True, check=True).stdout
    proof = next(line.split()[2] for line in fingerprint.splitlines() if line.startswith(b"FINGERPRINT "))
    current = root / (".tauminus-move-v2-" + "0"*32)
    receipts.append([current.name, "e"*32])
    args = [b"move-file", os.fsencode(root / "aside"), b"target", os.fsencode(current.name), b"e"*32, proof, "\n".join(" ".join(pair) for pair in receipts).encode()]
    def start():
        child = subprocess.Popen([sys.executable, "-c", helper, *(arg.hex() for arg in args)], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        assert child.stdout.readline() == b"__TAUMINUS_MOVE_READY__\n"
        assert all(path.exists() for path in stale)
        return child
    first = start()
    current.write_bytes(magic + b"f"*32)  # wrong SFTP namespace proof
    current.chmod(0o600)
    stdout, stderr = first.communicate(b"1", timeout=10)
    assert b"CHANGED" in stdout, (stdout, stderr)
    assert all(path.exists() for path in stale)
    assert original.read_bytes() == b"original"
    current.unlink()
    second = start()
    current.write_bytes(magic+b"e"*32)
    current.chmod(0o600)
    stdout, stderr = second.communicate(b"1", timeout=10)
    assert b"\nOK\n" in stdout, (stdout, stderr)
    assert all(not path.exists() for path in stale)
    assert all(path.exists() or path.is_symlink() for path in foreign)
    assert current.exists(), "the request must never retire its own live marker"
    assert (root / "aside").read_bytes() == b"original"
    assert not original.exists()
    # The cleanup itself needs no directory listing, including after capture.
    scope = {}
    exec(helper.rsplit("\ntry:\n    result = run()", 1)[0], scope)
    fd = os.open(root, os.O_RDONLY | os.O_DIRECTORY)
    listing = os.listdir
    os.listdir = lambda *_: (_ for _ in ()).throw(AssertionError("unexpected directory scan"))
    try:
        scope["clear_abandoned_moves"](fd, receipts, os.fsencode(current.name))
    finally:
        os.listdir = listing
        os.close(fd)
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
const MARKER_CLEANUP_TIME: Duration = Duration::from_secs(2);
/// What the helper says while it reads a file.
const READING: &str = "reading\n";

/// Why a file move gave no confirmed success.
#[derive(Debug)]
pub(super) enum MoveError {
    /// No name was moved: the helper was not told to go on, or the system
    /// refused its rename.
    NotMoved(SftpError),
    /// Any other answer, or none: the move may have happened.
    Other(SftpError),
}

impl From<MoveError> for SftpError {
    fn from(error: MoveError) -> Self {
        match error {
            MoveError::NotMoved(error) | MoveError::Other(error) => error,
        }
    }
}

/// Marker removal cannot change a result already confirmed by the helper.
async fn file_operation_with_cleanup<T, E>(
    operation: impl Future<Output = Result<T, SftpError>>,
    cleanup: impl Future<Output = Result<(), E>>,
    marker: &str,
) -> Result<T, SftpError>
where
    E: std::fmt::Debug,
{
    let result = tokio::time::timeout(HELPER_TIME, operation)
        .await
        .map_err(|_| SftpError::Server("Timed out waiting for a file replacement".into()))??;
    match tokio::time::timeout(MARKER_CLEANUP_TIME, cleanup).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            tracing::warn!(%marker, ?error, "could not remove the exclusive move marker");
        }
        Err(error) => {
            tracing::warn!(%marker, ?error, "timed out removing the exclusive move marker");
        }
    }
    Ok(result)
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn a_confirmed_move_survives_a_stalled_marker_cleanup() {
    let started = tokio::time::Instant::now();
    let operation = async {
        tokio::time::sleep(Duration::from_secs(19)).await;
        Ok::<_, SftpError>(true)
    };
    let cleanup = std::future::pending::<Result<(), &'static str>>();
    let result = file_operation_with_cleanup(operation, cleanup, "marker").await;
    assert!(matches!(result, Ok(true)), "{result:?}");
    assert!(started.elapsed() > HELPER_TIME);
    assert!(started.elapsed() < Duration::from_secs(25));
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn an_unconfirmed_move_keeps_its_operation_deadline() {
    let operation = std::future::pending::<Result<bool, SftpError>>();
    let cleanup = async { panic!("unconfirmed operations retain their guarded cleanup") };
    let result = file_operation_with_cleanup::<_, &'static str>(operation, cleanup, "marker").await;
    let Err(SftpError::Server(why)) = result else {
        panic!("{result:?}");
    };
    assert!(why.contains("Timed out waiting for a file replacement"));
}

/// The name of `from`, which has to be in the same folder as `to`.
fn sibling_name<'a>(from: &'a str, to: &str) -> Result<&'a str, SftpError> {
    from.rsplit_once('/')
        .filter(|_| {
            from.starts_with('/')
                && tauminus_domain::remote_parent(from) == tauminus_domain::remote_parent(to)
        })
        .map(|(_, name)| name)
        .ok_or(SftpError::Changed)
}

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
        let checking_move = matches!(
            args[0],
            "move-file" | "probe-file" | "publish-file" | "restore-file" | "verify-original"
        );
        let reply = directory_reply(result, || self.transfer_transport_closed())?;
        match reply {
            "HAS_CONTENTS" => Err(SftpError::Server(
                "Completed child files are still present".into(),
            )),
            "EXISTS" => Err(SftpError::Exists(destination.into())),
            "CHANGED" => Err(SftpError::Changed),
            "ORIGINAL_CHANGED" => {
                let original = if args[0] == "publish-file" {
                    args.get(5)
                        .and_then(|condition| {
                            serde_json::from_str::<(String, String)>(condition).ok()
                        })
                        .map(|(name, _)| name)
                } else {
                    args.get(2).map(|name| (*name).to_owned())
                };
                let original = original
                    .and_then(|name| {
                        tauminus_domain::remote_parent(destination)
                            .map(|parent| tauminus_domain::remote_join(parent, &name))
                    })
                    .unwrap_or_else(|| destination.into());
                Err(SftpError::PublicationIncomplete(format!(
                    "The original recorded for {destination} could not be verified at {original}. Publication remains unconfirmed and its recovery journal was kept. Check both paths before retrying."
                )))
            }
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
            _ if args.first() == Some(&"clean-file-markers")
                && (reply == "CLEARED" || reply.starts_with("CLEARED ")) =>
            {
                Ok(reply.into())
            }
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
    pub(super) async fn move_exclusive(
        &self,
        from: &str,
        to: &str,
        markers: &SftpMoveMarkers,
    ) -> Result<(), SftpError> {
        if self.try_move_exclusive(from, to, markers).await? {
            Ok(())
        } else {
            Err(SftpError::Server(
                "The server cannot move the file exclusively at this destination".into(),
            ))
        }
    }

    pub(super) async fn try_move_exclusive(
        &self,
        from: &str,
        to: &str,
        markers: &SftpMoveMarkers,
    ) -> Result<bool, MoveError> {
        #[cfg(feature = "testing")]
        crate::testing::reached(crate::testing::Step::BeforeFileMoveCapability, to);
        if !self.has_directory_helper().await {
            return if self.transfer_transport_closed() {
                Err(MoveError::NotMoved(SftpError::Closed))
            } else {
                Ok(false)
            };
        }
        let source = sibling_name(from, to).map_err(MoveError::NotMoved)?;
        self.run_file_move("move-file", to, source, None, markers, None)
            .await
    }

    /// Capture only the inode and metadata fingerprinted while still named.
    pub(super) async fn move_approved(
        &self,
        from: &str,
        to: &str,
        proof: &str,
        markers: &SftpMoveMarkers,
    ) -> Result<(), MoveError> {
        let source = sibling_name(from, to).map_err(MoveError::NotMoved)?;
        #[cfg(feature = "testing")]
        crate::testing::reached(crate::testing::Step::BeforeApprovedMove, from);
        if self
            .run_file_move("move-file", to, source, Some(proof), markers, None)
            .await?
        {
            Ok(())
        } else {
            Err(MoveError::NotMoved(SftpError::Changed))
        }
    }

    pub(super) async fn publish_captured(
        &self,
        from: &str,
        to: &str,
        original: &str,
        proof: &str,
        markers: &SftpMoveMarkers,
    ) -> Result<(), SftpError> {
        let parent = tauminus_domain::remote_parent(to).ok_or(SftpError::Changed)?;
        if !from.starts_with('/')
            || tauminus_domain::remote_parent(from) != Some(parent)
            || tauminus_domain::remote_parent(original) != Some(parent)
        {
            return Err(SftpError::Changed);
        }
        let source = from.rsplit('/').next().ok_or(SftpError::Changed)?;
        let original = original.rsplit('/').next().ok_or(SftpError::Changed)?;
        let condition = serde_json::to_string(&(original, proof)).map_err(std::io::Error::other)?;
        if self
            .run_file_move("publish-file", to, source, Some(&condition), markers, None)
            .await?
        {
            Ok(())
        } else {
            Err(SftpError::Server(
                "The server cannot publish the checked original".into(),
            ))
        }
    }

    pub(super) async fn move_original(
        &self,
        from: &str,
        to: &str,
        proof: &str,
        markers: &SftpMoveMarkers,
    ) -> Result<(), SftpError> {
        if !from.starts_with('/')
            || tauminus_domain::remote_parent(from) != tauminus_domain::remote_parent(to)
        {
            return Err(SftpError::Changed);
        }
        let source = from.rsplit('/').next().ok_or(SftpError::Changed)?;
        if self
            .run_file_move("restore-file", to, source, Some(proof), markers, None)
            .await?
        {
            Ok(())
        } else {
            Err(SftpError::Server(
                "The server cannot restore the checked original".into(),
            ))
        }
    }

    /// Checks the original saved as `original` beside the public `target`.
    pub(super) async fn verify_original(
        &self,
        original: &str,
        target: &str,
        proof: &str,
        markers: &SftpMoveMarkers,
    ) -> Result<(), SftpError> {
        let source = sibling_name(original, target)?;
        if self
            .run_file_move(
                "verify-original",
                target,
                source,
                Some(proof),
                markers,
                None,
            )
            .await?
        {
            Ok(())
        } else {
            Err(SftpError::Server(
                "The server cannot verify the saved original".into(),
            ))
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

    pub(super) async fn can_replace_in(&self, parent: &str, markers: &SftpMoveMarkers) -> bool {
        if !self.has_directory_helper().await {
            return false;
        }
        let target = tauminus_domain::remote_join(parent, ".tauminus-probe");
        self.run_file_move("probe-file", &target, "", None, markers, None)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(
                    ?error,
                    "could not check whether the server can replace a file"
                );
                false
            })
    }

    /// Clears every marker that an earlier request recorded for the folder of
    /// `to` and left there. It ends before a Replace records or moves anything.
    pub(super) async fn clear_owned_move_markers(
        &self,
        to: &str,
        markers: &SftpMoveMarkers,
    ) -> Result<(), SftpError> {
        let parent = tauminus_domain::remote_parent(to).ok_or(SftpError::Changed)?;
        let mut abandoned = super::move_markers::Store::new(markers, parent)
            .abandoned()
            .await?;
        loop {
            let batch = abandoned.next_batch().await?;
            if batch.is_empty() {
                return Ok(());
            }
            self.run_file_move("clean-file-markers", to, "", None, markers, Some(&batch))
                .await?;
        }
    }

    /// The helper pins the parent before asking SFTP for its namespace proof.
    /// One command channel covers both the handshake and the exclusive move.
    async fn run_file_move(
        &self,
        action: &str,
        to: &str,
        source: &str,
        proof: Option<&str>,
        markers: &SftpMoveMarkers,
        abandoned: Option<&[super::move_markers::Receipt]>,
    ) -> Result<bool, MoveError> {
        use rand::RngExt;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tauminus_domain::{remote_join, remote_parent};

        let parent = remote_parent(to)
            .filter(|_| to.starts_with('/'))
            .ok_or(MoveError::NotMoved(SftpError::Changed))?;
        let marker_name = format!(".tauminus-move-v2-{:032x}", rand::rng().random::<u128>());
        let marker = remote_join(parent, &marker_name);
        let nonce = format!("{:032x}", rand::rng().random::<u128>());
        let store = super::move_markers::Store::new(markers, parent);
        let previous = abandoned
            .unwrap_or_default()
            .iter()
            .map(|receipt| receipt.request.join(" "))
            .collect::<Vec<_>>()
            .join("\n");
        let mut args = vec![action, to, source, &marker_name, &nonce];
        if proof.is_some() || abandoned.is_some() {
            args.push(proof.unwrap_or(""));
        }
        if abandoned.is_some() {
            args.push(&previous);
        }
        let started = AtomicBool::new(false);
        let operation = async {
            let mut stream = self.open_move_command(&args).await?;
            let (capture, guard) = self
                .read_move_reply(
                    &mut stream,
                    (parent, &marker_name, &nonce),
                    &store,
                    &started,
                )
                .await?;
            let result = self.move_answer(&args, &capture);
            #[cfg(feature = "testing")]
            if action == "move-file" && matches!(result.as_deref(), Ok("OK")) {
                crate::testing::reached(
                    crate::testing::Step::MovedFile,
                    &remote_join(parent, source),
                );
            }
            #[cfg(feature = "testing")]
            if matches!(result.as_deref(), Ok("OK")) {
                crate::testing::reached(crate::testing::Step::BeforeMarkerCleanup, to);
            }
            Ok((result, guard))
        };
        let removed = AtomicBool::new(false);
        let (result, guard) = file_operation_with_cleanup(
            operation,
            async {
                self.raw.remove(marker.as_str()).await.map(|_| {
                    removed.store(true, Ordering::Relaxed);
                })
            },
            &marker,
        )
        .await
        .map_err(|error| {
            if started.load(Ordering::Relaxed) {
                MoveError::Other(error)
            } else {
                MoveError::NotMoved(error)
            }
        })?;
        guard.disarm();
        if removed.load(Ordering::Relaxed) {
            guard.retire_move_receipt().await;
        }
        let reply = result?;
        if let Some(names) = reply.strip_prefix("CLEARED") {
            // These names were observed and removed through the fresh namespace.
            // Missing names deliberately keep their receipts for late OPENs.
            for receipt in abandoned.unwrap_or_default() {
                if names
                    .trim_start()
                    .split(',')
                    .any(|name| name == receipt.request[0])
                {
                    receipt.retire_observed().await;
                }
            }
            return Ok(true);
        }
        match reply.as_str() {
            "OK" => Ok(true),
            "UNSUPPORTED" => Ok(false),
            _ => Err(MoveError::Other(SftpError::Changed)),
        }
    }

    async fn open_move_command(
        &self,
        args: &[&str],
    ) -> Result<tauminus_app::ports::TerminalStream, SftpError> {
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
        connection
            .interactive_exec(command, permit)
            .await
            .map_err(|error| {
                if self.transfer_transport_closed() {
                    SftpError::Closed
                } else {
                    SftpError::Server(error)
                }
            })
    }

    /// The answer of a helper that was told to go on.
    fn move_answer(
        &self,
        args: &[&str],
        capture: &crate::connection::ExecCapture,
    ) -> Result<String, MoveError> {
        self.helper_reply(args, capture).map_err(|error| {
            // A capture checks the file again after its rename, and reports
            // what it finds then as `IO`. A move without a proof ends with the
            // rename, so any error it reports is from before.
            let captures = args.len() > 5;
            match directory_reply(capture, || false) {
                Ok("EXISTS" | "CHANGED" | "DENIED" | "DISK_FULL") if args[0] == "move-file" => {
                    MoveError::NotMoved(error)
                }
                Ok(reply) if args[0] == "move-file" && !captures && reply.starts_with("IO ") => {
                    MoveError::NotMoved(error)
                }
                _ => MoveError::Other(error),
            }
        })
    }

    /// Sets `started` before the helper can be told to go on. While it is
    /// unset, whatever fails here has moved no name.
    async fn read_move_reply(
        &self,
        stream: &mut tauminus_app::ports::TerminalStream,
        (parent, marker, nonce): (&str, &str, &str),
        store: &super::move_markers::Store,
        started: &std::sync::atomic::AtomicBool,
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
                        // Recorded once the helper asks for the marker, so a
                        // refused command leaves no receipt behind.
                        let owned = store.remember(marker, nonce).await?;
                        let path = tauminus_domain::remote_join(parent, marker);
                        guard = Some(self.write_move_marker(&path, nonce, owned).await?);
                        started.store(true, std::sync::atomic::Ordering::Relaxed);
                        stream
                            .input
                            .send(TerminalInput::Data(vec![b'1']))
                            .await
                            .map_err(|_| SftpError::Closed)?;
                    }
                }
                TerminalEvent::Exited { code, .. } => {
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
        owned: super::move_markers::Receipt,
    ) -> Result<super::transfer::OpenGuard, SftpError> {
        use russh_sftp::protocol::{FileAttributes, OpenFlags};

        #[cfg(feature = "testing")]
        crate::testing::reached(
            crate::testing::Step::BeforeMarkerOpen,
            marker.rsplit_once('/').map_or(".", |(parent, _)| parent),
        );
        let opened = self
            .raw
            .open(
                marker,
                OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE,
                FileAttributes {
                    permissions: Some(0o600),
                    ..FileAttributes::default()
                },
            )
            .await;
        #[cfg(feature = "testing")]
        crate::testing::reached(
            crate::testing::Step::AfterMarkerOpen,
            marker.rsplit_once('/').map_or(".", |(parent, _)| parent),
        );
        let file = match opened {
            Ok(file) => file,
            Err(error) => {
                // The server answered this OPEN, so it makes no file later. The
                // receipt goes only when the name is seen to be absent as well.
                if matches!(error, russh_sftp::client::error::Error::Status(_))
                    && self
                        .raw
                        .lstat(marker)
                        .await
                        .is_err_and(|missing| super::transfer::is_absent(&missing))
                {
                    owned.retire().await;
                }
                return Err(super::server_error(error));
            }
        };
        let guard = super::transfer::OpenGuard::new(self, Some(marker));
        guard.hold_move_receipt(owned);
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
        guard.clear_handle();
        Ok(guard)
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
