// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Scripts contain no host-supplied text. Never run hc: it can start Herdr Core.
use tauminus_domain::OsFamily;

pub(super) const GROUPS: [&str; 8] = [
    "os", "shells", "access", "claude", "codex", "opencode", "gemini", "runtimes",
];

pub(super) fn argv(family: OsFamily, group: &str) -> Vec<String> {
    match family {
        OsFamily::Posix => vec!["sh".into(), "-c".into(), posix(group)],
        OsFamily::Windows => vec![
            "powershell.exe".into(),
            "-NoLogo".into(),
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-Command".into(),
            windows(group),
        ],
    }
}

const POSIX: &str = r#"set -eu
export LC_ALL=C
found() { printf 'found\t%s\t%s\t%s\t%s\t%s\n' "$1" "$2" "$3" "$4" "$5"; }
# Stream child output to HostExec's cap. Never capture a child's output in a variable.
emit() {
  printf 'found\t%s\t%s\t' "$1" "$2"
  if [ -n "$3" ]; then
    (set +e; "$2" "$3" 2>&1 </dev/null; printf '\037%s\037' "$?") | tr '\t\r\n' '   '
  fi
  printf '\tunknown\t%s\n' "$4"
}
auth() {
  printf 'auth\t%s\t' "$1"
  case "$1" in
    codex) ("$2" login status 2>&1 || :) | tr '\t\r\n' '   ';;
    claude) ("$2" auth status --json 2>&1 || :) | tr '\t\r\n' '   ';;
  esac
  printf '\n'
}
discover() {
  path=$(command -v "$1") || return 0
  case "$path" in /*) ;; *) return 0;; esac
  [ -x "$path" ] || return 0
  emit "$1" "$path" "$2" no
  case "$1" in codex|claude) auth "$1" "$path";; esac
}
"#;

fn posix(group: &str) -> String {
    let body = match group {
        "os" => r#"os=$(uname -s); arch=$(uname -m); found "$os" "$arch" "$(uname -r)" unknown no"#,
        "access" => {
            r#"uid=$(id -u); user=$(id -un); groups=$(id -G); found "$user" "$uid" "$groups" unknown no
root=no; [ "$uid" != 0 ] || root=yes
found root "$root" '' unknown no"#
        }
        "shells" => {
            r#"login=${SHELL:-}
# Read the account database when available; SHELL is only a fallback.
if command -v getent >/dev/null 2>&1; then
  account=$(getent passwd "$(id -u)") || account=
  [ -z "$account" ] || login=${account##*:}
elif command -v dscl >/dev/null 2>&1; then
  account=$(dscl . -read "/Users/$(id -un)" UserShell 2>/dev/null) || account=
  [ -z "$account" ] || login=${account#UserShell: }
fi
seen='|'
shell() {
  name=$1
  [ -n "$name" ] || return 0
  path=$(command -v "$name") || return 0
  case "$path" in /*) ;; *) return 0;; esac
  [ -x "$path" ] || return 0
  case "$seen" in *"|$path|"*) return 0;; esac
  seen="$seen$path|"
  is_login=no; [ "$path" != "$login" ] || is_login=yes
  flag=
  case "${path##*/}" in
    bash|zsh|fish|pwsh) flag=--version;;
    # These answer --version on some builds and reject it on others (sh may be dash,
    # csh may be BSD csh, ksh may be mksh). Ask once with the output discarded and
    # report a version only when the shell exits 0. dash never has one: it rejects
    # every option it does not know, so its version stays empty by design.
    sh|dash|ksh|csh|tcsh|rbash|nu|elvish|xonsh)
      if ("$path" --version >/dev/null 2>&1 </dev/null); then flag=--version; fi;;
  esac
  emit "${path##*/}" "$path" "$flag" "$is_login"
}
for name in "$login" sh bash zsh fish dash ksh csh tcsh rbash nu elvish xonsh pwsh; do shell "$name"; done
if [ -r /etc/shells ]; then
  while IFS= read -r name; do
    case "$name" in /*) shell "$name";; esac
  done < /etc/shells
fi"#
        }
        "claude" => "discover claude --version",
        "codex" => "discover codex --version",
        "opencode" => "discover opencode --version",
        "gemini" => "discover gemini --version",
        "runtimes" => "discover tmux -V\ndiscover herdr-core --version",
        _ => unreachable!("fixed probe group"),
    };
    format!("{POSIX}\n{body}\n")
}

/// Every shell the POSIX probe can discover by name, and whether it asks for a version:
/// `true` always, `false` only when the shell itself accepts `--version` (see the script).
/// Entries of `/etc/shells` with another name are listed without a version: the probe
/// does not run an unknown program with a flag.
#[cfg(test)]
pub(super) const POSIX_SHELLS: [(&str, bool); 13] = [
    ("sh", false),
    ("bash", true),
    ("zsh", true),
    ("fish", true),
    ("dash", false),
    ("ksh", false),
    ("csh", false),
    ("tcsh", false),
    ("rbash", false),
    ("nu", false),
    ("elvish", false),
    ("xonsh", false),
    ("pwsh", true),
];

/// The status a Windows script reports for a tool that wrote more than the script's
/// 4000-byte limit (stdout and stderr together). Probe fields hold 4096 bytes at most,
/// so such a tool cannot yield a record.
///
/// Windows PowerShell splits native output into lines before any pipeline stage sees
/// it, so a tool printing past the cap without a newline would be buffered whole.
/// `Native` reads the raw pipes in blocks and stops the tool at the limit, before any
/// text is parsed.
pub(super) const OVER_CAP: &str = "over-cap";

const WINDOWS: &str = r#"$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = New-Object System.Text.UTF8Encoding($false)
function Clean($value) { "$value" -replace '[\t\r\n]', ' ' }
function Found($name, $path, $version, $signed = 'unknown', $login = 'no') {
  [Console]::WriteLine("found`t$name`t$path`t$version`t$signed`t$login")
}
function Quote($value) { [string][char]34 + ("$value" -replace [string][char]34, ('\' + [char]34)) + [char]34 }
function Native($path, $arguments) {
  $limit = 4000
  $unit = [char]31
  try {
    $info = New-Object System.Diagnostics.ProcessStartInfo
    $info.FileName = $path
    $info.Arguments = (@($arguments) | ForEach-Object { Quote $_ }) -join ' '
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $process = [System.Diagnostics.Process]::Start($info)
  } catch { return "$unit" + 'spawn-failed' + "$unit" }
  $stream = @($process.StandardOutput.BaseStream, $process.StandardError.BaseStream)
  $buffer = @((New-Object byte[] 4096), (New-Object byte[] 4096))
  $pending = @($stream[0].ReadAsync($buffer[0], 0, 4096), $stream[1].ReadAsync($buffer[1], 0, 4096))
  $captured = New-Object System.IO.MemoryStream
  $over = $false
  while (-not $over) {
    $live = @(0, 1 | Where-Object { $null -ne $pending[$_] })
    if ($live.Count -eq 0) { break }
    $tasks = [System.Threading.Tasks.Task[]]@($live | ForEach-Object { $pending[$_] })
    $i = $live[[System.Threading.Tasks.Task]::WaitAny($tasks)]
    $count = $pending[$i].Result
    if ($count -le 0) { $pending[$i] = $null; continue }
    $room = [int]($limit - $captured.Length)
    if ($count -gt $room) { $captured.Write($buffer[$i], 0, $room); $over = $true; break }
    $captured.Write($buffer[$i], 0, $count)
    $pending[$i] = $stream[$i].ReadAsync($buffer[$i], 0, 4096)
  }
  $text = Clean ([System.Text.Encoding]::UTF8.GetString($captured.ToArray()))
  if ($over) {
    try { $process.Kill() } catch { }
    $status = 'over-cap'
  } else {
    $process.WaitForExit()
    $status = "$($process.ExitCode)"
  }
  return $text + ' ' + $unit + $status + $unit
}
function Emit($name, $path, $arguments, $login = 'no') {
  [Console]::Write("found`t$name`t$path`t")
  [Console]::Write((Native $path $arguments))
  [Console]::WriteLine("`tunknown`t$login")
}
function Discover($name, $flag) {
  $command = Get-Command $name -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
  if (!$command) { return }
  $path = $command.Source
  Emit $name $path @($flag)
  if ($name -in @('claude','codex')) {
    [Console]::Write("auth`t$name`t")
    if ($name -eq 'claude') { [Console]::Write((Native $path @('auth','status','--json'))) }
    else { [Console]::Write((Native $path @('login','status'))) }
    [Console]::WriteLine()
  }
}
"#;

/// The helper functions every Windows script starts with.
#[cfg(test)]
pub(super) fn windows_prelude() -> &'static str {
    WINDOWS
}

pub(super) fn windows(group: &str) -> String {
    let body = match group {
        "os" => {
            "Found Windows $env:PROCESSOR_ARCHITECTURE ([Environment]::OSVersion.Version.ToString())"
        }
        "access" => {
            "Found ([Environment]::UserName) ([Security.Principal.WindowsIdentity]::GetCurrent().User.Value) ''; $principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent()); Found administrator ($principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator).ToString()) ''"
        }
        "shells" => {
            r"foreach ($name in @('cmd.exe', 'powershell.exe', 'pwsh.exe', 'bash.exe', 'zsh.exe', 'fish.exe')) {
  $command = Get-Command $name -All -CommandType Application -ErrorAction SilentlyContinue |
    Where-Object { $_.Source -notmatch '(?i)\\AppData\\Local\\Microsoft\\WindowsApps\\' -and
      !($name -eq 'bash.exe' -and $_.Source -match '(?i)\\System32\\bash.exe$') } | Select-Object -First 1
  if (!$command) { continue }
  $path = $command.Source
  if ($name -eq 'cmd.exe') { $arguments = @('/d','/c','ver') }
  elseif ($name -eq 'powershell.exe') { $arguments = @('-NoProfile','-NonInteractive','-Command','$PSVersionTable.PSVersion.ToString()') }
  else { $arguments = @('--version') }
  $login = 'no'; if ($path -eq $env:COMSPEC) { $login = 'yes' }
  Emit $name $path $arguments $login
}"
        }
        "claude" => "Discover claude --version",
        "codex" => "Discover codex --version",
        "opencode" => "Discover opencode --version",
        "gemini" => "Discover gemini --version",
        "runtimes" => "Discover tmux -V\nDiscover herdr-core --version",
        _ => unreachable!("fixed probe group"),
    };
    format!("{WINDOWS}\n{body}\nexit 0\n")
}
