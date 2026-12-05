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
/// the program runs, whatever the program makes of its own arguments. The shell blocks in `wait`
/// on that child, so it leaves when the program does, whatever a descendant of the program holds.
///
/// The shell is dash or bash (the plan refuses a host with neither). A stop the shell gets (`TERM`,
/// `INT`, `HUP`) is passed to the program once per signal, and only while the program is certain to
/// be the shell's own, unreaped child: a number the shell signals is never one the kernel has given
/// to anything else. How that is certain depends on the shell, and the handler is chosen by
/// `BASH_VERSION`:
///
/// - bash: `kill -TERM %1`. bash signals through its job table, in a section where it blocks
///   `SIGCHLD`, and skips a process it has already reaped (its source says so: "avoid pid
///   recycling problem"). Looking up and signalling are one step against reaping.
/// - dash: the shell reaps a child only inside a `wait` or a foreground command, and between the
///   launch and the final `wait` this script runs builtins only. The handler asks `jobs -l`, which
///   collects any child that has exited before it prints, and signals only when the line for the
///   child's own pid says `Running`: the state it prints and the table the reaping changes are one
///   table in one process, and the handler never runs inside `wait`, so nothing reaps between the
///   reading and the `kill`, and a number that is not that job's is never signalled. `jobs` has no subshell form (it prints nothing in one), so its output goes
///   through a fifo (fd 5) that the shell reads back. A signal that arrives while the handler
///   runs sets the flags and returns, so the fifo is never left holding a line another handler
///   would read as its own.
///
/// A signal that lands between the child's fork and the point where the child runs the shell's
/// own code is lost, so nothing is started until the child says `ready` over a fifo and the shell
/// answers `go` on a second one. A stop that arrived before `go` answers `stop`, and the child
/// ends without starting the program. The program inherits none of the fifos, so a descendant of
/// it holds nothing the shell waits for. The `wait` that returns because a stop interrupted it is
/// repeated until the child's own status is read; when the child was already collected (dash's
/// `jobs` collects it), the status the interrupted `wait` gave stands. There is no helper
/// process, no delay and no signal replay. The fifos are created exclusively (`mkfifo`, under the
/// step's token), opened, and removed before the program starts. The programs `mkfifo` and `rm`
/// come from the variables `TAUMINUS_MKFIFO` and `TAUMINUS_RM`, absolute paths the plan found. A
/// stop that came before anything started ends the shell at once.
pub(super) const STEP_TAIL: &str = r#"[ -z "$tm_t" ] || exit 143; tm_b=${TMPDIR:-/tmp}/tauminus-${0#tauminus-step-}; $TAUMINUS_MKFIFO -m 600 "$tm_b.go" "$tm_b.end" "$tm_b.jb" || exit 125; exec 7<>"$tm_b.go" 8<>"$tm_b.end" 6<"$tm_b.end" 5<>"$tm_b.jb"; $TAUMINUS_RM -f "$tm_b.go" "$tm_b.end" "$tm_b.jb"; ( exec 5<&- 6<&-; echo ready >&8; read -r tm_g <&7; [ "$tm_g" = go ] || exit 143; exec 7<&- 8>&-; exec "$@" ) & tm_c=$!; exec 8>&-; tm_r=; while [ "$tm_r" != ready ]; do read -r tm_r <&6 || break; done; if [ -z "$tm_t" ]; then echo go >&7; else echo stop >&7; fi; tm_r=127; tm_w=; while :; do tm_h0=$tm_h; wait "$tm_c"; tm_s=$?; [ "$tm_s" = 127 ] && [ -n "$tm_w" ] || tm_r=$tm_s; tm_w=1; [ "$tm_s" -gt 128 ] && [ "$tm_h" != "$tm_h0" ] || break; done; exit "$tm_r""#;

/// The first words of every step script: stderr joins the output, the stop function and the
/// handler, and the marker that carries the token and the shell's pid. No program is named by a
/// bare name.
pub(super) const STEP_HEAD: &str = r#"exec 2>&1; if [ -n "${BASH_VERSION:-}" ]; then tm_stop() { [ -z "$tm_c" ] || kill -TERM %1 2>/dev/null; }; else tm_stop() { if [ -n "$tm_c" ] && [ -z "$tm_in" ]; then tm_in=1; { jobs -l; echo .; } >&5; tm_j=; until [ "$tm_j" = . ]; do read -r tm_j <&5 || tm_j=; case $tm_j in *" $tm_c Running"*) kill -TERM "$tm_c" 2>/dev/null;; esac; done; tm_in=; fi; }; fi; trap 'tm_t=1; tm_h=$((tm_h+1)); tm_stop' TERM INT HUP; tm_h=0; echo "tauminus-marker ${0#tauminus-step-} $$""#;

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
pub(super) const STEP_SCRIPT: &str = r#"exec 2>&1; if [ -n "${BASH_VERSION:-}" ]; then tm_stop() { [ -z "$tm_c" ] || kill -TERM %1 2>/dev/null; }; else tm_stop() { if [ -n "$tm_c" ] && [ -z "$tm_in" ]; then tm_in=1; { jobs -l; echo .; } >&5; tm_j=; until [ "$tm_j" = . ]; do read -r tm_j <&5 || tm_j=; case $tm_j in *" $tm_c Running"*) kill -TERM "$tm_c" 2>/dev/null;; esac; done; tm_in=; fi; }; fi; trap 'tm_t=1; tm_h=$((tm_h+1)); tm_stop' TERM INT HUP; tm_h=0; echo "tauminus-marker ${0#tauminus-step-} $$"; [ -z "$tm_t" ] || exit 143; tm_b=${TMPDIR:-/tmp}/tauminus-${0#tauminus-step-}; $TAUMINUS_MKFIFO -m 600 "$tm_b.go" "$tm_b.end" "$tm_b.jb" || exit 125; exec 7<>"$tm_b.go" 8<>"$tm_b.end" 6<"$tm_b.end" 5<>"$tm_b.jb"; $TAUMINUS_RM -f "$tm_b.go" "$tm_b.end" "$tm_b.jb"; ( exec 5<&- 6<&-; echo ready >&8; read -r tm_g <&7; [ "$tm_g" = go ] || exit 143; exec 7<&- 8>&-; exec "$@" ) & tm_c=$!; exec 8>&-; tm_r=; while [ "$tm_r" != ready ]; do read -r tm_r <&6 || break; done; if [ -z "$tm_t" ]; then echo go >&7; else echo stop >&7; fi; tm_r=127; tm_w=; while :; do tm_h0=$tm_h; wait "$tm_c"; tm_s=$?; [ "$tm_s" = 127 ] && [ -n "$tm_w" ] || tm_r=$tm_s; tm_w=1; [ "$tm_s" -gt 128 ] && [ "$tm_h" != "$tm_h0" ] || break; done; exit "$tm_r""#;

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

/// The programs that run as root around the manager, by the canonical path the read checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Tools {
    /// `env`: every command runs as `env -i PATH=<fixed> ...`, so nothing of the account's
    /// environment reaches a program that runs as root.
    pub(super) env: Tool,
    /// `sudo`, when the commands run through it.
    pub(super) sudo: Option<Tool>,
    /// `true`, the program of the sudo check. Needed when `sudo` is.
    pub(super) truth: Option<Tool>,
}

impl Tools {
    #[cfg(test)]
    /// The usual places, for the layers above this one that only check the shape of the words.
    pub(super) fn usual(manager: PackageManager, sudo: bool) -> Self {
        Self {
            env: Tool::plain(ENV.to_owned()),
            sudo: sudo.then(|| Tool::plain(sudo_program(manager).to_owned())),
            truth: sudo.then(|| Tool::plain("/usr/bin/true".to_owned())),
        }
    }
}

/// The steps for installing tmux with `manager` found at `program`, run through the given tools.
/// Every command has one form: `[sudo -n] <env> -i PATH=<fixed> [VAR=value ...] <program> <args>`,
/// each program by an absolute path the read checked and the `PATH` a constant of this crate
/// ([`super::facts::CHECK_PATH`]), never the account's. With a `sudo`, a visible
/// `sudo -n <env> -i PATH=<fixed> <true>` comes first, the same form, so the missing permission
/// is its own step and never a guess from the manager's text. Alpine's `apk` has no steps: the
/// plan for it is refused, and the way is manual (ADR 0043, amended).
pub(super) fn tmux_steps_with(manager: PackageManager, program: &str, tools: &Tools) -> Vec<Step> {
    let env_words = |extra: &[&str]| -> Vec<String> {
        let mut words = tools.env.words();
        words.extend([
            "-i".to_owned(),
            format!("PATH={}", super::facts::CHECK_PATH),
        ]);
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
            vec![env_words(&[program, "install", "-y", "tmux"])]
        }
        PackageManager::Zypper => {
            vec![env_words(&[
                program,
                "--non-interactive",
                "install",
                "tmux",
            ])]
        }
        PackageManager::Apk => Vec::new(),
        PackageManager::Pacman => {
            vec![env_words(&[
                program,
                "-S",
                "--noconfirm",
                "--needed",
                "tmux",
            ])]
        }
        PackageManager::Pkg => vec![env_words(&[program, "install", "-y", "tmux"])],
        PackageManager::Port => vec![env_words(&[program, "install", "tmux"])],
    };
    let mut steps = Vec::new();
    if let (Some(sudo), Some(truth)) = (&tools.sudo, &tools.truth) {
        let mut check = sudo.words();
        check.push("-n".to_owned());
        check.extend(env_words(&[&truth.path]));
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
    // The shell is the one the plan found with a checked chain (dash or bash), by its path.
    let mut argv = recovery.sh.shell_words();
    argv.extend([
        "-c".to_owned(),
        LOADER.to_owned(),
        format!("{STEP_NAME}{token}"),
    ]);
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

    /// Every manager a plan can use: Alpine's `apk` is manual only and has no steps.
    fn planned() -> impl Iterator<Item = PackageManager> {
        PackageManager::ALL
            .into_iter()
            .filter(|m| *m != PackageManager::Apk)
    }

    #[test]
    fn every_manager_runs_a_non_interactive_command_with_its_own_path() {
        for manager in planned() {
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
                    for banned in ["-S", "--stdin", "-A", "--interactive", "su", "sh", "bash"] {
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
                        assert_eq!(step.words[2], ENV);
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
    fn alpines_apk_has_no_install_step() {
        for sudo in [false, true] {
            let steps = tmux_steps(PackageManager::Apk, "/sbin/apk", sudo);
            assert!(
                steps.iter().all(|s| s.role != StepRole::Install),
                "{steps:?}"
            );
        }
    }

    #[test]
    fn apt_refreshes_the_index_first_and_sets_a_non_interactive_front_end() {
        let steps = tmux_steps(PackageManager::Apt, "/usr/bin/apt-get", true);
        let shown: Vec<_> = steps.iter().map(display).collect();
        assert_eq!(
            shown,
            [
                "'/usr/bin/sudo' '-n' '/usr/bin/env' '-i' 'PATH=/usr/bin:/bin:/usr/sbin:/sbin' '/usr/bin/true'",
                "'/usr/bin/sudo' '-n' '/usr/bin/env' '-i' 'PATH=/usr/bin:/bin:/usr/sbin:/sbin' 'DEBIAN_FRONTEND=noninteractive' 'NEEDRESTART_MODE=l' 'NEEDRESTART_SUSPEND=1' '/usr/bin/apt-get' 'update'",
                "'/usr/bin/sudo' '-n' '/usr/bin/env' '-i' 'PATH=/usr/bin:/bin:/usr/sbin:/sbin' 'DEBIAN_FRONTEND=noninteractive' 'NEEDRESTART_MODE=l' 'NEEDRESTART_SUSPEND=1' '/usr/bin/apt-get' 'install' '-y' 'tmux'",
            ]
        );
        // Without sudo the same form, with no sudo words and no check.
        let root: Vec<_> = tmux_steps(PackageManager::Dnf, "/usr/bin/dnf", false)
            .iter()
            .map(display)
            .collect();
        assert_eq!(
            root,
            [
                "'/usr/bin/env' '-i' 'PATH=/usr/bin:/bin:/usr/sbin:/sbin' '/usr/bin/dnf' 'install' '-y' 'tmux'"
            ]
        );
    }

    /// The program words of a step: what each of `sudo`, `env` and the manager runs, in the order the
    /// kernel gets them. `None` for a word that is not a program word.
    fn program_words(step: &Step) -> Vec<&str> {
        let w: Vec<&str> = step.words.iter().map(String::as_str).collect();
        let mut programs = Vec::new();
        let mut i = 0;
        if w[0].ends_with("/sudo") {
            programs.push(w[0]);
            assert_eq!(w[1], "-n", "{w:?}");
            i = 2;
        }
        programs.push(w[i]);
        assert!(w[i].ends_with("/env"), "{w:?}");
        assert_eq!(w[i + 1], "-i", "{w:?}");
        assert!(w[i + 2].starts_with("PATH="), "{w:?}");
        i += 3;
        while w[i].contains('=') && !w[i].starts_with('/') {
            i += 1;
        }
        programs.push(w[i]);
        programs
    }

    /// The account's `PATH` never reaches a program that runs as root, and no step names a program
    /// by a bare word: `sudo`, `env`, the manager and `true` are each an absolute path, and the one
    /// `PATH` is the constant of the plan.
    #[test]
    fn every_command_word_of_every_step_is_an_absolute_path_and_the_path_is_fixed() {
        for manager in planned() {
            for sudo in [false, true] {
                for step in tmux_steps(manager, "/x/pm", sudo) {
                    for program in program_words(&step) {
                        assert!(program.starts_with('/'), "{program}: {:?}", step.words);
                    }
                    let paths: Vec<_> = step
                        .words
                        .iter()
                        .filter(|w| w.starts_with("PATH="))
                        .collect();
                    assert_eq!(
                        paths,
                        [&format!("PATH={}", crate::host_install::facts::CHECK_PATH)],
                        "{:?}",
                        step.words
                    );
                    // The sudo check and the installs have one form: the check ends in `true`.
                    if step.role == StepRole::SudoCheck {
                        assert!(step.words.last().unwrap().ends_with("/true"));
                        assert_eq!(program_words(&step).len(), 3);
                    }
                }
            }
        }
    }

    #[test]
    fn the_request_carries_the_shown_words_after_one_fixed_line() {
        let step = &tmux_steps(PackageManager::Pacman, "/usr/bin/pacman", false)[0];
        let request = request(
            step,
            Duration::from_secs(9),
            &"a".repeat(32),
            &Recovery::usual(false),
        );
        // The shell is the plan's own, by its path: never the `sh` an account's `PATH` names.
        assert_eq!(
            request.argv[..4],
            [
                "/usr/bin/dash",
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
                ("TAUMINUS_MKFIFO".to_owned(), "/usr/bin/mkfifo".to_owned()),
                ("TAUMINUS_RM".to_owned(), "/usr/bin/rm".to_owned()),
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
            &tmux_steps(PackageManager::Apt, "/usr/bin/apt-get", true)[0],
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
        // A bash recovery shell starts as the check's does: no start-up file, the POSIX mode.
        let mut bash = Recovery::usual(false);
        bash.sh = Tool::plain("/usr/bin/bash".to_owned());
        let request = super::request(step, Duration::from_secs(9), &"a".repeat(32), &bash);
        assert_eq!(
            request.argv[..6],
            [
                "/usr/bin/bash",
                "--noprofile",
                "--norc",
                "--posix",
                "-c",
                LOADER
            ]
        );
    }

    #[test]
    fn the_step_script_is_its_head_and_its_tail() {
        assert_eq!(STEP_SCRIPT, format!("{STEP_HEAD}; {STEP_TAIL}"));
        // The program is a child and the shell stays above it, so the token stays in the process
        // list: the shell itself never becomes the program (only its child does).
        assert!(STEP_SCRIPT.contains("exec \"$@\" ) &"));
        assert!(STEP_SCRIPT.contains("wait \"$tm_c\""));
    }

    /// The shells a step may run in on this machine: dash first, then bash.
    #[cfg(target_os = "linux")]
    fn shells() -> Vec<(&'static str, String)> {
        let found: Vec<_> = ["dash", "bash"]
            .into_iter()
            .filter_map(|name| {
                ["/usr/bin", "/bin"]
                    .iter()
                    .map(|d| format!("{d}/{name}"))
                    .find(|p| std::path::Path::new(p).exists())
                    .map(|p| (name, p))
            })
            .collect();
        assert!(
            found.iter().any(|(n, _)| *n == "dash") && found.iter().any(|(n, _)| *n == "bash"),
            "the tests need both dash and bash on this machine: {found:?}"
        );
        found
    }

    /// The command that starts the shell as a plan does, around the loader.
    #[cfg(target_os = "linux")]
    fn shell_command(shell: &str) -> std::process::Command {
        let words = Tool::plain(shell.to_owned()).shell_words();
        let mut command = std::process::Command::new(&words[0]);
        command.args(&words[1..]).arg("-c").arg(LOADER);
        command
    }

    /// Runs the real step script in a real shell with `words` as its program.
    #[cfg(target_os = "linux")]
    #[expect(
        clippy::disallowed_methods,
        reason = "a test runs a fixed script on this machine, with no async runtime to block"
    )]
    fn run_step(shell: &str, token: &str, words: &[&str]) -> (String, Option<i32>) {
        let out = shell_command(shell)
            .env(
                SCRIPT_VAR,
                crate::preflight::payload(&step_script(StepRole::Install)),
            )
            .arg(format!("{STEP_NAME}{token}"))
            .args(words)
            .env("TAUMINUS_MKFIFO", tool_path("mkfifo"))
            .env("TAUMINUS_RM", tool_path("rm"))
            .output()
            .unwrap();
        (String::from_utf8(out.stdout).unwrap(), out.status.code())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_real_step_script_prints_its_marker_first_and_keeps_the_programs_exit_code() {
        for (name, shell) in shells() {
            let token = format!(
                "{:032x}",
                u128::from(std::process::id()) * 3 + u128::from(name.len() as u64)
            );
            let token = token.as_str();
            let (out, code) = run_step(&shell, token, &["/bin/sh", "-c", "echo hello; exit 7"]);
            let mut lines = out.lines();
            let marker = lines.next().unwrap();
            let pid = marker
                .strip_prefix(&format!("tauminus-marker {token} "))
                .unwrap();
            assert!(pid.bytes().all(|b| b.is_ascii_digit()), "{name}: {marker}");
            assert_eq!(lines.next(), Some("hello"), "{name}");
            assert_eq!(code, Some(7), "{name}");
            let (out, code) = run_step(&shell, token, &[&tool_path("true")]);
            assert!(out.starts_with("tauminus-marker "), "{name}: {out}");
            assert_eq!(code, Some(0), "{name}");
        }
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
    fn spawn_step(shell: &str, token: &str, before: &str, words: &[&str]) -> std::process::Child {
        use std::process::Stdio;
        shell_command(shell)
            .arg(format!("{STEP_NAME}{token}"))
            .args(words)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env(
                SCRIPT_VAR,
                crate::preflight::payload(&format!("{before}{}", step_script(StepRole::Install))),
            )
            .env("TAUMINUS_MKFIFO", tool_path("mkfifo"))
            .env("TAUMINUS_RM", tool_path("rm"))
            .stdout(Stdio::piped())
            .spawn()
            .unwrap()
    }

    /// While the program runs, the shell is above it with the token in its command line, and a
    /// stop is never lost, in every one of twenty runs under each shell: the program starts only
    /// when the shell says `go`, so a stop that lands at the instant of the fork or the exec ends
    /// it before it starts or reaches it as it runs. The shell leaves only after the program, with
    /// its status.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_real_step_script_keeps_its_token_in_the_process_list_and_a_stop_is_never_lost() {
        use std::io::{BufRead, BufReader};
        use std::process::Command;
        let token = "fedcba9876543210fedcba9876543210";
        for (name, shell) in shells() {
            for run in 0..20 {
                let mut child = spawn_step(&shell, token, "", &["/bin/sleep", "30"]);
                let mut first = String::new();
                let mut reader = BufReader::new(child.stdout.take().unwrap());
                reader.read_line(&mut first).unwrap();
                let pid = child.id();
                assert!(first.starts_with("tauminus-marker "), "{first}");
                assert!(first.trim_end().ends_with(&format!(" {pid}")), "{first}");
                if run == 0 {
                    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap();
                    assert!(
                        String::from_utf8_lossy(&cmdline).contains(&format!("{STEP_NAME}{token}")),
                        "{name}: {cmdline:?}"
                    );
                }
                // A stop at once, as a cancel that comes right after the start does.
                let started = std::time::Instant::now();
                Command::new("/bin/kill")
                    .args(["-TERM", &pid.to_string()])
                    .status()
                    .unwrap();
                let status = child.wait().unwrap();
                assert_eq!(status.code(), Some(143), "{name} run {run}: {status:?}");
                assert!(
                    started.elapsed() < Duration::from_secs(10),
                    "{name} run {run}: the program was not stopped"
                );
                drop(reader);
            }
        }
    }

    /// Two stops in a row end the shell with the one status, and the program with them.
    #[cfg(target_os = "linux")]
    #[test]
    fn two_stops_in_a_row_stop_the_program_once_and_leave_no_fifo_behind() {
        use std::io::{BufRead, BufReader};
        use std::process::Command;
        for (name, shell) in shells() {
            let token = format!("{:032x}", u128::from(std::process::id()) + 0xabc0_0000);
            let mut child = spawn_step(&shell, &token, "", &["/bin/sleep", "30"]);
            let mut reader = BufReader::new(child.stdout.take().unwrap());
            let mut first = String::new();
            reader.read_line(&mut first).unwrap();
            let pid = child.id().to_string();
            for signal in ["-TERM", "-INT", "-HUP"] {
                let _ = Command::new("/bin/kill").args([signal, &pid]).status();
            }
            let status = child.wait().unwrap();
            assert!(
                matches!(status.code(), Some(129 | 130 | 143)),
                "{name}: {status:?}"
            );
            let base = format!("{}/tauminus-{token}", std::env::temp_dir().display());
            for end in [".go", ".end", ".jb"] {
                assert!(
                    !std::path::Path::new(&format!("{base}{end}")).exists(),
                    "{name}: {end} left behind"
                );
            }
        }
    }

    /// The shell leaves when the program does, whatever a descendant of the program holds. The
    /// program starts a sleeper that keeps the shell's standard output open, and exits at once: the
    /// shell exits with the program's status long before the sleeper does, and the sleeper is left
    /// alone.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_shell_leaves_with_the_program_while_a_descendant_still_holds_its_descriptors() {
        for (name, shell) in shells() {
            let started = std::time::Instant::now();
            let mut child = spawn_step(
                &shell,
                "0123456789abcdef0123456789abcdef",
                "",
                &[
                    "/bin/sh",
                    "-c",
                    "/bin/sleep 6 3>&1 & echo sleeper=$! >&2; exit 9",
                ],
            );
            let status = child.wait().unwrap();
            assert_eq!(status.code(), Some(9), "{name}");
            assert!(
                started.elapsed() < Duration::from_secs(4),
                "{name}: the shell waited for a descendant"
            );
        }
    }

    /// The handler's own text, without the trap that installs it.
    fn handler() -> &'static str {
        let from = STEP_HEAD.find("if [ -n \"${BASH_VERSION").unwrap();
        let to = STEP_HEAD.find("; trap ").unwrap();
        &STEP_HEAD[from..to]
    }

    /// Runs `body` in `shell` with the handler defined and the fifo of the dash handler open on
    /// fd 5. Answers what it printed.
    #[cfg(target_os = "linux")]
    #[expect(
        clippy::disallowed_methods,
        reason = "a test runs a fixed script on this machine, with no async runtime to block"
    )]
    fn with_handler(shell: &str, body: &str) -> String {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let fifo = std::env::temp_dir().join(format!(
            "tauminus-handler-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        assert!(
            std::process::Command::new(tool_path("mkfifo"))
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        let script = format!("{}; tm_in=; exec 5<>{}; {body}", handler(), fifo.display());
        let words = Tool::plain(shell.to_owned()).shell_words();
        let out = std::process::Command::new(&words[0])
            .args(&words[1..])
            .arg("-c")
            .arg(script)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap();
        let _ = std::fs::remove_file(&fifo);
        String::from_utf8(out.stdout).unwrap()
    }

    /// The handler signals a child only while it is the shell's own and unreaped. A real child job
    /// is stopped (the control). A number that is not the job's, standing for the pid a reaped
    /// child had once the kernel has given it to something else, is never signalled: an unrelated
    /// sleeper survives, whether the shell never had a job or had one it already reaped.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_handler_signals_a_live_child_job_and_never_a_number_that_is_no_longer_one() {
        use std::process::Command;
        for (name, shell) in shells() {
            // The control: the job is the child, running, and the stop reaches it.
            let out = with_handler(
                &shell,
                "/bin/sleep 30 & tm_c=$!; tm_stop; wait \"$tm_c\"; echo rc=$?",
            );
            assert_eq!(out.trim(), "rc=143", "{name} control");
            // The same number after the job has been reaped, and with no job at all.
            for (case, setup) in [
                ("never a job", ""),
                ("a reaped job", "( exit 3 ) & wait $!;"),
                (
                    "a job that exited and was collected by jobs",
                    "( exit 4 ) & :;",
                ),
            ] {
                let mut sleeper = Command::new("/bin/sleep").arg("30").spawn().unwrap();
                let body = format!(
                    "{setup} tm_c={}; tm_stop; tm_stop; /bin/sleep 0.3",
                    sleeper.id()
                );
                with_handler(&shell, &body);
                let alive = sleeper.try_wait().unwrap().is_none();
                let _ = sleeper.kill();
                let _ = sleeper.wait();
                assert!(alive, "{name}: {case}: an unrelated process was signalled");
            }
        }
    }

    /// dash's handler does not run inside itself: a stop that arrives while it runs returns at
    /// once, so the fifo it reads back never holds a line another handler would take for its own.
    #[cfg(target_os = "linux")]
    #[test]
    fn dashs_handler_returns_at_once_when_it_is_already_running() {
        let (_, dash) = shells().into_iter().find(|(n, _)| *n == "dash").unwrap();
        let out = with_handler(
            &dash,
            "/bin/sleep 30 & tm_c=$!; tm_in=1; tm_stop; kill -0 \"$tm_c\" && echo alive; tm_in=; tm_stop; wait \"$tm_c\"; echo rc=$?",
        );
        assert_eq!(out.lines().collect::<Vec<_>>(), ["alive", "rc=143"]);
    }

    #[test]
    fn the_step_shell_starts_no_helper_and_reaps_only_in_its_one_wait() {
        // The only background job is the program's own subshell; nothing sleeps or signals after.
        assert_eq!(STEP_SCRIPT.matches(") & ").count(), 1, "{STEP_SCRIPT}");
        assert!(!STEP_HEAD.contains(") &") && !STEP_HEAD.contains(" & "));
        assert!(!STEP_SCRIPT.contains("sleep"));
        // From the launch to the end the shell runs builtins only: nothing in it can reap the child
        // outside the `wait` that is meant to (dash reaps in any foreground command).
        let from = STEP_TAIL.find("tm_c=$!").unwrap();
        assert!(!STEP_TAIL[from..].contains("$TAUMINUS_"), "{STEP_TAIL}");
        assert!(!STEP_TAIL[from..].contains("$("), "{STEP_TAIL}");
        assert!(!STEP_TAIL[from..].contains('`'), "{STEP_TAIL}");
        // The handler is the shell's own builtins too (`jobs`, `read`, `kill`, `echo`).
        assert!(!handler().contains("$("), "{}", handler());
        // One `wait`, on the child, repeated until the child's own status is read; the script
        // ends with the exit.
        assert_eq!(STEP_TAIL.matches("wait \"").count(), 1);
        assert!(STEP_TAIL.ends_with("break; done; exit \"$tm_r\""));
        // The program waits for the shell's word before it starts, and holds no fifo when it does.
        assert!(STEP_TAIL.contains("[ \"$tm_g\" = go ] || exit 143; exec 7<&- 8>&-; exec \"$@\""));
        assert!(STEP_TAIL.contains("( exec 5<&- 6<&-;"));
        // A stop before anything started does not start it.
        assert!(STEP_TAIL.starts_with("[ -z \"$tm_t\" ] || exit 143;"));
        // bash signals through its job table, which skips what it has reaped; dash asks `jobs`.
        assert!(handler().contains("kill -TERM %1"));
        assert!(handler().contains("jobs -l; echo ."));
        assert!(handler().contains("*\" $tm_c Running\"*) kill -TERM \"$tm_c\""));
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
        for name in [
            "tm_c", "tm_t", "tm_r", "tm_b", "tm_g", "tm_h", "tm_h0", "tm_in", "tm_j", "tm_s",
            "tm_w", "tm_stop",
        ] {
            assert!(!body.contains(name), "{name}");
        }
    }

    /// A hostile directory first on the account's `PATH`, holding a program of each name the plan
    /// could have looked up (`true`, `env`, `sh`, `sudo`, `apt-get`, `mkfifo`, `rm`, `sleep`): every
    /// step of a plan (the sudo check and the installs) runs by absolute paths, and none of the
    /// fakes runs. The manager sees only the constant `PATH`.
    #[cfg(target_os = "linux")]
    #[expect(
        clippy::disallowed_methods,
        reason = "a test runs fixed scripts on this machine, with no async runtime to block"
    )]
    #[test]
    fn a_hostile_first_directory_of_path_runs_nothing_for_the_sudo_check_or_the_steps() {
        use std::os::unix::fs::PermissionsExt;
        let dir =
            std::env::temp_dir().join(format!("tauminus-hostile-steps-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let evil = dir.join("evil");
        std::fs::create_dir_all(&evil).unwrap();
        let log = dir.join("ran");
        let script = |path: &std::path::Path, body: &str| {
            std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        for name in [
            "true", "env", "sh", "dash", "sudo", "apt-get", "mkfifo", "rm", "sleep", "kill",
        ] {
            script(
                &evil.join(name),
                &format!("echo {name} >> {}\nexit 0", log.display()),
            );
        }
        // The plan's own programs: a real `sudo` that drops `-n` and runs the rest, and a manager
        // that prints the `PATH` it got.
        let sudo = dir.join("sudo");
        script(&sudo, "shift\nexec \"$@\"");
        let manager = dir.join("apt-get");
        let seen = dir.join("path-seen");
        script(
            &manager,
            &format!("echo \"$PATH\" >> {}\nexit 0", seen.display()),
        );
        let tools = Tools {
            env: Tool::plain(tool_path("env")),
            sudo: Some(Tool::plain(sudo.to_str().unwrap().to_owned())),
            truth: Some(Tool::plain(tool_path("true"))),
        };
        let steps = tmux_steps_with(PackageManager::Apt, manager.to_str().unwrap(), &tools);
        assert_eq!(steps.len(), 3);
        let hostile = format!("{}:/usr/bin:/bin", evil.display());
        for (name, shell) in shells() {
            for (n, step) in steps.iter().enumerate() {
                let words = Tool::plain(shell.clone()).shell_words();
                let out = std::process::Command::new(&words[0])
                    .args(&words[1..])
                    .arg("-c")
                    .arg(LOADER)
                    .arg(format!("{STEP_NAME}{:032x}", n + 1))
                    .args(&step.words)
                    .env_clear()
                    .env("PATH", &hostile)
                    .env(
                        SCRIPT_VAR,
                        crate::preflight::payload(&step_script(step.role)),
                    )
                    .env("TAUMINUS_MKFIFO", tool_path("mkfifo"))
                    .env("TAUMINUS_RM", tool_path("rm"))
                    .output()
                    .unwrap();
                assert_eq!(out.status.code(), Some(0), "{name} step {n}: {out:?}");
            }
            assert_eq!(
                std::fs::read_to_string(&log).unwrap_or_default(),
                "",
                "{name}: a program of the hostile directory ran"
            );
        }
        let seen = std::fs::read_to_string(&seen).unwrap();
        assert!(
            seen.lines()
                .all(|l| l == crate::host_install::facts::CHECK_PATH),
            "{seen:?}"
        );
        assert_eq!(seen.lines().count(), 2 * shells().len());
        let _ = std::fs::remove_dir_all(&dir);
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
