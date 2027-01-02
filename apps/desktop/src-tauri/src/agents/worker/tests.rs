// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::fs;
use std::path::Path;
use std::sync::Arc;
#[cfg(unix)]
use std::time::Duration;

use tauminus_app::ports::LaunchParts;
use tauminus_domain::SessionId;
use tauminus_domain::agent_launch::AgentCli;
#[cfg(unix)]
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

use super::super::program;
use super::files::Runtime;

#[cfg(unix)]
#[tokio::test]
async fn server_uses_the_pinned_prefix_environment_and_folder_then_reaps() {
    use nix::sys::signal::kill;
    use nix::unistd::Pid;
    use std::os::unix::fs::PermissionsExt as _;

    let root = tempfile::tempdir().unwrap();
    let tool = root.path().join("codex");
    fs::copy("/bin/sh", &tool).unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o700)).unwrap();
    let path = tool.to_str().unwrap();
    let mut pinned = program::resolve(AgentCli::Codex, path, path).unwrap();
    pinned.argv.extend([
        "-c".into(),
        r#"read line; echo "$$"; echo "$PWD/$CODEX_HOME/$0/$1/$line"; exec sleep 60"#.into(),
    ]);
    let start = super::starter(pinned, vec![("CODEX_HOME", "home with space".into())]);
    let (mut input, output) = start(
        &["app-server".into(), "two words".into()],
        root.path().to_str().unwrap(),
    )
    .unwrap();
    input.write_all(b"ready\n").await.unwrap();
    let mut lines = BufReader::new(output).lines();
    let pid = Pid::from_raw(lines.next_line().await.unwrap().unwrap().parse().unwrap());
    assert_eq!(
        lines.next_line().await.unwrap().unwrap(),
        format!(
            "{}/home with space/app-server/two words/ready",
            root.path().canonicalize().unwrap().display()
        )
    );
    drop(input);
    drop(lines);
    tokio::time::timeout(Duration::from_secs(3), async {
        while kill(pid, None).is_ok() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_replaced_program_and_a_failed_spawn_never_echo_launch_data() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("codex.exe");
    let magic: &[u8] = if cfg!(windows) { b"MZ" } else { b"\x7fELF" };
    fs::write(&path, magic).unwrap();
    let path = path.to_str().unwrap();
    let pin = program::resolve(AgentCli::Codex, path, path).unwrap();
    let start = super::starter(pin, vec![("CODEX_HOME", "sensitive".into())]);
    let runtime = Runtime::open(root.path(), root.path()).unwrap();
    let mut parts = settings();
    let failed = (|| {
        let _files = runtime.stage(SessionId::new(1), &mut parts)?;
        assert!(Path::new(&parts.args[2]).is_file());
        start(&parts.args, "not a valid folder")
    })();
    assert_eq!(
        failed.err().as_deref(),
        Some("Could not start Codex app-server")
    );
    assert!(!Path::new(&parts.args[2]).parent().unwrap().exists());
    fs::write(path, b"other").unwrap();
    assert_eq!(
        start(&parts.args, path).err().as_deref(),
        Some("Codex program changed")
    );
}

fn settings() -> LaunchParts {
    LaunchParts {
        args: vec![
            "-p".into(),
            "--settings".into(),
            "claude.json".into(),
            "claude.json".into(),
        ],
        files: vec![("claude.json".into(), b"hooks".to_vec())],
        task_in_args: true,
        ..LaunchParts::default()
    }
}

#[test]
fn settings_are_private_and_ready_before_spawn_then_removed_with_the_session() {
    let root = tempfile::tempdir().unwrap();
    let runtime = Runtime::open(root.path(), root.path()).unwrap();
    let session = SessionId::new(17);
    let mut parts = settings();
    let files = runtime.stage(session, &mut parts).unwrap().unwrap();
    let path = Path::new(&parts.args[2]);
    assert!(path.is_absolute());
    assert!(path.ends_with(Path::new(&session.hex()).join("claude.json")));
    assert_eq!(fs::read(path).unwrap(), b"hooks");
    assert_eq!(parts.args[3], "claude.json");
    let dir = path.parent().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        assert!(dir.starts_with(root.path().join(".tauminus/run")));
        assert_eq!(fs::metadata(dir).unwrap().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(path).unwrap().mode() & 0o777, 0o600);
    }
    assert!(runtime.stage(session, &mut settings()).is_err());
    assert_eq!(fs::read(path).unwrap(), b"hooks");
    drop(files);
    assert!(!dir.exists());
}

#[test]
fn relative_files_share_a_private_subfolder_and_roll_back_together() {
    let root = tempfile::tempdir().unwrap();
    let runtime = Runtime::open(root.path(), root.path()).unwrap();
    let session = SessionId::new(18);
    let mut parts = settings();
    parts.args[2] = "hooks/claude.json".into();
    parts.files[0].0 = parts.args[2].clone();
    parts.files.push(("hooks/other".into(), b"more".to_vec()));
    let files = runtime.stage(session, &mut parts).unwrap().unwrap();
    let hooks = Path::new(&parts.args[2]).parent().unwrap();
    assert_eq!(fs::read(hooks.join("other")).unwrap(), b"more");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        assert_eq!(fs::metadata(hooks).unwrap().mode() & 0o777, 0o700);
    }
    let dir = hooks.parent().unwrap();
    drop(files);
    for name in [
        "",
        ".",
        "..",
        "/file",
        "../outside",
        "a/../../file",
        r"..\file",
        r"C:\file",
        "D:file",
        r"\\host\share",
        "x:stream",
        "nul.txt",
        "a/.. ",
        "claude.json",
    ] {
        let mut bad = settings();
        bad.files.push((name.into(), b"private".to_vec()));
        assert!(runtime.stage(session, &mut bad).is_err(), "{name}");
        assert!(!dir.exists());
        assert!(!dir.parent().unwrap().join("outside").exists());
        assert_eq!(bad.args, settings().args);
    }
    assert!(
        runtime
            .stage(session, &mut LaunchParts::default())
            .unwrap()
            .is_none()
    );
    assert!(!dir.exists());
}

#[test]
fn startup_only_removes_confirmed_stale_sessions_from_its_snapshot() {
    use tauminus_app::ports::{KeptSession, KeptState};

    let root = tempfile::tempdir().unwrap();
    let runtime = Runtime::open(root.path(), root.path()).unwrap();
    let leave = |n| {
        let mut parts = settings();
        runtime
            .stage(SessionId::new(n), &mut parts)
            .unwrap()
            .unwrap()
            .follow();
        Path::new(&parts.args[2]).parent().unwrap().to_owned()
    };
    let live = leave(1);
    let unknown = leave(2);
    let ended = leave(3);
    let stale = leave(4);
    let mut opening = settings();
    let pending = runtime
        .stage(SessionId::new(8), &mut opening)
        .unwrap()
        .unwrap();
    let folder = live.parent().unwrap();
    let unrelated = folder.join("notes");
    fs::create_dir(&unrelated).unwrap();
    let foreign = folder.join(SessionId::new(9).hex());
    fs::create_dir(&foreign).unwrap();
    let file = folder.join(SessionId::new(7).hex());
    fs::write(&file, b"leave this").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&live, folder.join(SessionId::new(6).hex())).unwrap();

    runtime.snapshot().unwrap().sweep(Ok((vec![], false)));
    runtime.snapshot().unwrap().sweep(Err("unavailable".into()));
    assert!(stale.exists());
    let at_start = runtime.snapshot().unwrap();
    // Another launch acquired a lock while holder discovery was running.
    let claimed = tauminus_pty::held::try_session_lock(&stale.join(".active")).unwrap();
    let fresh = leave(5);
    at_start.sweep(Ok((
        vec![
            KeptSession {
                id: SessionId::new(1),
                state: KeptState::Here,
            },
            KeptSession {
                id: SessionId::new(2),
                state: KeptState::Unreachable,
            },
            KeptSession {
                id: SessionId::new(3),
                state: KeptState::Ended { code: Some(0) },
            },
        ],
        true,
    )));

    for path in [&fresh, &live, &unknown] {
        assert_eq!(fs::read(path.join("claude.json")).unwrap(), b"hooks");
    }
    assert!(unrelated.is_dir());
    assert!(foreign.is_dir());
    assert!(file.is_file());
    assert_eq!(fs::read(&opening.args[2]).unwrap(), b"hooks");
    drop(pending);
    #[cfg(unix)]
    assert!(folder.join(SessionId::new(6).hex()).is_symlink());
    assert!(!ended.exists());
    assert!(stale.exists());
    drop(claimed);
    runtime.snapshot().unwrap().sweep(Ok((
        vec![KeptSession {
            id: SessionId::new(1),
            state: KeptState::Here,
        }],
        true,
    )));
    assert!(!stale.exists());
    assert!(live.exists());
}

#[test]
fn a_restore_during_the_startup_probe_still_cleans_up_on_exit() {
    use std::sync::mpsc;
    use std::time::Duration;

    let root = tempfile::tempdir().unwrap();
    let runtime = Runtime::open(root.path(), root.path()).unwrap();
    let id = SessionId::new(31);
    let mut parts = settings();
    drop(runtime.stage(id, &mut parts).unwrap().unwrap().follow());
    let path = Path::new(&parts.args[2]);
    std::thread::scope(|scope| {
        let probe = super::files::PROBE.lock().unwrap();
        let lock = tauminus_pty::held::try_session_lock(&path.with_file_name(".active")).unwrap();
        let (tx, rx) = mpsc::channel();
        let runtime = &runtime;
        let restore = scope.spawn(move || {
            tx.send(()).unwrap();
            let files = runtime.rejoin(id);
            tx.send(()).unwrap();
            files
        });
        rx.recv().unwrap();
        let early = rx.recv_timeout(Duration::from_millis(50));
        drop(lock);
        drop(probe);
        assert_eq!(early, Err(mpsc::RecvTimeoutError::Timeout));
        let guard = restore.join().unwrap().unwrap().follow();
        guard.ended(tauminus_app::SessionEnd {
            code: Some(0),
            ..Default::default()
        });
    });
    assert!(!path.exists());
}

#[test]
fn rejoined_settings_are_claimed_once_and_only_deleted_on_confirmed_exit() {
    use tauminus_app::SessionEnd;
    let root = tempfile::tempdir().unwrap();
    let runtime = Runtime::open(root.path(), root.path()).unwrap();
    let id = SessionId::new(23);
    let mut parts = settings();
    let open = runtime.stage(id, &mut parts).unwrap().unwrap().follow();
    let path = Path::new(&parts.args[2]);
    assert!(runtime.rejoin(id).is_none());
    drop(open);
    for end in [
        SessionEnd {
            lost: true,
            ..SessionEnd::default()
        },
        SessionEnd::default(),
    ] {
        let guard = runtime.rejoin(id).unwrap().follow();
        assert!(runtime.rejoin(id).is_none());
        guard.ended(end);
        drop(guard);
        assert!(path.is_file());
    }
    let guard = runtime.rejoin(id).unwrap().follow();
    runtime.snapshot().unwrap().sweep(Ok((vec![], true)));
    assert!(path.is_file());
    guard.ended(SessionEnd {
        signal: Some(9),
        ..SessionEnd::default()
    });
    drop(guard);
    assert!(!path.exists());
    assert!(runtime.rejoin(id).is_none());
}

#[cfg(windows)]
#[test]
fn only_the_holder_acl_is_accepted_at_the_runtime_root() {
    use tauminus_guard::windows_image::PinnedFolder;

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("worker-launch");
    fs::create_dir(&path).unwrap();
    assert!(Runtime::open(root.path(), root.path()).is_err());
    fs::remove_dir(&path).unwrap();
    let runtime = Runtime::open(root.path(), root.path()).unwrap();
    assert!(PinnedFolder::private(&path).is_ok());
    assert!(fs::remove_dir(&path).is_err());
    drop(runtime);
    fs::remove_dir(path).unwrap();
}

#[cfg(unix)]
#[test]
fn a_link_at_the_session_or_launch_root_cannot_redirect_settings() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let runtime = Runtime::open(root.path(), root.path()).unwrap();
    let folder = tauminus_pty::endpoint::launch_folder(root.path(), root.path()).unwrap();
    let id = SessionId::new(19);
    symlink(elsewhere.path(), folder.join(id.hex())).unwrap();
    fs::write(elsewhere.path().join(".active"), b"").unwrap();
    assert!(runtime.rejoin(id).is_none());
    fs::remove_file(elsewhere.path().join(".active")).unwrap();
    assert!(runtime.stage(id, &mut settings()).is_err());
    fs::remove_file(folder.join(id.hex())).unwrap();
    fs::remove_dir(&folder).unwrap();
    symlink(elsewhere.path(), &folder).unwrap();
    assert!(Runtime::open(root.path(), root.path()).is_err());
    assert_eq!(fs::read_dir(elsewhere.path()).unwrap().count(), 0);
}

#[test]
fn admission_uses_only_enabled_local_workers_and_validates_both_sources() {
    use tauminus_app::agent_calls::CallError;
    use tauminus_app::ports::WorkerLauncher as _;
    use tauminus_domain::HostRef;
    use tauminus_domain::settings::{Scope, Value};
    use tauri::Manager as _;

    let (app, _scratch) = crate::ipc_tests::app("worker-admission");
    tauri::async_runtime::block_on(async {
        let launcher = super::launcher::Workers::new(
            app.handle().clone(),
            Arc::new(|| Some("/bin/tauminus".into())),
        );
        let cli = AgentCli::ClaudeCode;
        let host = HostRef::Local;
        let available = || launcher.worker_clis(&host);
        let store = app
            .state::<crate::settings::StateDb>()
            .store
            .clone()
            .unwrap();
        let settings = app.state::<crate::settings::Settings>();
        let book = settings.book().unwrap();
        assert_eq!(available().await.unwrap(), []);
        store
            .put_setting(
                "agents.calls.local.claude-code".into(),
                r#"{"enabled":true,"checked_version":null}"#.into(),
            )
            .await
            .unwrap();
        assert_eq!(available().await.unwrap(), []);
        super::super::plain::tests::install_cli(&app, "claude").await;
        let clis = available().await.unwrap();
        let slot = launcher.reserve(&host, cli, &[], None).unwrap();
        assert!(slot.adapter(Arc::new(|_, _| {})).is_ok());
        drop(slot);
        assert_eq!(clis.len(), 1);
        assert_eq!(clis[0].cli, cli);
        assert!(clis[0].tui && clis[0].headless);
        let remote = HostRef::Saved(tauminus_domain::HostId::parse("remote").unwrap());
        assert_eq!(launcher.worker_clis(&remote).await.unwrap(), []);
        assert!(launcher.reserve(&remote, cli, &[], None).is_err());
        assert!(
            launcher
                .reserve(&host, AgentCli::OpenCode, &[], None)
                .is_err()
        );
        for saved in [false, true] {
            let words = ["--settings=private".to_owned()];
            if saved {
                book.write(
                    &Scope::App,
                    "agents.claudeArgs",
                    Value::Text(serde_json::to_string(&words).unwrap()),
                )
                .await
                .unwrap();
            }
            let caller = if saved { &[][..] } else { &words[..] };
            let error = launcher.reserve(&host, cli, caller, None).err().unwrap();
            assert!(
                matches!(error, CallError::Invalid(ref why) if why.contains("--settings") && !why.contains("private"))
            );
        }
    });
}

#[cfg(unix)]
mod launch {
    use super::*;
    use tauminus_app::ports::{
        HeldNote, LaunchCtx, LaunchError, PtyLauncher, TerminalEvent, TerminalStream, Terminator,
        WorkerLauncher as _,
    };
    use tauminus_domain::settings::{Scope, Value};
    use tauminus_domain::{HostRef, LocalShell, TerminalSize};
    use tauri::Manager as _;
    use tokio::sync::mpsc;

    struct Started {
        session: SessionId,
        shell: LocalShell,
        note: HeldNote,
        events: mpsc::Sender<TerminalEvent>,
    }

    struct Capture(std::sync::mpsc::Sender<Started>);
    impl Terminator for Capture {
        fn terminate(&self) {}
    }
    impl PtyLauncher for Capture {
        fn launch(&self, _: &LocalShell, _: TerminalSize) -> Result<TerminalStream, LaunchError> {
            unreachable!()
        }

        fn launch_kept(
            &self,
            session: SessionId,
            shell: &LocalShell,
            _: TerminalSize,
            note: &HeldNote,
        ) -> Result<TerminalStream, LaunchError> {
            let (tx, events) = mpsc::channel(4);
            self.0
                .send(Started {
                    session,
                    shell: shell.clone(),
                    note: note.clone(),
                    events: tx,
                })
                .unwrap();
            if shell.args.iter().any(|s| s == "private-uncertain") {
                return Err(LaunchError::MayStillRun);
            }
            if shell.args.iter().any(|s| s == "private-failure") {
                return Err(LaunchError::Spawn {
                    program: "private-path".into(),
                    source: std::io::Error::other("private-task (os error 2)"),
                });
            }
            Ok(TerminalStream {
                input: mpsc::channel(8).0,
                events,
                terminator: Box::new(Self(self.0.clone())),
            })
        }
    }

    #[test]
    fn failed_worker_keeps_settings_only_while_it_may_still_run() {
        let (app, _scratch, rx) = capture("worker-spawn-error");
        tauri::async_runtime::block_on(async {
            crate::agents::plain::tests::install_cli(&app, "claude").await;
            let launcher = super::super::launcher::Workers::new(
                app.handle().clone(),
                Arc::new(|| Some("/bin/tauminus".into())),
            );
            for task in ["private-failure", "private-uncertain"] {
                let mut slot = launcher
                    .reserve(&HostRef::Local, AgentCli::ClaudeCode, &[], None)
                    .unwrap();
                let adapter = slot.adapter(Arc::new(|_, _| {})).unwrap();
                let program = slot.program("/private-folder").await.unwrap();
                let ctx = LaunchCtx {
                    session: slot.session(),
                    host: HostRef::Local,
                    folder: "/private-folder".into(),
                    program: program.program,
                    helper: program.helper,
                    user_args: vec![],
                    intro: String::new(),
                    task: Some(task.into()),
                    headless: true,
                    resume: None,
                };
                let parts = adapter.launch(&ctx).await.unwrap();
                let error = slot.open(ctx, parts).await.unwrap_err();
                let started = rx.try_recv().unwrap();
                let path = Path::new(&started.shell.args[4]);
                assert!(!error.contains("private-"));
                if task == "private-uncertain" {
                    assert_eq!(error, "Could not attach to the program. It may still run.");
                    assert!(path.is_file());
                    assert!(
                        tauminus_pty::held::try_session_lock(&path.with_file_name(".active"))
                            .is_some()
                    );
                } else {
                    assert!(!path.parent().unwrap().exists());
                    assert!(error.contains("os error 2"), "{error}");
                }
            }
            let mut second = launcher
                .reserve(&HostRef::Local, AgentCli::ClaudeCode, &[], None)
                .unwrap();
            let program = second.program("/work").await.unwrap();
            fs::write(&program.program, b"replaced").unwrap();
            let ctx = LaunchCtx {
                session: second.session(),
                host: HostRef::Local,
                folder: "/work".into(),
                program: program.program,
                helper: program.helper,
                user_args: vec![],
                intro: String::new(),
                task: None,
                headless: false,
                resume: None,
            };
            assert_eq!(
                second.open(ctx, LaunchParts::default()).await.unwrap_err(),
                "Worker program changed"
            );
            assert!(rx.try_recv().is_err());
            let mut third = launcher
                .reserve(&HostRef::Local, AgentCli::ClaudeCode, &[], None)
                .unwrap();
            assert_eq!(
                third.program("/work").await.unwrap_err(),
                "Cannot verify worker program"
            );
        });
    }

    fn fake_server(home: &Path, ctx: &LaunchCtx, token: &str) {
        use serde_json::json;
        let folder = &ctx.folder;
        let hooks = [
            ("SessionStart", "sessionStart"),
            ("UserPromptSubmit", "userPromptSubmit"),
            ("Stop", "stop"),
            ("Interrupt", "interrupt"),
        ]
        .map(|(event, name)| {
            json!({
                "eventName":name, "handlerType":"command", "key":name, "currentHash":"verified",
                "source":"sessionFlags", "command":format!("'/bin/tauminus' hook codex {event}")
            })
        });
        let reply = json!({"id":2,"result":{"data":[{"cwd":folder,"hooks":hooks}]}});
        // The pinned shell reads its first argument as a script in the requested cwd.
        fs::write(
            home.join("app-server"),
            format!(
                r#"set -eu
test "$TAUMINUS_SESSION" = "{}"
test "$TAUMINUS_AGENT" = "{}"
read -r init
echo '{{"id":1,"result":{{}}}}'
read -r initialized
read -r request
if test "$#" -eq 0; then
    echo '{{"id":2,"result":{{"queuedSubmission":{{"id":"queued"}}}}}}'
else
    cat hooks.json
fi
"#,
                ctx.session.hex(),
                token
            ),
        )
        .unwrap();
        fs::write(home.join("hooks.json"), format!("{reply}\n")).unwrap();
    }

    fn capture(
        name: &str,
    ) -> (
        tauri::App<tauri::test::MockRuntime>,
        crate::ipc_tests::Scratch,
        std::sync::mpsc::Receiver<Started>,
    ) {
        let (tx, rx) = std::sync::mpsc::channel();
        let builder =
            tauri::test::mock_builder().manage(Arc::new(Capture(tx)) as Arc<dyn PtyLauncher>);
        let (app, scratch) = crate::ipc_tests::app_with_builder(name, |_| {}, builder);
        (app, scratch, rx)
    }

    #[test]
    fn codex_keeps_one_program_for_hooks_the_terminal_and_later_messages() {
        use crate::agents::plain::tests::install_cli;
        use serde_json::json;
        use tauminus_app::ports::{Delivery, Hook};
        let (app, _scratch, rx) = capture("worker-codex");
        tauri::async_runtime::block_on(async {
            install_cli(&app, "codex").await;
            let home = app
                .state::<crate::Paths>()
                .home
                .clone()
                .unwrap()
                .canonicalize()
                .unwrap();
            let tool = home.join("codex");
            fs::copy("/bin/sh", &tool).unwrap();
            let folder = home.to_str().unwrap();
            let launcher = super::super::launcher::Workers::new(
                app.handle().clone(),
                Arc::new(|| Some("/bin/tauminus".into())),
            );
            let mut slot = launcher
                .reserve(&HostRef::Local, AgentCli::Codex, &[], None)
                .unwrap();
            let adapter = slot.adapter(Arc::new(|_, _| {})).unwrap();
            let program = slot.program(folder).await.unwrap();
            assert_eq!(Path::new(&program.program), tool);
            // No Codex left in inventory after preparation.
            install_cli(&app, "claude").await;
            let ctx = LaunchCtx {
                session: slot.session(),
                host: HostRef::Local,
                folder: folder.into(),
                program: program.program,
                helper: program.helper,
                user_args: vec![],
                intro: String::new(),
                task: Some("single task".into()),
                headless: true,
                resume: None,
            };
            fake_server(&home, &ctx, slot.token().as_str());
            let parts = adapter.launch(&ctx).await.unwrap();
            slot.open(ctx, parts).await.unwrap();
            let started = rx.try_recv().unwrap();
            assert_eq!(started.shell.program.as_deref(), tool.to_str());
            assert_eq!(started.shell.cwd.as_ref(), Some(&home));
            assert_eq!(&started.shell.args[..2], ["exec", "--skip-git-repo-check"]);
            assert_eq!(started.shell.args.last().unwrap(), "single task");
            let hook = Hook {
                event: "SessionStart".into(),
                payload: json!({"session_id":"thread"}),
                env: std::collections::BTreeMap::new(),
            };
            adapter.hook(&hook, "", &[]).unwrap();
            assert_eq!(adapter.deliver("next").await, Ok(Delivery::Delivered));
            fs::remove_file(&tool).unwrap();
            fs::copy("/bin/sh", &tool).unwrap();
            assert_eq!(
                adapter.deliver("changed").await.unwrap_err(),
                "Codex program changed"
            );
            started
                .events
                .send(TerminalEvent::Exited {
                    code: Some(0),
                    signal: None,
                })
                .await
                .unwrap();
        });
    }

    async fn wait_for_release(path: &Path, confirmed: bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while path.exists()
                && (confirmed
                    || tauminus_pty::held::try_session_lock(&path.with_file_name(".active"))
                        .is_none())
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }

    #[test]
    fn admitted_words_and_private_settings_follow_the_reserved_session() {
        let (app, _scratch, rx) = capture("worker-session");
        tauri::async_runtime::block_on(async {
            crate::agents::plain::tests::install_cli(&app, "claude").await;
            let launcher = super::super::launcher::Workers::new(
                app.handle().clone(),
                Arc::new(|| Some("/bin/tauminus".into())),
            );
            let cli = AgentCli::ClaudeCode;
            let host = HostRef::Local;
            let settings = app.state::<crate::settings::Settings>();
            let book = settings.book().unwrap();
            let mut previous = None;
            for confirmed in [false, true] {
                book.write(
                    &Scope::App,
                    "agents.claudeArgs",
                    Value::Text(r#"["--model","saved"]"#.into()),
                )
                .await
                .unwrap();
                let caller = vec![String::new(), "two words".into()];
                let mut slot = launcher
                    .reserve(
                        &host,
                        cli,
                        &caller,
                        previous.as_ref().map(|(_, token)| token),
                    )
                    .unwrap();
                let session = slot.session();
                let token = slot.token();
                if let Some((old, old_token)) = previous.take() {
                    assert_ne!(session, old);
                    assert_eq!(token, old_token);
                }
                previous = Some((session, token.clone()));
                book.write(
                    &Scope::App,
                    "agents.claudeArgs",
                    Value::Text(r#"["--settings=changed"]"#.into()),
                )
                .await
                .unwrap();
                let adapter = slot.adapter(Arc::new(|_, _| {})).unwrap();
                let program = slot.program("/work").await.unwrap();
                assert!(slot.program("/other").await.is_err());
                let ctx = LaunchCtx {
                    session,
                    host: host.clone(),
                    folder: "/work".into(),
                    program: program.program.clone(),
                    helper: program.helper,
                    user_args: caller,
                    intro: String::new(),
                    task: Some("private task".into()),
                    headless: true,
                    resume: confirmed.then(|| "12345678-1234-1234-1234-123456789abc".into()),
                };
                let parts = adapter.launch(&ctx).await.unwrap();
                let adapter_args = parts.args.clone();
                slot.open(ctx, parts).await.unwrap();
                let started = rx.try_recv().unwrap();
                assert_eq!(started.session, session);
                assert_eq!(started.note.agent.unwrap().token, token.as_str());
                assert!(!started.note.full_access);
                let shell = started.shell;
                assert_eq!(shell.cwd.as_deref(), Some(Path::new("/work")));
                assert_eq!(shell.program, Some(program.program));
                assert_eq!(&shell.args[..4], &adapter_args[..4]);
                assert_eq!(
                    &shell.args[5..],
                    &["private task", "--model", "saved", "", "two words"]
                );
                let path = Path::new(&shell.args[4]);
                assert!(path.ends_with(Path::new(&session.hex()).join("claude.json")));
                assert!(fs::read_to_string(path).unwrap().contains("/bin/tauminus"));
                let end = if confirmed {
                    TerminalEvent::Exited {
                        code: Some(0),
                        signal: None,
                    }
                } else {
                    TerminalEvent::Closed
                };
                started.events.send(end).await.unwrap();
                wait_for_release(path, confirmed).await;
                assert_eq!(path.exists(), !confirmed);
            }
        });
    }
}
