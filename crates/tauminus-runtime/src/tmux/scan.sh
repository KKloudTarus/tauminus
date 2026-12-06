# SPDX-FileCopyrightText: 2026 Tauminus contributors
# SPDX-License-Identifier: GPL-3.0-or-later
#
# The tmux inventory scan (ADR 0044). Fixed text: nothing from the host is put in it.
unset TMUX TMUX_PANE HC_SESSION HC_SOCKET HC_TERMINAL_ID
if ! command -v tmux >/dev/null 2>&1; then
  printf '#end\t0\tabsent\n'
  exit 0
fi
printf '#version\t'
tmux -V 2>/dev/null | head -c 64 | tr -d '\000-\037\177'
printf '\n'
uid=$(id -u) || { printf '#end\t125\terror\n'; exit 125; }
sock="${TMUX_TMPDIR:-/tmp}/tmux-$uid/default"
nl=$(printf '\n_'); nl=${nl%_}
# A 3.1c server may retain a newer client's stdout after it exits. Read a
# private, bounded regular file once the client returns, without waiting for
# pipe EOF or interpreting any session name as a completion signal.
umask 077
listing=$(mktemp "${TMPDIR:-/tmp}/tauminus-scan.XXXXXXXX") || exit 125
trap ': > "$listing"; rm -f -- "$listing"' 0
trap 'exit 125' HUP INT TERM
# The session loop yields one digit per session, including on tmux 3.2a and 3.3a.
# list-commands expands server formats even without a pane on tmux 3.0/3.1.
# Select one command in the format; 3.0 cannot filter by command argument.
out=$( { (limit=$(LC_ALL=C ulimit -S -f) || exit 125
  if [ "$limit" = unlimited ] || [ "$limit" -gt 16385 ]; then
    ulimit -S -f 16385 || exit 125
  fi
  exec tmux -u -S "$sock" \
  if-shell -F '#{==:#{S:1},}' \
    "list-commands -F '#{?#{==:#{command_list_name},list-sessions},E 0 #{pid},}'" \
    "list-sessions -F 'S #{pid} #{start_time} #{session_id} #{session_created} #{session_windows} #{session_attached} #{session_name}' ; \
    list-sessions -F 'D #{session_id} #{session_path}' ; \
    display-message -p '=W=' ; \
    list-windows -a -F 'W #{session_id} #{window_id} #{window_index} #{window_panes} #{window_name}' ; \
    display-message -p '=P=' ; \
    list-panes -a -F 'P #{session_id} #{window_id} #{window_index} #{pane_index} #{pane_id} #{pane_pid} #{pane_dead} #{pane_current_path}' ; \
    list-panes -a -F 'Q #{pane_id} #{pane_start_path}'") 2>&1 > "$listing"
  printf '\nrc=%s\n' "$?"; } | head -c 600 )
# One byte over the parser's 8 MiB limit is sufficient to report overflow.
head -c 8388609 < "$listing" || exit 125
rc=${out##*rc=}
case $rc in ''|*[!0-9]*) rc=255;; esac
err=$(printf '%s' "${out%rc=*}")
kind=error
if [ "$rc" -eq 0 ]; then
  kind=ok
else
  case $err in
    *"$nl"*) ;;
    "no server running on /"*/default|"error connecting to /"*"/default (No such file or directory)") kind=noserver;;
  esac
fi
printf '#end\t%s\t%s\n' "$rc" "$kind"
exit "$rc"
