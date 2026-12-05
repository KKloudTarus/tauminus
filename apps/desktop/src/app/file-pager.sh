#!/bin/sh
# SPDX-FileCopyrightText: 2026 Tauminus contributors
# SPDX-License-Identifier: GPL-3.0-or-later

set -eu
fail() { printf '%s\n' "$1" >&2; exit 1; }
private() { fail 'Private key contents are never shown.'; }
check_name() {
    lower=$(printf '%s' "${1##*/}" | LC_ALL=C tr A-Z a-z)
    case "$lower" in
        id_rsa|id_dsa|id_ecdsa|id_ecdsa_sk|id_ed25519|id_ed25519_sk|identity|*.key|*.ppk|*.p12|*.pfx) private ;;
    esac
}

# A sentinel preserves trailing newlines during command substitution.
root=$(printf '%s' "$1" | base64 -d && printf .); root=${root%.}
path=$(printf '%s' "$2" | base64 -d && printf .); path=${path%.}
case "$root" in /*) ;; *) fail 'Invalid project root' ;; esac
case "/$path/" in *//*|*/./*|*/../*) fail 'Invalid project path' ;; esac
check_name "$path"
cd -P "$root"
# Skip special files in ordinary use; verify the actual descriptor again after open.
[ -f "./$path" ] || fail 'Not a regular file'
exec 3<"./$path"
[ -f /dev/fd/3 ] || fail 'Not a regular file'

# Get the kernel's name for the open file. A realpath of the input would
# describe a separate lookup. macOS provides F_GETPATH on the open descriptor.
if [ -d /proc/self/fd ]; then
    location=$(readlink /proc/self/fd/3 && printf .)
    location=${location%??}
elif [ "$(uname -s)" = Darwin ]; then
    location=$(/usr/bin/perl -e 'open(my $f,"<&=3") or die; my $p="\0"x1024; fcntl($f,50,$p) or die; $p =~ s/\0.*//s; print $p,"."' )
    location=${location%.}
else
    fail 'Cannot verify the open file on this host'
fi
physical=$(pwd -P && printf .); physical=${physical%??}
case "$location" in *" (deleted)") fail 'File was removed' ;; "${physical%/}/"*) ;; *) fail 'File is outside the project' ;; esac
check_name "$location"

# dd reads one bounded block from descriptor 3. Encode it as octal so the
# shell can replay the same bytes, including NULs, when the header is allowed.
prefix=$({ if dd bs=512 count=1 <&3 2>/dev/null; then printf S; else printf F; fi; } | od -A n -t u1 -v)
escaped=$(printf '%s\n' "$prefix" | LC_ALL=C awk '
    { for (i=1; i<=NF; i++) b[++n]=$i }
    END {
        # The last byte is the read status (ASCII S or F), outside the file data.
        if (!n || b[n--]!=83) exit 1
        for (i=1; i<=n; i++) out=out sprintf("\\0%03o", b[i])
        le=b[1]==255 && b[2]==254; be=b[1]==254 && b[2]==255
        i=(le || be) ? 3 : (b[1]==239 && b[2]==187 && b[3]==191 ? 4 : 1)
        while (i<=n) {
            c=b[i++]
            if (le || be) {
                if (i>n) break
                d=b[i++]; c=le ? c+256*d : 256*c+d
            } else if (c>=128) {
                # Decode whitespace the same way as the editor. Invalid UTF-8
                # is non-whitespace and cannot swallow an ASCII line boundary.
                width=c>=240 && c<=244 ? 3 : (c>=224 && c<=239 ? 2 : (c>=194 && c<=223 ? 1 : 0))
                c=width ? c%(2^(6-width)) : 65533
                for (j=0; j<width; j++) {
                    if (i>n || b[i]<128 || b[i]>191) { c=65533; break }
                    c=c*64+b[i++]-128
                }
            }
            if (c==13 || c==10) c=10
            else if ((c>=9 && c<=12) || c==32 || c==133 || c==160 || c==5760 || (c>=8192 && c<=8202) || c==8232 || c==8233 || c==8239 || c==8287 || c==12288) c=32
            header=header (c>=1 && c<128 ? sprintf("%c",c) : "?")
        }
        count=split(header, lines, "\n")
        for (i=1; i<=count; i++) {
            sub(/^ +/,"",lines[i])
            if (lines[i]=="" || lines[i] ~ /^#/) continue
            if (lines[i] ~ /^(-----BEGIN .*PRIVATE KEY|PuTTY-User-Key-File-|AGE-SECRET-KEY-)/) exit 1
            break
        }
        print out
    }') || private
{ printf '%b' "$escaped"; cat <&3; } | LESSSECURE=1 LESSOPEN= LESSCLOSE= LESS= less --
