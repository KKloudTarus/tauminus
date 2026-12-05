// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The commands of an install: fixed words, chosen by the package manager, with the manager's
//! own path as the only host-derived word. The words are the plan. What the dialog shows and
//! what runs are made from the same list by [`display`] and [`request`], and the digest the
//! claim compares is taken over that list.

use super::facts::{Recovery, Tool};
use crate::ports::ExecRequest;
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::time::Duration;
use tauminus_domain::host_install::PackageManager;

/// What a step is for. A failure of a `SudoCheck` step is the missing-permission case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StepRole {
    SudoCheck,
    Install,
}

/// One command of a plan: the words that run, in order. No shell reads them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Step {
    pub(super) words: Vec<String>,
    pub(super) role: StepRole,
}

/// The words every step script ends with: the program runs as a child and the shell stays above
/// it, so the token in the shell's command line (its `$0`) is in the process list for as long as
/// the program runs, whatever the program makes of its own arguments.
///
/// A stop the shell gets (`TERM`, `INT`, `HUP`) is passed to the program by the shell itself while
/// it still owns the child: the signal, a second of waiting inside the handler, and a second
/// signal only if the process is still this shell's own child. The second one is for a stop that
/// landed between the program's fork and its exec, when the new process still has the shell's
/// handler and loses it. There is no helper process and no signal to a pid the shell does not
/// own: [`STEP_HEAD`]'s `tm_mine` reads the parent of the pid and the answer is a child of this
/// shell or nothing. A stop that came before the program started ends the shell without starting
/// it. The loop at the end waits again while the pid is still the shell's child.
pub(super) const STEP_TAIL: &str = r#"[ -z "$tm_t" ] || exit 143; "$@" & tm_c=$!; [ -z "$tm_t" ] || tm_stop; wait "$tm_c"; tm_r=$?; while tm_mine "$tm_c"; do wait "$tm_c"; tm_r=$?; done; exit "$tm_r""#;

/// The first words of every step script: stderr joins the output, the functions of the stop, the
/// handler, and the marker that carries the token and the shell's pid. `sleep` and `ps` come from
/// the variables `TAUMINUS_SLEEP` and `TAUMINUS_PS`, absolute paths the plan found; no program is
/// named any other way.
pub(super) const STEP_HEAD: &str = r#"exec 2>&1; tm_mine() { tm_l=; { read -r tm_l < "/proc/$1/stat"; } 2>/dev/null || tm_l=; if [ -n "$tm_l" ]; then tm_l=${tm_l##*) }; set -- $tm_l; [ "${2:-}" = "$$" ]; else tm_l=$($TAUMINUS_PS -o ppid= -p "$1" 2>/dev/null); set -- $tm_l; [ "${1:-}" = "$$" ]; fi; }; tm_stop() { [ -z "$tm_c" ] || { kill -TERM "$tm_c" 2>/dev/null; $TAUMINUS_SLEEP 1; if tm_mine "$tm_c"; then kill -TERM "$tm_c" 2>/dev/null; fi; }; }; trap 'tm_t=1; tm_stop' TERM INT HUP; echo "tauminus-marker ${0#tauminus-step-} $$""#;

/// The variable that carries a script to the shell that runs it, as the text `printf %b` turns
/// back into the script (see [`crate::preflight::payload`]).
pub(super) const SCRIPT_VAR: &str = "TAUMINUS_SCRIPT";

/// The only script text on the command line of a step or of a check: it loads the real script from
/// [`SCRIPT_VAR`]. The command line stays a few dozen bytes before the first word that names it,
/// whatever the length of the script, because a `ps` may cut a line at 2 KiB (`BusyBox`) and the
/// token must be in what it shows.
pub(super) const LOADER: &str = r#"eval "$(printf %b "$TAUMINUS_SCRIPT")""#;

/// The prefix of the `$0` of a step, followed by its token.
pub(super) const STEP_NAME: &str = "tauminus-step-";

/// The fixed script of a step that writes nothing: [`STEP_HEAD`], then [`STEP_TAIL`]. One line, no
/// host text.
pub(super) const STEP_SCRIPT: &str = r#"exec 2>&1; tm_mine() { tm_l=; { read -r tm_l < "/proc/$1/stat"; } 2>/dev/null || tm_l=; if [ -n "$tm_l" ]; then tm_l=${tm_l##*) }; set -- $tm_l; [ "${2:-}" = "$$" ]; else tm_l=$($TAUMINUS_PS -o ppid= -p "$1" 2>/dev/null); set -- $tm_l; [ "${1:-}" = "$$" ]; fi; }; tm_stop() { [ -z "$tm_c" ] || { kill -TERM "$tm_c" 2>/dev/null; $TAUMINUS_SLEEP 1; if tm_mine "$tm_c"; then kill -TERM "$tm_c" 2>/dev/null; fi; }; }; trap 'tm_t=1; tm_stop' TERM INT HUP; echo "tauminus-marker ${0#tauminus-step-} $$"; [ -z "$tm_t" ] || exit 143; "$@" & tm_c=$!; [ -z "$tm_t" ] || tm_stop; wait "$tm_c"; tm_r=$?; while tm_mine "$tm_c"; do wait "$tm_c"; tm_r=$?; done; exit "$tm_r""#;

/// The fixed script a step of `role` runs. A writing step looks for a manual tmux first, in the
/// same remote action ([`super::facts::guarded_step_script`]).
pub(super) fn step_script(role: StepRole) -> String {
    match role {
        StepRole::SudoCheck => STEP_SCRIPT.to_owned(),
        StepRole::Install => super::facts::guarded_step_script(),
    }
}

/// The usual places of `env` and `sudo`; the plan uses the canonical paths the read checked, and
/// these only stand in where nothing was read. `env` and `sudo` are named by absolute path: a bare word would be looked up through PATH, which
/// a user who can write an early directory controls.
#[cfg(test)]
const ENV: &str = "/usr/bin/env";
/// `needrestart` on Debian and Ubuntu restarts services after an install; these two make it list
/// what it would restart and take no action, so the run changes tmux and its dependencies only.
const NEEDRESTART_LIST: &str = "NEEDRESTART_MODE=l";
const NEEDRESTART_SUSPEND: &str = "NEEDRESTART_SUSPEND=1";

/// Where sudo is, which is the same place the facts read checked.
#[cfg(test)]
fn sudo_program(manager: PackageManager) -> &'static str {
    if manager == PackageManager::Pkg {
        "/usr/local/bin/sudo"
    } else {
        "/usr/bin/sudo"
    }
}

fn words(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|p| (*p).to_owned()).collect()
}

/// The programs that run as root around the manager, by the canonical path the read checked. A
/// multicall binary carries its applet and runs as `<path> <applet>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Tools {
    /// `env`, which sets the front-end variables of apt.
    pub(super) env: Option<Tool>,
    /// `sudo`, when the commands run through it.
    pub(super) sudo: Option<Tool>,
}

impl Tools {
    #[cfg(test)]
    /// The usual places, for the layers above this one that only check the shape of the words.
    pub(super) fn usual(manager: PackageManager, sudo: bool) -> Self {
        Self {
            env: Some(Tool::plain(ENV.to_owned())),
            sudo: sudo.then(|| Tool::plain(sudo_program(manager).to_owned())),
        }
    }
}

/// The steps for installing tmux with `manager` found at `program`, run through the given tools.
/// With a `sudo`, a visible `sudo -n true` comes first and every command is prefixed `sudo -n`,
/// so the missing permission is its own step and never a guess from the manager's text.
pub(super) fn tmux_steps_with(manager: PackageManager, program: &str, tools: &Tools) -> Vec<Step> {
    let env_words = |extra: &[&str]| -> Vec<String> {
        let mut words = tools.env.as_ref().map(Tool::words).unwrap_or_default();
        words.extend(extra.iter().map(|w| (*w).to_owned()));
        words
    };
    let commands: Vec<Vec<String>> = match manager {
        PackageManager::Apt => vec![
            env_words(&[
                "DEBIAN_FRONTEND=noninteractive",
                NEEDRESTART_LIST,
                NEEDRESTART_SUSPEND,
                program,
                "update",
            ]),
            env_words(&[
                "DEBIAN_FRONTEND=noninteractive",
                NEEDRESTART_LIST,
                NEEDRESTART_SUSPEND,
                program,
                "install",
                "-y",
                "tmux",
            ]),
        ],
        PackageManager::Dnf | PackageManager::Yum => {
            vec![words(&[program, "install", "-y", "tmux"])]
        }
        PackageManager::Zypper => {
            vec![words(&[program, "--non-interactive", "install", "tmux"])]
        }
        PackageManager::Apk => vec![words(&[program, "add", "tmux"])],
        PackageManager::Pacman => {
            vec![words(&[program, "-S", "--noconfirm", "--needed", "tmux"])]
        }
        PackageManager::Pkg => vec![words(&[program, "install", "-y", "tmux"])],
        PackageManager::Port => vec![words(&[program, "install", "tmux"])],
    };
    let mut steps = Vec::new();
    if let Some(sudo) = &tools.sudo {
        let mut check = sudo.words();
        check.extend(words(&["-n", "true"]));
        steps.push(Step {
            words: check,
            role: StepRole::SudoCheck,
        });
    }
    for mut command in commands {
        if let Some(sudo) = &tools.sudo {
            let mut prefixed = sudo.words();
            prefixed.push("-n".to_owned());
            prefixed.append(&mut command);
            command = prefixed;
        }
        steps.push(Step {
            words: command,
            role: StepRole::Install,
        });
    }
    steps
}

/// The same steps through the usual places of the tools, for tests of the words.
#[cfg(test)]
pub(super) fn tmux_steps(manager: PackageManager, program: &str, sudo: bool) -> Vec<Step> {
    tmux_steps_with(manager, program, &Tools::usual(manager, sudo))
}

/// The command as the dialog shows it: the same quoting the SSH channel applies to the same
/// words.
pub(super) fn display(step: &Step) -> String {
    step.words
        .iter()
        .map(|w| crate::host_access::sh_quote(w))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The request that runs a step, named by its `token`. Its tail is [`display`]'s text; the words
/// are not changed. The token is the shell's `$0`, which shows in the process list, right after a
/// loader that is a few dozen bytes: the script itself travels in [`SCRIPT_VAR`], and the absolute
/// paths of the `sleep` and `ps` the shell uses in the variables beside it.
pub(super) fn request(
    step: &Step,
    timeout: Duration,
    token: &str,
    recovery: &Recovery,
) -> ExecRequest {
    let mut argv = vec![
        "sh".to_owned(),
        "-c".to_owned(),
        LOADER.to_owned(),
        format!("{STEP_NAME}{token}"),
    ];
    argv.extend(step.words.iter().cloned());
    let mut request = ExecRequest::new(argv);
    request.env = vec![(
        SCRIPT_VAR.to_owned(),
        crate::preflight::payload(&step_script(step.role)),
    )];
    request.env.extend(recovery.step_env());
    request.timeout = timeout;
    request.live_only = true;
    request
}

/// SHA-256 of the ordered words, as hex. Words are separated by NUL and steps by a newline,
/// so no two plans share a digest by shifting a boundary.
pub(super) fn digest(steps: &[Step]) -> String {
    let mut hasher = Sha256::new();
    for step in steps {
        for word in &step.words {
            hasher.update(word.as_bytes());
            hasher.update([0]);
        }
        hasher.update(b"\n");
    }
    hasher
        .finalize()
        .iter()
        .fold(String::with_capacity(64), |mut text, byte| {
            write!(text, "{byte:02x}").expect("formatting a String cannot fail");
            text
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_manager_runs_a_non_interactive_command_with_its_own_path() {
        for manager in PackageManager::ALL {
            for sudo in [false, true] {
                let steps = tmux_steps(manager, "/x/pm", sudo);
                let installs: Vec<_> = steps
                    .iter()
                    .filter(|s| s.role == StepRole::Install)
                    .collect();
                assert!(!installs.is_empty(), "{manager:?}");
                for step in &installs {
                    assert!(step.words.iter().any(|w| w == "/x/pm"), "{:?}", step.words);
                    assert!(
                        matches!(
                            step.words.last().map(String::as_str),
                            Some("tmux" | "update")
                        ),
                        "{:?}",
                        step.words
                    );
                    // Nothing before the manager's own word can read a password or ask.
                    let at = step.words.iter().position(|w| w == "/x/pm").unwrap();
                    for banned in [
                        "-S",
                        "--stdin",
                        "-A",
                        "-i",
                        "--interactive",
                        "su",
                        "sh",
                        "bash",
                    ] {
                        assert!(
                            !step.words[..at].iter().any(|w| w == banned),
                            "{:?}",
                            step.words
                        );
                    }
                    assert_eq!(
                        step.words.first().is_some_and(|w| w.ends_with("/bin/sudo")),
                        sudo,
                        "{:?}",
                        step.words
                    );
                    if sudo {
                        assert_eq!(step.words[1], "-n");
                    }
                }
                assert_eq!(
                    steps.first().map(|s| s.role),
                    Some(if sudo {
                        StepRole::SudoCheck
                    } else {
                        StepRole::Install
                    })
                );
            }
        }
    }

    #[test]
    fn apt_refreshes_the_index_first_and_sets_a_non_interactive_front_end() {
        let steps = tmux_steps(PackageManager::Apt, "/usr/bin/apt-get", true);
        let shown: Vec<_> = steps.iter().map(display).collect();
        assert_eq!(
            shown,
            [
                "'/usr/bin/sudo' '-n' 'true'",
                "'/usr/bin/sudo' '-n' '/usr/bin/env' 'DEBIAN_FRONTEND=noninteractive' 'NEEDRESTART_MODE=l' 'NEEDRESTART_SUSPEND=1' '/usr/bin/apt-get' 'update'",
                "'/usr/bin/sudo' '-n' '/usr/bin/env' 'DEBIAN_FRONTEND=noninteractive' 'NEEDRESTART_MODE=l' 'NEEDRESTART_SUSPEND=1' '/usr/bin/apt-get' 'install' '-y' 'tmux'",
            ]
        );
    }

    #[test]
    fn the_request_carries_the_shown_words_after_one_fixed_line() {
        let step = &tmux_steps(PackageManager::Apk, "/sbin/apk", false)[0];
        let request = request(
            step,
            Duration::from_secs(9),
            &"a".repeat(32),
            &Recovery::usual(false),
        );
        assert_eq!(
            request.argv[..4],
            [
                "sh",
                "-c",
                LOADER,
                &format!("tauminus-step-{}", "a".repeat(32))
            ]
        );
        assert_eq!(
            request.env,
            [
                (
                    SCRIPT_VAR.to_owned(),
                    crate::preflight::payload(&step_script(StepRole::Install))
                ),
                ("TAUMINUS_SLEEP".to_owned(), "/usr/bin/sleep".to_owned()),
                ("TAUMINUS_PS".to_owned(), "/usr/bin/ps".to_owned()),
            ]
        );
        // The token is in the first 256 bytes of the command line a `ps` shows, however long the
        // script is.
        let line = request.argv.join(" ");
        assert!(
            line.find("tauminus-step-").unwrap() + 14 + 32 <= 256,
            "{line}"
        );
        assert_eq!(request.argv[4..], step.words[..]);
        assert!(!STEP_SCRIPT.contains('\n'));
        assert!(LOADER.len() < 64 && !LOADER.contains('\n'));
        // The sudo check carries no guard: it writes nothing.
        let check = super::request(
            &Step {
                words: vec!["/usr/bin/sudo".into(), "-n".into(), "true".into()],
                role: StepRole::SudoCheck,
            },
            Duration::from_secs(1),
            &"b".repeat(32),
            &Recovery::usual(true),
        );
        assert_eq!(check.argv[2], LOADER);
        assert_eq!(check.env[0].1, crate::preflight::payload(STEP_SCRIPT));
        assert!(request.live_only);
        assert_eq!(request.timeout, Duration::from_secs(9));
        assert_eq!(request.env.len(), 3);
        assert_eq!(request.env_remove.len(), 0);
    }

    #[test]
    fn the_step_script_is_its_head_and_its_tail() {
        assert_eq!(STEP_SCRIPT, format!("{STEP_HEAD}; {STEP_TAIL}"));
        // The program is a child and the shell stays above it, so the token stays in the process
        // list: nothing replaces the shell.
        assert!(!STEP_SCRIPT.contains("exec \"$@\""));
        assert!(STEP_SCRIPT.contains("wait \"$tm_c\""));
    }

    /// Runs the real step script in a real shell with `words` as its program.
    #[cfg(target_os = "linux")]
    #[expect(
        clippy::disallowed_methods,
        reason = "a test runs a fixed script on this machine, with no async runtime to block"
    )]
    fn run_step(token: &str, words: &[&str]) -> (String, Option<i32>) {
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(LOADER)
            .env(
                SCRIPT_VAR,
                crate::preflight::payload(&step_script(StepRole::Install)),
            )
            .arg(format!("{STEP_NAME}{token}"))
            .args(words)
            .output()
            .unwrap();
        (String::from_utf8(out.stdout).unwrap(), out.status.code())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_real_step_script_prints_its_marker_first_and_keeps_the_programs_exit_code() {
        let token = "0123456789abcdef0123456789abcdef";
        let (out, code) = run_step(token, &["sh", "-c", "echo hello; exit 7"]);
        let mut lines = out.lines();
        let marker = lines.next().unwrap();
        let pid = marker
            .strip_prefix(&format!("tauminus-marker {token} "))
            .unwrap();
        assert!(pid.bytes().all(|b| b.is_ascii_digit()), "{marker}");
        assert_eq!(lines.next(), Some("hello"));
        assert_eq!(code, Some(7));
        let (out, code) = run_step(token, &["true"]);
        assert!(out.starts_with("tauminus-marker "), "{out}");
        assert_eq!(code, Some(0));
    }

    /// The absolute path of a program of this machine, as a plan would record it.
    #[cfg(target_os = "linux")]
    fn tool_path(name: &str) -> String {
        ["/usr/bin", "/bin"]
            .iter()
            .map(|d| format!("{d}/{name}"))
            .find(|p| std::path::Path::new(p).exists())
            .unwrap_or_else(|| panic!("{name} is missing on this machine"))
    }

    /// Starts the real step shell the way an adapter does, for the role's script, around `words`.
    /// `before` is shell text put in front of the script, to wrap a builtin in the test.
    #[cfg(target_os = "linux")]
    fn spawn_step(token: &str, before: &str, words: &[&str]) -> std::process::Child {
        use std::process::{Command, Stdio};
        Command::new("/bin/sh")
            .arg("-c")
            .arg(LOADER)
            .arg(format!("{STEP_NAME}{token}"))
            .args(words)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env(
                SCRIPT_VAR,
                crate::preflight::payload(&format!("{before}{}", step_script(StepRole::Install))),
            )
            .env("TAUMINUS_SLEEP", tool_path("sleep"))
            .env("TAUMINUS_PS", tool_path("ps"))
            .stdout(Stdio::piped())
            .spawn()
            .unwrap()
    }

    /// While the program runs, the shell is above it with the token in its command line, and a
    /// signal the shell gets reaches the program, in every one of several runs: the token is still
    /// there when the program is, a stop that lands at the instant of the fork and exec is not
    /// lost, and the shell leaves only after the program, with its status.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_real_step_script_keeps_its_token_in_the_process_list_and_a_stop_is_never_lost() {
        use std::io::{BufRead, BufReader};
        use std::process::Command;
        let token = "fedcba9876543210fedcba9876543210";
        for run in 0..6 {
            let mut shell = spawn_step(token, "", &["sleep", "30"]);
            let mut first = String::new();
            let mut reader = BufReader::new(shell.stdout.take().unwrap());
            reader.read_line(&mut first).unwrap();
            let pid = shell.id();
            assert!(first.starts_with("tauminus-marker "), "{first}");
            assert!(first.trim_end().ends_with(&format!(" {pid}")), "{first}");
            if run == 0 {
                // The command line of the shell, as `ps` reads it, holds the token.
                let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap();
                assert!(
                    String::from_utf8_lossy(&cmdline).contains(&format!("{STEP_NAME}{token}")),
                    "{cmdline:?}"
                );
            }
            // TERM at once, as a cancel that comes right after the start does.
            let started = std::time::Instant::now();
            Command::new("kill")
                .args(["-TERM", &pid.to_string()])
                .status()
                .unwrap();
            let status = shell.wait().unwrap();
            assert_eq!(status.code(), Some(143), "run {run}: {status:?}");
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "run {run}: the program was not stopped"
            );
            drop(reader);
        }
    }

    /// The step shell signals nothing it does not own. `kill` is wrapped to log its targets. The
    /// program exits at once, so it is gone by the time the shell looks again, and the pid it had
    /// could belong to anyone.
    #[cfg(target_os = "linux")]
    #[expect(
        clippy::disallowed_methods,
        reason = "a test runs fixed commands on this machine, with no async runtime to block"
    )]
    #[test]
    fn the_step_shell_signals_only_its_own_child_and_never_a_pid_it_has_reaped() {
        use std::io::Read;
        use std::process::Command;
        // The log is a file: the handler runs `kill` with its stderr dropped.
        let file = std::env::temp_dir().join(format!("tauminus-kill-log-{}", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let log = format!(
            "tm_log_kill() {{ echo \"KILL $*\" >> {}; command kill \"$@\"; }}\nalias kill=tm_log_kill\n",
            file.display()
        );
        // The first signal ends the program at once: the shell reaps it while it waits in the
        // handler, so a `kill` of that pid after the wait would signal whatever holds it now.
        let mut shell = spawn_step(
            "0123456789abcdef0123456789abcdef",
            &log,
            &["sh", "-c", "sleep 0.5"],
        );
        let mut out = shell.stdout.take().unwrap();
        // Wait for the marker, then stop it while the program runs.
        let mut seen = String::new();
        let mut byte = [0u8; 1];
        while !seen.ends_with('\n') {
            out.read_exact(&mut byte).unwrap();
            seen.push(char::from(byte[0]));
        }
        let own = shell.id().to_string();
        // Let the guard finish and the program start: a stop before that starts nothing. The
        // program is the child whose command line is exactly its own (a forked subshell of the
        // guard has the shell's command line, which holds those words too).
        let children = format!("/proc/{own}/task/{own}/children");
        let mut started = false;
        for _ in 0..200 {
            let list = std::fs::read_to_string(&children).unwrap_or_default();
            started = list.split_whitespace().any(|pid| {
                std::fs::read(format!("/proc/{pid}/cmdline"))
                    .is_ok_and(|c| c == b"sh\0-c\0sleep 0.5\0")
            });
            if started {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(started, "the program never started");
        Command::new("kill").args(["-TERM", &own]).status().unwrap();
        let status = shell.wait().unwrap();
        let mut ignored = String::new();
        out.read_to_string(&mut ignored).unwrap();
        let rest = std::fs::read_to_string(&file).unwrap_or_default();
        let _ = std::fs::remove_file(&file);
        let targets: Vec<&str> = rest
            .lines()
            .filter_map(|l| l.strip_prefix("KILL -TERM "))
            .collect();
        // One signal, to the child. Never two: the second would go to a pid the shell had reaped.
        assert_eq!(targets.len(), 1, "{rest:?} {ignored:?} {status:?}");
        assert_ne!(targets[0], own);
        assert!(targets[0].bytes().all(|b| b.is_ascii_digit()) && targets[0] != "0");
        let _ = Command::new("true").status();
    }

    /// The identity check the second signal rests on: a pid is the shell's own child, or it is not
    /// signalled. A process that is not its child (here, the shell's parent) is not.
    #[cfg(target_os = "linux")]
    #[expect(
        clippy::disallowed_methods,
        reason = "a test runs fixed commands on this machine, with no async runtime to block"
    )]
    #[test]
    fn the_ownership_check_accepts_a_child_of_the_shell_and_nothing_else() {
        use std::process::Command;
        let from = STEP_HEAD.find("tm_mine() {").unwrap();
        let to = STEP_HEAD.find("; tm_stop()").unwrap();
        let function = &STEP_HEAD[from..to];
        let script = format!(
            "{function}; sleep 5 & c=$!; tm_mine \"$c\" && echo child; tm_mine 1 || echo init; tm_mine \"$PPID\" || echo parent; tm_mine 999999999 || echo none; kill $c"
        );
        let out = Command::new("/bin/sh")
            .arg("-c")
            .arg(script)
            .env("PATH", "/usr/bin:/bin")
            .env("TAUMINUS_PS", tool_path("ps"))
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "child\ninit\nparent\nnone\n"
        );
    }

    #[test]
    fn the_step_shell_starts_no_helper_that_outlives_its_handler() {
        // The only background job is the program itself, and the handler waits inside itself for the
        // second signal: no `( ... ) &`, no detached `sleep`.
        assert_eq!(STEP_SCRIPT.matches(" & ").count(), 1, "{STEP_SCRIPT}");
        assert!(STEP_TAIL.contains("\"$@\" & tm_c=$!"));
        assert!(!STEP_HEAD.replace("2>&1", "").contains('&'));
        assert!(
            !STEP_SCRIPT.contains(") &") && !STEP_SCRIPT.contains(">/dev/null 2>&1 </dev/null &")
        );
        // A stop before the program started does not start it.
        assert!(STEP_TAIL.starts_with("[ -z \"$tm_t\" ] || exit 143; \"$@\" &"));
        // The handler is the only place that signals, after a wait inside itself.
        assert!(STEP_HEAD.contains("$TAUMINUS_SLEEP 1; if tm_mine"));
    }

    #[test]
    fn the_names_the_step_shell_keeps_are_used_by_nothing_between_its_head_and_its_tail() {
        // The guard of a writing step runs between the two. A name it also used would lose a stop
        // that came while it ran, so the names are ones no other script text has.
        let guarded = step_script(StepRole::Install);
        let body = guarded
            .strip_prefix(STEP_HEAD)
            .and_then(|rest| rest.strip_suffix(STEP_TAIL))
            .unwrap();
        for name in ["tm_c", "tm_t", "tm_r", "tm_l", "tm_stop", "tm_mine"] {
            assert!(!body.contains(name), "{name}");
        }
    }

    #[test]
    fn the_digest_follows_the_words_and_their_boundaries() {
        let a = vec![Step {
            words: vec!["a".into(), "bc".into()],
            role: StepRole::Install,
        }];
        let b = vec![Step {
            words: vec!["ab".into(), "c".into()],
            role: StepRole::Install,
        }];
        assert_ne!(digest(&a), digest(&b));
        assert_eq!(digest(&a), digest(&a.clone()));
        assert_eq!(digest(&a).len(), 64);
    }
}
