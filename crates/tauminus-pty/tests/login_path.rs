// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! An app that macOS started with the system's own folders runs what only the
//! user's login shell can find (ADR 0054). One test in a process of its own:
//! the `PATH` is read once for the whole process.

#![cfg(unix)]

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::time::Duration;

use tauminus_app::ports::{ExecError, ExecRequest, HostExec as _, ShellFinder as _};
use tauminus_app::search_path;
use tauminus_domain::HostRef;
use tauminus_pty::{LocalHost, NativeShellFinder, read_path_of};

fn program(at: &Path, text: &str) {
    std::fs::write(at, format!("#!/bin/sh\n{text}\n")).unwrap();
    std::fs::set_permissions(at, std::fs::Permissions::from_mode(0o755)).unwrap();
}

async fn said(argv: &[&str], change: impl FnOnce(&mut ExecRequest)) -> String {
    let argv = argv.iter().map(|&word| word.to_owned()).collect();
    let mut request = ExecRequest::new(argv);
    change(&mut request);
    let out = LocalHost::new().run(&HostRef::Local, request).await;
    String::from_utf8(out.unwrap().stdout).unwrap()
}

#[tokio::test]
async fn commands_run_with_the_path_of_the_login_shell() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("only in the shell's files");
    std::fs::create_dir(&bin).unwrap();
    program(&bin.join("tauminus-demo-cli"), "echo found");
    program(&bin.join("nu"), "");
    // Its interactive files start another program in its place, as some do
    // that open a terminal multiplexer. The second try goes without them.
    let shell = dir.path().join("shell");
    let go = dir.path().join("go");
    // The script names what is beside it without a path, which would need quotes.
    program(
        &shell,
        "cd \"${0%/*}\" || exit\n[ \"$2\" = -i ] && exec true\n\
         while [ ! -e go ]; do sleep 0.05; done\n\
         export PATH=\"$PWD/only in the shell's files:$PATH\"\n\
         for last; do :; done\neval \"$last\"",
    );

    let _shell = read_path_of(shell, [Duration::from_secs(120); 2]);
    // One that is cancelled does not wait for the shell.
    let (_cancel, cancelled) = tokio::sync::watch::channel(true);
    let request = ExecRequest::new(vec!["tauminus-demo-cli".into()]);
    let host = LocalHost::new();
    let host = host.bind(&HostRef::Local, false).await.unwrap();
    let result = host.run_cancellable(request, Some(cancelled)).await;
    assert!(matches!(result, Err(ExecError::Cancelled)), "{result:?}");
    assert_eq!(search_path::known(), None);
    // This one does.
    let (found, ()) = tokio::join!(said(&["tauminus-demo-cli"], |_| ()), async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        std::fs::write(&go, "").unwrap();
    });
    assert_eq!(found, "found\n");

    let show = ["/bin/sh", "-c", "printf %s \"$PATH\""];
    let first = |path: &str| path.split(':').next() == bin.to_str();
    assert!(first(&said(&show, |_| ()).await));
    // The install path's launchers and a request that names or removes `PATH`
    // do not take it.
    let trusted = said(&show, |request| request.trusted_launch = true);
    assert!(!first(&trusted.await));
    let removed = said(&show, |request| request.env_remove = vec!["PAT*".into()]);
    assert!(!first(&removed.await));
    let own = [("PATH".to_owned(), "/bin".to_owned())];
    let named = said(&show, |request| request.env = own.to_vec());
    assert_eq!(named.await, "/bin");

    let shells = NativeShellFinder.shells();
    let nu = bin.join("nu");
    let listed = shells.iter().any(|shell| Path::new(&shell.path) == nu);
    // A machine whose default shell is `nu` lists that one.
    assert!(listed || shells[0].name == "nu", "{shells:?}");
}
