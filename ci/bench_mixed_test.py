# SPDX-FileCopyrightText: 2026 Tauminus contributors
# SPDX-License-Identifier: GPL-3.0-or-later

import copy
import json
from pathlib import Path
import tempfile
import unittest

from bench_mixed import check, configure_desktop


class ScratchDesktopTest(unittest.TestCase):
    def test_saved_host_and_offline_startup_match_the_issued_endpoint(self):
        with tempfile.TemporaryDirectory() as temp:
            home = Path(temp) / "home"
            configure_desktop(home, "benchuser", 49173, Path(temp) / "client")
            config = home / "config/io.github.kkloudtarus.tauminus"
            host, = json.loads((config / "hosts.json").read_text())["hosts"]
            self.assertEqual((host["id"], host["address"]), ("mixed-sftp", "127.0.0.1"))
            self.assertEqual(host["settings"]["user"], "benchuser")
            self.assertEqual(host["settings"]["port"], 49173)
            self.assertEqual(host["settings"]["identityFiles"], [str(Path(temp) / "client")])
            self.assertIs(json.loads((config / "settings.json").read_text())["app"]["updates.auto"], False)


class MixedBudgetTest(unittest.TestCase):
    def setUp(self):
        self.panes = [1, 2, 3, 4]
        self.report = {
            "baseline": [0, 6000],
            "scenario": {"startedAt": 8000, "endedAt": 68000, "completed": True,
                         "frames": 3000, "droppedShare": .04999, "latencyMs": {"n": 210, "p99": 49.99}},
            "panes": self.panes, "agent": "fixture-key", "transfer": 9,
            "overlap": [[t, t + 1, t * 100, 1] for t in range(8000, 68001, 2000)],
            "samples": [[t, 1024, 2048, "wk/7"] for t in range(0, 68001, 1000)],
            "downloadVerified": True,
        }

    def test_observed_load_within_all_budgets(self):
        self.assertEqual(check(self.report), [])

    def test_faults_are_independent(self):
        changes = {
            "five percent": lambda r: r["scenario"].update(droppedShare=.05),
            "fifty ms": lambda r: r["scenario"]["latencyMs"].update(p99=50),
            "mid-flood RSS spike": lambda r: r["samples"][35].__setitem__(2, 2048 + 48829),
            "missing webview": lambda r: r["samples"][35].__setitem__(2, 0),
            "replacement webview": lambda r: r["samples"][35].__setitem__(3, "wk/8"),
            "RSS sampling gap": lambda r: r["samples"].__delitem__(slice(11, 21)),
            "static transfer": lambda r: [s.__setitem__(2, 100) for s in r["overlap"]],
            "silent agent": lambda r: [s.__setitem__(1, 100) for s in r["overlap"]],
            "flood never reached a pane": lambda r: [s.__setitem__(3, 0) for s in r["overlap"]],
            "missing pane": lambda r: r.update(panes=[1, 2, 3, 3]),
            "only outside interval": lambda r: r.update(overlap=[[7000, 1, 1, 1], [69000, 9, 9, 1]]),
            "corrupt download": lambda r: r.update(downloadVerified=False),
        }
        for name, change in changes.items():
            with self.subTest(name=name):
                report = copy.deepcopy(self.report)
                change(report)
                self.assertTrue(check(report))


if __name__ == "__main__":
    unittest.main()
