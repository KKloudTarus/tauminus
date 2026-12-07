// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! One passive, account-scoped snapshot of the TCP listener table.

use crate::ports::ExecRequest;
use base64::Engine as _;
use tauminus_domain::OsFamily;

const POSIX: &str = r#"uid=$(id -u) || exit 1
if [ "$(uname -s)" = Linux ] && command -v python3 >/dev/null; then
  exec python3 - <<'PYSCAN'
import ipaddress, os, sys
uid = os.geteuid()
sockets = {}
for filename in ('tcp', 'tcp6'):
    try:
        table = open('/proc/net/' + filename, encoding='ascii')
    except FileNotFoundError:
        if filename == 'tcp6': continue
        raise
    with table:
        next(table)
        for line in table:
            fields = line.split()
            if fields[3] != '0A' or int(fields[7]) != uid: continue
            addr, port = fields[1].split(':')
            packed = b''.join(int(addr[i:i+8], 16).to_bytes(4, sys.byteorder) for i in range(0, len(addr), 8))
            sockets[fields[9]] = (ipaddress.ip_address(packed), int(port, 16))
names = {}
for pid in os.listdir('/proc') if sockets else ():
    if not pid.isdecimal(): continue
    path = '/proc/' + pid
    try:
        if os.stat(path).st_uid != uid: continue
        with open(path + '/comm', 'rb') as f:
            name = f.read(256).decode('utf-8', 'replace').strip()
        for fd in os.listdir(path + '/fd'):
            try: link = os.readlink(path + '/fd/' + fd)
            except OSError: continue
            if link.startswith('socket:[') and link[8:-1] in sockets:
                names[link[8:-1]] = ''.join(c for c in name if c.isprintable())
    except OSError:
        continue
for inode, (address, port) in sockets.items():
    print('p0', 'c' + names.get(inode, ''), 'n' + str(address) + ':' + str(port), sep='\n')
PYSCAN
fi
command -v lsof >/dev/null || { echo 'lsof is unavailable on this host' >&2; exit 1; }
# BusyBox lsof ignores selection flags and prints an unrelated file table.
if ! lsof -h 2>&1 | grep -q -- '-F'; then
  echo 'This host needs full lsof with field output or Linux python3' >&2
  exit 1
fi
lsof -nP -a -u "$uid" -iTCP -sTCP:LISTEN -Fpcutn
status=$?
# lsof returns 1 for an empty selection. Diagnostics are handled by the caller.
[ "$status" -le 1 ]"#;

const WINDOWS: &str = r#"$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
try {
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$mine = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
$listeners = @(Get-CimInstance -Namespace root/StandardCimv2 -ClassName MSFT_NetTCPConnection -Filter 'State = 2')
foreach ($group in ($listeners | Group-Object OwningProcess)) {
  $proc = Get-CimInstance Win32_Process -Filter ("ProcessId=" + [int]$group.Name)
  if (!$proc) { continue }
  $owner = Invoke-CimMethod -InputObject $proc -MethodName GetOwnerSid -ErrorAction SilentlyContinue
  if (!$owner -or $owner.ReturnValue -ne 0 -or $owner.Sid -ne $mine) { continue }
  Write-Output ('p' + $group.Name)
  Write-Output ('c' + ($proc.Name -replace '[\p{C}]',''))
  foreach ($socket in $group.Group) {
    $address = $socket.LocalAddress
    if ($address.Contains(':')) { $address = '[' + $address + ']' }
    Write-Output ('n' + $address + ':' + $socket.LocalPort)
  }
}
} catch {
  [Console]::Error.WriteLine($_.Exception.Message)
  exit 1
}"#;

/// The only command used by the inspector's explicit Scan ports action.
pub fn request(family: OsFamily) -> ExecRequest {
    let argv = match family {
        OsFamily::Posix => vec!["sh".into(), "-c".into(), POSIX.into()],
        OsFamily::Windows => {
            // No quoting depends on which shell the Windows OpenSSH account uses.
            let bytes: Vec<u8> = WINDOWS.encode_utf16().flat_map(u16::to_le_bytes).collect();
            vec![
                "powershell.exe".into(),
                "-NoLogo".into(),
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-EncodedCommand".into(),
                base64::engine::general_purpose::STANDARD.encode(bytes),
            ]
        }
    };
    let mut request = ExecRequest::new(argv).with_stderr(1024);
    request.max_output = 1024 * 1024;
    request.live_only = true;
    request
}
