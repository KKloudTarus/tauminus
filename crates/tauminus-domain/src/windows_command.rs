// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The one line Windows gives a program for its arguments. A program splits
//! it as the C runtime does; a batch file is read by cmd.exe, which has rules
//! of its own, so it gets a line of its own.

/// Why a batch file cannot be given these arguments safely.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchRefused {
    /// cmd.exe ends a command at a line break, so what follows would be lost
    /// or run.
    LineBreak,
    /// A file name has no `"` and does not end with `\`.
    ScriptName,
}

impl std::fmt::Display for BatchRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::LineBreak => "an argument for a batch file has a line break",
            Self::ScriptName => "a batch file's name has a quote or ends with a backslash",
        })
    }
}

impl std::error::Error for BatchRefused {}

/// Whether `program` is a batch file, which Windows runs through cmd.exe.
/// Windows ignores dots and spaces at the end of a name.
#[must_use]
pub fn is_batch(program: &str) -> bool {
    let name = program.trim_end_matches(['.', ' ']);
    name.len()
        .checked_sub(4)
        .and_then(|start| name.get(start..))
        .is_some_and(|end| end.eq_ignore_ascii_case(".bat") || end.eq_ignore_ascii_case(".cmd"))
}

/// The command line of `argv`, which a program splits back into the same
/// arguments as the C runtime does.
#[must_use]
pub fn command_line<S: AsRef<str>>(argv: &[S]) -> String {
    let mut line = String::new();
    for (index, arg) in argv.iter().enumerate() {
        if index > 0 {
            line.push(' ');
        }
        quote(arg.as_ref(), &mut line);
    }
    line
}

/// Quotes `arg` as the C runtime splits a command line.
fn quote(arg: &str, line: &mut String) {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\x0b', '"']) {
        line.push_str(arg);
        return;
    }
    line.push('"');
    let mut backslashes = 0;
    for c in arg.chars() {
        if c == '\\' {
            backslashes += 1;
            continue;
        }
        let doubled = if c == '"' {
            2 * backslashes + 1
        } else {
            backslashes
        };
        line.extend(std::iter::repeat_n('\\', doubled));
        line.push(c);
        backslashes = 0;
    }
    line.extend(std::iter::repeat_n('\\', 2 * backslashes));
    line.push('"');
}

/// The line that runs `script` with `args` through cmd.exe, which is the
/// program to start with it. Nothing in an argument is read by cmd.exe: not
/// `&`, `|`, `<`, `>` or `^`, and not `%NAME%`. The script sees each argument
/// in quotes when it has anything but letters, digits and `#$*+-./:?@\_`,
/// with a `"` in it doubled.
///
/// The same as the Rust standard library does for a batch file.
///
/// # Errors
///
/// When an argument has a line break, or the script's name cannot be a file's.
pub fn batch_command_line<S: AsRef<str>>(script: &str, args: &[S]) -> Result<String, BatchRefused> {
    if script.contains('"') || script.ends_with('\\') {
        return Err(BatchRefused::ScriptName);
    }
    // Extensions on, which the `%` below needs; delayed expansion off, so
    // `!` is only a character; no AutoRun commands.
    let mut line = format!("cmd.exe /e:ON /v:OFF /d /c \"\"{script}\"");
    for arg in args {
        let arg = arg.as_ref();
        if arg.contains(['\r', '\n']) {
            return Err(BatchRefused::LineBreak);
        }
        line.push(' ');
        batch_arg(arg, &mut line);
    }
    // Closes the quote before the script, which `/c` takes off again.
    line.push('"');
    Ok(line)
}

/// Writes `arg` for a batch file.
fn batch_arg(arg: &str, line: &mut String) {
    // Every ASCII symbol is quoted but those known to be harmless. A `\` at
    // the end is quoted too, so a script's `"%~1"` does not end in `\"`.
    const PLAIN: &str = r"#$*+-./:?@\_";
    let quoted = arg.is_empty()
        || arg.ends_with('\\')
        || arg.chars().any(|c| {
            c.is_control() || (c.is_ascii() && !c.is_ascii_alphanumeric() && !PLAIN.contains(c))
        });
    if quoted {
        line.push('"');
    }
    let mut backslashes = 0;
    for c in arg.chars() {
        if c == '\\' {
            backslashes += 1;
        } else {
            if c == '"' {
                // The backslashes before it doubled, and the quote doubled.
                line.extend(std::iter::repeat_n('\\', backslashes));
                line.push('"');
            } else if c == '%' {
                // `%cd:~,%` is an empty part of a variable that is always
                // there, so nothing after this `%` names a variable.
                line.push_str("%%cd:~,");
            }
            backslashes = 0;
        }
        line.push(c);
    }
    if quoted {
        line.extend(std::iter::repeat_n('\\', backslashes));
        line.push('"');
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_line_splits_back_into_its_arguments() {
        let argv = [
            r"C:\Program Files\PowerShell\7\pwsh.exe",
            "-NoLogo",
            "",
            "a b",
            r#"say "hi""#,
            r"C:\path with space\",
            r"back\\slash",
        ];
        assert_eq!(
            command_line(&argv),
            r#""C:\Program Files\PowerShell\7\pwsh.exe" -NoLogo "" "a b" "say \"hi\"" "C:\path with space\\" back\\slash"#
        );
    }

    #[test]
    fn batch_files_are_known_by_their_extension() {
        for name in [r"C:\npm\claude.cmd", "A.BAT", "x.Cmd. ", "run.bat..."] {
            assert!(is_batch(name), "{name}");
        }
        for name in ["claude", "cmd.exe", "a.cmdx", "bat", r"C:\a.cmd\b.exe"] {
            assert!(!is_batch(name), "{name}");
        }
    }

    #[test]
    fn nothing_in_an_argument_is_read_by_cmd() {
        let line = batch_command_line(
            r"C:\npm\claude.cmd",
            &[
                "plain",
                "a b",
                r#"x" & calc & ""#,
                "100%",
                "%PATH%",
                "a&b|c<d>e^f",
                "",
                r"C:\dir\",
                "--flag=1",
            ],
        )
        .unwrap();
        assert_eq!(
            line,
            concat!(
                r#"cmd.exe /e:ON /v:OFF /d /c ""C:\npm\claude.cmd" plain "a b" "x"" & calc & """ "#,
                r#""100%%cd:~,%" "%%cd:~,%PATH%%cd:~,%" "a&b|c<d>e^f" "" "C:\dir\\" "--flag=1"""#,
            )
        );
    }

    #[test]
    fn what_cmd_cannot_carry_is_refused() {
        assert_eq!(
            batch_command_line("a.cmd", &["one\ntwo"]),
            Err(BatchRefused::LineBreak)
        );
        assert_eq!(
            batch_command_line("a.cmd", &["one\rtwo"]),
            Err(BatchRefused::LineBreak)
        );
        assert_eq!(
            batch_command_line(r#"a".cmd"#, &["x"]),
            Err(BatchRefused::ScriptName)
        );
        assert_eq!(
            batch_command_line::<&str>(r"dir\", &[]),
            Err(BatchRefused::ScriptName)
        );
    }
}
