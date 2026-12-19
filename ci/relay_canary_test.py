# SPDX-FileCopyrightText: 2026 Tauminus contributors
# SPDX-License-Identifier: GPL-3.0-or-later

"""Negative controls for the release check. Run with python3 ci/relay_canary_test.py."""

from pathlib import Path
import tempfile
import unittest

from relay_canary import markers, verify


class RelayEvidence(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        (self.root / "state").mkdir()
        self.ready = "LISTENING 192.0.2.1:4321"
        (self.root / "stdout").write_text(self.ready + "\n", encoding="ascii")
        (self.root / "stderr").write_bytes(b"RELAYED\n")
        self.values = markers("test")

    def check(self, wire=(b"up", b"down")):
        verify(self.root, self.ready, self.values, wire)

    def test_each_marker_is_detected_on_either_leg_and_in_logs(self):
        self.check()
        for value in self.values:
            for wire in [(b"up" + value, b"down"), (b"up", value + b"down")]:
                with self.assertRaisesRegex(RuntimeError, "plaintext"):
                    self.check(wire)
            for name in ("stdout", "stderr"):
                log = self.root / name
                original = log.read_bytes()
                log.write_bytes(original + value)
                with self.assertRaisesRegex(RuntimeError, "plaintext"):
                    self.check()
                log.write_bytes(original)

    def test_missing_receipt_and_extra_output_fail(self):
        for log in (b"", b"RELAYED\nextra\n"):
            (self.root / "stderr").write_bytes(log)
            with self.assertRaisesRegex(RuntimeError, "log output"):
                self.check()

    def test_even_an_unrecognized_record_fails(self):
        (self.root / "state" / "spool").write_bytes(b"unknown")
        with self.assertRaisesRegex(RuntimeError, "storage"):
            self.check()


if __name__ == "__main__":
    unittest.main()
