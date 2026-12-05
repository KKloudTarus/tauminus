#!/bin/sh
# SPDX-FileCopyrightText: 2026 Tauminus contributors
# SPDX-License-Identifier: GPL-3.0-or-later

# Run the same host-side pager on the applets supplied by BusyBox.
set -eu
src=$(cd "$(dirname "$0")/../apps/desktop/src/app" && pwd)
box=$(command -v busybox)
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
mkdir "$scratch/bin" "$scratch/project" "$scratch/home"
for applet in sh realpath uname base64 sha256sum dd od awk tr less cat mktemp rm rmdir; do
    ln -s "$box" "$scratch/bin/$applet"
done
case "$(uname -m)" in
    x86_64) arch=x86_64 ;;
    aarch64) arch=aarch64 ;;
    *) echo 'Unsupported test architecture' >&2; exit 1 ;;
esac
asset="$src/pager-native/linux-$arch.bin"
digest=$(sha256sum < "$asset")
digest=${digest%% *}
cp "$asset" "$scratch/home/.tauminus-pager-$digest"
chmod 700 "$scratch/home/.tauminus-pager-$digest"
dd if=/dev/zero of="$scratch/project/data" bs=65536 count=1 2>/dev/null
printf 'end of fixture' >> "$scratch/project/data"
ln -s data "$scratch/project/alias"
root=$(printf %s "$scratch/project" | base64)
page() {
    file=$(printf %s "$1" | base64)
    PATH="$scratch/bin" HOME="$scratch/home" "$box" sh "$src/file-pager.sh" "$root" "$file" "$digest"
}
page alias > "$scratch/output"
cmp "$scratch/project/data" "$scratch/output"
printf '# test fixture\nAGE-SECRET-KEY-FIXTURE\n' > "$scratch/project/header"
if page header > "$scratch/output"; then exit 1; fi
test ! -s "$scratch/output"
ln -s "$scratch/output" "$scratch/project/outside"
if page outside > "$scratch/output"; then exit 1; fi
test ! -s "$scratch/output"
