// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What a program starts with when its launch leaves that to the account, as
//! on a host the app reached over SSH: the login shell, the home folder and
//! the environment of the sign-in that started the holder.

#[cfg(unix)]
use std::borrow::Cow;
#[cfg(unix)]
use std::collections::BTreeMap;
use std::ffi::OsString;
#[cfg(unix)]
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};

use tauminus_domain::hold::Launch;

/// What belongs to the sign-in and not to the session, which outlives it: the
/// agent's socket goes away with it, and the addresses are of a connection
/// that is over.
const OF_THE_SIGN_IN: [&str; 7] = [
    "SSH_AUTH_SOCK",
    "SSH_CLIENT",
    "SSH_CONNECTION",
    "SSH_TTY",
    "SSH_ORIGINAL_COMMAND",
    "SSH_USER_AUTH",
    "XDG_SESSION_ID",
];
/// What the shell that ran the helper made up.
const OF_ITS_SHELL: [&str; 4] = ["OLDPWD", "PWD", "SHLVL", "_"];

/// A program ready to start.
#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Ready<'a> {
    pub(super) argv: Cow<'a, [Vec<u8>]>,
    /// Its `argv[0]`.
    pub(super) name: Cow<'a, [u8]>,
    pub(super) cwd: Cow<'a, [u8]>,
    pub(super) env: BTreeMap<OsString, OsString>,
}

/// Completes `launch` from `own`, this process's environment.
#[cfg(unix)]
pub(super) fn ready(
    launch: &Launch,
    own: impl IntoIterator<Item = (OsString, OsString)>,
) -> Ready<'_> {
    let mut env = BTreeMap::new();
    if launch.account {
        let kept = own.into_iter().filter(|(name, _)| {
            !(OF_THE_SIGN_IN.iter().chain(&OF_ITS_SHELL)).any(|dropped| name == dropped)
        });
        env.extend(kept);
        let user = nix::unistd::User::from_uid(nix::unistd::getuid());
        // A static helper reads the local list of accounts only, so what the
        // sign-in said goes first.
        if let Ok(Some(user)) = user {
            env.entry("SHELL".into())
                .or_insert_with(|| user.shell.into());
            env.entry("HOME".into()).or_insert_with(|| user.dir.into());
            env.entry("USER".into())
                .or_insert_with(|| user.name.clone().into());
            env.entry("LOGNAME".into()).or_insert(user.name.into());
        }
    }
    let of = |name: &str, fallback: &str| {
        let value = env.get(std::ffi::OsStr::new(name));
        let value = value.filter(|value| value.as_bytes().starts_with(b"/"));
        value.map_or(fallback.into(), |value| value.as_bytes().to_vec())
    };
    let argv = if launch.argv.is_empty() {
        Cow::Owned(vec![of("SHELL", "/bin/sh")])
    } else {
        Cow::Borrowed(&launch.argv[..])
    };
    let name = match &launch.arg0 {
        Some(name) => Cow::Borrowed(&name[..]),
        // A shell whose name begins with a dash is a login shell.
        None if launch.argv.is_empty() => {
            let file = argv[0].rsplit(|&byte| byte == b'/').next();
            Cow::Owned([b"-", file.unwrap_or_default()].concat())
        }
        None => Cow::Owned(argv[0].clone()),
    };
    let cwd = if launch.cwd.is_empty() {
        Cow::Owned(of("HOME", "/"))
    } else {
        Cow::Borrowed(&launch.cwd[..])
    };
    let text = |bytes: &[u8]| OsString::from_vec(bytes.to_vec());
    env.extend(
        launch
            .env
            .iter()
            .map(|(name, value)| (text(name), text(value))),
    );
    Ready {
        argv,
        name,
        cwd,
        env,
    }
}

/// A program ready to start on Windows: its path and arguments, its folder,
/// and its environment sorted by name, as the system wants it.
#[cfg(windows)]
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Ready {
    pub(super) argv: Vec<String>,
    pub(super) cwd: String,
    pub(super) env: Vec<(OsString, OsString)>,
}

/// Completes `launch` from `own`, this process's environment. `None` when the
/// launch is not text, which the app never sends on Windows.
#[cfg(windows)]
pub(super) fn ready(
    launch: &Launch,
    own: impl IntoIterator<Item = (OsString, OsString)>,
) -> Option<Ready> {
    // Windows would end each at a null character without a word.
    let text = |bytes: &[u8]| {
        String::from_utf8(bytes.to_vec())
            .ok()
            .filter(|text| !text.contains('\0'))
    };
    // Names are the same whatever their case.
    let mut env: Vec<(OsString, OsString)> = Vec::new();
    let set = |env: &mut Vec<(OsString, OsString)>, name: OsString, value: OsString| {
        env.retain(|(old, _)| !same_name(old, &name));
        env.push((name, value));
    };
    if launch.account {
        for (name, value) in own {
            let dropped = (OF_THE_SIGN_IN.iter().chain(&OF_ITS_SHELL))
                .any(|dropped| name.eq_ignore_ascii_case(dropped));
            if !dropped {
                set(&mut env, name, value);
            }
        }
    }
    for (name, value) in &launch.env {
        // What follows a `=` in a name would be read as its value.
        let name = text(name).filter(|name| !name.is_empty() && !name.contains('='))?;
        set(&mut env, name.into(), text(value)?.into());
    }
    let of = |name: &str| {
        let found = env.iter().find(|(key, _)| same_name(key, name.as_ref()));
        found
            .and_then(|(_, value)| value.to_str())
            .map(str::to_owned)
    };
    let argv = if launch.argv.is_empty() {
        vec![of("ComSpec").unwrap_or_else(|| r"C:\Windows\System32\cmd.exe".into())]
    } else {
        launch
            .argv
            .iter()
            .map(|arg| text(arg))
            .collect::<Option<_>>()?
    };
    let cwd = if launch.cwd.is_empty() {
        of("USERPROFILE").unwrap_or_else(|| r"C:\".into())
    } else {
        text(&launch.cwd)?
    };
    let mut argv = argv;
    argv[0] = find_program(
        &argv[0],
        of("PATH").as_deref(),
        of("PATHEXT").as_deref(),
        &cwd,
    );
    env.sort_by_key(|(name, _)| name.to_string_lossy().to_uppercase());
    Some(Ready { argv, cwd, env })
}

/// Whether Windows reads `a` and `b` as one variable's name: case does not
/// matter, beyond ASCII too.
#[cfg(windows)]
fn same_name(a: &std::ffi::OsStr, b: &std::ffi::OsStr) -> bool {
    a.eq_ignore_ascii_case(b)
        || a.to_str()
            .zip(b.to_str())
            .is_some_and(|(a, b)| a.to_uppercase() == b.to_uppercase())
}

/// The file `name` starts, as a shell would find it: a path from `cwd`, or a
/// name in a folder of `path`, which is also from `cwd` when it is relative. A name without an extension gets one of
/// `extensions`, as a script without one beside its `.cmd` is not what runs.
/// `name` itself when there is none, which then fails to start.
#[cfg(windows)]
fn find_program(name: &str, path: Option<&str>, extensions: Option<&str>, cwd: &str) -> String {
    use std::path::Path;
    let extensions = extensions.unwrap_or(".COM;.EXE;.BAT;.CMD");
    let bare = Path::new(name).extension().is_none();
    let found = |base: &Path| -> Option<String> {
        let mut tries = if bare {
            Vec::new()
        } else {
            vec![base.to_path_buf()]
        };
        for extension in extensions.split(';').filter(|e| e.starts_with('.')) {
            let mut with = base.as_os_str().to_owned();
            with.push(extension);
            tries.push(with.into());
        }
        tries
            .into_iter()
            .find(|file| file.is_file())
            .and_then(|file| file.into_os_string().into_string().ok())
    };
    if name.contains(['\\', '/', ':']) {
        return found(&Path::new(cwd).join(name)).unwrap_or_else(|| name.to_owned());
    }
    // As Windows reads it: a folder may be quoted, with `;` in it.
    std::env::split_paths(path.unwrap_or_default())
        .filter(|folder| !folder.as_os_str().is_empty())
        .find_map(|folder| found(&Path::new(cwd).join(folder).join(name)))
        .unwrap_or_else(|| name.to_owned())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use tauminus_domain::TerminalSize;
    use tauminus_domain::hold::{HeldId, Profile, Secret};

    fn launch(argv: &[&str]) -> Launch {
        Launch {
            session: HeldId::from_bytes([1; 16]),
            secret: Secret::from_bytes([2; 32]),
            argv: argv.iter().map(|arg| arg.as_bytes().to_vec()).collect(),
            arg0: None,
            cwd: b"/tmp".to_vec(),
            account: false,
            env: Vec::new(),
            size: TerminalSize::default(),
            folder: Vec::new(),
            profile: Profile::default(),
            full_access: false,
            history: Launch::HISTORY,
            note: Vec::new(),
        }
    }

    fn own() -> Vec<(OsString, OsString)> {
        [
            ("HOME", "/home/me"),
            ("SHELL", "/usr/bin/fish"),
            ("LANG", "en_US.UTF-8"),
            ("SSH_AUTH_SOCK", "/tmp/agent"),
            ("SSH_CONNECTION", "1.2.3.4 5 6.7.8.9 22"),
            ("SHLVL", "1"),
        ]
        .map(|(name, value)| (name.into(), value.into()))
        .into()
    }

    #[test]
    fn a_session_on_a_host_starts_as_a_sign_in_does() {
        let mut launch = launch(&[]);
        launch.account = true;
        launch.cwd.clear();
        launch.env = vec![(b"TERM".to_vec(), b"xterm-256color".to_vec())];
        let ready = ready(&launch, own());
        assert_eq!(*ready.argv, [b"/usr/bin/fish".to_vec()]);
        assert_eq!(*ready.name, *b"-fish");
        assert_eq!(*ready.cwd, *b"/home/me");
        assert_eq!(ready.env[&OsString::from("LANG")], "en_US.UTF-8");
        assert_eq!(ready.env[&OsString::from("TERM")], "xterm-256color");
        assert!(ready.env.contains_key(&OsString::from("USER")));
        for gone in ["SSH_AUTH_SOCK", "SSH_CONNECTION", "SHLVL"] {
            assert!(!ready.env.contains_key(&OsString::from(gone)), "{gone}");
        }
    }

    #[test]
    fn a_launch_that_says_everything_gets_nothing_more() {
        let mut launch = launch(&["/bin/sh", "-c", "true"]);
        launch.env = vec![(b"A".to_vec(), b"b".to_vec())];
        let ready = ready(&launch, own());
        assert_eq!(*ready.argv, launch.argv);
        assert_eq!(*ready.name, *b"/bin/sh");
        assert_eq!(*ready.cwd, launch.cwd);
        assert_eq!(ready.env, [("A".into(), "b".into())].into());
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use tauminus_domain::TerminalSize;
    use tauminus_domain::hold::{HeldId, Profile, Secret};

    fn launch(argv: &[&str], env: &[(&str, &str)]) -> Launch {
        Launch {
            session: HeldId::from_bytes([1; 16]),
            secret: Secret::from_bytes([2; 32]),
            argv: argv.iter().map(|arg| arg.as_bytes().to_vec()).collect(),
            arg0: None,
            cwd: Vec::new(),
            account: false,
            env: env
                .iter()
                .map(|(n, v)| (n.as_bytes().to_vec(), v.as_bytes().to_vec()))
                .collect(),
            size: TerminalSize::new(80, 24).unwrap(),
            folder: Vec::new(),
            profile: Profile::default(),
            full_access: false,
            history: Launch::HISTORY,
            note: Vec::new(),
        }
    }

    #[test]
    fn what_windows_would_cut_or_read_otherwise_is_refused() {
        assert!(ready(&launch(&["cmd.exe", "/c", "echo a\0b"], &[]), []).is_none());
        assert!(ready(&launch(&["cmd.exe"], &[("X", "a\0PATH=b")]), []).is_none());
        assert!(ready(&launch(&["cmd.exe"], &[("A=B", "c")]), []).is_none());
        assert!(ready(&launch(&["cmd.exe"], &[("", "c")]), []).is_none());
        let mut folder = launch(&["cmd.exe"], &[]);
        folder.cwd = b"C:\\a\0b".to_vec();
        assert!(ready(&folder, []).is_none());
        assert!(ready(&launch(&["cmd.exe"], &[("A", "b=c")]), []).is_some());
    }

    #[test]
    fn the_launch_says_what_runs_where() {
        let env = [
            ("Path", r"C:\bin"),
            ("USERPROFILE", r"C:\Users\me"),
            ("PATH", r"C:\x"),
        ];
        let ready = ready(&launch(&[r"C:\a b\pwsh.exe", "-NoLogo"], &env), []).unwrap();
        assert_eq!(ready.argv, [r"C:\a b\pwsh.exe", "-NoLogo"]);
        assert_eq!(ready.cwd, r"C:\Users\me");
        // The later of two names that differ in case wins, and the names are sorted.
        assert_eq!(
            ready.env,
            [
                ("PATH".into(), r"C:\x".into()),
                ("USERPROFILE".into(), r"C:\Users\me".into())
            ]
        );
        // Beyond ASCII too.
        let env = [("\u{c4}", "old"), ("\u{e4}", "new")];
        let ready = super::ready(&launch(&["cmd.exe"], &env), []).unwrap();
        assert_eq!(ready.env, [("\u{e4}".into(), "new".into())]);
    }

    #[test]
    fn an_account_launch_starts_its_shell_without_the_sign_in() {
        let mut one = launch(&[], &[]);
        one.account = true;
        let own = [
            ("ComSpec".into(), r"C:\Windows\system32\cmd.exe".into()),
            ("SSH_CONNECTION".into(), "1 2 3 4".into()),
            ("USERPROFILE".into(), r"C:\Users\me".into()),
        ];
        let ready = ready(&one, own).unwrap();
        assert_eq!(ready.argv, [r"C:\Windows\system32\cmd.exe"]);
        assert!(!ready.env.iter().any(|(name, _)| name == "SSH_CONNECTION"));
    }

    #[test]
    fn a_program_is_found_as_a_shell_finds_it() {
        let system = std::env::var("SystemRoot").unwrap();
        let folder = format!(r"{system}\System32");
        let cmd = format!(r"{folder}\cmd.exe");
        let find = |name: &str| find_program(name, Some(&format!("x;{folder}")), None, &system);
        assert!(find("cmd").eq_ignore_ascii_case(&cmd));
        assert!(find("CMD.EXE").eq_ignore_ascii_case(&cmd));
        assert!(find(r"System32\cmd").eq_ignore_ascii_case(&cmd));
        assert_eq!(find("no-such-program"), "no-such-program");
        assert_eq!(find(r"C:\nowhere\a.exe"), r"C:\nowhere\a.exe");
    }

    #[test]
    fn a_quoted_folder_and_a_script_beside_its_cmd_are_found_as_cmd_finds_them() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("a;b c");
        std::fs::create_dir(&folder).unwrap();
        // What npm puts there: a script for other shells and one for cmd.
        std::fs::write(folder.join("tool"), "#!/bin/sh").unwrap();
        std::fs::write(folder.join("tool.cmd"), "@echo off").unwrap();
        let path = format!(r#"C:\nowhere;"{}""#, folder.display());
        let found = find_program("tool", Some(&path), Some(".EXE;.CMD"), r"C:\");
        // Windows reads names in any case.
        assert!(
            found.eq_ignore_ascii_case(folder.join("tool.cmd").to_str().unwrap()),
            "{found}"
        );
        // A name with an extension is that file.
        let found = find_program("tool.cmd", Some(&path), Some(".EXE;.CMD"), r"C:\");
        assert_eq!(found, folder.join("tool.cmd").to_str().unwrap());
        // A relative folder is in the launch's folder, not the holder's.
        let cwd = root.path().to_str().unwrap();
        let found = find_program("tool.cmd", Some(r#""a;b c""#), Some(".EXE;.CMD"), cwd);
        assert_eq!(found, cwd.to_owned() + r"\a;b c\tool.cmd");
    }

    #[test]
    fn a_launch_that_is_not_text_is_refused() {
        let mut one = launch(&["a"], &[]);
        one.argv = vec![vec![0xff]];
        assert_eq!(ready(&one, []), None);
    }
}
