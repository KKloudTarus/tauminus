// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::fmt::Write as _;
use std::sync::Arc;

use serde::Serialize;
use specta::Type;
use tauminus_agents::launch::WorkerArgs;
use tauminus_agents::{LaunchPlan, LaunchRequest, Launcher};
use tauminus_app::agents::{AgentError, StartRequest};
use tauminus_app::held_host::{HostAgent, HostShells};
use tauminus_app::ports::{HeldAgent, HeldNote, LaunchParts, TerminalStream};
use tauminus_app::{KeptAgent, LocalShells, PlainStaging, SessionManager, SessionSlot};
use tauminus_domain::agent_launch::AgentMode;
use tauminus_domain::{
    AgentRef, HostRef, LocalShell, OsFamily, SessionId, SessionKey, SessionKind, SessionMeta,
    TerminalSize,
};
use tauri::ipc::Channel;
use tauri::{Manager as _, State};

use super::{AgentKeyView, AgentStartView, AgentsState, PreflightInventory};
use crate::ipc::{
    ChannelSink, CommandError, ErrorCode, GridSize, SessionExit, SessionHandle, TerminalFrame,
};

mod windows;

#[derive(Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PlainAgentOpened {
    session: SessionHandle,
    key: AgentKeyView,
    conversation: Option<String>,
}

/// What starts the agent: a local process with the pipe its script takes a
/// stop on, if any, or the exec request of a saved host with the launch data
/// it reads, when that goes first, and the same launch for a holder there.
enum Start {
    Local(LocalShell, Option<String>),
    Remote(String, Option<PlainStaging>, Option<HostAgent>),
}

fn launch_error(error: impl std::fmt::Display) -> CommandError {
    CommandError::new(ErrorCode::LaunchFailed, error.to_string())
}

fn agent_spawn_error(error: tauminus_app::SessionError) -> CommandError {
    use tauminus_app::ports::LaunchError;
    let tauminus_app::SessionError::Launch(error) = error else {
        return error.into();
    };
    let (code, message, source) = match error {
        LaunchError::MayStillRun => {
            return CommandError::new(ErrorCode::Unconfirmed, error.to_string());
        }
        LaunchError::FolderUnavailable { source, .. } => (
            ErrorCode::FolderUnavailable,
            "could not open the agent folder",
            source,
        ),
        LaunchError::Spawn { source, .. } | LaunchError::Io(source) => {
            (ErrorCode::LaunchFailed, "failed to start agent", source)
        }
    };
    // The PTY can wrap an OS error as text alongside a private path or PATH.
    let number = source.raw_os_error().or_else(|| {
        let text = source.to_string();
        let (_, number) = text.strip_suffix(')')?.rsplit_once("(os error ")?;
        number.parse().ok()
    });
    let cause = number.map_or_else(|| source.kind().into(), std::io::Error::from_raw_os_error);
    CommandError::new(code, format!("{message}: {cause}"))
}

fn posix_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// The exec request of a POSIX host, which carries the whole launch.
fn posix_command(plan: &LaunchPlan, folder: Option<&str>) -> String {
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
    format!("sh -c 'eval \"$(printf %b \"$1\")\"' sh '{bytes}'")
}

/// What starts `plan` on `host`, with every size limit checked. `direct`
/// starts a native program on This computer itself, with no script in
/// between, so it is loaded once the start returns (#1144). O(n) in the plan.
fn start_of(
    plan: LaunchPlan,
    host: &HostRef,
    family: OsFamily,
    folder: Option<&str>,
    direct: bool,
) -> Result<Start, CommandError> {
    let HostRef::Local = host else {
        return Ok(if family == OsFamily::Windows {
            let (command, staging) =
                windows::remote_launch(&plan, folder, &windows::launch_pipe())?;
            Start::Remote(command, Some(staging), None)
        } else {
            let command = posix_command(&plan, folder);
            let env = plan.env.into_iter();
            let agent = HostAgent {
                argv: plan.argv,
                env: env.map(|(name, value)| (name.to_owned(), value)).collect(),
                folder: folder.map(ToOwned::to_owned),
            };
            Start::Remote(command, None, Some(agent))
        });
    };
    let mut env: Vec<_> = plan
        .env
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.clone()))
        .collect();
    env.push(("SSH_AUTH_SOCK".into(), String::new()));
    env.push(("SSH_AGENT_PID".into(), String::new()));
    let mut stop = None;
    let mut argv = if family == OsFamily::Windows && direct {
        windows::check_direct(&plan.argv)?;
        // As the script sets it: cmd.exe, when the agent runs it, does not
        // look for a program in the project folder first.
        env.push(("NoDefaultCurrentDirectoryInExePath".into(), "1".into()));
        plan.argv.into_iter()
    } else if family == OsFamily::Windows {
        // The words travel in the environment, so the command line holds
        // only the fixed script whatever their size.
        env.extend(windows::local_env(&plan, folder)?);
        let (pipe, variable) = windows::local_stop();
        env.push(variable);
        stop = Some(pipe);
        vec![
            "powershell.exe".into(),
            "-NoLogo".into(),
            "-NoProfile".into(),
            "-EncodedCommand".into(),
            windows::local_command(),
        ]
        .into_iter()
    } else {
        plan.argv.into_iter()
    };
    Ok(Start::Local(
        LocalShell {
            program: argv.next(),
            args: argv.collect(),
            cwd: folder.map(Into::into),
            env,
            integration: false,
            typed: false,
        },
        stop,
    ))
}

/// Starts the agent with the `PATH` a terminal has (ADR 0054): the agent, the
/// `node` of its script and what it runs are found there. One the launch
/// names itself stays.
fn set_path(shell: &mut LocalShell, path: &std::ffi::OsStr) {
    if let Some(path) = path.to_str()
        && !shell.env.iter().any(|(name, _)| name == "PATH")
    {
        shell.env.push(("PATH".into(), path.to_owned()));
    }
}

/// The refusal of a YOLO launch whose grant no longer holds.
fn unverified_elevation() -> CommandError {
    CommandError::new(
        ErrorCode::AgentPolicyRejected,
        tauminus_agents::LaunchError::UnverifiedElevation.to_string(),
    )
}

impl Start {
    #[expect(
        clippy::too_many_arguments,
        reason = "the open takes each check of the launch it starts"
    )]
    async fn open(
        self,
        shells: &LocalShells,
        hosts: Option<&HostShells>,
        preflight: &crate::preflight::PreflightState,
        host: &HostRef,
        link: Option<&tauminus_app::ports::AgentLink>,
        checkout: Option<tauminus_app::ports::TaskAgentPin>,
        program: Option<super::policy::Pinned>,
        size: TerminalSize,
        (id, note): (SessionId, HeldNote),
    ) -> Result<(TerminalStream, SessionMeta), CommandError> {
        if link.is_some_and(tauminus_app::ports::AgentLink::retired) {
            return Err(launch_error("the saved host link was removed"));
        }
        Ok(match self {
            Self::Local(process, stop) => {
                let local = shells.clone();
                let mut stream = tauri::async_runtime::spawn_blocking(move || {
                    #[cfg(windows)]
                    let (process, admission) = if let Some(pin) = checkout {
                        let mut process = process;
                        let folder = process
                            .cwd
                            .as_deref()
                            .ok_or_else(|| launch_error("Missing task folder."))?;
                        let (cwd, guards) = tauminus_pty::hold_task_agent_directory(folder, &pin)
                            .map_err(launch_error)?;
                        process.cwd = Some(cwd);
                        let receipt = windows::task_start_receipt(&mut process, &pin)?;
                        (process, Some((guards, receipt, pin)))
                    } else {
                        (process, None)
                    };
                    #[cfg(not(windows))]
                    let _ = checkout;
                    // The files the launch bound, read once more on this
                    // thread right before the spawn: one replaced or
                    // rewritten since the launch check refuses it (#1136).
                    // They stay open until the program has loaded, and on
                    // Windows nothing can swap them meanwhile (#1144).
                    let held = match &program {
                        Some(pinned) => Some(pinned.program().hold().ok_or_else(|| {
                            if note.full_access {
                                unverified_elevation()
                            } else {
                                launch_error("Worker program changed")
                            }
                        })?),
                        None => None,
                    };
                    let stream = local
                        .launch_agent(id, &process, size, &note)
                        .map_err(agent_spawn_error)?;
                    #[cfg(windows)]
                    let mut stream = if let Some((_guards, receipt, pin)) = admission {
                        // The wrapper answers once it has started the program.
                        tauri::async_runtime::block_on(windows::confirm_task_start(
                            receipt, stream, &pin,
                        ))?
                    } else {
                        stream
                    };
                    // An interpreter opens its script at a time nobody tells:
                    // the files stay held until the session ends.
                    #[cfg(windows)]
                    if let Some(files) = held
                        && program.is_some_and(|pinned| pinned.program().is_script())
                    {
                        stream.terminator =
                            Box::new(windows::Holding::new(files, stream.terminator));
                    }
                    #[cfg(not(windows))]
                    drop(held);
                    Ok::<_, CommandError>(stream)
                })
                .await
                .map_err(|_| launch_error("Agent launch interrupted"))??;
                if let Some(pipe) = stop {
                    stream.terminator = Box::new(windows::StopFirst::new(pipe, stream.terminator));
                }
                (stream, SessionMeta::local())
            }
            Self::Remote(command, staging, agent) => {
                let access = preflight
                    .1
                    .as_ref()
                    .ok_or_else(|| launch_error("saved host access is unavailable"))?;
                let kept = hosts.zip(agent.as_ref());
                let kept = kept.map(|(shells, agent)| KeptAgent {
                    shells,
                    id,
                    note: &note,
                    agent,
                });
                let how = (&*command, staging.as_ref());
                let stream = access
                    .open_agent_kept(host, link, size, how, kept)
                    .await
                    .map_err(AgentError::Runtime)?;
                // The host only: nothing from the vault is typed into an agent.
                let mut meta = SessionMeta::of(SessionKind::Ssh);
                if let HostRef::Saved(host) = host {
                    meta.opened_from = Some(host.clone());
                }
                (stream, meta)
            }
        })
    }
}

fn launch_request(
    request: &StartRequest,
    token: &tauminus_domain::agent_launch::LaunchToken,
    slot: &SessionSlot,
    family: OsFamily,
    conversation: Option<String>,
) -> LaunchRequest {
    LaunchRequest {
        cli: request.cli,
        mode: request.mode,
        args: request.args.clone(),
        agent: token.clone(),
        session: Some(tauminus_domain::agent_launch::LaunchToken::from_bytes(
            slot.id().get().to_be_bytes(),
        )),
        family,
        executable: request.executable.clone(),
        conversation,
    }
}

fn add_parts(plan: &mut LaunchPlan, prefix: usize, parts: LaunchParts) {
    plan.argv.splice(prefix..prefix, parts.args);
    plan.env.extend(parts.env);
}

pub(crate) enum AgentLaunch {
    Foreground(AgentStartView),
    Worker {
        args: WorkerArgs,
        folder: String,
        token: tauminus_domain::agent_launch::LaunchToken,
        slot: SessionSlot,
    },
}

/// The caller attaches this stream to its slot with or without a foreground view.
pub(crate) struct OpenedAgent {
    pub(crate) request: StartRequest,
    pub(crate) token: tauminus_domain::agent_launch::LaunchToken,
    pub(crate) key: SessionKey,
    pub(crate) conversation: Option<AgentRef>,
    pub(crate) launch_mode: Option<AgentMode>,
    pub(crate) session_slot: SessionSlot,
    pub(crate) stream: TerminalStream,
    pub(crate) meta: SessionMeta,
}

pub(super) struct Prepared {
    request: StartRequest,
    selection: Option<crate::projects::TaskCheckoutSelection>,
    token: tauminus_domain::agent_launch::LaunchToken,
    session_slot: SessionSlot,
    link: Option<tauminus_app::ports::AgentLink>,
    family: OsFamily,
    plan: LaunchPlan,
    conversation: Option<AgentRef>,
    pinned: Option<super::policy::Pinned>,
}

impl Prepared {
    pub(super) fn matches(&self, ctx: &tauminus_app::ports::LaunchCtx) -> bool {
        self.session_slot.id() == ctx.session
            && self.request.host == ctx.host
            && self.request.folder.as_ref() == Some(&ctx.folder)
            && self.plan.argv.first() == Some(&ctx.program)
    }

    async fn add_worker_parts(
        &mut self,
        agents: &AgentsState,
        parts: LaunchParts,
    ) -> Result<(), CommandError> {
        let pin = self
            .pinned
            .as_ref()
            .ok_or_else(|| launch_error("Missing worker program"))?;
        if self.request.mode == AgentMode::Yolo {
            let store = agents
                .state_store
                .as_ref()
                .ok_or_else(unverified_elevation)?;
            let current = super::policy::pinned(store, self.request.cli)
                .await
                .ok_or_else(unverified_elevation)?;
            if current != *pin {
                return Err(unverified_elevation());
            }
        }
        add_parts(&mut self.plan, pin.program().argv.len(), parts);
        Ok(())
    }

    pub(super) fn program(&self) -> Option<&super::program::Program> {
        self.pinned.as_ref().map(super::policy::Pinned::program)
    }

    pub(super) fn env(&self) -> Vec<(&'static str, String)> {
        self.plan.env.clone()
    }
}

async fn plan_launch(
    inventory: PreflightInventory,
    host: &HostRef,
    launch: &LaunchRequest,
    worker: bool,
) -> Result<(LaunchPlan, Option<super::policy::Pinned>), CommandError> {
    let store = inventory.1.clone();
    let (mut plan, pinned) = if worker && launch.mode == AgentMode::Normal {
        let facts = inventory
            .0
            .inventory_get(host)
            .await
            .map_err(|_| launch_error("Worker inventory unavailable"))?;
        let found = super::found_agent(&facts, launch.cli)
            .ok()
            .flatten()
            .ok_or_else(|| launch_error("Worker is not installed"))?;
        let pin = super::policy::worker_pin(&facts, launch.cli, &found)
            .await
            .ok_or_else(|| launch_error("Cannot verify worker program"))?;
        let plan =
            tauminus_agents::launch::plan_worker(pin.path(), launch).map_err(launch_error)?;
        (plan, Some(pin))
    } else {
        let launcher = Launcher::new(Arc::new(inventory));
        let host_name = match host {
            HostRef::Saved(id) => id.as_str(),
            HostRef::Local => "This computer",
        };
        let plan = if worker {
            launcher.plan_worker(host, host_name, launch).await
        } else {
            launcher.plan(host, host_name, launch).await
        }
        .map_err(|error| match error {
            tauminus_agents::LaunchError::UnverifiedElevation => unverified_elevation(),
            tauminus_agents::LaunchError::Inventory(_) if worker => {
                launch_error("Worker inventory unavailable")
            }
            other => launch_error(other),
        })?;
        let pinned = if launch.mode == AgentMode::Yolo {
            let store = store.as_ref().ok_or_else(unverified_elevation)?;
            let pinned = super::policy::pinned(store, launch.cli)
                .await
                .ok_or_else(unverified_elevation)?;
            if plan.argv.first().map(String::as_str) != Some(pinned.path()) {
                return Err(unverified_elevation());
            }
            Some(pinned)
        } else {
            None
        };
        (plan, pinned)
    };
    if let Some(pin) = &pinned {
        plan.argv.splice(..1, pin.program().argv.iter().cloned());
        plan.env.extend(pin.env());
    }
    Ok((plan, pinned))
}

pub(super) async fn prepare<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    launch: AgentLaunch,
) -> Result<Prepared, CommandError> {
    let agents = app.state::<AgentsState>();
    let preflight = app.state::<crate::preflight::PreflightState>();
    let hosts = app.state::<crate::hosts::Hosts>();
    let links = app.state::<Arc<crate::host_links::SavedLinks>>();
    let shells = app.state::<LocalShells>();
    let (mut request, selection, token, session_slot, worker) = match launch {
        AgentLaunch::Foreground(mut view) => {
            let selection = view.task_checkout.take();
            let request: StartRequest = view.try_into()?;
            let token =
                tauminus_agents::runtime::plain_launch_token().map_err(AgentError::Runtime)?;
            (
                request,
                selection,
                token,
                shells.sessions().reserve()?,
                false,
            )
        }
        AgentLaunch::Worker {
            args,
            folder,
            token,
            slot,
        } => (args.into_request(folder), None, token, slot, true),
    };
    let host = request.host.clone();
    let link = super::launch_link(&hosts, &links, &host).await?;
    request.mode =
        super::policy::interactive_mode(agents.state_store.as_ref(), &request, worker).await;
    let (preflight_book, folders) = preflight
        .0
        .as_ref()
        .ok_or_else(|| launch_error("host inventory is unavailable"))?;
    let family = folders.family_live(&host).await.map_err(|error| {
        if worker {
            launch_error("Cannot determine worker platform")
        } else {
            launch_error(error)
        }
    })?;
    if let Some(folder) = &request.folder {
        tauminus_domain::HostPath::parse(family, folder).map_err(|error| {
            if worker {
                launch_error("Invalid worker folder")
            } else {
                launch_error(error)
            }
        })?;
    }
    let conversation = if worker {
        // The adapter supplies the conversation switch, including on resume.
        tauminus_agents::runtime::LaunchConversation::Unknown
    } else {
        tauminus_agents::runtime::plain_conversation(request.cli, &request.args)
            .map_err(launch_error)?
    };
    let launch = launch_request(
        &request,
        &token,
        &session_slot,
        family,
        conversation.new_id(),
    );
    let (plan, pinned) = plan_launch(
        PreflightInventory(Arc::clone(preflight_book), agents.state_store.clone()),
        &host,
        &launch,
        worker,
    )
    .await?;
    Ok(Prepared {
        request,
        selection,
        token,
        session_slot,
        link,
        family,
        plan,
        conversation: conversation.reference(),
        pinned,
    })
}

pub(super) async fn open_agent<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    mut prepared: Prepared,
    parts: Option<LaunchParts>,
    size: TerminalSize,
) -> Result<OpenedAgent, CommandError> {
    let agents = app.state::<AgentsState>();
    if let Some(parts) = parts {
        prepared.add_worker_parts(&agents, parts).await?;
    }
    let Prepared {
        request,
        selection,
        token,
        session_slot,
        mut link,
        family,
        mut plan,
        conversation,
        pinned,
    } = prepared;
    let preflight = app.state::<crate::preflight::PreflightState>();
    let shells = app.state::<LocalShells>();
    let host = request.host.clone();
    let key = agents.sessions.reserve_plain(&host, &token);
    let launch_mode = plan.mode;
    let selected = if let Some(selection) = selection {
        Some(
            selection
                .agent_target(&app.state::<crate::projects::ProjectsState>(), &request)
                .await?,
        )
    } else {
        None
    };
    let pin = selected.as_ref().map(|(_, pin)| pin.clone());
    if let Some(link) = &mut link {
        link.1.clone_from(&pin);
    }
    if let Some(pin) = &pin
        && family == OsFamily::Posix
    {
        plan.argv = pin.posix_argv(&plan.argv);
    }
    if pin.is_some() && family == OsFamily::Windows && host != HostRef::Local {
        return Err(launch_error("Remote Windows task agents are unavailable."));
    }
    // Local command planning uses the selected folder to classify network batch
    // launchers. The wrapper inherits the cwd opened under the registration handles.
    // A task's wrapper checks its checkout, so it stays in between.
    let direct = pinned.is_some() && pin.is_none();
    let mut launch = start_of(plan, &host, family, request.folder.as_deref(), direct)?;
    if let Start::Local(shell, _) = &mut launch
        && let Some(path) = tauminus_app::search_path::settled().await
    {
        set_path(shell, &path);
    }
    let note = HeldNote {
        reports_only: false,
        agent: Some(HeldAgent::new(
            &token,
            request.cli,
            launch_mode,
            request.project.as_ref(),
            conversation.as_ref(),
        )),
        full_access: launch_mode == Some(AgentMode::Yolo),
    };
    let kept = (session_slot.id(), note);
    let (stream, mut meta) = launch
        .open(
            &shells,
            app.state::<Arc<crate::held::Kept>>().on_hosts(),
            &preflight,
            &host,
            link.as_ref(),
            pin,
            pinned,
            size,
            kept,
        )
        .await?;
    drop(selected);
    meta.agent = true;
    Ok(OpenedAgent {
        request,
        token,
        key,
        conversation,
        launch_mode,
        session_slot: session_slot.with_size(size),
        stream,
        meta,
    })
}

/// Opens a foreground agent on its own PTY. Its process belongs to this
/// stream; no detached terminal or persistent runtime identity is created.
#[tauri::command]
#[specta::specta]
pub(crate) async fn agent_open_plain<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    agents: State<'_, AgentsState>,
    sessions: State<'_, Arc<SessionManager>>,
    request: AgentStartView,
    size: GridSize,
    on_output: Channel<TerminalFrame>,
    on_exit: Channel<SessionExit>,
) -> Result<PlainAgentOpened, CommandError> {
    let page = sessions.page();
    let size = TerminalSize::try_from(size)?;
    let OpenedAgent {
        request,
        token,
        key,
        conversation,
        launch_mode,
        session_slot,
        stream,
        meta,
    } = open_agent(
        &app,
        prepare(&app, AgentLaunch::Foreground(request)).await?,
        None,
        size,
    )
    .await?;
    let (sink, handle) = agents
        .sessions
        .sink(ChannelSink::new(on_output, on_exit, page));
    let session = sessions.attach(session_slot, stream, sink, meta);
    handle.set(session).expect("new stream handle");
    let opened = PlainAgentOpened {
        session: session.into(),
        key: (&key).into(),
        conversation: conversation.as_ref().map(|id| id.as_str().to_owned()),
    };
    if let Err(error) =
        agents
            .sessions
            .record_plain(request, key.clone(), token, conversation, launch_mode)
    {
        let _ = sessions.close(session);
        return Err(error.into());
    }
    if let Err(error) =
        agents
            .sessions
            .stream_started(&key, session, &handle, &*agents.screens, size)
    {
        // The PTY opened and has delivered its exit (or lost link) before
        // enrolment finished. The caller needs its identity to apply that
        // event, even when the agent row has already left the list.
        if matches!(error, AgentError::NotFound) && handle.has_ended() {
            return Ok(opened);
        }
        let _ = sessions.close(session);
        let _ = agents.sessions.remove(&key);
        return Err(error.into());
    }
    Ok(opened)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    #[cfg(unix)]
    use tauminus_domain::agent_status::Source;

    use tauminus_domain::agent_launch::{AgentCli, AgentMode};

    #[test]
    fn the_reserved_session_and_launch_token_reach_the_plan() {
        let sessions = SessionManager::new(tauminus_app::SessionConfig::default());
        let slot = sessions.reserve().unwrap();
        let token = tauminus_domain::agent_launch::LaunchToken::from_bytes([3; 16]);
        let request = StartRequest {
            host: HostRef::Local,
            cli: AgentCli::Codex,
            mode: AgentMode::Normal,
            args: vec![],
            project: None,
            folder: None,
            executable: None,
        };
        let launch = launch_request(&request, &token, &slot, OsFamily::Posix, None);
        let plan = tauminus_agents::launch::plan("codex", &launch).unwrap();
        assert_eq!(
            plan.env,
            [
                ("TAUMINUS_AGENT", token.to_string()),
                ("TAUMINUS_SESSION", slot.id().hex())
            ]
        );
    }

    #[test]
    fn worker_parts_follow_the_whole_program_and_precede_all_user_words() {
        use tauminus_domain::agent_status::Source as StatusSource;
        let mut plan = LaunchPlan {
            cli: AgentCli::Codex,
            mode: Some(AgentMode::Yolo),
            argv: [
                "node",
                "codex.js",
                "--dangerously-bypass-approvals-and-sandbox",
                "--model",
                "saved",
                "literal $HOME",
                "",
            ]
            .map(String::from)
            .into(),
            env: vec![("TAUMINUS_AGENT", "agent".into())],
            status: StatusSource::Osc7501,
        };
        let parts = LaunchParts {
            args: [
                "exec",
                "resume",
                "thread",
                "-c",
                "hooks.state={}",
                "first task",
            ]
            .map(String::from)
            .into(),
            env: vec![("CODEX_HOME", "/home/tool".into())],
            task_in_args: true,
            ..LaunchParts::default()
        };
        add_parts(&mut plan, 2, parts);
        let Start::Local(shell, _) =
            start_of(plan, &HostRef::Local, OsFamily::Posix, None, true).unwrap()
        else {
            panic!("expected local worker");
        };
        assert_eq!(shell.program.as_deref(), Some("node"));
        assert_eq!(
            shell.args,
            [
                "codex.js",
                "exec",
                "resume",
                "thread",
                "-c",
                "hooks.state={}",
                "first task",
                "--dangerously-bypass-approvals-and-sandbox",
                "--model",
                "saved",
                "literal $HOME",
                ""
            ]
        );
        assert!(
            shell
                .env
                .contains(&("CODEX_HOME".into(), "/home/tool".into()))
        );
        assert!(
            shell
                .env
                .contains(&("TAUMINUS_AGENT".into(), "agent".into()))
        );
    }

    #[test]
    fn agent_start_errors_keep_the_cause_without_private_paths() {
        use tauminus_app::ports::LaunchError;
        let folder = agent_spawn_error(tauminus_app::SessionError::Launch(
            LaunchError::FolderUnavailable {
                path: "/private-folder".into(),
                source: std::io::Error::new(std::io::ErrorKind::NotFound, "private-path"),
            },
        ));
        assert_eq!(folder.code, ErrorCode::FolderUnavailable);
        assert!(!folder.message.contains("private-"));
        let wrapped = std::io::Error::other("private-task (os error 2)");
        let error = agent_spawn_error(tauminus_app::SessionError::Launch(wrapped.into()));
        assert_eq!(error.code, ErrorCode::LaunchFailed);
        assert!(error.message.contains("os error 2"));
        assert!(!error.message.contains("private-"));
    }

    pub(in crate::agents) async fn install_cli(
        app: &tauri::App<tauri::test::MockRuntime>,
        name: &str,
    ) {
        use tauminus_app::preflight::InventoryStore;
        use tauminus_domain::preflight::{
            CheckStatus, Discovery, HostInventory, ProbeResult, SignIn,
        };
        let db = app.state::<crate::settings::StateDb>();
        let inventory = tauminus_store::preflight::StateInventory::new(db.store.clone().unwrap());
        let tool = app
            .state::<crate::Paths>()
            .home
            .as_ref()
            .unwrap()
            .join(name);
        let magic: &[u8] = if cfg!(windows) { b"MZ" } else { b"\x7fELF" };
        std::fs::write(&tool, magic).unwrap();
        let path = tool.to_str().unwrap();
        let facts = HostInventory {
            agents: Some(crate::agents::tests::runtime::agents_leading(path, path)),
            probes: vec![ProbeResult {
                group: name.into(),
                status: CheckStatus::Found,
                reason: None,
                checked_ms: 1,
                observed_ms: Some(1),
                data: vec![Discovery {
                    name: name.into(),
                    path: path.into(),
                    version: None,
                    distro_id: None,
                    signed_in: SignIn::Unknown,
                    login: false,
                    args: vec![],
                    observed_ms: Some(1),
                }],
            }],
            ..HostInventory::default()
        };
        inventory.put(&HostRef::Local, &facts, 1).await.unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn pinned_normal_worker_rejects_a_foreground_resume() {
        let (app, _scratch) = crate::ipc_tests::app("worker-resume");
        tauri::async_runtime::block_on(async {
            install_cli(&app, "claude").await;
            let preflight = app.state::<crate::preflight::PreflightState>();
            let inventory = PreflightInventory(Arc::clone(&preflight.0.as_ref().unwrap().0), None);
            let launch = LaunchRequest {
                cli: AgentCli::ClaudeCode,
                mode: AgentMode::Normal,
                args: vec!["--resume".into()],
                agent: tauminus_agents::runtime::plain_launch_token().unwrap(),
                session: None,
                family: OsFamily::Posix,
                executable: None,
                conversation: None,
            };
            let error = plan_launch(inventory, &HostRef::Local, &launch, true)
                .await
                .err()
                .expect("the adapter owns resume");
            assert!(error.message.contains("--resume"), "{error:?}");
        });
    }

    #[cfg(unix)]
    #[test]
    fn worker_rechecks_the_target_grant_after_adapter_setup() {
        use serde_json::json;
        let (app, _scratch) = crate::ipc_tests::app("worker-grant");
        tauri::async_runtime::block_on(async {
            install_cli(&app, "claude").await;
            let agents = app.state::<AgentsState>();
            let store = agents.state_store.as_ref().unwrap();
            let settings = app.state::<crate::settings::Settings>();
            let args = WorkerArgs::from_settings(
                settings.book().unwrap(),
                HostRef::Local,
                AgentCli::ClaudeCode,
                vec![],
            )
            .unwrap();
            let mut prepared = prepare(
                app.handle(),
                AgentLaunch::Worker {
                    args,
                    folder: "/work".into(),
                    token: tauminus_agents::runtime::plain_launch_token().unwrap(),
                    slot: app.state::<Arc<SessionManager>>().reserve().unwrap(),
                },
            )
            .await
            .unwrap();
            // Start at the boundary after live verification and before adding adapter parts.
            let pin = prepared.pinned.as_ref().unwrap();
            let grant = |enabled| {
                json!({
                    "enabled":enabled, "revision":1,
                    "selected":[["claude-code",pin.path(),null]],
                    "targets":{"claude-code":pin.path()},
                    "programs":{"claude-code":pin.program()},
                })
                .to_string()
            };
            let key = "agents.yolo.local.v1";
            let revoked = grant(false);
            store.put_setting(key.into(), grant(true)).await.unwrap();
            prepared.request.mode =
                super::super::policy::interactive_mode(Some(store), &prepared.request, true).await;
            assert_eq!(prepared.request.mode, AgentMode::Yolo);
            prepared
                .add_worker_parts(&agents, LaunchParts::default())
                .await
                .unwrap();
            store.put_setting(key.into(), revoked).await.unwrap();
            let error = prepared
                .add_worker_parts(&agents, LaunchParts::default())
                .await
                .unwrap_err();
            assert_eq!(error.code, ErrorCode::AgentPolicyRejected);
        });
    }

    #[cfg(unix)]
    #[test]
    fn worker_open_uses_reserved_ids_and_only_the_adapters_resume() {
        use tauminus_app::ports::{LaunchError, PtyLauncher};
        use tauminus_domain::settings::{Scope, Value};

        struct Capture(std::sync::mpsc::Sender<(SessionId, LocalShell, HeldNote)>);
        impl PtyLauncher for Capture {
            fn launch(
                &self,
                _: &LocalShell,
                _: TerminalSize,
            ) -> Result<TerminalStream, LaunchError> {
                unreachable!()
            }
            fn launch_kept(
                &self,
                id: SessionId,
                shell: &LocalShell,
                _: TerminalSize,
                note: &HeldNote,
            ) -> Result<TerminalStream, LaunchError> {
                self.0.send((id, shell.clone(), note.clone())).unwrap();
                Err(LaunchError::Spawn {
                    program: "/private-program".into(),
                    source: std::io::Error::from_raw_os_error(2),
                })
            }
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let builder =
            tauri::test::mock_builder().manage(Arc::new(Capture(tx)) as Arc<dyn PtyLauncher>);
        let (app, _scratch) = crate::ipc_tests::app_with_builder("worker-open", |_| {}, builder);
        tauri::async_runtime::block_on(async {
            install_cli(&app, "claude").await;
            let settings = app.state::<crate::settings::Settings>();
            let book = settings.book().unwrap();
            book.write(
                &Scope::App,
                "agents.claudeArgs",
                Value::Text(r#"["--model","saved"]"#.into()),
            )
            .await
            .unwrap();
            let args = WorkerArgs::from_settings(
                book,
                HostRef::Local,
                AgentCli::ClaudeCode,
                vec![String::new()],
            )
            .unwrap();
            let slot = app.state::<Arc<SessionManager>>().reserve().unwrap();
            let id = slot.id();
            let token = tauminus_agents::runtime::plain_launch_token().unwrap();
            let adapter = [
                "-p",
                "--resume",
                "thread",
                "--settings",
                "hooks",
                "private-task",
            ];
            let parts = LaunchParts {
                args: adapter.map(String::from).into(),
                task_in_args: true,
                ..LaunchParts::default()
            };
            let prepared = prepare(
                app.handle(),
                AgentLaunch::Worker {
                    args,
                    folder: "/work".into(),
                    token: token.clone(),
                    slot,
                },
            )
            .await
            .unwrap();
            let size = TerminalSize::new(80, 24).unwrap();
            let error = open_agent(app.handle(), prepared, Some(parts), size)
                .await
                .err()
                .unwrap();
            assert_eq!(error.code, ErrorCode::LaunchFailed);
            assert!(!error.message.contains("private-"));
            assert!(error.message.contains("os error 2"));
            assert_eq!(app.state::<AgentsState>().sessions.rows(), []);
            assert_eq!(app.state::<Arc<SessionManager>>().list(), []);
            let (actual, shell, note) = rx.try_recv().unwrap();
            assert_eq!(id, actual);
            assert_eq!(note.agent.unwrap().token, token.as_str());
            assert!(!note.full_access);
            assert_eq!(&shell.args[..adapter.len()], &adapter);
            assert_eq!(&shell.args[adapter.len()..], &["--model", "saved", ""]);
            assert!(
                shell
                    .env
                    .contains(&("TAUMINUS_AGENT".into(), token.to_string()))
            );
            assert!(shell.env.contains(&("TAUMINUS_SESSION".into(), id.hex())));
        });
    }

    #[test]
    fn normal_local_codex_resumes_without_approval_flags() {
        let request = LaunchRequest {
            cli: AgentCli::Codex,
            mode: AgentMode::Normal,
            args: vec!["resume".into(), "--last".into()],
            agent: tauminus_domain::agent_launch::LaunchToken::from_bytes([1; 16]),
            session: None,
            family: OsFamily::Windows,
            executable: None,
            conversation: None,
        };
        let plan = tauminus_agents::launch::plan("codex", &request).unwrap();
        assert_eq!(plan.argv, ["codex", "resume", "--last"]);
        assert_eq!(plan.mode, Some(AgentMode::Normal));
    }

    /// A saved host gets one command line for its shell, and a holder there
    /// gets the same words with no shell in between.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_start_on_a_saved_posix_host_has_the_same_words_with_and_without_a_shell() {
        let request = LaunchRequest {
            cli: AgentCli::Codex,
            mode: AgentMode::Normal,
            args: vec!["resume".into(), "it's $HOME".into()],
            agent: tauminus_domain::agent_launch::LaunchToken::from_bytes([1; 16]),
            session: None,
            family: OsFamily::Posix,
            executable: None,
            conversation: None,
        };
        let plan = tauminus_agents::launch::plan("/bin/echo", &request).unwrap();
        let host = HostRef::Saved(tauminus_domain::HostId::parse("web").unwrap());
        let Start::Remote(command, None, Some(agent)) =
            start_of(plan, &host, OsFamily::Posix, Some("/"), false).unwrap()
        else {
            panic!("expected a POSIX SSH exec request")
        };
        let terminal = tokio::process::Command::new("sh")
            .args(["-c", &command])
            .output()
            .await
            .unwrap();
        assert!(terminal.status.success());
        assert_eq!(terminal.stdout, b"resume it's $HOME\n");
        assert_eq!(agent.argv, ["/bin/echo", "resume", "it's $HOME"]);
        assert_eq!(agent.folder.as_deref(), Some("/"));
    }

    /// Exercise the foreground adapter with a child that prints the words it
    /// received, both directly and through the POSIX host exec request.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_foreground_resume_delivers_the_existing_id_with_no_new_session_id() {
        let id = "11111111-1111-4111-8111-111111111111";
        let args = vec!["--resume".to_owned(), id.to_owned()];
        let cli = AgentCli::ClaudeCode;
        let conversation = tauminus_agents::runtime::plain_conversation(cli, &args).unwrap();
        let plan = tauminus_agents::launch::plan(
            "/bin/echo",
            &LaunchRequest {
                cli,
                mode: AgentMode::Normal,
                args,
                agent: tauminus_domain::agent_launch::LaunchToken::from_bytes([1; 16]),
                session: None,
                family: OsFamily::Posix,
                executable: None,
                conversation: conversation.new_id(),
            },
        )
        .unwrap();
        let remote = posix_command(&plan, Some("/"));
        let Start::Local(shell, _) =
            start_of(plan, &HostRef::Local, OsFamily::Posix, Some("/"), false).unwrap()
        else {
            panic!("expected a local process")
        };
        let local = tokio::process::Command::new(shell.program.unwrap())
            .args(shell.args)
            .current_dir(shell.cwd.unwrap())
            .envs(shell.env)
            .output()
            .await
            .unwrap();
        let host = tokio::process::Command::new("sh")
            .args(["-c", &remote])
            .output()
            .await
            .unwrap();
        for child in [local, host] {
            assert!(child.status.success());
            assert_eq!(
                String::from_utf8(child.stdout).unwrap(),
                format!("--resume {id}\n")
            );
        }
        assert_eq!(conversation.reference().unwrap().as_str(), id);
    }

    #[test]
    fn an_agent_gets_the_path_of_a_terminal_unless_it_names_its_own() {
        let mut shell = LocalShell::default();
        set_path(&mut shell, "/opt/homebrew/bin:/bin".as_ref());
        set_path(&mut shell, "/later".as_ref());
        let path = ("PATH".to_owned(), "/opt/homebrew/bin:/bin".to_owned());
        assert_eq!(shell.env, [path]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn plain_remote_argv_and_folder_survive_shell_metacharacters() {
        let arg = "two words ' \" $(echo wrong) ; $x";
        let plan = LaunchPlan {
            cli: AgentCli::Custom,
            mode: None,
            argv: vec!["/usr/bin/printf".into(), "%s".into(), arg.into()],
            env: vec![],
            status: Source::Screen,
        };
        let result = tokio::process::Command::new("sh")
            .args(["-c", &posix_command(&plan, Some("/tmp"))])
            .output()
            .await
            .unwrap();
        assert!(result.status.success());
        assert_eq!(result.stdout, arg.as_bytes());
    }
}
