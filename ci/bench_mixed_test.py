# SPDX-FileCopyrightText: 2026 Tauminus contributors
# SPDX-License-Identifier: GPL-3.0-or-later

import copy
import json
from pathlib import Path
import tempfile
import unittest

from bench_mixed import (
    check,
    check_macos_network_log,
    check_windows_firewall_log,
    configure_desktop,
    parse_macos_ps,
    read_ready_file,
    select_windows_processes,
)


class ScratchDesktopTest(unittest.TestCase):
    def test_saved_host_matches_the_issued_endpoint(self):
        with tempfile.TemporaryDirectory() as temp:
            home = Path(temp) / "home"
            configure_desktop(home, "benchuser", 49173, Path(temp) / "client")
            config = home / "config/io.github.kkloudtarus.tauminus"
            host, = json.loads((config / "hosts.json").read_text())["hosts"]
            self.assertEqual((host["id"], host["address"]), ("mixed-sftp", "127.0.0.1"))
            self.assertEqual(host["settings"]["user"], "benchuser")
            self.assertEqual(host["settings"]["port"], 49173)
            self.assertEqual(host["settings"]["identityFiles"], [str(Path(temp) / "client")])


class MixedBudgetTest(unittest.TestCase):
    def setUp(self):
        self.panes = [1, 2, 3, 4]
        self.report = {
            "baseline": [0, 6000],
            "scenario": {"startedAt": 8000, "endedAt": 68000, "completed": True,
                         "frames": 3421, "droppedShare": 179 / 3600, "maxGapMs": 50,
                         "coverage": {"droppedFrames": 179, "frameTailMs": 0, "emptyRefreshSlots": 179,
                                      "firstInputAt": 8050, "lastInputAt": 67900,
                                      "maxInputGapMs": 310, "observedInputs": 210},
                         "latencyMs": {"n": 210, "p99": 49.99}},
            "panes": self.panes, "agent": "fixture-key", "transfer": 9,
            "overlap": [[t, t + 1, t * 100, 1, t, t, t, t, t, t] for t in range(8000, 68001, 2000)],
            "samples": [[t, 1024, 2048, "wk/7"] for t in range(0, 68001, 1000)],
            "downloadVerified": True,
        }

    def test_observed_load_within_all_budgets(self):
        self.assertEqual(check(self.report), [])

    def test_faster_callbacks_cannot_replace_earlier_empty_slots(self):
        s = self.report["scenario"]
        s.update(frames=3600, droppedShare=0, maxGapMs=20)
        s["coverage"].update(droppedFrames=0, emptyRefreshSlots=200)
        self.assertIn("no callback in 200/3600 complete 60 Hz intervals, budget <5%", check(self.report))

    def test_nine_ms_does_not_add_a_complete_refresh_deadline(self):
        s = self.report["scenario"]
        s.update(endedAt=68009, frames=3600, droppedShare=180 / 3780)
        s["coverage"].update(droppedFrames=180, emptyRefreshSlots=180)
        self.assertIn("stalls lost 180/3600 fixed 60 Hz frames, budget <5%", check(self.report))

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
            "one frame": lambda r: r["scenario"].update(frames=1, droppedShare=0),
            "tail hides a stall": lambda r: r["scenario"]["coverage"].update(frameTailMs=4000),
            "one probe": lambda r: r["scenario"]["latencyMs"].update(n=1),
            "late probes": lambda r: r["scenario"]["coverage"].update(firstInputAt=35000),
            "missing mid-run probes": lambda r: r["scenario"]["coverage"].update(maxInputGapMs=10000),
            "frozen second flood": lambda r: [s.__setitem__(5, 22) for s in r["overlap"]],
            "third flood parsed but never painted": lambda r: [s.__setitem__(9, 0) for s in r["overlap"]],
        }
        for name, change in changes.items():
            with self.subTest(name=name):
                report = copy.deepcopy(self.report)
                change(report)
                self.assertTrue(check(report))

    def test_alternating_agent_and_transfer_progress_is_not_a_shared_interval(self):
        for i, point in enumerate(self.report["overlap"]):
            point[1] = 10 + i // 2
            point[2] = 10 + (i + 1) // 2
        self.assertTrue(check(self.report))

    def test_six_isolated_joint_intervals_do_not_cover_a_minute(self):
        for i, point in enumerate(self.report["overlap"]):
            point[5] = i // 5
        self.assertTrue(check(self.report))
        self.assertEqual(self.report["jointWindow"]["longestMs"], 2000)
        self.assertEqual(self.report["jointWindow"]["totalMs"], 12000)

    def test_steady_slow_refreshes_count_the_missing_60_hz_slots(self):
        for gap, shown, lost in ((20, 3000, 600), (24, 2500, 1100)):
            with self.subTest(gap=gap):
                report = copy.deepcopy(self.report)
                report["scenario"].update(frames=shown, maxGapMs=gap, droppedShare=0)
                report["scenario"]["coverage"]["droppedFrames"] = 0
                self.assertTrue(check(report))
                self.assertEqual(report["frameBudget"]["elapsedMissing"], lost)
                self.assertAlmostEqual(report["frameBudget"]["droppedShare"], lost / 3600)

    def test_fast_callbacks_cannot_hide_stalls_against_the_fixed_60_hz_budget(self):
        scenario = self.report["scenario"]
        scenario.update(frames=4254, maxGapMs=1100, droppedShare=195 / (4254 + 195))
        scenario["coverage"]["droppedFrames"] = 195
        self.assertTrue(check(self.report))
        self.assertAlmostEqual(self.report["frameBudget"]["stalledShareAt60Hz"], 195 / 3600)

    def test_terminal_refresh_deadline_and_exact_five_percent_budget(self):
        for tail, lost, invalid in ((249.999, 14, False), (250, 14, True),
                                    (249.999, 179, False), (250, 180, True)):
            with self.subTest(tail=tail, lost=lost):
                report = copy.deepcopy(self.report)
                scenario = report["scenario"]
                scenario.update(frames=3600, maxGapMs=250, droppedShare=lost / (3600 + lost))
                scenario["coverage"].update(frameTailMs=tail, droppedFrames=lost)
                self.assertEqual(bool(check(report)), invalid)


class ReadyFileTest(unittest.TestCase):
    def test_accepts_the_started_servers_port(self):
        with tempfile.TemporaryDirectory() as temp:
            ready = Path(temp) / "ready"
            for port in (1, 49173, 65535):
                with self.subTest(port=port):
                    ready.write_text(json.dumps({"port": port, "pid": 42}))
                    self.assertEqual(read_ready_file(ready, 42), port)

    def test_rejects_invalid_ready_records(self):
        with tempfile.TemporaryDirectory() as temp:
            ready = Path(temp) / "ready"
            for port, pid in ((True, 1), (0, 1), (65536, 1), ("22", 1), (22, True),
                              (22, 1.0), (22, 2)):
                with self.subTest(port=port, pid=pid):
                    ready.write_text(json.dumps({"port": port, "pid": pid}))
                    with self.assertRaises(ValueError):
                        read_ready_file(ready, 1)
            for invalid in ("{", "[]", "{}"):
                with self.subTest(invalid=invalid):
                    ready.write_text(invalid)
                    with self.assertRaises(ValueError):
                        read_ready_file(ready, 1)


class MacosProcessTest(unittest.TestCase):
    start = "Tue Dec  8 12:00:00 2026"
    desktop = f"  10  1 {start} 512 /tmp/tauminus-desktop /tmp/tauminus-desktop"
    network = f"  11  1 {start} 768 /XPC/com.apple.WebKit.Networking /XPC/com.apple.WebKit.Networking"
    content = f"  12  1 {start} 1024 WebContent /XPC/com.apple.WebKit.WebContent"
    unrelated = f"  13 10 {start} 2048 /bin/bash /bin/bash"

    def test_selects_webkit_xpc_processes_and_ignores_shells(self):
        backend, webview = parse_macos_ps(
            10, "\n".join((self.desktop, self.network, self.content, self.unrelated, "bad row"))
        )
        self.assertEqual(backend, {(10, self.start): (0, 512, "/tmp/tauminus-desktop")})
        self.assertEqual(webview, {
            (11, self.start): (0, 768, "/XPC/com.apple.WebKit.Networking"),
            (12, self.start): (0, 1024, "WebContent"),
        })

    def test_requires_the_desktop(self):
        with self.assertRaisesRegex(RuntimeError, "desktop"):
            parse_macos_ps(10, self.content)

    def test_requires_web_content(self):
        with self.assertRaisesRegex(RuntimeError, "WebContent"):
            parse_macos_ps(10, "\n".join((self.desktop, self.network)))

    def test_isolates_root_pid_when_owners_separates_safari_webkit(self):
        safari = f"  20  1 {self.start} 4096 /Applications/Safari.app/Contents/MacOS/Safari /Applications/Safari.app/Contents/MacOS/Safari"
        safari_net = f"  21  1 {self.start} 512 /XPC/com.apple.WebKit.Networking /XPC/com.apple.WebKit.Networking"
        safari_web = f"  22  1 {self.start} 2048 WebContent /XPC/com.apple.WebKit.WebContent"
        owners = {11: 10, 12: 10, 21: 20, 22: 20}
        backend, webview = parse_macos_ps(
            10,
            "\n".join((self.desktop, self.network, self.content, safari, safari_net, safari_web)),
            pre_existing=frozenset({(21, self.start), (22, self.start)}),
            owners=owners,
        )
        self.assertEqual(backend, {(10, self.start): (0, 512, "/tmp/tauminus-desktop")})
        self.assertEqual(webview, {
            (11, self.start): (0, 768, "/XPC/com.apple.WebKit.Networking"),
            (12, self.start): (0, 1024, "WebContent"),
        })

    def test_rejects_pre_existing_without_owners(self):
        with self.assertRaisesRegex(RuntimeError, "ambiguous"):
            parse_macos_ps(
                10,
                "\n".join((self.desktop, self.network, self.content)),
                pre_existing=frozenset({(12, self.start)}),
            )

    def test_rejects_safari_or_foreign_desktop_without_owners(self):
        safari = f"  20  1 {self.start} 4096 /Applications/Safari.app/Contents/MacOS/Safari /Applications/Safari.app/Contents/MacOS/Safari"
        foreign_desktop = f"  20  1 {self.start} 512 /tmp/tauminus-desktop /tmp/tauminus-desktop"
        for extra in (safari, foreign_desktop):
            with self.subTest(extra=extra):
                with self.assertRaisesRegex(RuntimeError, "ambiguous"):
                    parse_macos_ps(10, "\n".join((self.desktop, self.network, self.content, extra)))

    def test_ignores_macos_safari_background_daemons_without_owners(self):
        sync_agent = (
            f"  20  1 {self.start} 512 "
            "/System/Library/CoreServices/SafariSupport.bundle/Contents/MacOS/SafariBookmarksSyncAgent "
            "/System/Library/CoreServices/SafariSupport.bundle/Contents/MacOS/SafariBookmarksSyncAgent"
        )
        safe_browsing = (
            f"  21  1 {self.start} 512 "
            "/System/Library/PrivateFrameworks/SafariSafeBrowsing.framework/Versions/A/com.apple.Safari.SafeBrowsing.Service "
            "/System/Library/PrivateFrameworks/SafariSafeBrowsing.framework/Versions/A/com.apple.Safari.SafeBrowsing.Service"
        )
        backend, webview = parse_macos_ps(
            10,
            "\n".join((self.desktop, self.network, self.content, sync_agent, safe_browsing)),
        )
        self.assertEqual(backend, {(10, self.start): (0, 512, "/tmp/tauminus-desktop")})
        self.assertEqual(webview, {
            (11, self.start): (0, 768, "/XPC/com.apple.WebKit.Networking"),
            (12, self.start): (0, 1024, "WebContent"),
        })

        safari = (
            f"  22  1 {self.start} 4096 "
            "/Applications/Safari.app/Contents/MacOS/Safari "
            "/Applications/Safari.app/Contents/MacOS/Safari"
        )
        safari_tp = (
            f"  23  1 {self.start} 4096 "
            "/Applications/Safari Technology Preview.app/Contents/MacOS/Safari Technology Preview "
            "/Applications/Safari Technology Preview.app/Contents/MacOS/Safari Technology Preview"
        )
        for foreign in (safari, safari_tp):
            with self.subTest(foreign=foreign):
                with self.assertRaisesRegex(RuntimeError, "ambiguous"):
                    parse_macos_ps(
                        10,
                        "\n".join((self.desktop, self.network, self.content, sync_agent, safe_browsing, foreign)),
                    )

    def test_rejects_duplicate_webkit_roles_without_owners(self):
        extra_content = f"  14  1 {self.start} 1024 WebContent /XPC/com.apple.WebKit.WebContent"
        extra_network = f"  15  1 {self.start} 768 /XPC/com.apple.WebKit.Networking /XPC/com.apple.WebKit.Networking"
        for extra in (extra_content, extra_network):
            with self.subTest(extra=extra):
                with self.assertRaisesRegex(RuntimeError, "ambiguous"):
                    parse_macos_ps(10, "\n".join((self.desktop, self.network, self.content, extra)))


class WindowsProcessTest(unittest.TestCase):
    desktop = (10, 10, "tauminus-desktop.exe", 100, 512)
    shell = (11, 10, "cmd.exe", 110, 768)
    webview = (12, 11, "MSEdgeWebView2.EXE", 120, 1024)
    unrelated = (13, 1, "msedgewebview2.exe", 130, 2048)

    def test_selects_webview_descendants_and_ignores_other_processes(self):
        backend, webview = select_windows_processes(
            10, iter((self.webview, self.unrelated, self.shell, self.desktop))
        )
        self.assertEqual(backend, {(10, 100): (0, 512, "tauminus-desktop.exe")})
        self.assertEqual(webview, {(12, 120): (0, 1024, "MSEdgeWebView2.EXE")})

    def test_requires_the_desktop(self):
        with self.assertRaisesRegex(RuntimeError, "desktop"):
            select_windows_processes(10, (self.shell, self.webview))

    def test_requires_a_webview_descendant(self):
        with self.assertRaisesRegex(RuntimeError, "WebView2"):
            select_windows_processes(10, (self.desktop, self.shell, self.unrelated))

    def test_rejects_unreadable_owned_webview_renderer_even_with_readable_parent(self):
        unreadable_renderer = (14, 12, "msedgewebview2.exe", None, None)
        with self.assertRaisesRegex(RuntimeError, "cannot read owned WebView2 process 14 memory"):
            select_windows_processes(10, (self.desktop, self.shell, self.webview, unreadable_renderer))

    def test_rejects_unreadable_root(self):
        unreadable_root = (10, 1, "tauminus-desktop.exe", None, None)
        with self.assertRaisesRegex(RuntimeError, "desktop process memory"):
            select_windows_processes(10, (unreadable_root, self.shell, self.webview))

    def test_ignores_unreadable_unrelated_webview(self):
        unreadable_unrelated = (15, 1, "msedgewebview2.exe", None, None)
        backend, webview = select_windows_processes(
            10, (self.desktop, self.shell, self.webview, unreadable_unrelated)
        )
        self.assertEqual(backend, {(10, 100): (0, 512, "tauminus-desktop.exe")})
        self.assertEqual(webview, {(12, 120): (0, 1024, "MSEdgeWebView2.EXE")})


class NetworkAuditTest(unittest.TestCase):
    def test_macos_network_log_accepts_loopback_app_and_external_runner(self):
        log = "\n".join((
            "12:00:00.100 (lo0, proc tauminus-desktop:100, svc BE, out) IP 127.0.0.1.50000 > 127.0.0.1.2222: Flags [S]",
            "12:00:00.200 (lo0, proc com.apple.WebKi:101, svc BE, in) IP6 ::1.50001 > ::1.8080: Flags [S]",
            "12:00:00.300 (en0, proc Runner.Worker:200, svc BE, out) IP 10.0.0.2.50002 > 140.82.114.4.443: Flags [P.]",
        ))
        check_macos_network_log(log)

    def test_macos_network_log_rejects_empty_or_missing_metadata(self):
        for log in ("", "12:00:00.100 IP 127.0.0.1.50000 > 127.0.0.1.2222: Flags [S]"):
            with self.subTest(log=log):
                with self.assertRaisesRegex(RuntimeError, "pktap"):
                    check_macos_network_log(log)

    def test_macos_network_log_rejects_non_loopback_packets_for_audited_procs(self):
        for proc in ("tauminus-deskto", "com.apple.WebKi", "paced_sftp"):
            with self.subTest(proc=proc):
                log = f"12:00:00.100 (en0, proc {proc}:100, svc BE, out) IP 10.0.0.2.50000 > 93.184.216.34.443: Flags [S]"
                with self.assertRaisesRegex(RuntimeError, "non-loopback"):
                    check_macos_network_log(log)
        with self.assertRaisesRegex(RuntimeError, "non-loopback"):
            check_macos_network_log(
                "12:00:00.100 (lo0, proc tauminus-deskto:100) IP 127.0.0.1.50000 > 1.1.1.1.443: Flags [S]"
            )

    def test_windows_firewall_log_accepts_loopback_and_blocked_measured_pids(self):
        log = "\n".join((
            "#Version: 1.5",
            "#Software: Microsoft Windows Firewall",
            "#Fields: date time action protocol src-ip dst-ip src-port dst-port size tcpflags tcpsyn tcpack tcpwin icmptype icmpcode info path pid",
            "2026-12-08 12:00:00 DROP TCP 198.51.100.2 10.0.0.2 12345 445 52 S 0 0 8192 - - - RECEIVE 4",
            "2026-12-08 12:00:01 ALLOW TCP 10.0.0.2 168.63.129.16 50000 443 52 S 0 0 8192 - - - SEND 4076",
            "2026-12-08 12:00:02 ALLOW TCP 127.0.0.1 127.0.0.1 50001 2222 52 S 0 0 8192 - - - SEND 7720",
            "2026-12-08 12:00:03 ALLOW TCP ::1 ::1 50002 2222 52 S 0 0 8192 - - - SEND 7720",
            "2026-12-08 12:00:04 DROP TCP 10.0.0.2 93.184.216.34 50003 443 52 S 0 0 8192 - - - SEND 7720",
        ))
        check_windows_firewall_log(log, measured_pids={7720})

    def test_windows_firewall_log_rejects_missing_header_and_allowed_non_loopback_for_measured_pids(self):
        with self.assertRaisesRegex(RuntimeError, "header"):
            check_windows_firewall_log(
                "2026-12-08 12:00:00 ALLOW TCP 127.0.0.1 127.0.0.1 1 2 0 - - - - - - - SEND 7720",
                measured_pids={7720},
            )
        for pid in (7720, 100):
            with self.subTest(pid=pid):
                log = "\n".join((
                    "#Software: Microsoft Windows Firewall",
                    f"2026-12-08 12:00:00 ALLOW TCP 10.0.0.2 150.171.22.17 50000 443 52 S 0 0 8192 - - - SEND {pid}",
                ))
                with self.assertRaisesRegex(RuntimeError, "allowed outbound non-loopback"):
                    check_windows_firewall_log(log, measured_pids={7720, 100})


if __name__ == "__main__":
    unittest.main()
