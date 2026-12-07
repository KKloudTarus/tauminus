# SPDX-FileCopyrightText: 2026 Tauminus contributors
# SPDX-License-Identifier: GPL-3.0-or-later

import errno
import fcntl
import os
import stat
import subprocess
import sys
import tempfile

if sys.platform == 'darwin':
    # XNU F_SETLEASE defaults to one expected open for a write lease.
    set_lease = 106
elif sys.platform.startswith('linux') and hasattr(fcntl, 'F_SETLEASE'):
    set_lease = fcntl.F_SETLEASE
else:
    sys.exit(9)


def acquire_exclusive(original):
    try:
        fcntl.fcntl(original, set_lease, fcntl.F_WRLCK)
    except OSError as error:
        sys.exit(8 if error.errno in (errno.EAGAIN, errno.EBUSY) else 9)

if len(sys.argv) == 2:
    target = sys.argv[1]
    # Exercise the same filesystem and inode used by Remove, before Add writes.
    try:
        with tempfile.TemporaryDirectory(dir=os.path.dirname(target)) as work:
            probe = os.path.join(work, "probe")
            if os.path.lexists(target):
                os.link(target, probe, follow_symlinks=False)
            else:
                with open(probe, "xb"):
                    pass
            with open(probe, "r+b") as original:
                acquire_exclusive(original)
                # Remove uses the host utility to link a path without
                # following a symlink that replaced it during preparation.
                subprocess.run(["ln", "-P", probe, os.path.join(work, "linked")], check=True)
    except (OSError, subprocess.CalledProcessError):
        sys.exit(9)
    sys.exit(0)

held, base, staged, target = sys.argv[1:]
with open(held, "r+b") as original, open(base, "rb") as snapshot:
    # Even a read-only descriptor can change mode. Require every other
    # descriptor to close before comparing permissions and publishing.
    acquire_exclusive(original)
    while True:
        chunk = original.read(65536)
        if chunk != snapshot.read(65536):
            sys.exit(6)
        if not chunk:
            break
    # Never publish permissions or ownership copied before a user's change.
    # Recheck after the byte comparison, on the captured inode and the actual
    # replacement, even when the edit left all file bytes untouched.
    current = os.fstat(original.fileno())
    replacement = os.stat(staged, follow_symlinks=False)
    if (stat.S_IMODE(current.st_mode), current.st_uid, current.st_gid) != (
        stat.S_IMODE(replacement.st_mode), replacement.st_uid, replacement.st_gid
    ):
        sys.exit(6)
    try:
        os.link(staged, target)
    except FileExistsError:
        sys.exit(6)
