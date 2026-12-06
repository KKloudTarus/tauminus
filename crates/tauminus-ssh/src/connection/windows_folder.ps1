# SPDX-FileCopyrightText: 2026 Tauminus contributors
# SPDX-License-Identifier: GPL-3.0-or-later

try {
    Set-Location -LiteralPath $dir -ErrorAction Stop
    [Environment]::CurrentDirectory = (Get-Location).ProviderPath
} catch {
    $code = if ([IO.File]::Exists($dir)) { 2 } elseif ([IO.Directory]::Exists($dir)) { 3 } else { 1 }
    [Console]::Write("~tauminus:cwd:$code~")
    exit 1
}
[Console]::Write('~tauminus:cwd:0~')
$loginShell = (Get-ItemProperty -LiteralPath 'HKLM:\SOFTWARE\OpenSSH' -Name DefaultShell -ErrorAction SilentlyContinue).DefaultShell
if (!$loginShell) { $loginShell = $env:ComSpec }
