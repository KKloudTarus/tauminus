// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Starts a planned agent argv on a Windows host through `PowerShell`, which
//! reads every word as data.
//!
//! Each argument appears once in the launch data, already quoted the way its
//! target process reads it. On This computer the data travels in
//! [`LAUNCH_VAR`] and the command line holds only the fixed script. Over SSH
//! the data sits in a single-quoted here-string of the encoded script, and the
//! whole command must fit cmd.exe, the shell Windows `OpenSSH` runs an exec
//! request with unless the host chose another one.
//!
//! Every limit is checked before anything starts, and a refusal names sizes
//! only, never argument contents.

use std::iter::repeat_n;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use tauminus_agents::LaunchPlan;

use super::launch_error;
use crate::ipc::CommandError;

/// The longest command line `ProcessStartInfo` passes on .NET Framework
/// (32,699 characters), under `CreateProcessW`'s 32,767 with its NUL.
pub(super) const PROCESS_LINE: usize = 32_698;
/// The longest command cmd.exe runs.
pub(super) const CMD_LINE: usize = 8_191;
/// The longest value of one environment variable, in UTF-16 units.
pub(super) const ENV_VALUE: usize = 32_766;
/// Carries a local launch's data to `PowerShell` outside its command line.
pub(super) const LAUNCH_VAR: &str = "TAUMINUS_LAUNCH";

/// The `PowerShell` that starts the launch data in `$data`. Errors print a
/// fixed sentence and the exception's message, never the script's lines.
const SCRIPT: &str = r"$ErrorActionPreference = 'Stop'
try {
    $p = ConvertFrom-Json $data
} catch {
    [Console]::Error.WriteLine('Tauminus could not read the agent launch data.')
    exit 1
}
try {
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

/// The launch data as JSON: the program, its words once as the target reads
/// them, the folder and the environment. O(n) in the plan.
///
/// # Errors
/// A plan without an executable, a word cmd.exe cannot take, or a command
/// line over its process's limit.
pub(super) fn launch_data(plan: &LaunchPlan, folder: Option<&str>) -> Result<String, CommandError> {
    let (program, args) = plan
        .argv
        .split_first()
        .ok_or_else(|| launch_error("missing executable"))?;
    let extension = program
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase());
    let target = match extension.as_deref() {
        Some("ps1") => serde_json::json!({ "mode": "script", "program": program, "args": args }),
        Some("cmd" | "bat") => {
            let line = batch_line(program, args)?;
            let length = units(&line);
            if length > CMD_LINE {
                return Err(too_long("batch command", length, CMD_LINE));
            }
            serde_json::json!({ "mode": "batch", "line": line })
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
            serde_json::json!({ "mode": "process", "program": program, "line": line })
        }
    };
    let mut data = target;
    data["folder"] = folder.into();
    data["env"] = serde_json::json!(plan.env);
    // JSON escapes CR and LF. A here-string must also never meet a character
    // a reader could take for a line break.
    Ok(data
        .to_string()
        .replace('\u{85}', "\\u0085")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029"))
}

fn encode(script: &str) -> String {
    STANDARD.encode(
        script
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>(),
    )
}

/// The `-EncodedCommand` of a local launch, which reads its data from
/// [`LAUNCH_VAR`] and clears it before anything starts.
pub(super) fn local_command() -> String {
    encode(&format!(
        "$data = $env:{LAUNCH_VAR}\n[Environment]::SetEnvironmentVariable('{LAUNCH_VAR}', $null, 'Process')\n{SCRIPT}"
    ))
}

/// The environment value of a local launch.
///
/// # Errors
/// Data over the limit of one environment variable.
pub(super) fn local_data(plan: &LaunchPlan, folder: Option<&str>) -> Result<String, CommandError> {
    let data = launch_data(plan, folder)?;
    let length = units(&data);
    if length > ENV_VALUE {
        return Err(too_long("launch environment value", length, ENV_VALUE));
    }
    Ok(data)
}

/// The exec request of a launch over SSH.
///
/// # Errors
/// What [`launch_data`] refuses, or a command over cmd.exe's limit.
pub(super) fn remote_command(
    plan: &LaunchPlan,
    folder: Option<&str>,
) -> Result<String, CommandError> {
    let data = launch_data(plan, folder)?;
    let command = format!(
        "powershell.exe -NoLogo -NoProfile -EncodedCommand {}",
        encode(&format!("$data = @'\n{data}\n'@\n{SCRIPT}"))
    );
    let length = command.len();
    if length > CMD_LINE {
        return Err(too_long(
            "command for the host's SSH shell",
            length,
            CMD_LINE,
        ));
    }
    Ok(command)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tauminus_domain::agent_launch::AgentCli;
    use tauminus_domain::agent_launch::MAX_ARG_BYTES;
    use tauminus_domain::agent_status::Source;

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

    fn script_of(encoded: &str) -> String {
        let bytes = STANDARD.decode(encoded).unwrap();
        let words = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_le_bytes(pair))
            .collect::<Vec<_>>();
        String::from_utf16(&words).unwrap()
    }

    fn data(text: &str) -> serde_json::Value {
        serde_json::from_str(text).unwrap()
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
        let text = launch_data(
            &plan(r"C:\npm\claude.cmd", &["--append-system-prompt", argument]),
            None,
        )
        .unwrap();
        assert_eq!(
            data(&text)["line"],
            r#"/e:ON /v:OFF /d /c ""C:\npm\claude.cmd" --append-system-prompt "Use 100%%cd:~,% of the input"""#
        );
        assert_eq!(data(&text)["mode"], "batch");
        let error = launch_data(&plan(r"C:\npm\claude.cmd", &["two\nlines"]), None).unwrap_err();
        assert!(!error.message.contains("two"));
    }

    #[test]
    fn each_word_appears_once_in_the_launch_data() {
        let marker = "only-once-marker";
        for program in [
            r"C:\Tools\tool.exe",
            r"C:\Tools\tool.cmd",
            r"C:\Tools\tool.ps1",
        ] {
            let text = local_data(&plan(program, &[marker]), Some(r"C:\Work")).unwrap();
            assert_eq!(text.matches(marker).count(), 1, "{program}");
            let command = remote_command(&plan(program, &[marker]), Some(r"C:\Work")).unwrap();
            let script = script_of(command.rsplit_once(' ').unwrap().1);
            assert_eq!(script.matches(marker).count(), 1, "{program}");
        }
        assert!(!script_of(&local_command()).contains(marker));
    }

    #[test]
    fn the_remote_script_reads_its_data_from_a_literal_here_string() {
        let argument = "it's $(not) run'@\u{2028}'@";
        let command = remote_command(&plan(r"C:\Tools\tool.exe", &[argument]), None).unwrap();
        let script = script_of(command.rsplit_once(' ').unwrap().1);
        let body = script
            .strip_prefix("$data = @'\n")
            .and_then(|rest| rest.split_once("\n'@\n"))
            .unwrap()
            .0;
        assert!(!body.contains(['\n', '\r', '\u{2028}']));
        assert_eq!(data(body)["line"], windows_word(argument));
        assert_eq!(data(body)["env"][0][1], "key");
    }

    #[test]
    fn the_largest_accepted_arguments_start_a_local_native_executable() {
        // MAX_ARG_BYTES of ASCII in one word, and spread over many.
        let one = "x".repeat(MAX_ARG_BYTES);
        let many = vec!["--flag"; MAX_ARG_BYTES / "--flag".len()];
        for args in [vec![one.as_str()], many] {
            let launch = plan(r"C:\Program Files\agent\agent.exe", &args);
            let text = local_data(&launch, Some(r"C:\Work")).unwrap();
            let line = data(&text)["line"].as_str().unwrap().to_owned();
            assert!(units(&line) <= PROCESS_LINE);
            assert!(units(&text) <= ENV_VALUE);
        }
        // The fixed command line holds no argument.
        assert!(local_command().len() < CMD_LINE);
    }

    #[test]
    fn launches_over_a_limit_are_refused_by_size_without_their_contents() {
        let quotes = "\"".repeat(MAX_ARG_BYTES);
        let percents = "%".repeat(2000);
        let long = "y".repeat(MAX_ARG_BYTES);
        for (launch, remote) in [
            // Every quote mark needs a backslash before it on the command line.
            (plan(r"C:\a.exe", &[&quotes, &quotes, &quotes]), false),
            (plan(r"C:\a.cmd", &[&percents]), false),
            (plan(r"C:\a.exe", &[&long]), true),
        ] {
            let error = if remote {
                remote_command(&launch, None).unwrap_err()
            } else {
                local_data(&launch, None).unwrap_err()
            };
            let message = error.message;
            assert!(message.contains("characters"), "{message}");
            assert!(
                !message.contains("yyyy") && !message.contains("%%") && !message.contains("\"\"")
            );
        }
    }

    #[cfg(windows)]
    fn run_local(launch: &LaunchPlan) -> std::process::ExitStatus {
        std::process::Command::new("powershell.exe")
            .args(["-NoLogo", "-NoProfile", "-EncodedCommand", &local_command()])
            .env(LAUNCH_VAR, local_data(launch, None).unwrap())
            .status()
            .unwrap()
    }

    #[cfg(windows)]
    #[test]
    fn a_batch_launcher_receives_percent_signs_literally() {
        let dir = std::env::temp_dir().join(format!("tauminus-plain-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("echo.cmd");
        std::fs::write(&script, "@echo off\r\n>\"%~dp0out.txt\" echo(%*\r\n").unwrap();
        let argument = "Use 100% of %PATH% now";
        let script = script.to_str().unwrap();
        assert!(run_local(&plan(script, &["--append-system-prompt", argument])).success());
        let echoed = std::fs::read_to_string(dir.join("out.txt")).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            echoed.trim_end(),
            format!("--append-system-prompt \"{argument}\"")
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_native_executable_receives_the_largest_accepted_argument() {
        let root = std::env::var("SystemRoot").unwrap();
        let powershell = format!(r"{root}\System32\WindowsPowerShell\v1.0\powershell.exe");
        // `-Command` joins the words; the last one is a comment there.
        let last = format!("#{}", "x".repeat(MAX_ARG_BYTES - 1));
        let status = run_local(&plan(
            &powershell,
            &[
                "-NoProfile",
                "-Command",
                "exit ([Environment]::GetCommandLineArgs()[-1].Length)",
                &last,
            ],
        ));
        assert_eq!(status.code(), Some(i32::try_from(MAX_ARG_BYTES).unwrap()));
    }
}
