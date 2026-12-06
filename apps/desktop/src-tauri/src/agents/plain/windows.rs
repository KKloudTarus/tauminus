// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Starts a planned agent argv on a Windows host through `PowerShell`, which
//! reads every word as data.
//!
//! Each argument travels once, already quoted the way its target process
//! reads it, and never on a command line of its own:
//!
//! - On This computer each field is one environment variable of the
//!   `PowerShell` process, as it is, behind a one-character prefix that keeps
//!   an empty field from deleting its variable. The command line holds only
//!   the fixed script.
//! - Over SSH the fields are JSON in a private file of the host's temporary
//!   folder. A channel with no PTY writes the file from its stdin, and the
//!   agent's exec request only names the file, so both requests fit cmd.exe,
//!   the shell Windows `OpenSSH` runs them with, whatever the arguments.
//!
//! What remains is the limit of the process that receives the words: a
//! native executable's command line, or cmd.exe's for a batch launcher.
//! Every limit is checked before anything starts, and a refusal names sizes
//! only, never argument contents.
//!
//! cmd.exe cannot start in a network folder. There the script reads a
//! batch launcher's file and takes the first of these that applies:
//!
//! 1. When its text is the template npm's cmd-shim writes for a `node`
//!    script and a `node.exe` is beside it or on `PATH`, that `node.exe`
//!    starts with the script and the quoted words, in the folder.
//! 2. Any other batch launcher runs through the cmd.exe command line a
//!    drive letter uses, started by an outer cmd.exe that maps a free drive
//!    letter to the folder with `pushd` first and removes it with `popd`
//!    after. The outer cmd.exe takes the folder, the command line and a
//!    record path from environment variables with delayed expansion, which
//!    never parses a value again, so the words reach the batch launcher as
//!    they do from a drive letter. The batch launcher sees those variables
//!    too. cmd.exe's limits on the words apply here and are checked only
//!    once this rule is chosen: a launcher (1) starts takes what a native
//!    executable takes.
//! 3. When `pushd` maps no letter, the `.ps1` launcher of the same name runs
//!    instead if the execution policy runs scripts; else the launch is
//!    refused with a sentence that says why.
//!
//! The record of (2) is a file in the temporary folder that holds the
//! share, then the letter once `pushd` mapped it, then `popd` once that
//! ran. A letter is removed only by a process that holds its ownership at
//! that moment: the outer cmd.exe with `popd`, which also covers a killed
//! batch launcher; the script once the outer cmd.exe has exited; or, when
//! the script is killed first, as a stop does, a hidden `PowerShell` with
//! a console of its own that the script starts beside the outer cmd.exe
//! and that waits for both. When that one is killed too, the letter stays
//! mapped and its record is never read again: once its owner is gone, no
//! launch can prove that a letter still mapping the share is the one the
//! killed launch made.
//!
//! A staged file the agent never read, because the connection dropped
//! between the two requests, lives until the next launch on that host
//! account: each staging removes the launch files older than
//! [`STAGED_LIFETIME_MINUTES`].

use std::collections::hash_map::RandomState;
use std::fmt::Write as _;
use std::hash::{BuildHasher as _, Hasher as _};
use std::iter::repeat_n;
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use tauminus_agents::LaunchPlan;
use tauminus_app::PlainStaging;
use tauminus_domain::agent_launch::{MAX_ARG_BYTES, MAX_ARGS};

use super::launch_error;
use crate::ipc::CommandError;

/// The longest command line `ProcessStartInfo` passes on .NET Framework
/// (32,699 characters), under `CreateProcessW`'s 32,767 with its NUL.
pub(super) const PROCESS_LINE: usize = 32_698;
/// The longest command cmd.exe runs.
pub(super) const CMD_LINE: usize = 8_191;
/// The longest value of one environment variable, in UTF-16 units.
pub(super) const ENV_VALUE: usize = 32_766;
/// Names the environment variables of a local launch.
const LAUNCH_PREFIX: &str = "TAUMINUS_LAUNCH_";
/// Room on a native command line for the executable's path and the words
/// the launch plan adds to the user's.
const PLAN_ROOM: usize = 8 * 1024;
/// How long a staged launch file may wait for its agent. An agent reads
/// its file within seconds of the staging; one older than this was left by
/// a connection that dropped in between.
pub(super) const STAGED_LIFETIME_MINUTES: u32 = 5;
/// What npm's cmd-shim (6.0 to 8.0, npm 10 and 11) writes before the
/// path of a `node` script, relative to the launcher's folder. The
/// `node.exe` beside the launcher and the one on `PATH` share this text:
/// the launcher chooses between them when it runs. The template travels
/// with the launch fields, where the commands' size limit does not apply.
const SHIM_HEAD: &str = "@ECHO off\r\nGOTO start\r\n:find_dp0\r\nSET dp0=%~dp0\r\nEXIT /b\r\n:start\r\nSETLOCAL\r\nCALL :find_dp0\r\n\r\nIF EXIST \"%dp0%\\node.exe\" (\r\n  SET \"_prog=%dp0%\\node.exe\"\r\n) ELSE (\r\n  SET \"_prog=node\"\r\n  SET PATHEXT=%PATHEXT:;.JS;=;%\r\n)\r\n\r\nendLocal & goto #_undefined_# 2>NUL || title %COMSPEC% & \"%_prog%\"  \"%dp0%\\";
/// What cmd-shim writes after the script's path.
const SHIM_TAIL: &str = "\" %*\r\n";
/// The characters a script path may hold: none that cmd.exe would expand,
/// and none that would end the quoted path or name another drive.
const SHIM_PATH: &str = r"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789\._-@+~ ";
/// The longest launcher read: the template and a long script path.
const SHIM_BYTES: usize = 4096;
/// The arguments of the outer cmd.exe that runs a batch launcher in a
/// network folder. It holds no `%`, `^` or user text: the folder, the
/// quoted cmd.exe, the drive-letter command line and the record expand
/// from `TAUMINUS_LAUNCH_*` with delayed expansion, after cmd.exe has
/// split the line, and are never parsed again. The record gets the mapped
/// letter only when `pushd` succeeded. `popd` runs after the batch launcher
/// returns, also when it was killed, and the record gets `popd` after it.
/// The outer cmd.exe exits with the batch launcher's code. No `call`, which
/// would expand `%` once more. A `PowerShell` string: it holds no `'`.
const OUTER: &str = r#"/d /e:ON /v:ON /s /c "pushd "!TAUMINUS_LAUNCH_DIR!" && (>>"!TAUMINUS_LAUNCH_RECORD!" echo(!CD:~0,2!& !TAUMINUS_LAUNCH_CMD! !TAUMINUS_LAUNCH_LINE!& set "TAUMINUS_LAUNCH_CODE=!errorlevel!"& popd& >>"!TAUMINUS_LAUNCH_RECORD!" echo(popd& exit !TAUMINUS_LAUNCH_CODE!)""#;
/// Room on the outer cmd.exe's line for the quoted path of cmd.exe, at most
/// `MAX_PATH`, and the space before the drive-letter command line.
const CMD_PATH_ROOM: usize = 263;
/// The refusal of a batch launcher in a network folder that `pushd` could
/// not map and that has no `.ps1` launcher the execution policy runs. A
/// `PowerShell` string: it holds no `'`.
const NO_DRIVE: &str = "The agent launcher is a .cmd or .bat file, and cmd.exe could not map a drive letter to this network folder to run it. A .ps1 launcher of the same name runs instead only when the execution policy runs scripts. Free a drive letter, or open the project from a drive letter.";

/// Removes the letter of a record's lines when the outer cmd.exe mapped it
/// and exited before `popd`: exactly the share and a letter, and the letter
/// still maps that share. It is called only by a process that knows the
/// outer cmd.exe has exited and that no one else acts on the record. Not
/// forced: a letter a process still uses is tried again for ten seconds,
/// then left.
const RELEASE: &str = r"function Release-Drive([string[]] $lines) {
    try {
        if ($lines.Count -ne 2 -or $lines[1] -notmatch '^[A-Z]:$') { return }
        $network = New-Object -ComObject WScript.Network
        for ($try = 0; $try -lt 20; $try++) {
            $drives = @($network.EnumNetworkDrives())
            $mapped = $false
            for ($i = 0; $i + 1 -lt $drives.Count; $i += 2) {
                if ($drives[$i] -eq $lines[1] -and $drives[$i + 1] -eq $lines[0]) { $mapped = $true }
            }
            if (-not $mapped) { return }
            try { $network.RemoveNetworkDrive($lines[1], $false, $false); return } catch { Start-Sleep -Milliseconds 500 }
        }
    } catch { }
}";

/// The hidden `PowerShell` that owns a record while the script that made
/// it is gone: it waits for the outer cmd.exe, then for the script, which
/// removes the record itself when it lives. A record still there then is
/// its alone; it removes it first, then the letter. Each process is the one
/// the script named only when its start time matches, so a reused process
/// id is never waited for.
const GUARD: &str = r"$ErrorActionPreference = 'Stop'
RELEASE_DRIVE
function Get-Watched([string] $id, [string] $started) {
    try {
        $found = Get-Process -Id ([int] $id)
        $null = $found.Handle
        if ($found.StartTime.ToFileTimeUtc() -eq [long] $started) { return $found }
    } catch { }
    return $null
}
try {
    $record = $env:TAUMINUS_GUARD_RECORD
    $batch = Get-Watched $env:TAUMINUS_GUARD_CMD $env:TAUMINUS_GUARD_CMD_START
    $loader = Get-Watched $env:TAUMINUS_GUARD_LOADER $env:TAUMINUS_GUARD_LOADER_START
    if ($batch) { $batch.WaitForExit() }
    while ($loader -and -not $loader.HasExited -and [IO.File]::Exists($record)) { Start-Sleep -Milliseconds 200 }
    if ([IO.File]::Exists($record)) {
        $lines = @([IO.File]::ReadAllLines($record))
        Remove-Item -LiteralPath $record -Force
        Release-Drive $lines
    }
} catch { }";

// The arguments Settings accepts always fit a native executable: quoting
// at most doubles a word and adds two quotes and a space, and a UTF-8 text
// has at least as many bytes as UTF-16 units.
const _: () = assert!(2 * MAX_ARG_BYTES + 3 * MAX_ARGS + PLAN_ROOM <= PROCESS_LINE);

/// The `PowerShell` that starts the launch fields in `$p`. Errors print a
/// fixed sentence and the exception's message, never the fields. It
/// travels with the fields, so no command line carries its size.
const SCRIPT: &str = r#"try {
    RELEASE_DRIVE
    if ($null -ne $p.folder) {
        Set-Location -LiteralPath $p.folder
        [Environment]::CurrentDirectory = (Get-Location).ProviderPath
    }
    foreach ($pair in $p.env) { [Environment]::SetEnvironmentVariable($pair[0], $pair[1], 'Process') }
    if ($p.mode -eq 'script') {
        $words = @($p.args)
        & $p.program @words
        exit $LASTEXITCODE
    }
    $program = $p.program
    $line = $p.line
    $folder = [Environment]::CurrentDirectory
    $cmd = [IO.Path]::Combine([Environment]::SystemDirectory, 'cmd.exe')
    $record = $null
    if ($p.mode -eq 'batch') { $program = $cmd }
    if ($p.mode -eq 'network') {
        $file = New-Object IO.FileInfo([IO.Path]::GetFullPath($program))
        $text = ''
        if ($file.Exists -and $file.Length -le SHIM_BYTES) { $text = [Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes($file.FullName)) }
        $rest = $text.Length - $p.head.Length - $p.tail.Length
        $target = ''
        if ($rest -gt 0 -and $text.StartsWith($p.head, 'Ordinal') -and $text.EndsWith($p.tail, 'Ordinal')) { $target = $text.Substring($p.head.Length, $rest) }
        $node = ''
        if ($target -and -not $target.Trim($p.safe.ToCharArray()) -and -not $target.StartsWith('\') -and -not $target.EndsWith('\')) {
            $dp0 = $file.DirectoryName.TrimEnd('\') + '\'
            $node = $dp0 + '\node.exe'
            if (-not [IO.File]::Exists($node)) {
                $node = ''
                $pathext = if ($env:PATHEXT) { $env:PATHEXT } else { '.COM;.EXE;.BAT;.CMD' }
                $extensions = @($pathext -split ';' | Where-Object { $_ -and $_ -ne '.js' })
                foreach ($dir in $env:PATH -split ';') {
                    $dir = $dir.Trim('"').TrimEnd('\')
                    foreach ($e in $extensions) { if (-not $node -and $dir -and [IO.File]::Exists("$dir\node$e")) { $node = "$dir\node$e" } }
                }
                if ([IO.Path]::GetExtension($node) -notin '.exe', '.com') { $node = '' }
            }
        }
        if ($node) {
            $program = $node
            $line = '"' + $dp0 + '\' + $target + '"'
            if ($p.line) { $line += ' ' + $p.line }
        } else {
            if ($p.refusal) {
                [Console]::Error.WriteLine($p.refusal)
                exit 1
            }
            $record = [IO.Path]::Combine([IO.Path]::GetTempPath(), 'tauminus-drive-' + [guid]::NewGuid().ToString('N') + '.txt')
            $security = New-Object Security.AccessControl.FileSecurity
            $security.SetAccessRuleProtection($true, $false)
            $security.AddAccessRule((New-Object Security.AccessControl.FileSystemAccessRule([Security.Principal.WindowsIdentity]::GetCurrent().User, 'FullControl', 'Allow')))
            $share = [Text.Encoding]::UTF8.GetBytes([regex]::Match($folder, '^\\\\[^\\]+\\[^\\]+').Value + "`r`n")
            $stream = New-Object IO.FileStream($record, [IO.FileMode]::CreateNew, [Security.AccessControl.FileSystemRights]::FullControl, [IO.FileShare]::None, 4096, [IO.FileOptions]::None, $security)
            try { $stream.Write($share, 0, $share.Length) } finally { $stream.Dispose() }
            $outer = @{ DIR = $folder; CMD = '"' + $cmd + '"'; LINE = $p.batch; RECORD = $record }
            foreach ($name in $outer.Keys) { [Environment]::SetEnvironmentVariable('TAUMINUS_LAUNCH_' + $name, $outer[$name], 'Process') }
            $program = $cmd
            $line = 'OUTER_LINE'
            $folder = [Environment]::SystemDirectory
        }
    }
    $start = New-Object Diagnostics.ProcessStartInfo
    $start.UseShellExecute = $false
    $start.WorkingDirectory = $folder
    $start.FileName = $program
    $start.Arguments = $line
    $process = [Diagnostics.Process]::Start($start)
    if ($record) {
        foreach ($name in $outer.Keys) { [Environment]::SetEnvironmentVariable('TAUMINUS_LAUNCH_' + $name, $null, 'Process') }
        try {
            $guard = New-Object Diagnostics.ProcessStartInfo
            $guard.UseShellExecute = $false
            $guard.CreateNoWindow = $true
            $guard.WorkingDirectory = [Environment]::SystemDirectory
            $guard.FileName = [IO.Path]::Combine($PSHOME, 'powershell.exe')
            $guard.Arguments = '-NoLogo -NoProfile -NonInteractive -EncodedCommand GUARD_COMMAND'
            $me = [Diagnostics.Process]::GetCurrentProcess()
            $watch = @{ RECORD = $record; CMD = [string]$process.Id; CMD_START = [string]$process.StartTime.ToFileTimeUtc(); LOADER = [string]$me.Id; LOADER_START = [string]$me.StartTime.ToFileTimeUtc() }
            foreach ($name in $watch.Keys) { $guard.EnvironmentVariables['TAUMINUS_GUARD_' + $name] = $watch[$name] }
            $null = [Diagnostics.Process]::Start($guard)
        } catch { }
    }
    $process.WaitForExit()
    $code = $process.ExitCode
    if ($record) {
        # Unread lines count as a letter: the batch launcher may have run.
        $lines = $null
        try { $lines = @([IO.File]::ReadAllLines($record)) } catch { }
        Remove-Item -LiteralPath $record -Force -ErrorAction SilentlyContinue
        Release-Drive $lines
        if ($null -ne $lines -and $lines.Count -lt 2) {
            $companion = [IO.Path]::ChangeExtension($p.program, '.ps1')
            if ([IO.File]::Exists($companion) -and [string](Get-ExecutionPolicy) -notin 'Restricted', 'Undefined') {
                $words = @($p.args)
                & $companion @words
                exit $LASTEXITCODE
            }
            [Console]::Error.WriteLine('NO_DRIVE')
            exit 1
        }
    }
    exit $code
} catch {
    [Console]::Error.WriteLine('Tauminus could not start the agent: ' + $_.Exception.Message)
    exit 1
}"#;

/// Reads the fields of a local launch from the environment, clears them
/// before anything starts, and runs [`SCRIPT`] from them.
const LOCAL_FIELDS: &str = r"$ErrorActionPreference = 'Stop'
function Take([string] $name) {
    $key = 'TAUMINUS_LAUNCH_' + $name
    $value = [Environment]::GetEnvironmentVariable($key, 'Process')
    [Environment]::SetEnvironmentVariable($key, $null, 'Process')
    if ($null -ne $value) { $value.Substring(1) }
}
$count = [int](Take 'COUNT')
$p = [pscustomobject]@{
    mode = Take 'MODE'
    program = Take 'PROGRAM'
    line = Take 'LINE'
    batch = Take 'BATCH'
    refusal = Take 'REFUSAL'
    head = Take 'HEAD'
    tail = Take 'TAIL'
    safe = Take 'SAFE'
    script = Take 'SCRIPT'
    args = @(for ($i = 0; $i -lt $count; $i++) { Take ('ARG_' + $i) })
}
& ([ScriptBlock]::Create($p.script))
";

fn units(text: &str) -> usize {
    text.encode_utf16().count()
}

fn too_long(what: &str, length: usize, limit: usize) -> CommandError {
    launch_error(format!(
        "The launch arguments make a {what} of {length} characters, over its limit of {limit}. Shorten the agent's launch arguments in Settings."
    ))
}

/// Quotes one word for `CommandLineToArgvW` and the Microsoft C runtime. O(n).
pub(super) fn windows_word(value: &str) -> String {
    let mut quoted = String::from("\"");
    let mut slashes = 0;
    for ch in value.chars() {
        if ch == '\\' {
            slashes += 1;
            continue;
        }
        if ch == '"' {
            slashes = slashes * 2 + 1;
        }
        quoted.extend(repeat_n('\\', slashes));
        quoted.push(ch);
        slashes = 0;
    }
    quoted.extend(repeat_n('\\', slashes * 2));
    quoted.push('"');
    quoted
}

/// Appends one word for a batch file run by cmd.exe, as the Rust standard
/// library quotes `Command` arguments for one (CVE-2024-24576): a word with
/// any ASCII symbol outside a known safe set is quoted, `"` doubles, and each
/// `%` becomes `%%cd:~,%`, which cmd.exe reads as `%` followed by an empty
/// substring of `%cd%`, so no `%name%` expands. O(n).
fn batch_word(line: &mut String, word: &str) {
    const UNQUOTED: &str = r"#$*+-./:?@\_";
    let quote = word.is_empty()
        || word.ends_with('\\')
        || word.chars().any(|c| {
            (c.is_ascii() && !(c.is_ascii_alphanumeric() || UNQUOTED.contains(c))) || c.is_control()
        });
    if quote {
        line.push('"');
    }
    let mut slashes = 0;
    for c in word.chars() {
        if c == '\\' {
            slashes += 1;
        } else {
            if c == '"' {
                line.extend(repeat_n('\\', slashes));
                line.push('"');
            } else if c == '%' {
                line.push_str("%%cd:~,");
            }
            slashes = 0;
        }
        line.push(c);
    }
    if quote {
        line.extend(repeat_n('\\', slashes));
        line.push('"');
    }
}

/// The arguments of cmd.exe that run `script` with `args`. cmd.exe drops the
/// outer quotes after `/c`; `/v:OFF` leaves `!` alone. O(n).
fn batch_line(script: &str, args: &[String]) -> Result<String, CommandError> {
    if script.contains('"') || script.ends_with('\\') {
        return Err(launch_error(
            "The batch launcher's path cannot be passed to cmd.exe.",
        ));
    }
    let mut line = format!("/e:ON /v:OFF /d /c \"\"{script}\"");
    for arg in args {
        // cmd.exe ends a command at a line break.
        if arg.contains(['\r', '\n']) {
            return Err(launch_error(
                "A batch launcher cannot receive an argument with a line break. Remove the line break from the agent's launch arguments.",
            ));
        }
        line.push(' ');
        batch_word(&mut line, arg);
    }
    line.push('"');
    Ok(line)
}

/// A folder cmd.exe cannot start in: it would run in the Windows folder
/// instead. The SSH terminal refuses the same folders for cmd.exe
/// (`windows_folder.ps1`).
fn network_folder(folder: &str) -> bool {
    folder.starts_with(['\\', '/'])
}

/// The quoted words of a native command line. O(n).
fn native_line(args: &[String]) -> String {
    args.iter()
        .map(|word| windows_word(word))
        .collect::<Vec<_>>()
        .join(" ")
}

/// What runs the plan's program: `PowerShell` itself for a script, cmd.exe
/// with its whole command for a batch file, a batch file in a network
/// folder, or the program with its quoted words.
#[derive(Debug, PartialEq, Eq)]
enum Target<'a> {
    Script {
        program: &'a str,
        args: &'a [String],
    },
    /// A batch launcher in a network folder, which the host starts by the
    /// first rule of the module's list that applies: `line` holds the
    /// words `node.exe` gets after the script's path, `batch` the
    /// drive-letter cmd.exe command line, and `args` the words of a `.ps1`
    /// launcher. When cmd.exe cannot take the words, `batch` is empty and
    /// `refusal` holds the sentence the host prints if it chooses cmd.exe.
    Network {
        program: &'a str,
        args: &'a [String],
        line: String,
        batch: String,
        refusal: String,
    },
    Batch {
        line: String,
    },
    Process {
        program: &'a str,
        line: String,
    },
}

/// The target of `plan` started in `folder`, with the limit of the process
/// that receives the words checked. O(n) in the plan.
///
/// # Errors
/// A plan without an executable, a batch launcher with a word cmd.exe
/// cannot take, or a command line over its process's limit.
fn target<'a>(plan: &'a LaunchPlan, folder: Option<&str>) -> Result<Target<'a>, CommandError> {
    let (program, args) = plan
        .argv
        .split_first()
        .ok_or_else(|| launch_error("missing executable"))?;
    let extension = program
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase());
    match extension.as_deref() {
        Some("ps1") => Ok(Target::Script { program, args }),
        Some("cmd" | "bat") => {
            let network = folder.is_some_and(network_folder);
            // In a network folder the outer cmd.exe's line holds the quoted
            // cmd.exe before the command line.
            let batch = batch_line(program, args).and_then(|batch| {
                let length = units(&batch) + if network { CMD_PATH_ROOM } else { 0 };
                if length > CMD_LINE {
                    return Err(too_long("batch command", length, CMD_LINE));
                }
                Ok(batch)
            });
            if !network {
                return batch.map(|line| Target::Batch { line });
            }
            // `node.exe` sees its path, the script's and the words; both
            // paths fit in the room the plan keeps.
            let line = native_line(args);
            let length = units(&windows_word(program)) + 1 + units(&line);
            if length > PROCESS_LINE {
                return Err(too_long("Windows command line", length, PROCESS_LINE));
            }
            // Only the host knows whether cmd.exe runs the launcher.
            let (batch, refusal) = match batch {
                Ok(batch) => (batch, String::new()),
                Err(error) => (String::new(), error.message),
            };
            Ok(Target::Network {
                program,
                args,
                line,
                batch,
                refusal,
            })
        }
        _ => {
            let line = native_line(args);
            // The process sees the quoted program, a space and the words.
            let length = units(&windows_word(program)) + 1 + units(&line);
            if length > PROCESS_LINE {
                return Err(too_long("Windows command line", length, PROCESS_LINE));
            }
            Ok(Target::Process { program, line })
        }
    }
}

/// The `-EncodedCommand` of `script`, each line without its indentation.
/// No script here holds a string that spans lines. O(n).
fn encode(script: &str) -> String {
    let script = script
        .lines()
        .map(str::trim_start)
        .collect::<Vec<_>>()
        .join("\n");
    STANDARD.encode(
        script
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>(),
    )
}

fn powershell(flags: &str, script: &str) -> String {
    format!(
        "powershell.exe -NoLogo -NoProfile{flags} -EncodedCommand {}",
        encode(script)
    )
}

/// The `-EncodedCommand` of a local launch, which reads its fields and
/// its script from the variables of [`local_env`].
pub(super) fn local_command() -> String {
    encode(LOCAL_FIELDS)
}

/// The `-EncodedCommand` of [`GUARD`].
fn guard_command() -> String {
    encode(&GUARD.replace("RELEASE_DRIVE", RELEASE))
}

/// [`SCRIPT`] with its limits, the outer cmd.exe line, the refusal and the
/// guardian filled in.
fn script() -> String {
    SCRIPT
        .replace("RELEASE_DRIVE", RELEASE)
        .replace("SHIM_BYTES", &SHIM_BYTES.to_string())
        .replace("OUTER_LINE", OUTER)
        .replace("NO_DRIVE", NO_DRIVE)
        .replace("GUARD_COMMAND", &guard_command())
}

/// Removes this account's launch files older than
/// [`STAGED_LIFETIME_MINUTES`]: only names [`file_name`] makes, and never a
/// file of another account, which its access list keeps from this one.
fn sweep() -> String {
    format!(
        r"try {{
    $stale = [DateTime]::UtcNow.AddMinutes(-{STAGED_LIFETIME_MINUTES})
    Get-ChildItem -LiteralPath ([IO.Path]::GetTempPath()) -Filter 'tauminus-launch-*.json' -File -ErrorAction SilentlyContinue |
        Where-Object {{ $_.Name -cmatch '^tauminus-launch-[0-9a-f]{{32}}\.json$' -and $_.LastWriteTimeUtc -lt $stale }} |
        Remove-Item -Force -ErrorAction SilentlyContinue
}} catch {{ }}
"
    )
}

/// The environment variables that carry a local launch's fields. The
/// plan's own variables go to the process as they are. The folder is the
/// process's working directory.
///
/// # Errors
/// What [`target`] refuses, or a field over the limit of one variable.
pub(super) fn local_env(
    plan: &LaunchPlan,
    folder: Option<&str>,
) -> Result<Vec<(String, String)>, CommandError> {
    fn put_args(put: &mut dyn FnMut(&str, &str), args: &[String]) {
        put("COUNT", &args.len().to_string());
        for (index, arg) in args.iter().enumerate() {
            put(&format!("ARG_{index}"), arg);
        }
    }
    let mut fields = Vec::new();
    let mut put = |name: &str, value: &str| {
        fields.push((format!("{LAUNCH_PREFIX}{name}"), format!(".{value}")));
    };
    put("SCRIPT", &script());
    match target(plan, folder)? {
        Target::Script { program, args } => {
            put("MODE", "script");
            put("PROGRAM", program);
            put_args(&mut put, args);
        }
        Target::Network {
            program,
            args,
            line,
            batch,
            refusal,
        } => {
            put("MODE", "network");
            put("PROGRAM", program);
            put("LINE", &line);
            put("BATCH", &batch);
            put("REFUSAL", &refusal);
            put("HEAD", SHIM_HEAD);
            put("TAIL", SHIM_TAIL);
            put("SAFE", SHIM_PATH);
            put_args(&mut put, args);
        }
        Target::Batch { line } => {
            put("MODE", "batch");
            put("LINE", &line);
        }
        Target::Process { program, line } => {
            put("MODE", "process");
            put("PROGRAM", program);
            put("LINE", &line);
        }
    }
    if let Some(length) = fields
        .iter()
        .map(|(_, value)| units(value))
        .find(|&length| length > ENV_VALUE)
    {
        return Err(too_long("launch environment value", length, ENV_VALUE));
    }
    Ok(fields)
}

/// The fields of a launch over SSH as JSON. O(n) in the plan.
fn remote_data(plan: &LaunchPlan, folder: Option<&str>) -> Result<Vec<u8>, CommandError> {
    let mut data = match target(plan, folder)? {
        Target::Script { program, args } => {
            serde_json::json!({ "mode": "script", "program": program, "args": args })
        }
        Target::Network {
            program,
            args,
            line,
            batch,
            refusal,
        } => serde_json::json!({
            "mode": "network",
            "program": program,
            "args": args,
            "line": line,
            "batch": batch,
            "refusal": refusal,
            "head": SHIM_HEAD,
            "tail": SHIM_TAIL,
            "safe": SHIM_PATH,
        }),
        Target::Batch { line } => serde_json::json!({ "mode": "batch", "line": line }),
        Target::Process { program, line } => {
            serde_json::json!({ "mode": "process", "program": program, "line": line })
        }
    };
    data["folder"] = folder.into();
    data["env"] = serde_json::json!(plan.env);
    data["script"] = script().into();
    Ok(data.to_string().into_bytes())
}

/// A file name for one launch's data. It only has to be unique: the file's
/// access list keeps it to the account that wrote it.
pub(super) fn file_name() -> String {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let mut name = String::from("tauminus-launch-");
    for _ in 0..2 {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u64(COUNT.fetch_add(1, Ordering::Relaxed));
        hasher.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos()),
        );
        write!(name, "{:016x}", hasher.finish()).expect("String");
    }
    name.push_str(".json");
    name
}

fn temp_path(name: &str) -> String {
    format!("[IO.Path]::Combine([IO.Path]::GetTempPath(), '{name}')")
}

/// The launch over SSH: the agent's exec request and the staging that
/// writes its data to `name` in the host's temporary folder first. Every
/// command has the same size whatever the plan.
///
/// # Errors
/// What [`target`] refuses.
pub(super) fn remote_launch(
    plan: &LaunchPlan,
    folder: Option<&str>,
    name: &str,
) -> Result<(String, PlainStaging), CommandError> {
    let data = remote_data(plan, folder)?;
    let path = temp_path(name);
    // The transport ends complete data with the byte `1` (`atomic_stdin`):
    // data without it was cut short and is never saved. Only this account
    // may open the file, and CreateNew never takes over a file that is
    // there already.
    let sweep = sweep();
    let write = format!(
        r"$ErrorActionPreference = 'Stop'
{sweep}$path = {path}
$made = $false
try {{
    $buffer = New-Object IO.MemoryStream
    [Console]::OpenStandardInput().CopyTo($buffer)
    $bytes = $buffer.ToArray()
    if ($bytes.Length -eq 0 -or $bytes[$bytes.Length - 1] -ne 49) {{ throw 'incomplete' }}
    $security = New-Object Security.AccessControl.FileSecurity
    $security.SetAccessRuleProtection($true, $false)
    $user = [Security.Principal.WindowsIdentity]::GetCurrent().User
    $security.AddAccessRule((New-Object Security.AccessControl.FileSystemAccessRule($user, 'FullControl', 'Allow')))
    $file = New-Object IO.FileStream($path, [IO.FileMode]::CreateNew, [Security.AccessControl.FileSystemRights]::FullControl, [IO.FileShare]::None, 4096, [IO.FileOptions]::None, $security)
    $made = $true
    try {{ $file.Write($bytes, 0, $bytes.Length - 1) }} finally {{ $file.Dispose() }}
}} catch {{
    if ($made) {{ Remove-Item -LiteralPath $path -Force -ErrorAction SilentlyContinue }}
    [Console]::Error.WriteLine('Tauminus could not save the agent launch data.')
    exit 1
}}
exit 0"
    );
    // The agent reads the file and removes it before anything starts, then
    // runs the script the file holds. The file is this account's alone,
    // like the program it names.
    let read = format!(
        r"$ErrorActionPreference = 'Stop'
$path = {path}
try {{
    $p = ConvertFrom-Json ([IO.File]::ReadAllText($path, [Text.Encoding]::UTF8))
}} catch {{
    $p = $null
}} finally {{
    Remove-Item -LiteralPath $path -Force -ErrorAction SilentlyContinue
}}
if ($null -eq $p -or $p.script -isnot [string]) {{
    [Console]::Error.WriteLine('Tauminus could not read the agent launch data.')
    exit 1
}}
& ([ScriptBlock]::Create($p.script))"
    );
    let remove =
        format!("{sweep}Remove-Item -LiteralPath ({path}) -Force -ErrorAction SilentlyContinue");
    Ok((
        powershell("", &read),
        PlainStaging {
            write: powershell(" -NonInteractive", &write),
            data,
            remove: powershell(" -NonInteractive", &remove),
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use tauminus_domain::agent_launch::AgentCli;
    use tauminus_domain::agent_status::Source;

    const NAME: &str = "tauminus-launch-0123456789abcdef0123456789abcdef.json";

    /// The script path of an npm launcher whose text is `text`, relative to
    /// the launcher's folder, or `None` for any other text. The script in
    /// [`SCRIPT`] makes the same check on the host. O(n).
    fn shim_script(text: &str) -> Option<&str> {
        let target = text.strip_prefix(SHIM_HEAD)?.strip_suffix(SHIM_TAIL)?;
        let safe = !target.is_empty()
            && target.chars().all(|c| SHIM_PATH.contains(c))
            && !target.starts_with('\\')
            && !target.ends_with('\\');
        safe.then_some(target)
    }

    fn plan(program: &str, args: &[&str]) -> LaunchPlan {
        LaunchPlan {
            cli: AgentCli::Custom,
            argv: std::iter::once(program)
                .chain(args.iter().copied())
                .map(str::to_owned)
                .collect(),
            env: vec![("TAUMINUS_AGENT", "key".into())],
            status: Source::Screen,
        }
    }

    /// The script of an `-EncodedCommand`, or of a command that ends in one.
    fn script_of(command: &str) -> String {
        let bytes = STANDARD
            .decode(command.rsplit(' ').next().unwrap())
            .unwrap();
        let words = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_le_bytes(pair))
            .collect::<Vec<_>>();
        String::from_utf16(&words).unwrap()
    }

    /// The fields of a local launch as the script reads them back.
    fn fields(vars: &[(String, String)]) -> BTreeMap<String, String> {
        vars.iter()
            .map(|(name, value)| {
                (
                    name.strip_prefix(LAUNCH_PREFIX).unwrap().to_owned(),
                    value.strip_prefix('.').unwrap().to_owned(),
                )
            })
            .collect()
    }

    fn remote(
        launch: &LaunchPlan,
        folder: Option<&str>,
    ) -> (String, PlainStaging, serde_json::Value) {
        let (command, staging) = remote_launch(launch, folder, NAME).unwrap();
        let data = serde_json::from_slice(&staging.data).unwrap();
        (command, staging, data)
    }

    #[test]
    fn crt_words_keep_quotes_empty_words_and_trailing_slashes() {
        assert_eq!(windows_word(""), "\"\"");
        assert_eq!(
            windows_word("quoted \"text\" and a trailing slash\\"),
            "\"quoted \\\"text\\\" and a trailing slash\\\\\""
        );
    }

    #[test]
    fn batch_words_are_quoted_as_the_standard_library_does() {
        let word = |text: &str| {
            let mut line = String::new();
            batch_word(&mut line, text);
            line
        };
        assert_eq!(word("--model"), "--model");
        assert_eq!(word(""), "\"\"");
        assert_eq!(
            word("Use 100% of the input"),
            "\"Use 100%%cd:~,% of the input\""
        );
        assert_eq!(word("%PATH%"), "\"%%cd:~,%PATH%%cd:~,%\"");
        assert_eq!(word("say \"hi\""), "\"say \"\"hi\"\"\"");
        assert_eq!(word(r"C:\dir\"), r#""C:\dir\\""#);
        assert_eq!(word("a&b|c<d>e^f!g"), "\"a&b|c<d>e^f!g\"");
    }

    #[test]
    fn a_batch_launcher_takes_a_percent_sign_and_refuses_only_a_line_break() {
        let argument = "Use 100% of the input";
        let launch = plan(r"C:\npm\claude.cmd", &["--append-system-prompt", argument]);
        assert_eq!(
            target(&launch, None).unwrap(),
            Target::Batch {
                line: r#"/e:ON /v:OFF /d /c ""C:\npm\claude.cmd" --append-system-prompt "Use 100%%cd:~,% of the input"""#.into()
            }
        );
        let error = target(&plan(r"C:\npm\claude.cmd", &["two\nlines"]), None).unwrap_err();
        assert!(!error.message.contains("two"));
    }

    /// What cmd-shim 6.0.3 (npm 10) writes for a global install of a
    /// package whose bin is `bin/codex.js` with `#!/usr/bin/env node`:
    /// `<prefix>\codex.cmd`. cmd-shim 8.0.0 (npm 11) writes the same bytes.
    const GLOBAL_SHIM: &str = "@ECHO off\r\nGOTO start\r\n:find_dp0\r\nSET dp0=%~dp0\r\nEXIT /b\r\n:start\r\nSETLOCAL\r\nCALL :find_dp0\r\n\r\nIF EXIST \"%dp0%\\node.exe\" (\r\n  SET \"_prog=%dp0%\\node.exe\"\r\n) ELSE (\r\n  SET \"_prog=node\"\r\n  SET PATHEXT=%PATHEXT:;.JS;=;%\r\n)\r\n\r\nendLocal & goto #_undefined_# 2>NUL || title %COMSPEC% & \"%_prog%\"  \"%dp0%\\node_modules\\@openai\\codex\\bin\\codex.js\" %*\r\n";

    #[test]
    fn npm_launchers_parse_only_in_their_exact_form() {
        // A global install and a project's `node_modules\.bin`.
        assert_eq!(
            shim_script(GLOBAL_SHIM),
            Some(r"node_modules\@openai\codex\bin\codex.js")
        );
        let local = GLOBAL_SHIM.replace(
            r"node_modules\@openai\codex\bin\codex.js",
            r"..\@google\gemini-cli\dist\index.js",
        );
        assert_eq!(
            shim_script(&local),
            Some(r"..\@google\gemini-cli\dist\index.js")
        );
        let target = r#""%dp0%\node_modules\@openai\codex\bin\codex.js" %*"#;
        // What cmd-shim writes for other shebangs, which runs more than
        // node and the script.
        let shebang_args = GLOBAL_SHIM.replace(r#""%_prog%"  "#, r#""%_prog%" --no-warnings "#);
        let shebang_vars = GLOBAL_SHIM.replace(
            "CALL :find_dp0\r\n",
            "CALL :find_dp0\r\n@SET NODE_ENV=production\r\n",
        );
        let shell = GLOBAL_SHIM
            .replace(r"%dp0%\node.exe", r"%dp0%\/bin/sh.exe")
            .replace(r#""_prog=node""#, r#""_prog=/bin/sh""#);
        let native = format!(
            "@ECHO off\r\nGOTO start\r\n:find_dp0\r\nSET dp0=%~dp0\r\nEXIT /b\r\n:start\r\nSETLOCAL\r\nCALL :find_dp0\r\n{}\r\n",
            target.replace(r#"codex.js" %*"#, r#"codex.exe"   %*"#)
        );
        for (case, text) in [
            ("shebang arguments", shebang_args),
            ("shebang variables", shebang_vars),
            ("a shell script", shell),
            ("a native target", native),
            ("line feeds only", GLOBAL_SHIM.replace("\r\n", "\n")),
            ("a line after it", format!("{GLOBAL_SHIM}echo more\r\n")),
            ("a byte order mark", format!("\u{feff}{GLOBAL_SHIM}")),
            (
                "a hand-written launcher",
                "@echo off\r\nnode \"%~dp0cli.js\" %*\r\n".into(),
            ),
            (
                "no script",
                GLOBAL_SHIM.replace(r"node_modules\@openai\codex\bin\codex.js", ""),
            ),
            (
                "an expanded name",
                GLOBAL_SHIM.replace("codex.js", "%PATH%.js"),
            ),
            ("a delayed name", GLOBAL_SHIM.replace("codex.js", "!x!.js")),
            (
                "a quote",
                GLOBAL_SHIM.replace("codex.js", r#"codex.js" & calc & ""#),
            ),
            (
                "another drive",
                GLOBAL_SHIM.replace(r"node_modules\@openai", r"C:\x"),
            ),
            (
                "a trailing backslash",
                GLOBAL_SHIM.replace("codex.js", "codex\\"),
            ),
            (
                "a leading backslash",
                GLOBAL_SHIM.replace(r"node_modules\@openai", r"\x"),
            ),
            (
                "a non-ASCII name",
                GLOBAL_SHIM.replace("codex.js", "c\u{f3}dex.js"),
            ),
        ] {
            assert_eq!(shim_script(&text), None, "{case}");
        }
    }

    /// Words with every character cmd.exe treats specially, an empty word
    /// and a trailing backslash.
    const NETWORK_WORDS: [&str; 7] = [
        "",
        "say \"hi\"",
        "trailing\\",
        "100% %PATH% ^&|<>!",
        "!PATH! ^^ \"&\" (x)",
        "two words",
        "%%cd:~,%",
    ];

    #[test]
    fn a_batch_launcher_in_a_network_folder_carries_the_drive_letter_command_line() {
        let line = native_line(&NETWORK_WORDS.map(str::to_owned));
        assert_eq!(
            line,
            r#""" "say \"hi\"" "trailing\\" "100% %PATH% ^&|<>!" "!PATH! ^^ \"&\" (x)" "two words" "%%cd:~,%""#
        );
        for program in [r"C:\npm\codex.cmd", r"C:\Tools\Agent.BAT"] {
            let launch = plan(program, &NETWORK_WORDS);
            // What cmd.exe runs from a drive letter, byte for byte.
            let Target::Batch { line: drive } = target(&launch, Some(r"C:\Work")).unwrap() else {
                panic!("batch");
            };
            assert_eq!(drive, batch_line(program, &launch.argv[1..]).unwrap());
            assert_eq!(fields(&local_env(&launch, None).unwrap())["MODE"], "batch");
            for folder in [r"\\files\projects\app", "//files/projects/app"] {
                let local = fields(&local_env(&launch, Some(folder)).unwrap());
                assert_eq!(local["MODE"], "network");
                assert_eq!(local["PROGRAM"], program);
                assert_eq!(local["LINE"], line);
                assert_eq!(local["BATCH"], drive);
                assert_eq!(local["REFUSAL"], "");
                assert_eq!(local["COUNT"], NETWORK_WORDS.len().to_string());
                for (index, word) in NETWORK_WORDS.iter().enumerate() {
                    assert_eq!(local[&format!("ARG_{index}")], *word);
                }
                let (_, _, data) = remote(&launch, Some(folder));
                assert_eq!(data["mode"], "network");
                assert_eq!(data["program"], program);
                assert_eq!(data["line"], line.as_str());
                assert_eq!(data["batch"], drive.as_str());
                assert_eq!(data["refusal"], "");
                assert_eq!(data["args"], serde_json::json!(NETWORK_WORDS));
                assert_eq!(data["folder"], folder);
            }
        }
        // PowerShell and a native executable keep a network folder as they are.
        for (program, mode) in [
            (r"C:\Tools\codex.exe", "process"),
            (r"C:\Tools\codex.ps1", "script"),
        ] {
            let (_, _, data) = remote(&plan(program, &[]), Some(r"\\files\app"));
            assert_eq!(data["mode"], mode);
            assert_eq!(data["program"], program);
        }
        // The outer line keeps room for the quoted cmd.exe.
        let long = "x".repeat(CMD_LINE - 40);
        let launch = plan(r"C:\a.cmd", &[&long]);
        assert!(target(&launch, Some(r"C:\Work")).is_ok());
        let Target::Network { batch, refusal, .. } = target(&launch, Some(r"\\files\app")).unwrap()
        else {
            panic!("network");
        };
        assert_eq!(batch, "");
        assert!(refusal.contains("characters") && !refusal.contains("xxx"));
    }

    /// A multi-line prompt and a long argument of `%` signs: a native
    /// executable takes both, cmd.exe neither in a network folder.
    fn node_only_words() -> [String; 3] {
        [
            "--append-system-prompt".into(),
            "first line\nsecond line".into(),
            "%".repeat(1_000),
        ]
    }

    #[test]
    fn a_network_folder_checks_cmd_exe_s_limits_only_where_cmd_exe_runs() {
        let words = node_only_words();
        let words = words.each_ref().map(String::as_str);
        let launch = plan(r"C:\npm\codex.cmd", &words);
        // From a drive letter cmd.exe always runs it: refused up front.
        let lines = target(&plan(r"C:\npm\codex.cmd", &words[..2]), None).unwrap_err();
        assert!(lines.message.contains("line break"));
        assert!(local_env(&launch, Some(r"C:\Work")).is_err());
        assert!(remote_launch(&launch, Some(r"C:\Work"), NAME).is_err());
        let percents = plan(r"C:\npm\codex.cmd", &[words[2]]);
        assert!(target(&percents, None).is_ok());
        let Target::Network { refusal, .. } = target(&percents, Some(r"\\files\app")).unwrap()
        else {
            panic!("network");
        };
        assert!(refusal.contains("batch command of 8") && !refusal.contains('%'));
        // In a network folder the launch starts, the words travel to node
        // unchanged, and the refusal waits for the host to choose cmd.exe.
        for folder in [r"\\files\app", "//files/app"] {
            let local = fields(&local_env(&launch, Some(folder)).unwrap());
            let (_, _, data) = remote(&launch, Some(folder));
            assert_eq!(local["MODE"], "network");
            assert_eq!(data["mode"], "network");
            assert_eq!(local["LINE"], native_line(&launch.argv[1..]));
            assert_eq!(data["line"], local["LINE"].as_str());
            for (index, word) in words.iter().enumerate() {
                assert_eq!(local[&format!("ARG_{index}")], *word);
            }
            assert_eq!(data["args"], serde_json::json!(words));
            assert_eq!(local["BATCH"], "");
            assert_eq!(data["batch"], "");
            // The sentence a drive letter gives, without the words.
            assert_eq!(local["REFUSAL"], lines.message);
            assert_eq!(data["refusal"], lines.message.as_str());
            assert!(!local["REFUSAL"].contains("second"));
        }
        // The host prints it only in the branch of rule 2, before the
        // record, the letter or cmd.exe; rule 1 never reads it.
        let script = script();
        assert_eq!(script.matches("$p.refusal").count(), 2);
        let node = script.find("if ($node) {").unwrap();
        let other = script
            .find("} else {\n            if ($p.refusal) {")
            .unwrap();
        let refuse = script
            .find("if ($p.refusal) {\n                [Console]::Error.WriteLine($p.refusal)\n                exit 1\n            }")
            .unwrap();
        let record = script.find("$record = [IO.Path]::Combine(").unwrap();
        let start = script.find("[Diagnostics.Process]::Start($start)").unwrap();
        assert!(node < other && other < refuse && refuse < record && record < start);
        assert!(LOCAL_FIELDS.contains("refusal = Take 'REFUSAL'"));
    }

    #[test]
    fn the_outer_cmd_runs_the_drive_letter_line_without_parsing_it_again() {
        // cmd.exe reads `%` and `^` before it splits the line; the outer line
        // has neither, and no `call`, which would expand `%` once more.
        assert!(!OUTER.contains(['%', '^', '\'']));
        assert!(!OUTER.to_ascii_lowercase().contains("call"));
        assert!(OUTER.starts_with(r#"/d /e:ON /v:ON /s /c ""#) && OUTER.ends_with(r#")""#));
        // The folder is current through a mapped letter, the record gets
        // that letter only once `pushd` succeeded, and the batch launcher
        // runs as from a drive letter: the quoted cmd.exe and its line, each
        // a value of its own.
        let pushd = OUTER.find(r#"pushd "!TAUMINUS_LAUNCH_DIR!" && ("#).unwrap();
        let record = OUTER
            .find(r#">>"!TAUMINUS_LAUNCH_RECORD!" echo(!CD:~0,2!&"#)
            .unwrap();
        let run = OUTER
            .find("& !TAUMINUS_LAUNCH_CMD! !TAUMINUS_LAUNCH_LINE!&")
            .unwrap();
        let code = OUTER
            .find(r#"set "TAUMINUS_LAUNCH_CODE=!errorlevel!"&"#)
            .unwrap();
        // `popd` runs whatever the batch launcher's end, then marks the
        // record: from then on the letter is no longer the launch's.
        let popd = OUTER
            .find(r#"& popd& >>"!TAUMINUS_LAUNCH_RECORD!" echo(popd& exit"#)
            .unwrap();
        let exit = OUTER.find("exit !TAUMINUS_LAUNCH_CODE!)").unwrap();
        assert!(pushd < record && record < run && run < code && code < popd && popd < exit);
        // Every variable it reads is one the script sets, and clears after.
        let mut read = OUTER
            .split('!')
            .filter_map(|part| part.strip_prefix(LAUNCH_PREFIX))
            .filter(|name| *name != "CODE")
            .collect::<Vec<_>>();
        read.sort_unstable();
        read.dedup();
        // The script sets exactly these, in `$outer`.
        let set = ["CMD", "DIR", "LINE", "RECORD"];
        assert_eq!(read, set);
        let script = script();
        assert!(script.contains(
            r#"$outer = @{ DIR = $folder; CMD = '"' + $cmd + '"'; LINE = $p.batch; RECORD = $record }"#
        ));
        assert!(script.contains("foreach ($name in $outer.Keys) { [Environment]::SetEnvironmentVariable('TAUMINUS_LAUNCH_' + $name, $null, 'Process') }"));
        // cmd.exe is the system's, never one in the project folder, and it
        // starts outside the network folder it cannot start in.
        assert!(
            script.contains("$cmd = [IO.Path]::Combine([Environment]::SystemDirectory, 'cmd.exe')")
        );
        assert!(script.contains(&format!("$line = '{OUTER}'")));
        assert!(script.contains("$folder = [Environment]::SystemDirectory"));
        // What the outer cmd.exe starts once the values expand is what a
        // drive letter starts: the same program and the same line.
        let launch = plan(r"C:\npm\codex.cmd", &NETWORK_WORDS);
        let Target::Network { batch, .. } = target(&launch, Some(r"\\f\a")).unwrap() else {
            panic!("network");
        };
        let Target::Batch { line } = target(&launch, None).unwrap() else {
            panic!("batch");
        };
        let system = r"C:\Windows\system32\cmd.exe";
        let outer = OUTER
            .replace("!TAUMINUS_LAUNCH_CMD!", &format!("\"{system}\""))
            .replace("!TAUMINUS_LAUNCH_LINE!", &batch);
        assert!(outer.contains(&format!("& \"{system}\" {line}&")));
    }

    #[test]
    fn the_host_checks_npm_launchers_as_the_parser_does() {
        // The template travels with the fields, exactly, on both transports.
        let launch = plan(r"C:\npm\codex.cmd", &["--model", "o4"]);
        let local = fields(&local_env(&launch, Some(r"\\files\app")).unwrap());
        let (_, _, remote) = remote(&launch, Some(r"\\files\app"));
        for (name, key, value) in [
            ("HEAD", "head", SHIM_HEAD),
            ("TAIL", "tail", SHIM_TAIL),
            ("SAFE", "safe", SHIM_PATH),
        ] {
            assert_eq!(local[name], value);
            assert_eq!(remote[key], value);
        }
        assert_eq!(
            format!(
                "{SHIM_HEAD}{}{SHIM_TAIL}",
                r"node_modules\@openai\codex\bin\codex.js"
            ),
            GLOBAL_SHIM
        );
        assert!(SHIM_BYTES > GLOBAL_SHIM.len());
        let script = script();
        assert!(script.contains(&format!("$file.Length -le {SHIM_BYTES}")));
        // The same tests as `shim_script`, ordinal, before anything starts.
        for check in [
            "$rest = $text.Length - $p.head.Length - $p.tail.Length",
            "$rest -gt 0 -and $text.StartsWith($p.head, 'Ordinal') -and $text.EndsWith($p.tail, 'Ordinal')",
            "$target = $text.Substring($p.head.Length, $rest)",
            r"if ($target -and -not $target.Trim($p.safe.ToCharArray()) -and -not $target.StartsWith('\') -and -not $target.EndsWith('\'))",
        ] {
            assert!(script.contains(check), "{check}");
        }
        // node.exe beside the launcher, else the first on PATH that is a
        // native executable; never a .js file, never the current folder.
        assert!(script.contains(r"$node = $dp0 + '\node.exe'"));
        assert!(script.contains("$_ -ne '.js'"));
        assert!(
            script.contains(
                "if ([IO.Path]::GetExtension($node) -notin '.exe', '.com') { $node = '' }"
            )
        );
        // Node sees the script as the launcher passes it, then the words.
        // Without a template or a node.exe the batch launcher itself runs.
        let node = script.find("if ($node) {").unwrap();
        let other = script
            .find("} else {\n            if ($p.refusal)")
            .unwrap();
        assert!(node < other);
        assert!(script[node..other].contains(r#"$line = '"' + $dp0 + '\' + $target + '"'"#));
        assert!(script[node..other].contains("if ($p.line) { $line += ' ' + $p.line }"));
        assert!(script.contains("$start.FileName = $program"));
        assert!(script.contains("$start.Arguments = $line"));
    }

    /// The letter a record's owner removes, from the record's text and the
    /// network drives mapped now as (letter, share), or `None`. The
    /// function in [`RELEASE`] decides the same way. O(n).
    fn release(text: &str, drives: &[(&str, &str)]) -> Option<String> {
        let lines = text.lines().collect::<Vec<_>>();
        let [share, letter] = lines[..] else {
            return None;
        };
        let bytes = letter.as_bytes();
        let letter_like = bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
        (letter_like
            && drives.iter().any(|(mapped, mapped_share)| {
                mapped.eq_ignore_ascii_case(letter) && mapped_share.eq_ignore_ascii_case(share)
            }))
        .then(|| letter.to_owned())
    }

    #[test]
    fn only_the_owner_of_a_mapping_removes_it_and_only_before_popd() {
        let share = r"\\files\projects";
        let drives = [("Z:", share), ("Y:", r"\\other\share")];
        // The outer cmd.exe mapped Z: and was killed before `popd`.
        let killed = format!("{share}\r\nZ:\r\n");
        assert_eq!(release(&killed, &drives), Some("Z:".into()));
        assert_eq!(release(&killed.to_lowercase(), &drives), Some("z:".into()));
        // `popd` ran, so the letter is no longer the launch's.
        assert_eq!(release(&format!("{killed}popd\r\n"), &drives), None);
        // The letter is free again, or maps another share now.
        assert_eq!(release(&killed, &[]), None);
        assert_eq!(release(&killed, &[("Z:", r"\\files\other")]), None);
        assert_eq!(release(&format!("{share}\r\nY:\r\n"), &drives), None);
        // `pushd` mapped nothing, or the text is not a record.
        assert_eq!(release(&format!("{share}\r\n"), &drives), None);
        assert_eq!(release("", &drives), None);
        assert_eq!(release(&format!("{share}\r\nZ:\\x\r\n"), &drives), None);
        for check in [
            "if ($lines.Count -ne 2 -or $lines[1] -notmatch '^[A-Z]:$') { return }",
            "$drives = @($network.EnumNetworkDrives())",
            "if ($drives[$i] -eq $lines[1] -and $drives[$i + 1] -eq $lines[0]) { $mapped = $true }",
            "if (-not $mapped) { return }",
            // Not forced: a letter a process still uses is tried again, then
            // left.
            "try { $network.RemoveNetworkDrive($lines[1], $false, $false); return } catch { Start-Sleep -Milliseconds 500 }",
        ] {
            assert!(RELEASE.contains(check), "{check}");
        }
        // No launch looks at another launch's records or letters: the
        // script acts on its own record, after its own outer cmd.exe.
        let script = script();
        assert!(!script.contains("tauminus-drive-*") && !script.contains("Get-ChildItem"));
        assert_eq!(script.matches("Release-Drive $lines").count(), 1);
        let write = script
            .find(r"$share = [Text.Encoding]::UTF8.GetBytes([regex]::Match($folder, '^\\\\[^\\]+\\[^\\]+').Value")
            .unwrap();
        for check in [
            "$security.SetAccessRuleProtection($true, $false)",
            "$stream = New-Object IO.FileStream($record, [IO.FileMode]::CreateNew,",
        ] {
            assert!(script[..write + 400].contains(check), "{check}");
        }
        let start = script.find("[Diagnostics.Process]::Start($start)").unwrap();
        let wait = script.find("$process.WaitForExit()").unwrap();
        let read = script
            .find("try { $lines = @([IO.File]::ReadAllLines($record)) } catch { }")
            .unwrap();
        let remove = script
            .find("Remove-Item -LiteralPath $record -Force -ErrorAction SilentlyContinue")
            .unwrap();
        let unmap = script.find("Release-Drive $lines").unwrap();
        assert!(write < start && start < wait && wait < read && read < remove && remove < unmap);
    }

    #[test]
    fn a_guardian_outside_the_console_owns_the_mapping_when_the_script_is_killed() {
        let script = script();
        let guard = guard_command();
        // The script starts it right after the outer cmd.exe, without a
        // window and with a console of its own, so a stop that ends the
        // script and closes the pseudo console leaves it running.
        let start = script.find("[Diagnostics.Process]::Start($start)").unwrap();
        let begin = script
            .find("$guard = New-Object Diagnostics.ProcessStartInfo")
            .unwrap();
        let end = script
            .find("$null = [Diagnostics.Process]::Start($guard)")
            .unwrap();
        let wait = script.find("$process.WaitForExit()").unwrap();
        assert!(start < begin && begin < end && end < wait);
        let starts = &script[begin..end];
        for check in [
            "$guard.UseShellExecute = $false",
            "$guard.CreateNoWindow = $true",
            "$guard.FileName = [IO.Path]::Combine($PSHOME, 'powershell.exe')",
            &format!(
                "$guard.Arguments = '-NoLogo -NoProfile -NonInteractive -EncodedCommand {guard}'"
            ),
            "CMD = [string]$process.Id; CMD_START = [string]$process.StartTime.ToFileTimeUtc()",
            "LOADER = [string]$me.Id; LOADER_START = [string]$me.StartTime.ToFileTimeUtc()",
            "$guard.EnvironmentVariables['TAUMINUS_GUARD_' + $name] = $watch[$name]",
        ] {
            assert!(starts.contains(check), "{check}");
        }
        // The script fails no launch when the guardian cannot start.
        assert!(script[end..wait].contains("} catch { }"));
        // It waits for the outer cmd.exe, then lets the living script act
        // alone; a record still there then is its own, removed before the
        // letter, so the two never act on one record.
        let text = script_of(&guard);
        assert!(text.starts_with("$ErrorActionPreference = 'Stop'\nfunction Release-Drive("));
        let release = text.find("function Release-Drive").unwrap();
        let named = text
            .find("if ($found.StartTime.ToFileTimeUtc() -eq [long] $started) { return $found }")
            .unwrap();
        let batch = text.find("if ($batch) { $batch.WaitForExit() }").unwrap();
        let loader = text
            .find("while ($loader -and -not $loader.HasExited -and [IO.File]::Exists($record)) { Start-Sleep -Milliseconds 200 }")
            .unwrap();
        let read = text
            .find("$lines = @([IO.File]::ReadAllLines($record))")
            .unwrap();
        let remove = text
            .find("Remove-Item -LiteralPath $record -Force\n")
            .unwrap();
        let unmap = text.find("Release-Drive $lines").unwrap();
        assert!(release < named && named < batch && batch < loader);
        assert!(loader < read && read < remove && remove < unmap);
        // Each process is held from the moment it is named.
        assert!(text.contains("$null = $found.Handle"));
        // It fits the command line of the process that starts it, and any
        // shell's.
        assert!(guard.len() <= CMD_LINE, "{}", guard.len());
    }

    #[test]
    fn a_launcher_pushd_cannot_map_falls_back_to_powershell_only_under_its_policy() {
        let script = script();
        let after = &script[script.find("$process.WaitForExit()").unwrap()..];
        // Only when no letter was recorded, so the batch launcher never ran.
        let unmapped = after
            .find("if ($null -ne $lines -and $lines.Count -lt 2) {\n            $companion")
            .unwrap();
        let companion = after
            .find("$companion = [IO.Path]::ChangeExtension($p.program, '.ps1')")
            .unwrap();
        let policy = after
            .find("[IO.File]::Exists($companion) -and [string](Get-ExecutionPolicy) -notin 'Restricted', 'Undefined'")
            .unwrap();
        let run = after.find("& $companion @words").unwrap();
        let refuse = after
            .find(&format!("[Console]::Error.WriteLine('{NO_DRIVE}')"))
            .unwrap();
        assert!(unmapped < companion && companion < policy && policy < run && run < refuse);
        // The policy is read, never set.
        assert!(!script.contains("Set-ExecutionPolicy") && !script.contains(" -ExecutionPolicy"));
        assert!(!NO_DRIVE.contains('\''));
    }

    #[test]
    fn every_staging_sweeps_launch_files_left_past_their_lifetime() {
        let (command, staging, _) = remote(&plan(r"C:\a.exe", &[]), None);
        // As the commands carry it, without indentation.
        let sweep = sweep()
            .lines()
            .map(str::trim_start)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(sweep.contains(&format!("AddMinutes(-{STAGED_LIFETIME_MINUTES})")));
        // Only the names `file_name` makes, under this account's temp folder.
        assert!(sweep.contains("[IO.Path]::GetTempPath()"));
        assert!(sweep.contains(r"-cmatch '^tauminus-launch-[0-9a-f]{32}\.json$'"));
        let pattern = |name: &str| {
            name.strip_prefix("tauminus-launch-")
                .and_then(|rest| rest.strip_suffix(".json"))
                .is_some_and(|hex| {
                    hex.len() == 32 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                })
        };
        assert!(pattern(&file_name()));
        assert!(pattern(NAME));
        // The next staging and every cleanup sweep before they touch their
        // own file; the agent's own read does not, so it never races a
        // launch that is still opening.
        let write = script_of(&staging.write);
        assert!(write.find(&sweep).unwrap() < write.find("$path =").unwrap());
        assert!(script_of(&staging.remove).starts_with(&sweep));
        assert!(!script_of(&command).contains(&sweep));
    }

    #[test]
    fn local_fields_round_trip_every_word_once() {
        let words = ["", "two words", "say \"hi\"", "trailing\\", "100% $(x) '@"];
        let script = fields(&local_env(&plan(r"C:\Tools\tool.ps1", &words), None).unwrap());
        assert_eq!(script["MODE"], "script");
        assert_eq!(script["PROGRAM"], r"C:\Tools\tool.ps1");
        assert_eq!(script["COUNT"], words.len().to_string());
        for (index, word) in words.iter().enumerate() {
            assert_eq!(script[&format!("ARG_{index}")], *word);
        }
        let native = fields(&local_env(&plan(r"C:\Tools\tool.exe", &words), None).unwrap());
        assert_eq!(native["MODE"], "process");
        assert_eq!(
            native["LINE"],
            words
                .iter()
                .map(|w| windows_word(w))
                .collect::<Vec<_>>()
                .join(" ")
        );
        // An empty field still has a variable.
        assert!(
            local_env(&plan(r"C:\Tools\tool.ps1", &[""]), None)
                .unwrap()
                .iter()
                .all(|(_, value)| !value.is_empty())
        );
        // The plan's variables go to the process as they are, not here.
        assert!(native.keys().all(|name| name != "TAUMINUS_AGENT"));
    }

    #[test]
    fn remote_data_round_trips_and_no_command_carries_it() {
        let marker = "only-once-marker";
        let words = [
            marker,
            "it's $(not) run'@\u{2028}'@",
            "two\nlines",
            "\"quoted\"",
        ];
        let (command, staging, data) =
            remote(&plan(r"C:\Tools\tool.ps1", &words), Some(r"C:\Work"));
        assert_eq!(data["mode"], "script");
        assert_eq!(data["args"], serde_json::json!(words));
        assert_eq!(data["env"][0], serde_json::json!(["TAUMINUS_AGENT", "key"]));
        let (_, _, native) = remote(&plan(r"C:\Tools\tool.exe", &words), None);
        assert_eq!(
            native["line"],
            words
                .iter()
                .map(|w| windows_word(w))
                .collect::<Vec<_>>()
                .join(" ")
        );
        assert_eq!(
            String::from_utf8_lossy(&staging.data)
                .matches(marker)
                .count(),
            1
        );
        for command in [&command, &staging.write, &staging.remove] {
            let script = script_of(command);
            assert!(!script.contains(marker));
            assert!(script.contains(NAME));
        }
        assert!(!script_of(&local_command()).contains(marker));
    }

    #[test]
    fn the_remote_commands_have_one_size_whatever_the_plan() {
        let small = remote_launch(&plan(r"C:\a.exe", &[]), None, NAME).unwrap();
        let quotes = "\"".repeat(MAX_ARG_BYTES);
        let large = remote_launch(&plan(r"C:\a.exe", &[&quotes]), Some(r"C:\Work"), NAME).unwrap();
        assert_eq!(small.0.len(), large.0.len());
        assert_eq!(small.1.write, large.1.write);
        assert_eq!(small.1.remove, large.1.remove);
        // Every command fits cmd.exe, the shell Windows `OpenSSH` runs it
        // with; the local one too, though it starts without cmd.exe.
        for command in [&large.0, &large.1.write, &large.1.remove] {
            assert!(command.len() <= CMD_LINE, "{}", command.len());
        }
        assert!(local_command().len() <= CMD_LINE);
        // The script travels with the fields on both transports.
        let script = script();
        assert!(units(&script) <= ENV_VALUE);
        let data = serde_json::from_slice::<serde_json::Value>(&large.1.data).unwrap();
        assert_eq!(data["script"], script.as_str());
        let local = fields(&local_env(&plan(r"C:\a.exe", &[]), None).unwrap());
        assert_eq!(local["SCRIPT"], script);
        assert!(script_of(&local_command()).ends_with("& ([ScriptBlock]::Create($p.script))"));
        // The file is created for this account alone, read once, and its
        // script runs only after it is gone.
        let write = script_of(&large.1.write);
        assert!(write.contains("[IO.FileMode]::CreateNew"));
        assert!(write.contains("SetAccessRuleProtection($true, $false)"));
        let read = script_of(&large.0);
        assert!(read.contains("} finally {\nRemove-Item -LiteralPath $path"));
        assert!(read.ends_with("& ([ScriptBlock]::Create($p.script))"));
    }

    #[test]
    fn file_names_are_unique_and_need_no_quoting() {
        let first = file_name();
        let second = file_name();
        assert_ne!(first, second);
        for name in [first, second] {
            let middle = name
                .strip_prefix("tauminus-launch-")
                .and_then(|rest| rest.strip_suffix(".json"))
                .unwrap();
            assert_eq!(middle.len(), 32);
            assert!(middle.bytes().all(|b| b.is_ascii_hexdigit()));
        }
    }

    #[test]
    fn the_largest_accepted_arguments_fit_both_transports() {
        // The cases of the review: 8,180 quote marks on This computer, 4,000
        // bytes of ASCII on a saved host.
        let review_quotes = "\"".repeat(8_180);
        let review_ascii = "x".repeat(4_000);
        // What Settings accepts at most, in one word and in many.
        let longest = "\"".repeat(MAX_ARG_BYTES);
        let piece = "\"".repeat(MAX_ARG_BYTES / MAX_ARGS);
        let cases: [Vec<&str>; 4] = [
            vec![&review_quotes],
            vec![&review_ascii],
            vec![&longest],
            vec![&piece; MAX_ARGS],
        ];
        for args in cases {
            assert!(
                tauminus_domain::agent_launch::validate_arg_list(
                    &args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>()
                )
                .is_ok()
            );
            let launch = plan(r"C:\Program Files\agent\agent.exe", &args);
            let vars = local_env(&launch, Some(r"C:\Work")).unwrap();
            assert!(vars.iter().all(|(_, value)| units(value) <= ENV_VALUE));
            let line = &fields(&vars)["LINE"];
            assert!(units(line) <= PROCESS_LINE);
            let (_, _, data) = remote(&launch, Some(r"C:\Work"));
            assert_eq!(data["line"], line.as_str());
        }
    }

    #[test]
    fn launches_over_a_limit_are_refused_by_size_without_their_contents() {
        let quotes = "\"".repeat(MAX_ARG_BYTES);
        let percents = "%".repeat(2000);
        for launch in [
            // Every quote mark needs a backslash before it on the command line.
            plan(r"C:\a.exe", &[&quotes, &quotes, &quotes]),
            plan(r"C:\a.cmd", &[&percents]),
        ] {
            for error in [
                local_env(&launch, None).unwrap_err(),
                remote_launch(&launch, None, NAME).unwrap_err(),
            ] {
                let message = error.message;
                assert!(message.contains("characters"), "{message}");
                assert!(!message.contains("%%") && !message.contains("\"\""));
            }
        }
    }

    /// The execution policy of every launch here: one that runs no script
    /// file, as on a Windows client that was never changed.
    #[cfg(windows)]
    const NO_SCRIPTS: (&str, &str) = ("PSExecutionPolicyPreference", "Restricted");

    #[cfg(windows)]
    fn spawn_local(launch: &LaunchPlan, folder: &std::path::Path) -> std::process::Child {
        std::process::Command::new("powershell.exe")
            .args(["-NoLogo", "-NoProfile", "-EncodedCommand", &local_command()])
            .envs(local_env(launch, folder.to_str()).unwrap())
            .env(NO_SCRIPTS.0, NO_SCRIPTS.1)
            .current_dir(folder)
            .spawn()
            .unwrap()
    }

    #[cfg(windows)]
    fn run_local(launch: &LaunchPlan, folder: &std::path::Path) -> std::process::ExitStatus {
        spawn_local(launch, folder).wait().unwrap()
    }

    /// Runs a launch as Windows `OpenSSH` would: each request through
    /// `cmd.exe /c`, the staging with its data on stdin.
    #[cfg(windows)]
    fn run_remote(launch: &LaunchPlan, folder: &std::path::Path) -> std::process::ExitStatus {
        use std::io::Write as _;
        use std::os::windows::process::CommandExt as _;
        let shell = |command: &str| {
            let mut shell = std::process::Command::new("cmd.exe");
            shell
                .raw_arg("/c")
                .raw_arg(command)
                .env(NO_SCRIPTS.0, NO_SCRIPTS.1);
            shell
        };
        let name = file_name();
        let (command, staging) =
            remote_launch(launch, Some(folder.to_str().unwrap()), &name).unwrap();
        let mut write = shell(&staging.write)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = write.stdin.take().unwrap();
        // The SSH transport ends complete data with `1`.
        stdin.write_all(&staging.data).unwrap();
        stdin.write_all(b"1").unwrap();
        drop(stdin);
        assert!(write.wait().unwrap().success());
        let status = shell(&command).status().unwrap();
        assert!(!std::env::temp_dir().join(&name).exists());
        status
    }

    #[cfg(windows)]
    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("tauminus-plain-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("work")).unwrap();
        dir
    }

    #[cfg(windows)]
    #[test]
    fn a_batch_launcher_receives_percent_signs_literally() {
        let _launches = one_launcher();
        let dir = scratch("percent");
        let script = dir.join("echo.cmd");
        std::fs::write(&script, "@echo off\r\n>\"%~dp0out.txt\" echo(%*\r\n").unwrap();
        let argument = "Use 100% of %PATH% now";
        let script = script.to_str().unwrap();
        assert!(run_local(&plan(script, &["--append-system-prompt", argument]), &dir).success());
        let echoed = std::fs::read_to_string(dir.join("out.txt")).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            echoed.trim_end(),
            format!("--append-system-prompt \"{argument}\"")
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_batch_launcher_runs_in_the_project_folder() {
        let _launches = one_launcher();
        let dir = scratch("folder");
        let work = dir.join("work");
        let script = dir.join("cd.cmd");
        std::fs::write(&script, "@echo off\r\n>>\"%~dp0cd.txt\" echo(%CD%\r\n").unwrap();
        let launch = plan(script.to_str().unwrap(), &[]);
        assert!(run_local(&launch, &work).success());
        assert!(run_remote(&launch, &work).success());
        let seen = std::fs::read_to_string(dir.join("cd.txt")).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let seen = seen.lines().collect::<Vec<_>>();
        assert_eq!(seen.len(), 2);
        for line in seen {
            assert!(line.eq_ignore_ascii_case(work.to_str().unwrap()), "{line}");
        }
    }

    /// Starts Windows `PowerShell`, a native executable, with `last` as its
    /// last word; it exits 0 only when that word arrived unchanged.
    #[cfg(windows)]
    fn receives(run: impl Fn(&LaunchPlan) -> std::process::ExitStatus, mark: char, count: usize) {
        let root = std::env::var("SystemRoot").unwrap();
        let powershell = format!(r"{root}\System32\WindowsPowerShell\v1.0\powershell.exe");
        // `-Command` joins the words; the last one is a comment there.
        let last = format!("#{}", mark.to_string().repeat(count - 1));
        let check = format!(
            "if ([Environment]::GetCommandLineArgs()[-1] -ceq ('#' + [string][char]{} * {})) {{ exit 0 }}; exit 1",
            u32::from(mark),
            count - 1
        );
        let status = run(&plan(
            &powershell,
            &["-NoProfile", "-Command", &check, &last],
        ));
        assert!(status.success(), "{mark:?} x {count}");
    }

    #[cfg(windows)]
    #[test]
    fn a_native_executable_receives_the_reviewed_arguments_unchanged() {
        let _launches = one_launcher();
        let dir = scratch("native");
        let work = dir.join("work");
        receives(|launch| run_local(launch, &work), '"', 8_180);
        receives(|launch| run_remote(launch, &work), 'x', 4_000);
        receives(|launch| run_local(launch, &work), 'x', MAX_ARG_BYTES - 64);
        receives(|launch| run_remote(launch, &work), '"', MAX_ARG_BYTES - 64);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `path` through the administrative share of its drive, a UNC path
    /// cmd.exe cannot start in. Needs an administrator, as CI runners are.
    #[cfg(windows)]
    fn unc(path: &std::path::Path) -> std::path::PathBuf {
        let text = path.to_str().unwrap();
        let (drive, rest) = text.split_once(':').unwrap();
        std::path::PathBuf::from(format!(r"\\localhost\{drive}${rest}"))
    }

    /// The `node.exe` on this runner's `PATH`.
    #[cfg(windows)]
    fn node_on_path() -> std::path::PathBuf {
        std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|dir| dir.join("node.exe"))
            .find(|node| node.is_file())
            .expect("node.exe on PATH")
    }

    #[cfg(windows)]
    #[test]
    fn an_npm_launcher_in_a_network_folder_runs_node_there_with_exact_words() {
        let _launches = one_launcher();
        let dir = scratch("shim");
        let share = unc(&dir.join("work"));
        assert!(share.is_dir(), "{}", share.display());
        // A batch-only install: the launcher and its script, no .ps1.
        let npm = dir.join("npm");
        let bin = npm.join(r"node_modules\@openai\codex\bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(npm.join("codex.cmd"), GLOBAL_SHIM).unwrap();
        std::fs::write(
            bin.join("codex.js"),
            "require('fs').appendFileSync(require('path').join(__dirname, 'seen.txt'), \
             JSON.stringify({ argv: process.argv.slice(2), cwd: process.cwd(), node: process.execPath }) + '\\n');\n\
             process.exitCode = 7;\n",
        )
        .unwrap();
        // With a multi-line prompt and `%` signs past cmd.exe's room in a
        // network folder, which node takes unchanged.
        let node_only = node_only_words();
        let args = [
            "",
            "say \"hi\"",
            "trailing\\",
            "100% %PATH% ^&|<>!",
            "two words",
            node_only[1].as_str(),
            node_only[2].as_str(),
        ];
        let launch = plan(npm.join("codex.cmd").to_str().unwrap(), &args);
        // The node.exe on PATH, then one beside the launcher, which wins.
        let path_node = node_on_path();
        let beside = npm.join("node.exe");
        for node in [&path_node, &beside] {
            if node == &beside {
                std::fs::copy(&path_node, &beside).unwrap();
            }
            assert_eq!(run_local(&launch, &share).code(), Some(7));
            assert_eq!(run_remote(&launch, &share).code(), Some(7));
        }
        // The policy holds: a script file is not run.
        std::fs::write(
            npm.join("codex.ps1"),
            "Set-Content -LiteralPath \"$PSScriptRoot\\ps.txt\" -Value ran\r\n",
        )
        .unwrap();
        let script = plan(npm.join("codex.ps1").to_str().unwrap(), &[]);
        assert!(!run_local(&script, &share).success());
        let seen = std::fs::read_to_string(bin.join("seen.txt")).unwrap_or_default();
        let refused = npm.join("ps.txt").exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!refused);
        let seen = seen
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(seen.len(), 4);
        for (index, run) in seen.iter().enumerate() {
            assert_eq!(run["argv"], serde_json::json!(args), "{index}");
            let cwd = run["cwd"].as_str().unwrap();
            assert!(cwd.eq_ignore_ascii_case(share.to_str().unwrap()), "{cwd}");
            let node = std::path::Path::new(run["node"].as_str().unwrap());
            let expected = if index < 2 { &path_node } else { &beside };
            assert!(
                node.to_str()
                    .unwrap()
                    .eq_ignore_ascii_case(expected.to_str().unwrap()),
                "{}",
                node.display()
            );
        }
    }

    /// Runs the tests that launch one at a time: each compares the mappings
    /// and records it leaves with those before it, which another launch
    /// would change while it runs.
    #[cfg(windows)]
    fn one_launcher() -> std::sync::MutexGuard<'static, ()> {
        static LAUNCHES: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LAUNCHES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The network drives of this logon session as (letter, share).
    #[cfg(windows)]
    fn mapped() -> Vec<(String, String)> {
        let output = std::process::Command::new("powershell.exe")
            .args([
                "-NoLogo",
                "-NoProfile",
                "-Command",
                "$d = @((New-Object -ComObject WScript.Network).EnumNetworkDrives()); \
                 for ($i = 0; $i + 1 -lt $d.Count; $i += 2) { $d[$i] + ' ' + $d[$i + 1] }",
            ])
            .output()
            .unwrap();
        assert!(output.status.success());
        let mut drives = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.split_once(' '))
            .map(|(letter, share)| (letter.to_ascii_uppercase(), share.to_ascii_lowercase()))
            .collect::<Vec<_>>();
        drives.sort();
        drives
    }

    /// The drive records in this account's temporary folder.
    #[cfg(windows)]
    fn records() -> Vec<std::path::PathBuf> {
        let mut records = std::fs::read_dir(std::env::temp_dir())
            .unwrap()
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("tauminus-drive-"))
            })
            .collect::<Vec<_>>();
        records.sort();
        records
    }

    /// The share `pushd` maps for `path`, as `mapped` prints it.
    #[cfg(windows)]
    fn share_of(path: &std::path::Path) -> String {
        let text = path.to_str().unwrap().to_ascii_lowercase();
        let rest = text.strip_prefix(r"\\").unwrap();
        let mut parts = rest.splitn(3, '\\');
        format!(r"\\{}\{}", parts.next().unwrap(), parts.next().unwrap())
    }

    #[cfg(windows)]
    #[test]
    fn a_batch_launcher_in_a_network_folder_runs_there_as_from_a_drive_letter() {
        let _launches = one_launcher();
        let before = (mapped(), records());
        let dir = scratch("network");
        let work = dir.join("work");
        let share = unc(&work);
        assert!(share.is_dir(), "{}", share.display());
        // The npm launcher with a comment and a line added by hand: not the
        // template any more, so cmd.exe runs it.
        let npm = dir.join("npm");
        let bin = npm.join(r"node_modules\@openai\codex\bin");
        std::fs::create_dir_all(&bin).unwrap();
        let launcher = GLOBAL_SHIM.replacen(
            "@ECHO off\r\n",
            "@ECHO off\r\nrem Edited by hand.\r\n>>\"%~dp0cd.txt\" echo(%CD%\r\n",
            1,
        );
        assert_eq!(shim_script(&launcher), None);
        std::fs::write(npm.join("codex.cmd"), launcher).unwrap();
        std::fs::write(
            bin.join("codex.js"),
            "const fs = require('fs'), path = require('path');\n\
             fs.appendFileSync(path.join(__dirname, 'seen.txt'), \
             JSON.stringify({ argv: process.argv.slice(2), cwd: process.cwd() }) + '\\n');\n\
             fs.writeFileSync(path.join(process.cwd(), 'mark-' + process.pid), '');\n\
             process.exitCode = 7;\n",
        )
        .unwrap();
        let launch = plan(npm.join("codex.cmd").to_str().unwrap(), &NETWORK_WORDS);
        // From a drive letter, then from the share on both transports.
        assert_eq!(run_local(&launch, &work).code(), Some(7));
        assert_eq!(run_local(&launch, &share).code(), Some(7));
        assert_eq!(run_remote(&launch, &share).code(), Some(7));
        let after = (mapped(), records());
        let seen = std::fs::read_to_string(bin.join("seen.txt")).unwrap_or_default();
        let cds = std::fs::read_to_string(npm.join("cd.txt")).unwrap_or_default();
        let marks = std::fs::read_dir(&work)
            .unwrap()
            .filter(|entry| {
                entry
                    .as_ref()
                    .is_ok_and(|entry| entry.file_name().to_string_lossy().starts_with("mark-"))
            })
            .count();
        let _ = std::fs::remove_dir_all(&dir);
        // No letter and no record is left behind.
        assert_eq!(after, before);
        let seen = seen
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect::<Vec<_>>();
        let cds = cds.lines().collect::<Vec<_>>();
        assert_eq!((seen.len(), cds.len(), marks), (3, 3, 3));
        // The words arrive as they do from a drive letter.
        for run in &seen[1..] {
            assert_eq!(run["argv"], seen[0]["argv"]);
        }
        // %CD% is the drive letter's folder, then a mapped letter whose
        // folder is the share's: each run left its mark in `work`.
        let work = work.to_str().unwrap();
        assert!(cds[0].eq_ignore_ascii_case(work), "{}", cds[0]);
        for (cd, run) in cds[1..].iter().zip(&seen[1..]) {
            assert_eq!(cd.as_bytes()[1], b':', "{cd}");
            assert!(!cd[..1].eq_ignore_ascii_case(&work[..1]), "{cd}");
            assert!(cd[2..].eq_ignore_ascii_case(&work[2..]), "{cd}");
            assert!(run["cwd"].as_str().unwrap().eq_ignore_ascii_case(cd));
        }
    }

    /// Runs `command` in Windows `PowerShell` and returns its output lines.
    #[cfg(windows)]
    fn ps(command: &str) -> Vec<String> {
        let output = std::process::Command::new("powershell.exe")
            .args(["-NoLogo", "-NoProfile", "-Command", command])
            .output()
            .unwrap();
        assert!(output.status.success(), "{command}");
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// The processes `parent` started, as (id, image name).
    #[cfg(windows)]
    fn children(parent: u32) -> Vec<(u32, String)> {
        ps(&format!(
            "Get-CimInstance Win32_Process -Filter 'ParentProcessId={parent}' | ForEach-Object {{ [string]$_.ProcessId + ' ' + $_.Name }}"
        ))
        .iter()
        .filter_map(|line| line.split_once(' '))
        .map(|(id, name)| (id.parse().unwrap(), name.to_ascii_lowercase()))
        .collect()
    }

    /// The one child of `parent` named `name`, once it has started.
    #[cfg(windows)]
    fn child_named(parent: u32, name: &str) -> u32 {
        let mut found = Vec::new();
        eventually(&format!("no single {name} under {parent}"), || {
            found = children(parent)
                .into_iter()
                .filter(|(_, image)| image == name)
                .map(|(id, _)| id)
                .collect();
            found.len() == 1
        });
        found[0]
    }

    #[cfg(windows)]
    fn kill(pid: u32, tree: bool) {
        let pid = pid.to_string();
        let mut args = vec!["/F", "/PID", pid.as_str()];
        if tree {
            args.push("/T");
        }
        assert!(
            std::process::Command::new("taskkill.exe")
                .args(&args)
                .status()
                .unwrap()
                .success()
        );
    }

    /// Polls `done` for up to 60 seconds.
    #[cfg(windows)]
    fn eventually(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !done() {
            assert!(std::time::Instant::now() < deadline, "{what}");
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }

    /// A network launch of a batch launcher that waits to be killed, once
    /// it runs in its mapped letter: the scratch folder, the launch, and
    /// the (letter, share) it mapped.
    #[cfg(windows)]
    struct Waiting {
        dir: std::path::PathBuf,
        child: std::process::Child,
        drive: (String, String),
        share: String,
    }

    #[cfg(windows)]
    fn start_waiting(tag: &str) -> Waiting {
        let dir = scratch(tag);
        let share = unc(&dir.join("work"));
        let waits = dir.join("waits.cmd");
        std::fs::write(
            &waits,
            "@echo off\r\nrem Waits to be killed.\r\n>\"%~dp0cd.tmp\" echo(%CD%\r\nmove /y \"%~dp0cd.tmp\" \"%~dp0cd.txt\" >nul\r\nping -n 120 127.0.0.1 >nul\r\n",
        )
        .unwrap();
        let child = spawn_local(&plan(waits.to_str().unwrap(), &[]), &share);
        let mut cd = String::new();
        eventually("the launcher never ran", || {
            cd = std::fs::read_to_string(dir.join("cd.txt")).unwrap_or_default();
            !cd.is_empty()
        });
        let drive = (cd[..2].to_ascii_uppercase(), share_of(&share));
        assert!(mapped().contains(&drive), "{drive:?}");
        Waiting {
            dir,
            child,
            drive,
            share: share.to_str().unwrap().to_owned(),
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_killed_batch_launcher_s_letter_is_removed_by_the_outer_cmd() {
        let _launches = one_launcher();
        let before = (mapped(), records());
        let mut run = start_waiting("child");
        // The script, the outer cmd.exe, then the drive-letter cmd.exe
        // that runs the batch launcher.
        let outer = child_named(run.child.id(), "cmd.exe");
        let batch = child_named(outer, "cmd.exe");
        kill(batch, true);
        let status = run.child.wait().unwrap();
        let after = (mapped(), records());
        let _ = std::fs::remove_dir_all(&run.dir);
        assert!(!status.success());
        assert_eq!(after, before);
    }

    #[cfg(windows)]
    #[test]
    fn a_stopped_launch_s_letter_is_removed_by_its_guardian() {
        let _launches = one_launcher();
        let before = (mapped(), records());
        let mut run = start_waiting("stopped");
        let script = run.child.id();
        let outer = child_named(script, "cmd.exe");
        let guardian = child_named(script, "powershell.exe");
        // A stop ends the script, then the console's processes.
        kill(script, false);
        let _ = run.child.wait();
        assert!(mapped().contains(&run.drive));
        kill(outer, true);
        eventually("the guardian never removed the letter", || {
            (mapped(), records()) == before
        });
        eventually("the guardian never exited", || {
            !children(script).iter().any(|(id, _)| *id == guardian)
        });
        let _ = std::fs::remove_dir_all(&run.dir);
    }

    #[cfg(windows)]
    #[test]
    fn a_letter_whose_owners_were_killed_stays_and_a_later_mapping_is_left_alone() {
        let _launches = one_launcher();
        let before = (mapped(), records());
        let mut run = start_waiting("orphan");
        let script = run.child.id();
        let guardian = child_named(script, "powershell.exe");
        kill(guardian, false);
        kill(script, true);
        let _ = run.child.wait();
        // No process that owned the letter is left: it stays mapped, with
        // its record.
        let (letter, share) = run.drive.clone();
        assert!(mapped().contains(&run.drive));
        let left = records()
            .into_iter()
            .filter(|record| !before.1.contains(record))
            .collect::<Vec<_>>();
        assert_eq!(left.len(), 1);
        // The person disconnects it and maps the same letter to the same
        // share: from here the mapping is theirs.
        ps(&format!(
            "$n = New-Object -ComObject WScript.Network; $n.RemoveNetworkDrive('{letter}', $true, $false); $n.MapNetworkDrive('{letter}', '{share}')"
        ));
        assert!(mapped().contains(&run.drive));
        // Later launches, one that maps a letter of its own among them,
        // leave it.
        let ok = run.dir.join("ok.cmd");
        std::fs::write(&ok, "@echo off\r\nexit /b 0\r\n").unwrap();
        let whoami = plan(r"C:\Windows\System32\whoami.exe", &[]);
        let work = std::path::PathBuf::from(&run.share);
        let results = [
            run_local(&whoami, &run.dir).success(),
            run_local(&plan(ok.to_str().unwrap(), &[]), &work).success(),
            run_remote(&plan(ok.to_str().unwrap(), &[]), &work).success(),
        ];
        let kept = mapped().contains(&run.drive);
        let records_after = records();
        ps(&format!(
            "(New-Object -ComObject WScript.Network).RemoveNetworkDrive('{letter}', $true, $false)"
        ));
        for record in &left {
            let _ = std::fs::remove_file(record);
        }
        let _ = std::fs::remove_dir_all(&run.dir);
        assert_eq!(results, [true; 3]);
        assert!(kept);
        // The killed launch's record is ignored, not read or removed.
        assert!(left.iter().all(|record| records_after.contains(record)));
        assert_eq!((mapped(), records()), before);
    }

    #[cfg(windows)]
    #[test]
    fn a_staging_removes_launch_files_a_dropped_connection_left() {
        let _launches = one_launcher();
        let temp = std::env::temp_dir();
        // A connection dropped after its staging: the file stayed, and the
        // cleanup that would have run over that connection never did.
        let left = temp.join(file_name());
        let fresh = temp.join(file_name());
        let other = temp.join(format!("{}.keep", file_name()));
        for path in [&left, &fresh, &other] {
            std::fs::write(path, b"{}").unwrap();
        }
        let old = std::time::SystemTime::now()
            - std::time::Duration::from_secs(u64::from(STAGED_LIFETIME_MINUTES) * 60 + 60);
        for path in [&left, &other] {
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
        // The next launch on the same account sweeps before it stages.
        let dir = scratch("sweep");
        let status = run_remote(
            &plan(r"C:\Windows\System32\whoami.exe", &[]),
            &dir.join("work"),
        );
        let _ = std::fs::remove_dir_all(&dir);
        assert!(status.success());
        assert!(!left.exists());
        assert!(fresh.exists() && other.exists());
        let _ = std::fs::remove_file(&fresh);
        let _ = std::fs::remove_file(&other);
    }
}
