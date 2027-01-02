// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

#[cfg(unix)]
use std::time::Duration;
use tauminus_domain::agent_launch::AgentCli;
#[cfg(unix)]
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

use super::super::program;

#[cfg(unix)]
#[tokio::test]
async fn server_uses_the_pinned_prefix_environment_and_folder_then_reaps() {
    use nix::sys::signal::kill;
    use nix::unistd::Pid;
    use std::os::unix::fs::PermissionsExt as _;

    let root = tempfile::tempdir().unwrap();
    let tool = root.path().join("codex");
    std::fs::copy("/bin/sh", &tool).unwrap();
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o700)).unwrap();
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
            root.path().display()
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
    std::fs::write(&path, magic).unwrap();
    let path = path.to_str().unwrap();
    let pin = program::resolve(AgentCli::Codex, path, path).unwrap();
    let start = super::starter(pin, vec![("CODEX_HOME", "sensitive".into())]);
    let args = ["app-server".into(), "PRIVATE".into()];
    assert_eq!(
        start(&args, "not a valid folder").err().as_deref(),
        Some("Could not start Codex app-server")
    );
    std::fs::write(path, b"other").unwrap();
    assert_eq!(
        start(&args, path).err().as_deref(),
        Some("Codex program changed")
    );
}
