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

/// Whether `program` names cmd.exe, by its name as Windows reads it: `cmd`,
/// `cmd.exe` and `cmd.exe\.` in any case, in any folder.
#[must_use]
pub fn is_cmd(program: &str) -> bool {
    let path = program.trim_end_matches(['.', ' ', '\\', '/']);
    let name = path.rsplit(['\\', '/']).next().unwrap_or(path);
    let name = name.trim_end_matches(['.', ' ']);
    name.eq_ignore_ascii_case("cmd") || name.eq_ignore_ascii_case("cmd.exe")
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
/// program to start with it: [`batch_arguments`] after `cmd.exe`.
///
/// # Errors
///
/// As [`batch_arguments`].
pub fn batch_command_line<S: AsRef<str>>(script: &str, args: &[S]) -> Result<String, BatchRefused> {
    Ok(format!("cmd.exe {}", batch_arguments(script, args)?))
}

/// What cmd.exe is given to run `script` with `args`. Nothing in an argument
/// or in the script's path is read by cmd.exe: not `&`, `|`, `<`, `>` or
/// `^`, and not `%NAME%`. The script sees each argument in quotes when it has
/// anything but letters, digits and `#$*+-./:?@\_`, with a `"` in it doubled.
///
/// The same as the Rust standard library does for a batch file
/// (CVE-2024-24576).
///
/// # Errors
///
/// When an argument has a line break, or the script's path cannot be a file's.
pub fn batch_arguments<S: AsRef<str>>(script: &str, args: &[S]) -> Result<String, BatchRefused> {
    if script.contains('"') || script.ends_with('\\') {
        return Err(BatchRefused::ScriptName);
    }
    // Extensions on, which the `%` below needs; delayed expansion off, so
    // `!` is only a character; no AutoRun commands. `/c` takes off the
    // quotes around the whole command.
    let mut line = String::from("/e:ON /v:OFF /d /c \"");
    batch_word(&mut line, script, true);
    for arg in args {
        let arg = arg.as_ref();
        if arg.contains(['\r', '\n']) {
            return Err(BatchRefused::LineBreak);
        }
        line.push(' ');
        batch_word(&mut line, arg, false);
    }
    line.push('"');
    Ok(line)
}

/// Writes `word` for cmd.exe and a batch file. O(n).
fn batch_word(line: &mut String, word: &str, always_quote: bool) {
    // Every ASCII symbol is quoted but those known to be harmless. A `\` at
    // the end is quoted too, so a script's `"%~1"` does not end in `\"`.
    const PLAIN: &str = r"#$*+-./:?@\_";
    let quoted = always_quote
        || word.is_empty()
        || word.ends_with('\\')
        || word.chars().any(|c| {
            c.is_control() || (c.is_ascii() && !c.is_ascii_alphanumeric() && !PLAIN.contains(c))
        });
    if quoted {
        line.push('"');
    }
    let mut backslashes = 0;
    for c in word.chars() {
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

/// The file `name` starts, as cmd.exe finds it, where `is_file` says which
/// files there are. Windows paths are text here, read the same on every
/// system.
///
/// A name with a folder in it is from `cwd`; another is looked for in each
/// folder of `path`, which is also from `cwd` when it is relative. A name
/// with no extension gets one of `extensions` and is never the file without
/// one, as a script beside its `.cmd`, like the ones npm writes, is not what
/// runs. An entry of `extensions` that is not a `.` and a name is skipped.
/// `None` when nothing is found.
pub fn find_program(
    name: &str,
    path: Option<&str>,
    extensions: Option<&str>,
    cwd: &str,
    is_file: impl Fn(&str) -> bool,
) -> Option<String> {
    let extensions: Vec<&str> = extensions
        .unwrap_or(".COM;.EXE;.BAT;.CMD")
        .split(';')
        .map(str::trim)
        .filter(|extension| {
            extension.strip_prefix('.').is_some_and(|rest| {
                !rest.is_empty() && !rest.contains(['.', '\\', '/', ':', ' ', '"'])
            })
        })
        .collect();
    let bare = !has_extension(name);
    let found = |base: String| {
        let own = (!bare).then(|| base.clone());
        own.into_iter()
            .chain(
                extensions
                    .iter()
                    .map(|extension| format!("{base}{extension}")),
            )
            .find(|file| is_file(file))
    };
    if name.contains(['\\', '/', ':']) {
        return found(join(cwd, name));
    }
    path_folders(path.unwrap_or_default())
        .into_iter()
        .find_map(|folder| found(join(&join(cwd, &folder), name)))
}

/// The folders of a `PATH` as Windows reads it: split at each `;` outside
/// quotes, the quotes taken out, and none that is empty.
pub fn path_folders(path: &str) -> Vec<String> {
    let mut folders = vec![String::new()];
    let mut quoted = false;
    for c in path.chars() {
        match c {
            '"' => quoted = !quoted,
            ';' if !quoted => folders.push(String::new()),
            c => folders.last_mut().map_or((), |folder| folder.push(c)),
        }
    }
    folders.retain(|folder| !folder.is_empty());
    folders
}

/// Whether the last name in `path` has an extension, as Windows reads it:
/// `x.cmd\.` is `x.cmd`, and `.profile` has none.
fn has_extension(path: &str) -> bool {
    let path = path.trim_end_matches(['.', ' ', '\\', '/']);
    let name = path.rsplit(['\\', '/']).next().unwrap_or(path);
    name.rfind('.').is_some_and(|dot| dot > 0)
}

/// `name` from `folder`, as Windows reads it: a whole path, with a drive or
/// on another machine, is itself; one from the root, such as `\tools`, is
/// on the drive or share of `folder`.
fn join(folder: &str, name: &str) -> String {
    let separator = |c: char| c == '\\' || c == '/';
    let mut start = name.chars();
    let rooted = start.next().is_some_and(separator);
    let whole =
        (rooted && start.next().is_some_and(separator)) || name.as_bytes().get(1) == Some(&b':');
    if whole || folder.is_empty() {
        name.to_owned()
    } else if rooted {
        format!("{}{name}", root(folder))
    } else if folder.ends_with(separator) {
        format!("{folder}{name}")
    } else {
        format!("{folder}\\{name}")
    }
}

/// The drive or share `path` is on, without the separator after it: `C:`,
/// `\\server\share`, `\\?\C:` or `\\?\UNC\server\share`. Nothing for a
/// path that names neither.
fn root(path: &str) -> &str {
    let separator = |c: char| c == '\\' || c == '/';
    // How many names after the leading separators make the root.
    let (lead, names) = if let Some(rest) = path
        .strip_prefix(r"\\?\")
        .or_else(|| path.strip_prefix(r"\\.\"))
    {
        let unc = rest
            .get(..4)
            .is_some_and(|unc| unc.eq_ignore_ascii_case(r"UNC\"));
        (4, if unc { 3 } else { 1 })
    } else if path.starts_with(r"\\") || path.starts_with("//") {
        (2, 2)
    } else if path.as_bytes().get(1) == Some(&b':') {
        return &path[..2];
    } else {
        return "";
    };
    let mut end = lead;
    for _ in 0..names {
        let rest = &path[end..];
        let next = rest.find(separator).unwrap_or(rest.len());
        end += next;
        if end < path.len() {
            end += 1;
        }
    }
    path[..end].trim_end_matches(separator)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_is_found_as_cmd_finds_it() {
        let files = [
            r"C:\one\tool",
            r"C:\two\tool",
            r"C:\two\tool.cmd",
            r"C:\two\other.exe",
            r"C:\home\bin\mine.bat",
            r"C:\a;b\quoted.exe",
        ];
        let is_file = |file: &str| files.iter().any(|known| known.eq_ignore_ascii_case(file));
        // Windows reads names in any case.
        let same = |found: Option<String>, wanted: &str| {
            assert!(
                found
                    .as_deref()
                    .is_some_and(|found| found.eq_ignore_ascii_case(wanted)),
                "{found:?} for {wanted}"
            );
        };
        let find = |name: &str, extensions: Option<&str>| {
            find_program(
                name,
                Some(r#"C:\one;;C:\two\;bin;"C:\a;b""#),
                extensions,
                r"C:\home",
                is_file,
            )
        };
        // An empty or broken extension is skipped, and a script without one
        // is passed over for the `.cmd` in a later folder.
        for extensions in [Some(".EXE;.CMD;"), Some(";.;CMD;.EXE;.CMD"), None] {
            same(find("tool", extensions), r"C:\two\tool.cmd");
        }
        same(find("tool.cmd", None), r"C:\two\tool.cmd");
        same(find("other", None), r"C:\two\other.exe");
        // A relative folder is from the launch's own.
        same(find("mine", None), r"C:\home\bin\mine.bat");
        same(find("quoted", None), r"C:\a;b\quoted.exe");
        same(find(r"bin\mine", None), r"C:\home\bin\mine.bat");
        same(find(r"C:\two\tool", None), r"C:\two\tool.cmd");
        assert_eq!(find("missing", None), None);
        // From the root, on the launch folder's drive or share; a whole path
        // stays as it is.
        let rooted = [r"C:\tools\sample.bat", r"\\server\share\tools\sample.bat"];
        // Windows reads `/` as `\`.
        let is_rooted = |file: &str| {
            let file = file.replace('/', "\\");
            rooted.iter().any(|known| known.eq_ignore_ascii_case(&file))
        };
        let from = |name: &str, path: Option<&str>, cwd: &str| {
            find_program(name, path, Some(".BAT"), cwd, is_rooted)
        };
        same(
            from(r"\tools\sample.bat", None, r"C:\home"),
            r"C:\tools\sample.bat",
        );
        same(
            from(r"/tools/sample", None, r"C:\home").map(|found| found.replace('/', "\\")),
            r"C:\tools\sample.bat",
        );
        same(
            from("sample", Some(r"\tools"), r"C:\home"),
            r"C:\tools\sample.bat",
        );
        same(
            from(r"\tools\sample", None, r"\\server\share\project"),
            r"\\server\share\tools\sample.bat",
        );
        same(
            from(r"C:\tools\sample", None, r"\\server\share\project"),
            r"C:\tools\sample.bat",
        );
        same(
            from(r"\\server\share\tools\sample", None, r"C:\home"),
            r"\\server\share\tools\sample.bat",
        );
        assert_eq!(root(r"\\?\C:\a"), r"\\?\C:");
        assert_eq!(root(r"\\?\UNC\server\share\a"), r"\\?\UNC\server\share");
        assert_eq!(root(r"\\server\share"), r"\\server\share");
        assert_eq!(root("relative"), "");
        assert_eq!(path_folders(r#";"a;b";;c"#), ["a;b", "c"]);
    }

    #[test]
    fn cmd_is_known_by_its_name_however_it_is_spelled() {
        for cmd in [
            "cmd",
            "CMD.EXE",
            r"C:\Windows\System32\cmd.exe",
            r"C:\Windows\System32\cmd.exe\.",
            "cmd.exe. ",
            "C:/Windows/System32/Cmd.Exe",
        ] {
            assert!(is_cmd(cmd), "{cmd}");
        }
        for other in ["cmdx.exe", r"C:\cmd\pwsh.exe", "pwsh", "", "acmd.exe"] {
            assert!(!is_cmd(other), "{other}");
        }
    }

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
    fn batch_words_are_quoted_as_the_standard_library_does() {
        let word = |text: &str| {
            let mut line = String::new();
            batch_word(&mut line, text, false);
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
    fn nothing_in_the_scripts_path_is_read_by_cmd() {
        assert_eq!(
            batch_arguments::<&str>(r"C:\a %TEMP% ^b\x.cmd", &[]).unwrap(),
            r#"/e:ON /v:OFF /d /c ""C:\a %%cd:~,%TEMP%%cd:~,% ^b\x.cmd"""#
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
