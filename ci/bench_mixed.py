#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Tauminus contributors
# SPDX-License-Identifier: GPL-3.0-or-later
"""Run the Linux four-pane benchmark against one local agent and a paced loopback SFTP peer."""

import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import shlex
import shutil
import statistics
import subprocess
import tempfile
import time

from bench_session_load import process_sample, rss_kib, running, sshd_fixture, wait_for


def complete_window(times, start, end, max_gap):
    return (len(times) >= 2 and times[0] - start <= max_gap and end - times[-1] <= max_gap
            and all(0 < b - a <= max_gap for a, b in zip(times, times[1:])))


def check(report):
    scenario = report["scenario"]
    start, end = scenario["startedAt"], scenario["endedAt"]
    baseline_start, baseline_end = report["baseline"]
    failures = []
    panes = report["panes"]
    if len(panes) != 4 or len(set(panes)) != 4 or None in panes:
        failures.append("expected four distinct live PTYs")
    if not scenario["completed"] or end - start < 60_000:
        failures.append("three 60 s terminal floods did not finish")
    if not report.get("downloadVerified"):
        failures.append("the fixture download did not publish the source bytes")
    frames = scenario["droppedShare"]
    if not scenario["frames"] or frames is None or not 0 <= frames < .05:
        failures.append(f"dropped frame share {frames}, budget <0.05")
    p99 = scenario["latencyMs"]["p99"]
    if not scenario["latencyMs"]["n"] or p99 is None or not 0 <= p99 < 50:
        failures.append(f"input p99 {p99} ms, budget <50 ms")

    # [wall ms, agent PTY bytes, downloaded bytes, all three terminals showing flood output].
    overlap = [p for p in report["overlap"] if start <= p[0] <= end]
    if (not report["agent"] or report["transfer"] is None
            or not complete_window([p[0] for p in overlap], start, end, 6000)):
        failures.append("missing in-window agent or transfer observations")
    for field, name in ((1, "agent output"), (2, "download bytes")):
        # Require repeated joint progress while the three product terminals actually display y output.
        points = [p for p in overlap if p[3] == 1]
        advancing = [b[0] for a, b in zip(points, points[1:]) if b[field] > a[field]]
        if (not complete_window(advancing, start, end, 10_000)
                or any(b[field] < a[field] for a, b in zip(overlap, overlap[1:]))):
            failures.append(f"{name} did not advance throughout the concurrent flood")

    samples = report["samples"]
    idle = [p for p in samples if baseline_start <= p[0] <= baseline_end]
    busy = [p for p in samples if start <= p[0] <= end]
    if (baseline_end - baseline_start < 5000 or baseline_end > start
            or not complete_window([p[0] for p in idle], baseline_start, baseline_end, 2500)
            or not complete_window([p[0] for p in busy], start, end, 2500)
            or any(not math.isfinite(p[2]) or p[2] <= 0 or not p[3] for p in idle + busy)
            or len({p[3] for p in idle + busy}) != 1):
        failures.append("missing or discontinuous RSS observations of the same WebKit processes")
    else:
        base = statistics.median(p[2] for p in idle)
        delta = max(abs(p[2] - base) for p in busy) * 1024
        report["webviewRss"] = {"idleMedianKiB": base, "peakKiB": max(p[2] for p in busy),
                                "maxDeviationBytes": delta, "budgetBytes": 50_000_000}
        if delta > 50_000_000:
            failures.append(f"webview RSS deviation {delta} bytes, budget <=50000000")
    return failures


def configure_desktop(home, user, port, identity):
    # OpenSSH resolves its default config from the account's passwd home.
    # Install a saved host directly in this isolated product profile instead.
    config = home / "config/io.github.kkloudtarus.tauminus"
    config.mkdir(parents=True)
    host = {"id": "mixed-sftp", "label": "Mixed SFTP", "address": "127.0.0.1",
            "settings": {"user": user, "port": port, "methods": ["publicKey"],
                         "identitiesOnly": True, "identityFiles": [str(identity)]}}
    (config / "hosts.json").write_text(json.dumps({"version": 19, "hosts": [host]}))
    (config / "settings.json").write_text(json.dumps({"version": 1, "app": {"updates.auto": False}}))


def measure(binary, xtask, out, scratch, report):
    import pwd  # Linux fixture; the gate tests also run on Windows.

    user = pwd.getpwuid(os.getuid()).pw_name
    config, home = sshd_fixture(scratch, user)
    configure_desktop(home, user, int((scratch / "port").read_text()), scratch / "client")
    pv = shutil.which("pv")
    sftp = Path("/usr/lib/openssh/sftp-server")
    if not pv or not sftp.is_file():
        raise RuntimeError("mixed load needs pv and OpenSSH's sftp-server")
    # This server allows only read-only SFTP. Pace stdout so one bounded transfer
    # remains active throughout the 60 s flood, including on tmpfs.
    wrapper = scratch / "read-only-sftp"
    wrapper.write_text(f'#!/bin/sh\n{shlex.quote(str(sftp))} -R | exec {shlex.quote(pv)} -q -L 256k\n')
    wrapper.chmod(0o700)
    with config.open("a") as stream:
        stream.write("Subsystem sftp internal-sftp\n")
    source = home / "source"
    source.mkdir()
    received = home / "received"
    received.mkdir()
    payload = source / "payload.bin"
    with payload.open("wb") as stream:
        for i in range(32):
            stream.write(bytes([i]) * (1024 * 1024))
    agent = home / "mixed-agent"
    agent.write_text("#!/bin/sh\nset -eu\nfor i in $(seq 1 240); do\n"
                     " printf '\\033]7501;state=working:app=custom\\007mixed agent %s\\n' \"$i\"\n"
                     " sleep 1\ndone\n")
    agent.chmod(0o700)
    raw = out / "mixed-native.json"
    env = {**os.environ, "HOME": str(home), "USER": user, "SHELL": "/bin/bash",
           "PATH": os.pathsep.join([str(xtask.parent), os.environ["PATH"]]),
           "XDG_CONFIG_HOME": str(home / "config"), "XDG_DATA_HOME": str(home / "data"),
           "XDG_STATE_HOME": str(home / "state"), "XDG_CACHE_HOME": str(home / "cache"),
           "TAUMINUS_BENCH_OUT": str(raw)}
    for name in ("SSH_AUTH_SOCK", "BASH_ENV", "ENV", "TAUMINUS_SESSION_LOAD"):
        env.pop(name, None)
    with running(["/usr/sbin/sshd", "-D", "-e", "-o", f"ForceCommand={wrapper}", "-f", config],
                 out / "mixed-sshd.log") as server:
        wait_for(scratch / "sshd.pid", server, 10)
        if int((scratch / "sshd.pid").read_text()) != server.pid:
            raise RuntimeError("the loopback sshd did not own its fixture PID file")
        with running([binary], out / "mixed-app.log", env=env, cwd=home) as app:
            deadline = time.monotonic() + 360
            while not raw.exists():
                if app.poll() is not None or time.monotonic() >= deadline:
                    raise RuntimeError(f"mixed report missing, desktop exit {app.poll()}")
                try:
                    backend, web = process_sample(app.pid)
                except RuntimeError:
                    # WebKit has not started or has disappeared. Record the gap.
                    sample = [round(time.time() * 1000), 0, 0, ""]
                else:
                    ids = ",".join(f"{pid}/{start}" for pid, start in sorted(web))
                    sample = [round(time.time() * 1000), rss_kib(backend), rss_kib(web), ids]
                report["samples"].append(sample)
                time.sleep(1)
    native = json.loads(raw.read_text())
    if "error" in native:
        raise RuntimeError(native["error"])
    report.update(native)
    destination = received / payload.name
    def digest(path):
        with path.open("rb") as stream:
            return hashlib.sha256(stream.read()).hexdigest()
    report["downloadVerified"] = destination.is_file() and digest(payload) == digest(destination)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("xtask", type=Path)
    parser.add_argument("output", type=Path, help="a new directory for these measurements")
    args = parser.parse_args()
    out = args.output.resolve()
    out.mkdir(parents=True, exist_ok=False)
    report = {"samples": []}
    with tempfile.TemporaryDirectory(prefix="tauminus-mixed-") as temp:
        try:
            measure(args.binary.resolve(strict=True), args.xtask.resolve(strict=True), out, Path(temp), report)
            report["failed"] = check(report)
        except (OSError, ValueError, KeyError, TypeError, RuntimeError, subprocess.SubprocessError) as error:
            report["failed"] = [str(error)]
    (out / "mixed.json").write_text(json.dumps(report, indent=2, allow_nan=False) + "\n")
    print(json.dumps({k: v for k, v in report.items() if k not in ("samples", "overlap")}, indent=2))
    return int(bool(report["failed"]))


if __name__ == "__main__":
    raise SystemExit(main())
