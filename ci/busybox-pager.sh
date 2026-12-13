#!/bin/sh
# SPDX-FileCopyrightText: 2026 Tauminus contributors
# SPDX-License-Identifier: GPL-3.0-or-later

# Run the same host-side pager on the applets supplied by BusyBox.
set -eu
src=$(cd "$(dirname "$0")/../apps/desktop/src/app" && pwd)
# BusyBox's own shell (as in the chroot of busybox-pager-symlink.sh) answers
# `command -v busybox` with the bare applet name, so the path can be given.
box=${TAUMINUS_BUSYBOX:-$(command -v busybox)}
case "$box" in /*) ;; *) echo 'Set TAUMINUS_BUSYBOX to the path of busybox' >&2; exit 1 ;; esac
scratch=$(mktemp -d)
home="$scratch/home"
if [ "${1:-}" = --noexec-home ]; then home=$(mktemp -d /var/tmp/tauminus-test.XXXXXXXX); fi
trap 'rm -rf "$home" "$scratch"' EXIT
mkdir -p "$scratch/bin" "$scratch/project" "$home"
# No base64: the pager decodes its words in awk, and some BusyBox builds
# (Ubuntu 22.04's 1.30) have no base64 applet. This script encodes them
# with od and awk for the same reason: it also runs in a BusyBox chroot.
for applet in sh realpath uname sha256sum dd od awk tr less cat mktemp rm rmdir stat id mkdir head chmod ln gzip; do
    ln -s "$box" "$scratch/bin/$applet"
done
case "$(uname -m)" in
    x86_64|aarch64|riscv64|ppc64le|s390x|loongarch64) arch=$(uname -m) ;;
    i[3-6]86) arch=x86 ;;
    armv7l|armv8l) arch=armv7 ;;
    armv6l) arch=armhf ;;
    *) echo 'Unsupported test architecture' >&2; exit 1 ;;
esac
asset="$src/pager-native/linux-$arch.bin"
digest=$(sha256sum < "$asset")
digest=${digest%% *}
cat "$src/pager-location.sh" "$src/../../src-tauri/src/inspector/pager-install.sh" > "$scratch/install.sh"
size=$(wc -c < "$asset")
install_reader() {
    PATH="$scratch/bin" HOME="$home" "$box" sh "$scratch/install.sh" "$digest" "$size" < "$asset"
}
if [ "${1:-}" = --noexec-home ]; then
    cached="/tmp/.tauminus-pager-$(id -u)/.tauminus-pager-$digest"
    # This variant runs on fresh private mounts and removes only its own cache.
    test ! -e "$cached" && test ! -L "$cached" || exit 1
    install_reader
    cmp "$asset" "$cached"
    test ! -e "$home/.tauminus-pager-$digest"
    # Also prepare with a valid reader cached before the home became noexec.
    cp "$asset" "$home/.tauminus-pager-$digest"
    chmod 700 "$home/.tauminus-pager-$digest"
    rm "$cached"
    install_reader
    cmp "$asset" "$cached"
else
    install_reader
    cmp "$asset" "$home/.tauminus-pager-$digest"
fi
mkdir -p "$scratch/shared/child"
chmod 0777 "$scratch/shared"
PATH="$scratch/bin" "$box" sh -ec '
    . "$1"
    if reader_dir "$2" >/dev/null; then exit 1; fi
    chmod 1777 "$3"
    reader_dir "$2" >/dev/null
' sh "$src/pager-location.sh" "$scratch/shared/child" "$scratch/shared"
dd if=/dev/zero of="$scratch/project/data" bs=65536 count=1 2>/dev/null
printf 'end of fixture' >> "$scratch/project/data"
ln -s data "$scratch/project/alias"
encode() {
    od -A n -t u1 -v | awk '
        BEGIN { a = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/" }
        { for (i = 1; i <= NF; i++) b[n++] = $i }
        END {
            for (i = 0; i < n; i += 3) {
                x = b[i] * 65536 + b[i + 1] * 256 + b[i + 2]
                c = i + 1 < n ? substr(a, int(x / 64) % 64 + 1, 1) : "="
                d = i + 2 < n ? substr(a, x % 64 + 1, 1) : "="
                printf "%s%s%s%s", substr(a, int(x / 262144) + 1, 1), substr(a, int(x / 4096) % 64 + 1, 1), c, d
            }
        }'
}
root=$(printf %s "$scratch/project" | encode)
# The command the app types (file-pager.ts): the program as gzip in base64,
# decoded by the awk program file-pager.sh keeps, then the pager's words.
while IFS= read -r line; do
    case "$line" in "b64='"*) decoder=${line#"b64='"}; decoder=${decoder%"'"} ;; esac
done < "$src/file-pager.sh"
program=$(cat "$src/pager-location.sh" "$src/file-pager.sh" | gzip -c | encode)
page() {
    file=$(printf %s "$1" | encode)
    PATH="$scratch/bin" HOME="$home" "$box" sh -c '
        printf %s "$1" | awk "$2" | sh -c '\''printf %b "$(cat)"'\'' | gzip -dc | sh -s -- "$3" "$4" "$5"
    ' sh "$program" "$decoder" "$root" "$file" "$digest"
}
page alias > "$scratch/output"
cmp "$scratch/project/data" "$scratch/output"
printf '# test fixture\nAGE-SECRET-KEY-FIXTURE\n' > "$scratch/project/header"
if page header > "$scratch/output"; then exit 1; fi
test ! -s "$scratch/output"
ln -s "$scratch/output" "$scratch/project/outside"
if page outside > "$scratch/output"; then exit 1; fi
test ! -s "$scratch/output"
