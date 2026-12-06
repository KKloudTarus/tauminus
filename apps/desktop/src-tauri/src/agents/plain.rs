// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::fmt::Write as _;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::Serialize;
use specta::Type;
use tauminus_agents::{LaunchPlan, LaunchRequest, Launcher};
use tauminus_app::agents::{AgentError, StartRequest};
use tauminus_app::{LocalShells, SessionManager};
use tauminus_domain::{HostRef, LocalShell, OsFamily, SessionKind, SessionMeta, TerminalSize};
use tauri::State;
use tauri::ipc::Channel;

use super::{
    AgentKeyView, AgentStartView, AgentsState, HostGuards, PreflightInventory, guarded_start,
};
use crate::ipc::{
    ChannelSink, CommandError, ErrorCode, GridSize, OutputChunk, SessionExit, SessionHandle,
};

#[derive(Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PlainAgentOpened {
    session: SessionHandle,
    key: AgentKeyView,
}

fn launch_error(error: impl std::fmt::Display) -> CommandError {
    CommandError::new(ErrorCode::LaunchFailed, error.to_string())
}

fn posix_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Quote one word for CommandLineToArgvW and the Microsoft C runtime.
fn windows_word(value: &str) -> String {
    let mut quoted = String::from("\"");
    let mut slashes = 0;
    for ch in value.chars() {
        if ch == '\\' {
            slashes += 1;
            continue;
        }
        if ch == '"' {
            slashes = slashes * 2 + 1;
        }
        quoted.extend(std::iter::repeat_n('\\', slashes));
        quoted.push(ch);
        slashes = 0;
    }
    quoted.extend(std::iter::repeat_n('\\', slashes * 2));
    quoted.push('"');
    quoted
}

/// PowerShell receives data separately from code. Native executables receive
/// CRT-quoted arguments unchanged, including empty words and trailing slashes.
fn windows_payload(plan: &LaunchPlan, folder: Option<&str>) -> Result<String, CommandError> {
    let (program, args) = plan
        .argv
        .split_first()
        .ok_or_else(|| launch_error("missing executable"))?;
    let extension = program
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase());
    let batch = matches!(extension.as_deref(), Some("cmd" | "bat"));
    if batch
        && !plan.argv.iter().all(|word| {
            word.chars()
                .all(|c| c.is_alphanumeric() || " _.-:/\\=+@,".contains(c))
        })
    {
        return Err(launch_error(
            "The batch launcher cannot pass these arguments literally. Select a native executable or PowerShell script.",
        ));
    }
    let native_line = if batch {
        format!(
            "/d /v:off /s /c \"{}\"",
            plan.argv
                .iter()
                .map(|word| windows_word(word))
                .collect::<Vec<_>>()
                .join(" ")
        )
    } else {
        args.iter()
            .map(|word| windows_word(word))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let data = serde_json::json!({
        "program": program, "args": args, "line": native_line, "batch": batch,
        "script": extension.as_deref() == Some("ps1"), "folder": folder, "env": plan.env,
    });
    let encoded = STANDARD.encode(data.to_string());
    let script = format!(
        r#"$ErrorActionPreference = 'Stop'
$p = ConvertFrom-Json ([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{encoded}')))
if ($null -ne $p.folder) {{
    Set-Location -LiteralPath $p.folder
    [Environment]::CurrentDirectory = (Get-Location).ProviderPath
}}
foreach ($pair in $p.env) {{ [Environment]::SetEnvironmentVariable($pair[0], $pair[1], 'Process') }}
if ($p.script) {{
    $words = @($p.args)
    & $p.program @words
    exit $LASTEXITCODE
}}
$start = New-Object Diagnostics.ProcessStartInfo
$start.UseShellExecute = $false
$start.WorkingDirectory = [Environment]::CurrentDirectory
$start.FileName = if ($p.batch) {{ [IO.Path]::Combine([Environment]::SystemDirectory, 'cmd.exe') }} else {{ $p.program }}
$start.Arguments = $p.line
$process = [Diagnostics.Process]::Start($start)
$process.WaitForExit()
exit $process.ExitCode"#
    );
    Ok(STANDARD.encode(
        script
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>(),
    ))
}

fn remote_command(
    plan: &LaunchPlan,
    folder: Option<&str>,
    family: OsFamily,
) -> Result<String, CommandError> {
    if family == OsFamily::Windows {
        return Ok(format!(
            "powershell.exe -NoLogo -NoProfile -EncodedCommand {}",
            windows_payload(plan, folder)?
        ));
    }
    let mut script = String::new();
    if let Some(folder) = folder {
        writeln!(script, "cd -- {} || exit 1", posix_literal(folder)).expect("String");
    }
    script.push_str("exec env --");
    for (name, value) in &plan.env {
        write!(script, " {}", posix_literal(&format!("{name}={value}"))).expect("String");
    }
    for arg in &plan.argv {
        write!(script, " {}", posix_literal(arg)).expect("String");
    }
    let mut bytes = String::new();
    for byte in script.bytes() {
        write!(bytes, "\\0{byte:03o}").expect("String");
    }
    Ok(format!("sh -c 'eval \"$(printf %b \"$1\")\"' sh '{bytes}'"))
}

/// Opens a foreground agent on its own PTY. Its process belongs to this
/// stream; no detached terminal or persistent runtime identity is created.
#[tauri::command]
#[specta::specta]
#[expect(
    clippy::too_many_arguments,
    reason = "Tauri injects separate services and terminal channels"
)]
pub(crate) async fn agent_open_plain(
    agents: State<'_, AgentsState>,
    sessions: State<'_, Arc<SessionManager>>,
    shells: State<'_, LocalShells>,
    preflight: State<'_, crate::preflight::PreflightState>,
    hosts: State<'_, crate::hosts::Hosts>,
    links: State<'_, Arc<crate::host_links::SavedLinks>>,
    request: AgentStartView,
    size: GridSize,
    on_output: Channel<OutputChunk>,
    on_exit: Channel<SessionExit>,
) -> Result<PlainAgentOpened, CommandError> {
    let request: StartRequest = request.try_into()?;
    let size = TerminalSize::try_from(size)?;
    let host = request.host.clone();
    if let HostRef::Saved(id) = &host
        && hosts.book()?.guarded(id).await.unwrap_or(true)
    {
        return Err(AgentError::Runtime(guarded_start()).into());
    }
    let link = super::launch_link(&hosts, &links, &host).await?;
    let (preflight_book, folders) = preflight
        .0
        .as_ref()
        .ok_or_else(|| launch_error("host inventory is unavailable"))?;
    let family = folders.family_live(&host).await.map_err(launch_error)?;
    if let Some(folder) = &request.folder {
        tauminus_domain::HostPath::parse(family, folder).map_err(launch_error)?;
    }
    let (token, key, agent_slot) = agents.sessions.reserve_plain(&host)?;
    let plan = Launcher::new(Arc::new(PreflightInventory(Arc::clone(preflight_book))))
        .plan(
            &host,
            match &host {
                HostRef::Saved(id) => id.as_str(),
                HostRef::Local => "This computer",
            },
            &LaunchRequest {
                cli: request.cli,
                args: request.args.clone(),
                agent: token.clone(),
                session: None,
                hook: None,
                family,
                executable: request.executable.clone(),
                conversation: None,
            },
        )
        .await
        .map_err(launch_error)?;
    let session_slot = sessions.reserve()?;
    if link.as_ref().is_some_and(|link| link.retired()) {
        return Err(launch_error("the saved host link was removed"));
    }
    let (stream, mut meta) = match &host {
        HostRef::Local => {
            let mut argv = if family == OsFamily::Windows {
                vec![
                    "powershell.exe".into(),
                    "-NoLogo".into(),
                    "-NoProfile".into(),
                    "-EncodedCommand".into(),
                    windows_payload(&plan, request.folder.as_deref())?,
                ]
                .into_iter()
            } else {
                plan.argv.into_iter()
            };
            let mut env: Vec<_> = plan
                .env
                .into_iter()
                .map(|(name, value)| (name.to_owned(), value))
                .collect();
            env.push(("SSH_AUTH_SOCK".into(), String::new()));
            env.push(("SSH_AGENT_PID".into(), String::new()));
            let process = LocalShell {
                program: argv.next(),
                args: argv.collect(),
                cwd: request.folder.as_ref().map(Into::into),
                env,
            };
            let local = shells.inner().clone();
            let stream =
                tauri::async_runtime::spawn_blocking(move || local.launch_agent(&process, size))
                    .await
                    .map_err(launch_error)??;
            (stream, SessionMeta::local())
        }
        HostRef::Saved(_) => {
            let access = preflight
                .1
                .as_ref()
                .ok_or_else(|| launch_error("saved host access is unavailable"))?;
            let command = remote_command(&plan, request.folder.as_deref(), family)?;
            let stream = access
                .open_plain_agent(&host, link.as_ref(), size, &command)
                .await
                .map_err(AgentError::Runtime)?;
            (stream, SessionMeta::of(SessionKind::Ssh))
        }
    };
    meta.agent = true;
    let (sink, handle) = agents.sessions.sink(ChannelSink {
        output: on_output,
        exit: on_exit,
    });
    let session = sessions.attach(session_slot, stream, sink, meta);
    handle.set(session).expect("new stream handle");
    if let Err(error) = agents.sessions.record_plain(request, key.clone(), token) {
        let _ = sessions.close(session);
        return Err(error.into());
    }
    if let Err(error) = agents.sessions.stream_started_replaying(
        agent_slot,
        session,
        &handle,
        &*agents.screens,
        size,
        None,
    ) {
        let _ = sessions.close(session);
        let _ = agents.sessions.remove(&key);
        return Err(error.into());
    }
    Ok(PlainAgentOpened {
        session: SessionHandle::try_from(session)?,
        key: (&key).into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tauminus_domain::agent_launch::AgentCli;
    use tauminus_domain::agent_status::Source;

    #[test]
    fn windows_launch_keeps_literals_out_of_the_script() {
        let arg = "quoted \"text\" and a trailing slash\\";
        assert_eq!(windows_word(""), "\"\"");
        assert_eq!(
            windows_word(arg),
            "\"quoted \\\"text\\\" and a trailing slash\\\\\""
        );
        let mut plan = LaunchPlan {
            cli: AgentCli::Custom,
            argv: vec![r"C:\Program Files\tool.exe".into(), arg.into()],
            env: vec![],
            status: Source::Screen,
        };
        let encoded = windows_payload(&plan, Some(r"C:\Work")).unwrap();
        let bytes = STANDARD.decode(encoded).unwrap();
        let words = bytes
            .chunks_exact(2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .collect::<Vec<_>>();
        let script = String::from_utf16(&words).unwrap();
        assert!(!script.contains(arg));
        let start = script.split_once("FromBase64String('").unwrap().1;
        let data = STANDARD.decode(start.split_once("')").unwrap().0).unwrap();
        let data: serde_json::Value = serde_json::from_slice(&data).unwrap();
        assert_eq!(data["program"], plan.argv[0].as_str());
        assert_eq!(data["args"][0], arg);
        assert_eq!(data["line"], windows_word(arg));
        plan.argv[0] = r"C:\Tools\tool.cmd".into();
        assert!(windows_payload(&plan, None).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn plain_remote_argv_and_folder_survive_shell_metacharacters() {
        let arg = "two words ' \" $(echo wrong) ; $x";
        let plan = LaunchPlan {
            cli: AgentCli::Custom,
            argv: vec!["/usr/bin/printf".into(), "%s".into(), arg.into()],
            env: vec![],
            status: Source::Screen,
        };
        let result = std::process::Command::new("sh")
            .args([
                "-c",
                &remote_command(&plan, Some("/tmp"), OsFamily::Posix).unwrap(),
            ])
            .output()
            .unwrap();
        assert!(result.status.success());
        assert_eq!(result.stdout, arg.as_bytes());
    }
}
