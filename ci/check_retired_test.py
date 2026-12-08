# SPDX-FileCopyrightText: 2026 Tauminus contributors
# SPDX-License-Identifier: GPL-3.0-or-later

import subprocess
import tempfile
import unittest
from pathlib import Path

from check_retired import findings


class DeletionMapTest(unittest.TestCase):
    def test_retired_paths_and_commands_in_the_working_tree(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            subprocess.run(["git", "init", "--quiet", str(root)], check=True)
            ipc = root / "apps/desktop/src/ipc"
            ipc.mkdir(parents=True)
            (ipc / "ai.ts").touch()
            bindings = ipc / "bindings.ts"
            bindings.write_text('export const command = "sftp_edit";\n', encoding="utf-8")
            self.assertCountEqual(findings(root), [
                "apps/desktop/src/ipc/ai.ts: retired path is present",
                "apps/desktop/src/ipc/bindings.ts:1: retired identifier sftp_edit",
            ])
            (ipc / "ai.ts").unlink()
            # Rewritten files, current commands and reader migrations can stay.
            bindings.write_text('export const command = "new_sftp_edit";\n', encoding="utf-8")
            app = root / "apps/desktop/src/app"
            app.mkdir()
            (app / "icons.tsx").touch()
            (app / "settings.ts").write_text('const previous = "ai.json";\n', encoding="utf-8")
            self.assertEqual(list(findings(root)), [])


if __name__ == "__main__":
    unittest.main()
