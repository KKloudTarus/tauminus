// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Whether a holder started by a sign-in over SSH outlives it. systemd-logind
//! can be told to end everything of a user who signs out. What runs under
//! the user's own service manager is spared if the user "lingers".

/// Where a holder has to run to stay.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Stay {
    /// Where the sign-in put it.
    Here,
    /// In a scope of the user's service manager.
    Scope,
    /// Nowhere: it would end with the connection.
    Nowhere,
}

/// What to say when there is no place for it.
pub(super) const NOWHERE: &str = "this host ends everything a user runs when they sign out (KillUserProcesses in logind.conf), and lingering is off for this user";

/// Reads what `busctl` said: the manager's `KillUserProcesses`,
/// `KillOnlyUsers` and `KillExcludeUsers`, a line each, and the user's `Name`
/// and `Linger`. An answer nobody can read leaves things as most systems
/// have them, where nothing is ended.
fn read(manager: &str, user: &str) -> Stay {
    let mut manager = manager.lines();
    if manager.next().map(str::trim) != Some("b true") {
        return Stay::Here;
    }
    let mut user = user.lines();
    let name = user.next().and_then(|line| line.trim().strip_prefix("s "));
    let mut named = || {
        let line = manager.next().unwrap_or_default();
        // `as 2 "one" "two"`
        let names = line.split_whitespace().skip(2);
        (
            names.clone().count(),
            names.map(Some).any(|one| one == name),
        )
    };
    let (only, among) = named();
    let (_, spared) = named();
    if spared || (only > 0 && !among) {
        return Stay::Here;
    }
    if user.next().map(str::trim) == Some("b true") {
        Stay::Scope
    } else {
        Stay::Nowhere
    }
}

/// Looks at how this process was started. Nothing to find without systemd.
pub(super) fn look() -> Stay {
    const MANAGER: &str = "/org/freedesktop/login1";
    if std::env::var_os("SSH_CONNECTION").is_none() {
        // The user's own computer: closing the app is no signing out.
        return Stay::Here;
    }
    let groups = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    if !in_session(&groups) {
        return Stay::Here;
    }
    let manager = ask(
        MANAGER,
        "org.freedesktop.login1.Manager",
        &["KillUserProcesses", "KillOnlyUsers", "KillExcludeUsers"],
    );
    if !manager.starts_with("b true") {
        return Stay::Here;
    }
    let user = format!("{MANAGER}/user/_{}", nix::unistd::getuid());
    let user = ask(&user, "org.freedesktop.login1.User", &["Name", "Linger"]);
    read(&manager, &user)
}

/// Whether logind made a scope for this sign-in, which it can end.
fn in_session(groups: &str) -> bool {
    groups.lines().any(|line| {
        let mut parts = line.split('/');
        parts.any(|part| part.starts_with("session-") && part.strip_suffix(".scope").is_some())
    })
}

#[expect(
    clippy::disallowed_methods,
    reason = "this process does nothing else, and the question has a time limit"
)]
fn ask(object: &str, interface: &str, properties: &[&str]) -> String {
    let answer = std::process::Command::new("busctl")
        .args(["--system", "--timeout=3", "get-property"])
        .args(["org.freedesktop.login1", object, interface])
        .args(properties)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output();
    let answer = answer.map(|answer| answer.stdout).unwrap_or_default();
    String::from_utf8_lossy(&answer).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_sign_in_that_logind_ends_needs_another_place() {
        let me = |linger| format!("s \"me\"\nb {linger}\n");
        let on = "b true\nas 0\nas 1 \"root\"\n";
        assert_eq!(read(on, &me(false)), Stay::Nowhere);
        assert_eq!(read(on, &me(true)), Stay::Scope);
        assert_eq!(read("b false\nas 0\nas 0\n", &me(false)), Stay::Here);
        // Lists of users: only these, or all but these.
        let some = "b true\nas 2 \"you\" \"me\"\nas 0\n";
        assert_eq!(read(some, &me(false)), Stay::Nowhere);
        assert_eq!(read("b true\nas 1 \"you\"\nas 0\n", &me(false)), Stay::Here);
        assert_eq!(read("b true\nas 0\nas 1 \"me\"\n", &me(false)), Stay::Here);
        // No systemd, or one that says something else.
        for none in ["", "b\n", "Failed to connect"] {
            assert_eq!(read(none, ""), Stay::Here);
        }
        assert_eq!(read("b true\n", ""), Stay::Nowhere);
    }

    #[test]
    fn a_session_scope_is_found_in_both_versions_of_cgroups() {
        let one = "0::/user.slice/user-1000.slice/session-c1.scope\n";
        assert!(in_session(one));
        let old = "2:cpu:/\n1:name=systemd:/user.slice/user-1000.slice/session-3.scope\n0::/\n";
        assert!(in_session(old));
        let service = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/x.scope\n";
        assert!(!in_session(service));
        assert!(!in_session("0::/\n"));
    }
}
