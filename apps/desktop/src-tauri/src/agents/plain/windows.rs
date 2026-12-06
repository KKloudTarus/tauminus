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
//! cmd.exe cannot start in a network folder. There a batch launcher gives
//! way to the `PowerShell` launcher of the same name beside it, which npm
//! installs with every `.cmd` shim, and the launch is refused only when
//! the host has none.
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
/// The refusal of a batch launcher in a network folder with no `PowerShell`
/// launcher beside it. A `PowerShell` string: it holds no `'`.
const NO_SIBLING: &str = "The agent launcher is a .cmd or .bat file, which cmd.exe cannot start in a network folder, and no .ps1 launcher of the same name is beside it. Open the project from a drive letter.";

// The arguments Settings accepts always fit a native executable: quoting
// at most doubles a word and adds two quotes and a space, and a UTF-8 text
// has at least as many bytes as UTF-16 units.
const _: () = assert!(2 * MAX_ARG_BYTES + 3 * MAX_ARGS + PLAN_ROOM <= PROCESS_LINE);

/// The `PowerShell` that starts the launch fields in `$p`. Errors print a
/// fixed sentence and the exception's message, never the fields.
const SCRIPT: &str = r"try {
    if ($p.mode -eq 'sibling' -and -not (Test-Path -LiteralPath $p.program -PathType Leaf)) {
        [Console]::Error.WriteLine('NO_SIBLING')
        exit 1
    }
    if ($null -ne $p.folder) {
        Set-Location -LiteralPath $p.folder
        [Environment]::CurrentDirectory = (Get-Location).ProviderPath
    }
    foreach ($pair in $p.env) { [Environment]::SetEnvironmentVariable($pair[0], $pair[1], 'Process') }
    if ($p.mode -eq 'script' -or $p.mode -eq 'sibling') {
        $words = @($p.args)
        & $p.program @words
        exit $LASTEXITCODE
    }
    $start = New-Object Diagnostics.ProcessStartInfo
    $start.UseShellExecute = $false
    $start.WorkingDirectory = [Environment]::CurrentDirectory
    $start.FileName = if ($p.mode -eq 'batch') { [IO.Path]::Combine([Environment]::SystemDirectory, 'cmd.exe') } else { $p.program }
    $start.Arguments = $p.line
    $process = [Diagnostics.Process]::Start($start)
    $process.WaitForExit()
    exit $process.ExitCode
} catch {
    [Console]::Error.WriteLine('Tauminus could not start the agent: ' + $_.Exception.Message)
    exit 1
}";

/// Reads the fields of a local launch from the environment and clears them
/// before anything starts.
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
    args = @(for ($i = 0; $i -lt $count; $i++) { Take ('ARG_' + $i) })
}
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

/// The `PowerShell` launcher beside the batch launcher `program`, whose
/// extension is the `extension` bytes at its end: `codex.cmd` gives
/// `codex.ps1`. O(n).
fn sibling_script(program: &str, extension: usize) -> String {
    format!("{}ps1", &program[..program.len() - extension])
}

/// What runs the plan's program: `PowerShell` itself for a script, cmd.exe
/// with its whole command for a batch file, the script beside a batch file
/// in a network folder, or the program with its quoted words.
#[derive(Debug, PartialEq, Eq)]
enum Target<'a> {
    Script {
        program: &'a str,
        args: &'a [String],
    },
    /// Runs as a script when the host has it, and is refused otherwise.
    Sibling {
        program: String,
        args: &'a [String],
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
            if folder.is_some_and(network_folder) {
                return Ok(Target::Sibling {
                    program: sibling_script(program, 3),
                    args,
                });
            }
            let line = batch_line(program, args)?;
            let length = units(&line);
            if length > CMD_LINE {
                return Err(too_long("batch command", length, CMD_LINE));
            }
            Ok(Target::Batch { line })
        }
        _ => {
            let line = args
                .iter()
                .map(|word| windows_word(word))
                .collect::<Vec<_>>()
                .join(" ");
            // The process sees the quoted program, a space and the words.
            let length = units(&windows_word(program)) + 1 + units(&line);
            if length > PROCESS_LINE {
                return Err(too_long("Windows command line", length, PROCESS_LINE));
            }
            Ok(Target::Process { program, line })
        }
    }
}

fn encode(script: &str) -> String {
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

/// The `-EncodedCommand` of a local launch, which reads its fields from
/// the variables of [`local_env`].
pub(super) fn local_command() -> String {
    encode(&format!("{LOCAL_FIELDS}{}", script()))
}

/// [`SCRIPT`] with its refusal filled in.
fn script() -> String {
    SCRIPT.replace("NO_SIBLING", NO_SIBLING)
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
    let mut fields = Vec::new();
    let mut put = |name: &str, value: &str| {
        fields.push((format!("{LAUNCH_PREFIX}{name}"), format!(".{value}")));
    };
    match target(plan, folder)? {
        Target::Script { program, args } => {
            put("MODE", "script");
            put("PROGRAM", program);
            put("COUNT", &args.len().to_string());
            for (index, arg) in args.iter().enumerate() {
                put(&format!("ARG_{index}"), arg);
            }
        }
        Target::Sibling { program, args } => {
            put("MODE", "sibling");
            put("PROGRAM", &program);
            put("COUNT", &args.len().to_string());
            for (index, arg) in args.iter().enumerate() {
                put(&format!("ARG_{index}"), arg);
            }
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
        Target::Sibling { program, args } => {
            serde_json::json!({ "mode": "sibling", "program": program, "args": args })
        }
        Target::Batch { line } => serde_json::json!({ "mode": "batch", "line": line }),
        Target::Process { program, line } => {
            serde_json::json!({ "mode": "process", "program": program, "line": line })
        }
    };
    data["folder"] = folder.into();
    data["env"] = serde_json::json!(plan.env);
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
    // The agent reads the file and removes it before anything starts.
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
if ($null -eq $p) {{
    [Console]::Error.WriteLine('Tauminus could not read the agent launch data.')
    exit 1
}}
{script}",
        script = script()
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

    #[test]
    fn a_batch_launcher_in_a_network_folder_gives_way_to_its_powershell_sibling() {
        let args = ["--model", "o4"];
        for (program, sibling) in [
            (r"C:\npm\codex.cmd", r"C:\npm\codex.ps1"),
            (r"C:\Tools\Agent.BAT", r"C:\Tools\Agent.ps1"),
        ] {
            let launch = plan(program, &args);
            for folder in [r"\\files\projects\app", "//files/projects/app"] {
                let local = fields(&local_env(&launch, Some(folder)).unwrap());
                assert_eq!(local["MODE"], "sibling");
                assert_eq!(local["PROGRAM"], sibling);
                assert_eq!(local["COUNT"], "2");
                assert_eq!(
                    (local["ARG_0"].as_str(), local["ARG_1"].as_str()),
                    ("--model", "o4")
                );
                let (_, _, data) = remote(&launch, Some(folder));
                assert_eq!(data["mode"], "sibling");
                assert_eq!(data["program"], sibling);
                assert_eq!(data["args"], serde_json::json!(args));
                assert_eq!(data["folder"], folder);
            }
            // On a drive letter cmd.exe starts the batch launcher itself.
            let (_, _, data) = remote(&launch, Some(r"C:\Work"));
            assert_eq!(data["mode"], "batch");
            assert_eq!(data["folder"], r"C:\Work");
            assert_eq!(fields(&local_env(&launch, None).unwrap())["MODE"], "batch");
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
        // The sibling runs only when the host has it; otherwise the launch is
        // refused with a fixed sentence, before the folder or any variable
        // is touched.
        let script = script();
        let check = script
            .find("if ($p.mode -eq 'sibling' -and -not (Test-Path -LiteralPath $p.program -PathType Leaf))")
            .unwrap();
        let refusal = script.find(NO_SIBLING).unwrap();
        assert!(check < refusal && refusal < script.find("Set-Location").unwrap());
        assert!(script.contains("if ($p.mode -eq 'script' -or $p.mode -eq 'sibling')"));
        assert!(!NO_SIBLING.contains('\''));
        assert!(script_of(&local_command()).contains(NO_SIBLING));
    }

    #[test]
    fn every_staging_sweeps_launch_files_left_past_their_lifetime() {
        let (command, staging, _) = remote(&plan(r"C:\a.exe", &[]), None);
        let sweep = sweep();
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
        for command in [&large.0, &large.1.write, &large.1.remove] {
            assert!(command.len() <= CMD_LINE, "{}", command.len());
        }
        assert!(local_command().len() <= CMD_LINE);
        // The file is created for this account alone, and read once.
        let write = script_of(&large.1.write);
        assert!(write.contains("[IO.FileMode]::CreateNew"));
        assert!(write.contains("SetAccessRuleProtection($true, $false)"));
        let read = script_of(&large.0);
        assert!(read.contains("} finally {\n    Remove-Item -LiteralPath $path"));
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

    #[cfg(windows)]
    fn run_local(launch: &LaunchPlan, folder: &std::path::Path) -> std::process::ExitStatus {
        std::process::Command::new("powershell.exe")
            .args(["-NoLogo", "-NoProfile", "-EncodedCommand", &local_command()])
            .envs(local_env(launch, folder.to_str()).unwrap())
            .current_dir(folder)
            .status()
            .unwrap()
    }

    /// Runs a launch as Windows `OpenSSH` would: each request through
    /// `cmd.exe /c`, the staging with its data on stdin.
    #[cfg(windows)]
    fn run_remote(launch: &LaunchPlan, folder: &std::path::Path) -> std::process::ExitStatus {
        use std::io::Write as _;
        use std::os::windows::process::CommandExt as _;
        let shell = |command: &str| {
            let mut shell = std::process::Command::new("cmd.exe");
            shell.raw_arg("/c").raw_arg(command);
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

    #[cfg(windows)]
    #[test]
    fn a_batch_launcher_in_a_network_folder_runs_its_sibling_there() {
        let dir = scratch("share");
        let share = unc(&dir.join("work"));
        assert!(share.is_dir(), "{}", share.display());
        // The batch launcher would record cmd.exe's fallback folder. The
        // sibling records its own folder and that of a native child, as an
        // npm .ps1 shim starts node.exe.
        std::fs::write(
            dir.join("cd.cmd"),
            "@echo off\r\n>>\"%~dp0cmd.txt\" echo(%CD%\r\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("cd.ps1"),
            "Add-Content -LiteralPath (Join-Path $PSScriptRoot 'ps.txt') -Value ((Get-Location).ProviderPath)\r\n\
             & powershell.exe -NoProfile -Command \"Add-Content -LiteralPath '$PSScriptRoot\\child.txt' -Value ([Environment]::CurrentDirectory)\"\r\n\
             exit 7\r\n",
        )
        .unwrap();
        let launch = plan(dir.join("cd.cmd").to_str().unwrap(), &[]);
        assert_eq!(run_local(&launch, &share).code(), Some(7));
        assert_eq!(run_remote(&launch, &share).code(), Some(7));
        let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap_or_default();
        let (ps, child, cmd) = (read("ps.txt"), read("child.txt"), read("cmd.txt"));
        // Without the sibling the launch is refused, and cmd.exe never runs.
        std::fs::remove_file(dir.join("cd.ps1")).unwrap();
        assert_eq!(run_local(&launch, &share).code(), Some(1));
        assert_eq!(run_remote(&launch, &share).code(), Some(1));
        let refused_cmd = read("cmd.txt");
        let _ = std::fs::remove_dir_all(&dir);
        for seen in [ps, child] {
            let seen = seen.lines().collect::<Vec<_>>();
            assert_eq!(seen.len(), 2);
            for line in seen {
                assert!(line.eq_ignore_ascii_case(share.to_str().unwrap()), "{line}");
            }
        }
        assert!(cmd.is_empty() && refused_cmd.is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn a_staging_removes_launch_files_a_dropped_connection_left() {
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
