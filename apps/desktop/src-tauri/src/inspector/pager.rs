// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::{
    InspectorReadScope, RECONNECT_TO_PREVIEW, ResolvedPreview, resolve_preview, unavailable,
};
use crate::ipc::{CommandError, ErrorCode};
use std::{sync::Arc, time::Duration};
use tauminus_app::ports::{FsError, ProjectFs, TerminalEvent, TerminalInput, TerminalStream};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons};

const PROBE: &str = r#"case "$(uname -s)" in Darwin) printf native;; Linux) case "$(tar --version 2>/dev/null)" in *"GNU tar"*) printf native;; *) uname -m;; esac;; *) exit 1;; esac"#;
const HOME: &str = r#"set -eu
cd -P "$HOME"
[ "$(stat -c %u .)" = "$(id -u)" ]
mode=$(stat -c %a .)
[ "$((0$mode & 022))" -eq 0 ]
pwd -P"#;
const AMD: (&str, &[u8]) = (
    "ab83351370d55d73c8326fdac9e97dedb56f6cd93c43d6c9f045ed3bdf75eeca",
    include_bytes!("../../../src/app/pager-native/linux-x86_64.bin"),
);
const ARM: (&str, &[u8]) = (
    "613b1a80a1b3b68b24e711c4bac148f73b6e83e012cbf3d4eedc77b92f8273a3",
    include_bytes!("../../../src/app/pager-native/linux-aarch64.bin"),
);

struct ProbeStream(TerminalStream);

impl Drop for ProbeStream {
    fn drop(&mut self) {
        self.0.terminator.kill();
    }
}

fn shell_word(word: &str) -> String {
    format!("'{}'", word.replace('\'', "'\\''"))
}

async fn probe(current: &ResolvedPreview, script: &str) -> Result<String, CommandError> {
    exchange(current, script, None).await
}

async fn exchange(
    current: &ResolvedPreview,
    script: &str,
    asset: Option<&'static [u8]>,
) -> Result<String, CommandError> {
    let output = tokio::time::timeout(Duration::from_secs(10), async {
        if let Some(connection) = &current.connection {
            let command = format!("sh -c {}", shell_word(script));
            let stream = connection
                .open_control(&command)
                .await
                .map_err(unavailable)?;
            let mut stream = ProbeStream(stream);
            if let Some(bytes) = asset {
                stream
                    .0
                    .input
                    .send(TerminalInput::Data(bytes.to_vec()))
                    .await
                    .map_err(unavailable)?;
            }
            let mut data = Vec::new();
            while let Some(event) = stream.0.events.recv().await {
                match event {
                    TerminalEvent::Output(bytes) if bytes.len() <= 8192 - data.len() => {
                        data.extend(bytes);
                    }
                    TerminalEvent::Exited { code: Some(0) } => return Ok(data),
                    _ => break,
                }
            }

            return Err(unavailable("The pager host probe failed."));
        }
        let result = tokio::process::Command::new("sh")
            .args(["-c", script])
            .kill_on_drop(true)
            .output()
            .await
            .map_err(unavailable)?;
        if !result.status.success() || result.stdout.len() > 8192 {
            return Err(unavailable("The local pager probe failed."));
        }
        Ok(result.stdout)
    })
    .await
    .map_err(|_| unavailable("The pager host probe timed out."))??;
    String::from_utf8(output).map_err(unavailable)
}

async fn checked<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    id: &str,
    scope: &InspectorReadScope,
) -> Result<ResolvedPreview, CommandError> {
    let current = resolve_preview(app, id, RECONNECT_TO_PREVIEW).await?;
    scope.check(&current.scope, &current.context)?;
    Ok(current)
}

async fn verify(current: &ResolvedPreview, digest: &str) -> Result<bool, CommandError> {
    // Only a compile-time digest is inserted. HOME and the filename are single shell arguments.
    let command = format!(
        r#"f="$HOME/.tauminus-pager-{digest}"; if [ ! -e "$f" ] && [ ! -L "$f" ]; then printf missing; else [ ! -L "$f" ] && [ -f "$f" ] && [ "$(stat -c '%a:%u' "$f")" = "700:$(id -u)" ] && set -- $(sha256sum <"$f") && [ "$1" = '{digest}' ] && printf ready; fi"#
    );
    match probe(current, &command).await?.as_str() {
        "missing" => Ok(false),
        "ready" => Ok(true),
        _ => Err(unavailable("Cannot verify the pager reader.")),
    }
}

/// Prepares the fixed, read-only pager helper for the currently selected project.
#[tauri::command]
#[specta::specta]
pub(crate) async fn inspector_prepare_pager<R: tauri::Runtime>(
    project_id: String,
    scope: InspectorReadScope,
    app: tauri::AppHandle<R>,
) -> Result<Option<String>, CommandError> {
    let current = checked(&app, &project_id, &scope).await?;
    if current.scope.root.family() == tauminus_domain::OsFamily::Windows
        || (current.connection.is_none() && !cfg!(target_os = "linux"))
    {
        return Ok(None);
    }
    let (digest, bytes) = match probe(&current, PROBE).await?.trim() {
        "native" => return Ok(None),
        "aarch64" => ARM,
        "x86_64" => AMD,
        _ => {
            return Err(unavailable(
                "This host architecture has no packaged pager reader.",
            ));
        }
    };
    let home = probe(&current, HOME).await?;
    let home = home
        .strip_suffix('\n')
        .ok_or_else(|| unavailable("Invalid shell home."))?;
    if !home.starts_with('/') || home.chars().any(char::is_control) {
        return Err(unavailable("Invalid shell home."));
    }
    if verify(&current, digest).await? {
        return Ok(Some(digest.into()));
    }
    let filename = format!(".tauminus-pager-{digest}");
    let path = format!("{}/{filename}", home.trim_end_matches('/'));
    let target = scope.host.as_deref().unwrap_or("this computer");
    let question = format!(
        "Install the read-only terminal pager helper on {target}? Tauminus will create {path} for your account."
    );
    let dialog = app.clone();
    let approved = tauri::async_runtime::spawn_blocking(move || {
        dialog
            .dialog()
            .message(question)
            .title("Install terminal pager reader")
            .buttons(MessageDialogButtons::OkCancelCustom(
                "Install".into(),
                "Cancel".into(),
            ))
            .blocking_show()
    })
    .await
    .map_err(unavailable)?;
    if !approved {
        return Err(CommandError::new(
            ErrorCode::Cancelled,
            "Pager helper installation cancelled.",
        ));
    }
    let latest = checked(&app, &project_id, &scope).await?;
    if let (Some(before), Some(after)) = (&current.connection, &latest.connection)
        && !Arc::ptr_eq(before, after)
    {
        return Err(unavailable("The SSH connection changed."));
    }
    if probe(&latest, HOME).await? != format!("{home}\n") {
        return Err(unavailable("The shell home changed."));
    }
    if let Some(connection) = &latest.connection {
        let fs = connection.open_sftp().await.map_err(unavailable)?;
        let canonical = fs.canonicalize(home).await.map_err(unavailable)?;
        if canonical != home || fs.canonicalize(".").await.map_err(unavailable)? != home {
            return Err(unavailable("The SSH shell and SFTP homes differ."));
        }
        let script = install_script(home, digest, bytes.len());
        exchange(&latest, &script, Some(bytes)).await?;
    } else {
        publish_local(home, &path, bytes).await?;
    }
    if !verify(&latest, digest).await? {
        return Err(unavailable("The pager reader was not published."));
    }
    Ok(Some(digest.into()))
}

// The SSH channel supplies exactly the bundled bytes. The private stage and
// final hard link share a filesystem. link(2) fails if the destination exists.
fn install_script(home: &str, digest: &str, size: usize) -> String {
    format!(
        r#"set -eu
umask 077
cd -P "$HOME"
[ "$(pwd -P)" = {home} ]
[ "$(stat -c %u .)" = "$(id -u)" ]
mode=$(stat -c %a .)
[ "$((0$mode & 022))" -eq 0 ]
dir=$(mktemp -d .tauminus-pager-stage.XXXXXXXX)
trap 'rm -f "$dir/reader"; rmdir "$dir"' EXIT
trap 'exit 1' HUP INT TERM
head -c {size} > "$dir/reader"
set -- $(sha256sum < "$dir/reader")
[ "$1" = '{digest}' ]
chmod 700 "$dir/reader"
ln -T "$dir/reader" ".tauminus-pager-{digest}" || [ -e ".tauminus-pager-{digest}" ]"#,
        home = shell_word(home)
    )
}

async fn publish_local(home: &str, path: &str, bytes: &[u8]) -> Result<(), CommandError> {
    let fs: Arc<dyn ProjectFs> = Arc::new(tauminus_pty::LocalProjectFs::new());
    let bound = fs.bind_root(home).await.map_err(unavailable)?;
    let stage_name = format!(
        "{path}.partial-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(unavailable)?
            .as_nanos()
    );
    let stage = bound
        .write_staged(&stage_name, bytes, Some(0o700))
        .await
        .map_err(unavailable)?;
    match stage.publish_no_replace(path).await {
        Ok(()) | Err(FsError::AlreadyExists(_)) => Ok(()),
        Err(e) => Err(unavailable(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn installation_converges_without_overwriting_existing_files() {
        use std::io::Write;
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};
        use std::process::{Command, Stdio};
        let temp = std::env::temp_dir().join(format!(
            "tauminus-pager-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&temp)
            .unwrap();
        let home = temp.to_str().unwrap();
        let (digest, bytes) = AMD;
        let script = install_script(home, digest, bytes.len());
        let start = || {
            let mut child = Command::new("sh")
                .arg("-c")
                .arg(&script)
                .env("HOME", home)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(bytes).unwrap();
            child
        };
        let mut first = start();
        let mut second = start();
        assert!(first.wait().unwrap().success());
        assert!(second.wait().unwrap().success());
        let path = temp.join(format!(".tauminus-pager-{digest}"));
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o700);
        std::fs::write(&path, b"preserve existing file").unwrap();
        assert!(start().wait().unwrap().success());
        assert_eq!(std::fs::read(&path).unwrap(), b"preserve existing file");
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(temp).unwrap();
    }
}
