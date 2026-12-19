# SPDX-FileCopyrightText: 2026 Tauminus contributors
# SPDX-License-Identifier: GPL-3.0-or-later

"""Exercise a release relay between two TLS endpoints on an isolated test network."""

import argparse
import hashlib
import ipaddress
import os
from pathlib import Path
import re
import secrets
import socket
import ssl
import subprocess
import tempfile
import time


def tls_context(server):
    # Share the public, test-only identities used by the runtime watch tests.
    root = Path(__file__).resolve().parents[1]
    fixture = root / "crates/tauminus-runtime/src/watch/tests/identities.rs"
    pem = dict(re.findall(r'const (\w+): &str = "([^"]+)";', fixture.read_text(encoding="utf-8")))
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER if server else ssl.PROTOCOL_TLS_CLIENT)
    context.minimum_version = ssl.TLSVersion.TLSv1_3
    context.verify_mode = ssl.CERT_REQUIRED
    context.load_verify_locations(cadata=pem["CA"])
    name = "HOST" if server else "PHONE"
    with tempfile.TemporaryDirectory() as tmp:
        pair = Path(tmp) / "identity.pem"
        pair.write_text(pem[name] + pem[name + "_KEY"], encoding="ascii")
        context.load_cert_chain(pair)
    return context


def markers(tag):
    return [f"tauminus-{name}-{tag}".encode() for name in ("vault", "terminal", "transcript")]


def device(address, tag):
    host, port = address.rsplit(":", 1)
    vault, terminal, transcript = markers(tag)
    context = tls_context(False)
    with socket.create_connection((host, int(port)), timeout=10) as conn:
        if conn.getsockname()[0] == conn.getpeername()[0]:
            raise RuntimeError("run the device on a separate machine or network namespace")
        with context.wrap_socket(conn, server_hostname="localhost") as channel:
            channel.sendall(vault)
            expected = terminal + transcript
            received = bytearray()
            while len(received) < len(expected):
                chunk = channel.recv(4096)
                if not chunk:
                    break
                received.extend(chunk)
            if received != expected:
                raise RuntimeError("device did not receive both host markers")
            channel.sendall(b"OK")
            channel.unwrap().close()
    print("Device received terminal output and agent transcript over TLS 1.3")


def host(conn, values):
    # Observe exactly the bytes crossing the relay/host boundary, before TLS
    # decodes them. Keep each direction contiguous across TCP fragmentation.
    incoming, outgoing = ssl.MemoryBIO(), ssl.MemoryBIO()
    channel = tls_context(True).wrap_bio(incoming, outgoing, server_side=True)
    upstream, downstream = bytearray(), bytearray()

    def flush():
        data = outgoing.read()
        downstream.extend(data)
        conn.sendall(data)

    def pump():
        flush()
        data = conn.recv(16384)
        if not data:
            raise EOFError("early TCP close")
        upstream.extend(data)
        if len(upstream) > 1024 * 1024:
            raise RuntimeError("unexpected canary traffic volume")
        incoming.write(data)

    def receive(size):
        plain = bytearray()
        while len(plain) < size:
            try:
                chunk = channel.read(size - len(plain))
                if not chunk:
                    raise EOFError("early TLS close")
                plain.extend(chunk)
            except ssl.SSLWantReadError:
                pump()
        return bytes(plain)

    vault, terminal, transcript = values
    if receive(len(vault)) != vault:
        raise RuntimeError("host did not receive vault marker")
    channel.write(terminal)
    channel.write(transcript)
    flush()
    if receive(2) != b"OK":
        raise RuntimeError("device did not confirm delivery")
    # Complete the TLS shutdown and capture the final records as well.
    while True:
        try:
            channel.unwrap()
            break
        except ssl.SSLWantReadError:
            pump()
    flush()
    return upstream, downstream


def wait_line(process, path, timeout=10):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if process.poll() is not None:
            raise RuntimeError("relay stopped unexpectedly")
        data = path.read_bytes()
        if data.endswith(b"\n"):
            return data.decode("ascii").strip()
        time.sleep(0.02)
    raise TimeoutError("no relay receipt")


def verify(evidence, ready, values, wire):
    if any((evidence / "state").iterdir()):
        raise RuntimeError("unexpected relay storage at rest")
    logs = [(evidence / name).read_bytes() for name in ("stdout", "stderr")]
    if any(value in data for data in (*wire, *logs) for value in values):
        raise RuntimeError("plaintext marker found in relay traffic or logs")
    if logs[0].splitlines() != [ready.encode()] or logs[1].splitlines() != [b"RELAYED"]:
        raise RuntimeError("unexpected production log output")


def audit(binary, bind, evidence):
    if bind.is_loopback or bind.is_unspecified or bind.is_multicast:
        raise ValueError("choose an isolated, non-loopback interface address")
    evidence.mkdir()
    state = evidence / "state"
    state.mkdir()
    stdout, stderr = evidence / "stdout", evidence / "stderr"
    tag = secrets.token_hex(16)
    values = markers(tag)
    print("Binary SHA-256", hashlib.sha256(binary.read_bytes()).hexdigest())
    with (
        socket.create_server(("127.0.0.1", 0)) as listener,
        stdout.open("wb") as out,
        stderr.open("wb") as err,
    ):
        listener.settimeout(120)
        upstream = f"127.0.0.1:{listener.getsockname()[1]}"
        env = dict.fromkeys(("HOME", "TMPDIR", "XDG_STATE_HOME", "XDG_DATA_HOME"), str(state))
        if "SystemRoot" in os.environ:
            env["SystemRoot"] = os.environ["SystemRoot"]
        with subprocess.Popen(
            [binary, f"{bind}:0", upstream], cwd=state, env=env,
            stdin=subprocess.DEVNULL, stdout=out, stderr=err,
        ) as relay:
            try:
                ready = wait_line(relay, stdout)
                address = ready.removeprefix("LISTENING ")
                if not address.startswith(f"{bind}:") or address == ready:
                    raise RuntimeError("wrong relay listener")
                print(f"On the second device run: python3 ci/relay_canary.py device {address} {tag}", flush=True)
                conn, _ = listener.accept()
                with conn:
                    conn.settimeout(10)
                    wire = host(conn, values)
                wait_line(relay, stderr)
                if any(state.iterdir()):
                    raise RuntimeError("unexpected relay storage while running")
            finally:
                relay.kill()
                relay.wait()
    verify(evidence, ready, values, wire)
    print(f"Observed {len(wire[0])} upstream and {len(wire[1])} downstream bytes")
    print("PASS: three markers delivered, zero plaintext matches, zero stored records, one RELAYED")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    modes = parser.add_subparsers(required=True)
    run = modes.add_parser("audit")
    run.add_argument("binary", type=Path)
    run.add_argument("bind", type=ipaddress.IPv4Address)
    run.add_argument("evidence", type=Path)
    phone = modes.add_parser("device")
    phone.add_argument("address")
    phone.add_argument("tag")
    args = parser.parse_args()
    if hasattr(args, "binary"):
        audit(args.binary.resolve(), args.bind, args.evidence.resolve())
    else:
        device(args.address, args.tag)
