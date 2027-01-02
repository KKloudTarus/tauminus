// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::fs;
use std::path::Path;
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
            .detach();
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
    assert!(runtime.stage(id, &mut settings()).is_err());
    fs::remove_file(folder.join(id.hex())).unwrap();
    fs::remove_dir(&folder).unwrap();
    symlink(elsewhere.path(), &folder).unwrap();
    assert!(Runtime::open(root.path(), root.path()).is_err());
    assert_eq!(fs::read_dir(elsewhere.path()).unwrap().count(), 0);
}
