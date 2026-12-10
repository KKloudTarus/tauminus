# SPDX-FileCopyrightText: 2026 Tauminus contributors
# SPDX-License-Identifier: GPL-3.0-or-later

# Keep the established system locations available even when the agent's PATH is empty.
for git do
    if test -f "$git" && test -x "$git"; then
        printf '%s\n' "$git"
        exit 0
    fi
done

# PATH in this shell is fixed by the caller. The login account's PATH is only data.
# Resolve aliases before checking ownership and keep the physical path for launch.
uid=$(id -u) || exit 1
trusted_install() {
    test -f "$1" && test -x "$1" || return 1
    resolved=$(realpath "$1" 2>/dev/null && printf .) ||
        resolved=$(readlink -f "$1" 2>/dev/null && printf .) || return 1
    git=${resolved%??}
    case "$git" in *[[:cntrl:]]*) return 1;; /*) ;; *) return 1;; esac
    test -f "$git" && test -x "$git" || return 1
    p=$git
    while :; do
        # BSD and GNU stat both report octal permission bits with these formats.
        attrs=$(stat -c '%u:%a' "$p" 2>/dev/null) ||
            attrs=$(stat -f '%u:%Lp' "$p" 2>/dev/null) || return 1
        case "${attrs%%:*}" in 0|"$uid") ;; *) return 1;; esac
        mode=${attrs#*:}
        case "$mode" in ''|*[!0-7]*|*[2367]?|*[2367]) return 1;; esac
        if test -d "$p" && { test -e "$p/.git" || test -L "$p/.git"; }; then return 1; fi
        test "$p" = / && break
        p=${p%/*}
        p=${p:-/}
    done
    printf '%s\n' "$git"
}

rest=${TAUMINUS_OLDPATH-}:
while test -n "$rest"; do
    dir=${rest%%:*}
    rest=${rest#*:}
    case "$dir" in /*) trusted_install "${dir%/}/git" && exit 0;; esac
done
exit 1
