# SPDX-FileCopyrightText: 2026 Tauminus contributors
# SPDX-License-Identifier: GPL-3.0-or-later

"""Observe the pinned Codex TUI's own /status through a disposable Linux PTY."""

import base64
import errno
import fcntl
import json
import os
from pathlib import Path
import pty
import re
import select
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time
import tomllib
import uuid


def configured_control(argv):
    overrides = [
        "-c", 'approval_policy="on-request"',
        "-c", 'sandbox_mode="read-only"',
        "-c", 'approvals_reviewer="user"',
    ]
    assert argv[-len(overrides):] == overrides, argv
    return argv[:-len(overrides)]


def thread_policy(argv, work, env, *, seed=False, resume=None):
    # Capture the installed session service's policy. A synthetic history
    # item makes a conversation resumable without starting a model turn.
    args = [word for word in argv if word != "--no-daemon"]
    with subprocess.Popen(
        [*args, "app-server", "--listen", "stdio://"],
        cwd=work, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL, text=True, bufsize=1,
    ) as server:
        deadline = threading.Timer(30, server.kill)
        deadline.start()

        def send(method, params, request_id=None):
            message = {"method": method, "params": params}
            if request_id is not None:
                message["id"] = request_id
            server.stdin.write(json.dumps(message) + "\n")
            server.stdin.flush()
            if request_id is not None:
                for line in server.stdout:
                    reply = json.loads(line)
                    if reply.get("id") == request_id:
                        assert "error" not in reply, reply
                        return reply["result"]
                raise AssertionError(f"{method} received no response")

        try:
            send("initialize", {"clientInfo": {"name": "tauminus-fixture", "version": "1"}}, 1)
            send("initialized", {})
            if resume is None:
                thread = send("thread/start", {"cwd": str(work)}, 2)
            else:
                thread = send("thread/resume", {"threadId": str(resume), "cwd": str(work)}, 2)
            identity = uuid.UUID(thread["thread"]["id"])
            if resume is not None:
                assert identity == resume
            if seed:
                note = {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "Synthetic local note"}],
                }
                send("thread/inject_items", {"threadId": str(identity), "items": [note]}, 3)
            policy = (
                thread["approvalPolicy"],
                thread["approvalsReviewer"],
                thread["sandbox"]["type"],
            )
            return identity, policy
        finally:
            server.terminate()
            try:
                server.wait(timeout=5)
            except subprocess.TimeoutExpired:
                server.kill()
                server.wait()
            deadline.cancel()


def observe(root, argv, file_policy, version, expected_thread, *, save_control=False):
    home, work = root / "home", root / "project"
    settings = home / ".codex" / "config.toml"
    settings.parent.mkdir(parents=True)
    work.mkdir()
    modern = version != "0.143.0"
    extra = 'sandbox_mode = "workspace-write"\napprovals_reviewer = "auto_review"\n' if modern else ""
    settings.write_text(
        f'approval_policy = "{file_policy}"\n{extra}'
        'model = "gpt-5.2-codex"\nmodel_provider = "fixture"\n'
        'check_for_update_on_startup = false\n'
        '[tui]\nstatus_line = ["session-id"]\n'
        f'[projects.{json.dumps(str(work))}]\ntrust_level = "trusted"\n'
        '[model_providers.fixture]\nname = "Offline fixture"\n'
        'base_url = "http://127.0.0.1:9/v1"\nwire_api = "responses"\n',
        encoding="utf-8",
    )
    env = {
        **os.environ,
        "HOME": str(home),
        "CODEX_HOME": str(settings.parent),
        "TERM": "xterm-256color",
        "LANG": "C.UTF-8",
        "SHELL": "/bin/sh",
    }
    installed = subprocess.check_output(
        [argv[0], "--version"], env=env, cwd=work, text=True, timeout=10
    )
    assert installed.strip() == f"codex-cli {version}", installed
    original_config = tomllib.loads(settings.read_text(encoding="utf-8"))
    saved_id = None
    if save_control:
        control = configured_control(argv)
        saved_id, initial = thread_policy(control, work, env, seed=True)
        _, stored = thread_policy(control, work, env, resume=saved_id)
        assert stored == initial == ("never", "auto_review", "workspaceWrite"), (initial, stored)
        # The Rust caller checks that its planner refuses this saved UUID.
        print(f"Saved conversation {saved_id}", flush=True)
    if expected_thread is not None:
        _, actual_thread = thread_policy(argv, work, env)
        assert actual_thread == expected_thread, (actual_thread, expected_thread)
    child, fd = pty.fork()
    if child == 0:
        try:
            fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", 65, 180, 0, 0))
            os.chdir(work)
            os.execve(argv[0], argv, env)
        finally:
            os._exit(127)

    captured = bytearray()

    def wait_for(pattern):
        deadline = time.monotonic() + 40
        start = len(captured)
        while time.monotonic() < deadline:
            if not select.select([fd], [], [], max(0, deadline - time.monotonic()))[0]:
                break
            try:
                chunk = os.read(fd, 65536)
            except OSError as error:
                if error.errno == errno.EIO:
                    break
                raise
            if not chunk:
                break
            # crossterm asks the terminal for its cursor position on startup.
            previous = len(captured)
            captured.extend(chunk)
            if b"\x1b[6n" in captured[max(0, previous - 3):]:
                os.write(fd, b"\x1b[1;1R")
            plain = re.sub(rb"\x1b\[[0-?]*[ -/]*[@-~]", b"", captured[start:])
            screen = plain.decode(errors="replace")
            if re.search(pattern, screen):
                return screen
        raise AssertionError(f"Codex did not display {pattern!r}: {captured[-1200:]!r}")

    try:
        session_pattern = r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}"
        startup = wait_for(session_pattern)
        started_session = uuid.UUID(re.search(session_pattern, startup)[0])
        assert started_session != saved_id, (started_session, saved_id)
        os.write(fd, b"/status")
        wait_for("show current session configuration")
        os.write(fd, b"\r")
        report = wait_for(r"Token usage:\s*0\s*total\s*\(0\s*input\s*\+\s*0\s*output\)")
        if "Permissions:" not in report:
            # Recent Codex shows an interactive status panel. Its "copy all"
            # action writes the complete status to the terminal through OSC 52.
            os.write(fd, b"c")
            copied = wait_for(r"\x1b\]52;c;[A-Za-z0-9+/=]+\x07")
            payload = re.search(r"\x1b\]52;c;([A-Za-z0-9+/=]+)\x07", copied)[1]
            report = base64.b64decode(payload, validate=True).decode("utf-8")
        permissions = re.search(r"Permissions:\s*(.*?)\s*(?:│|\r|\n|Agents\.md:)", report)
        session = re.search(r"Session:\s*([0-9a-f-]{36})", report)
        assert permissions is not None and session is not None, report
        assert uuid.UUID(session[1]) == started_session, report
        configured = tomllib.loads(settings.read_text(encoding="utf-8"))
        for field in ("approval_policy", "sandbox_mode", "approvals_reviewer"):
            assert configured.get(field) == original_config.get(field), field
        return permissions[1].strip(), started_session
    finally:
        try:
            os.killpg(child, signal.SIGKILL)
        except ProcessLookupError:
            pass
        os.waitpid(child, 0)
        os.close(fd)


def main():
    if sys.argv[1] == "--modern":
        version, *argv = sys.argv[2:]
        # Remove exactly the planner's three config overrides. Both trials use
        # the same launch mode and synthetic user policy in separate workspaces.
        control = configured_control(argv)
        configured = ("never", "auto_review", "workspaceWrite")
        supervised = ("on-request", "user", "readOnly")
        cases = [
            ("control", control, "never", "Custom (workspace, never)", configured),
            ("planned", argv, "never", "Read Only (Ask for approval)", supervised),
        ]
    else:
        version, argv = "0.143.0", sys.argv[1:]
        cases = legacy_cases(argv)
    observed_sessions = set()
    for label, args, file_policy, expected, expected_thread in cases:
        with tempfile.TemporaryDirectory(prefix="tauminus-codex-") as scratch:
            actual, session = observe(
                Path(scratch), args, file_policy, version, expected_thread,
                save_control=version != "0.143.0" and label == "planned",
            )
        # A terminal repaint can omit spaces already present in its cells.
        assert "".join(actual.split()) == "".join(expected.split()), (
            f"{label} session {session}: expected {expected!r}, saw {actual!r}"
        )
        print(f"Codex {version} {label}: session {session}, {expected}", flush=True)
        assert session not in observed_sessions, f"{label} reused session {session}"
        observed_sessions.add(session)


def legacy_cases(argv):
    # The control retains the planner's sandbox and environment.
    pos = argv.index("--ask-for-approval")
    control = argv[:pos] + argv[pos + 2:]
    return [
        ("control", control, "on-request", "Workspace (Ask for approval)", None),
        ("planned", argv, "on-request", "Custom (workspace, untrusted)", None),
        ("edited", argv, "never", "Custom (workspace, untrusted)", None),
    ]


if __name__ == "__main__":
    main()
