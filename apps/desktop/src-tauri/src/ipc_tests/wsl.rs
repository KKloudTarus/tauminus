// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;

#[test]
fn distribution_rows_are_injected_without_changing_the_native_default() {
    let source = crate::commands::WslShells(Arc::new(|| {
        vec![tauminus_pty::wsl::WslDistro {
            name: "Ubuntu Work 研究".into(),
            default: true,
        }]
    }));
    let (app, _scratch) = app_with_builder("wsl-rows", |_| {}, mock_builder().manage(source));
    let rows = call(&app, "local_shells", json!({})).unwrap();
    let distros: Vec<_> = rows
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| {
            row["path"]
                .as_str()
                .is_some_and(|path| path.starts_with("wsl:"))
        })
        .collect();
    if cfg!(windows) {
        assert_eq!(distros.len(), 1);
        assert_eq!(distros[0]["path"], "wsl:Ubuntu Work 研究");
        assert_eq!(distros[0]["default"], false);
    } else {
        assert_eq!(distros, Vec::<&Value>::new());
    }
    assert_eq!(
        rows.as_array()
            .unwrap()
            .iter()
            .filter(|row| row["default"] == true)
            .count(),
        1
    );
}

#[cfg(windows)]
mod launch {
    use super::*;
    use std::sync::Mutex;

    use tauminus_app::ports::{
        HeldNote, LaunchError, PtyLauncher, TerminalEvent, TerminalInput, TerminalStream,
        Terminator,
    };
    use tauminus_domain::{LocalShell, SessionId, TerminalSize};
    use tokio::sync::mpsc;

    #[derive(Default)]
    struct NoTerminator;

    impl Terminator for NoTerminator {
        fn terminate(&self) {}
    }

    #[derive(Default)]
    struct Recording {
        launched: Mutex<Vec<LocalShell>>,
        events: Mutex<Vec<mpsc::Sender<TerminalEvent>>>,
        inputs: Mutex<Vec<mpsc::Receiver<TerminalInput>>>,
    }

    impl Recording {
        fn launches(&self) -> usize {
            self.launched.lock().unwrap().len()
        }

        fn take_shell(&self) -> LocalShell {
            self.launched
                .lock()
                .unwrap()
                .pop()
                .expect("a stream was launched")
        }
    }

    impl PtyLauncher for Recording {
        fn launch(
            &self,
            _shell: &LocalShell,
            _size: TerminalSize,
        ) -> Result<TerminalStream, LaunchError> {
            unreachable!("session_open uses launch_kept")
        }

        fn launch_kept(
            &self,
            _id: SessionId,
            shell: &LocalShell,
            _size: TerminalSize,
            _note: &HeldNote,
        ) -> Result<TerminalStream, LaunchError> {
            self.launched.lock().unwrap().push(shell.clone());
            let (events_tx, events_rx) = mpsc::channel(8);
            let (input_tx, input_rx) = mpsc::channel(8);
            self.events.lock().unwrap().push(events_tx);
            self.inputs.lock().unwrap().push(input_rx);
            Ok(TerminalStream {
                input: input_tx,
                events: events_rx,
                terminator: Box::new(NoTerminator),
            })
        }
    }

    fn inventory(
        distros: Arc<Mutex<Vec<tauminus_pty::wsl::WslDistro>>>,
    ) -> crate::commands::WslShells {
        crate::commands::WslShells(Arc::new(move || distros.lock().unwrap().clone()))
    }

    fn open_args(shell: &str) -> Value {
        json!({
            "project": "home",
            "size": {"cols": 80, "rows": 24},
            "shell": shell,
            "onOutput": "__CHANNEL__:1",
            "onExit": "__CHANNEL__:2"
        })
    }

    #[test]
    fn a_listed_distro_removed_before_session_open_is_refused_without_a_launch() {
        let distros = Arc::new(Mutex::new(vec![tauminus_pty::wsl::WslDistro {
            name: "Ubuntu Work 研究".into(),
            default: true,
        }]));
        let launcher = Arc::new(Recording::default());
        let builder = mock_builder()
            .manage(inventory(Arc::clone(&distros)))
            .manage(Arc::clone(&launcher) as Arc<dyn PtyLauncher>);
        let (app, _scratch) = app_with_builder("wsl-removed-before-open", |_| {}, builder);
        let rows = call(&app, "local_shells", json!({})).unwrap();
        assert!(
            rows.as_array()
                .unwrap()
                .iter()
                .any(|row| row["path"] == "wsl:Ubuntu Work 研究"),
            "{rows}"
        );
        distros.lock().unwrap().clear();
        let refused = call(&app, "session_open", open_args("wsl:Ubuntu Work 研究")).unwrap_err();
        assert_eq!(refused["code"], "invalid_argument", "{refused}");
        assert!(
            refused["message"]
                .as_str()
                .unwrap()
                .contains("wsl:Ubuntu Work 研究"),
            "{refused}"
        );
        assert_eq!(launcher.launches(), 0);
    }

    #[test]
    fn a_listed_unicode_space_distro_launches_system_wsl_with_one_exact_argument() {
        let distros = Arc::new(Mutex::new(vec![tauminus_pty::wsl::WslDistro {
            name: "Ubuntu Work 研究".into(),
            default: true,
        }]));
        let launcher = Arc::new(Recording::default());
        let builder = mock_builder()
            .manage(inventory(Arc::clone(&distros)))
            .manage(Arc::clone(&launcher) as Arc<dyn PtyLauncher>);
        let (app, _scratch) = app_with_builder("wsl-open-exact-args", |_| {}, builder);
        let rows = call(&app, "local_shells", json!({})).unwrap();
        assert!(
            rows.as_array()
                .unwrap()
                .iter()
                .any(|row| row["path"] == "wsl:Ubuntu Work 研究"),
            "{rows}"
        );
        let id = call(&app, "session_open", open_args("wsl:Ubuntu Work 研究")).unwrap();
        assert_eq!(launcher.launches(), 1);
        let shell = launcher.take_shell();
        let expected = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap())
            .join("System32")
            .join("wsl.exe")
            .to_string_lossy()
            .into_owned();
        assert_eq!(shell.program.as_deref(), Some(expected.as_str()));
        assert_eq!(shell.args, ["--distribution", "Ubuntu Work 研究"]);
        call(&app, "session_close", json!({"id": id})).unwrap();
    }
}
