# SPDX-FileCopyrightText: 2026 Tauminus contributors
# SPDX-License-Identifier: GPL-3.0-or-later

import errno
import fcntl
import os
import subprocess
import sys
import tempfile

if sys.platform == 'darwin':
    # XNU F_SETLEASE with expected write count zero.
    set_lease = 106
elif sys.platform.startswith('linux') and hasattr(fcntl, 'F_SETLEASE'):
    set_lease = fcntl.F_SETLEASE
else:
    sys.exit(9)


def exclude_writers(original):
    try:
        fcntl.fcntl(original, set_lease, fcntl.F_RDLCK)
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
            with open(probe, "rb") as original:
                exclude_writers(original)
                # Remove uses the host utility to link a path without
                # following a symlink that replaced it during preparation.
                subprocess.run(["ln", "-P", probe, os.path.join(work, "linked")], check=True)
    except (OSError, subprocess.CalledProcessError):
        sys.exit(9)
    sys.exit(0)

held, base, staged, target = sys.argv[1:]
with open(held, "rb") as original, open(base, "rb") as snapshot:
    exclude_writers(original)
    while True:
        chunk = original.read(65536)
        if chunk != snapshot.read(65536):
            sys.exit(6)
        if not chunk:
            break
    try:
        os.link(staged, target)
    except FileExistsError:
        sys.exit(6)
