// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The runtime that starts agent CLIs (spec 9.1, ADR 0044): each start makes
//! a new tmux session on a saved host that runs the planned agent and no
//! shell, with no forwarded agent and no vault secret in its environment
//! (27-R8). The session is identified by the key the host confirmed, never
//! by its name.

use std::sync::Arc;

use tauminus_agents::launch::{LaunchRequest, plan};
use tauminus_app::ports::{
    AgentRuntime, AgentRuntimeError, AgentStart, AgentStarted, BoxFuture, Prompter,
};
use tauminus_app::{CreateProgress, SessionCommand, TmuxSessions};
use tauminus_domain::agent_launch::{AgentCli, LaunchToken};
use tauminus_domain::{AgentRef, HostRef, OsFamily, SessionKey, SessionName};
use tauri::Manager as _;

use crate::host_opens::check_saved_host;
use crate::ipc::CommandError;
use crate::preflight::PreflightState;
use crate::runtime_sessions::ssh_hosts;
use crate::ssh::login;

/// Starts agents in tmux sessions on saved hosts. The app's state is read
/// at each start, so the runtime can be made before the rest is managed.
pub(crate) struct TmuxAgentRuntime<R: tauri::Runtime> {
    app: tauri::AppHandle<R>,
}

impl<R: tauri::Runtime> TmuxAgentRuntime<R> {
    pub(crate) fn new(app: tauri::AppHandle<R>) -> Self {
        Self { app }
    }

    async fn launch(
        &self,
        start: &AgentStart,
        prompter: Arc<dyn Prompter>,
    ) -> Result<AgentStarted, AgentRuntimeError> {
        let HostRef::Saved(host) = &start.host else {
            return Err(AgentRuntimeError::Unavailable(
                "this computer has no runtime sessions yet; start the agent on a saved host".into(),
            ));
        };
        let hosts = self.app.state::<crate::hosts::Hosts>();
        // The session's token is the create's own: a create whose reply was
        // lost finds the session by it and never makes a second one.
        let token = new_token(&hosts)?;
        let agent = LaunchToken::parse(&new_token(&hosts)?).map_err(failed)?;
        let name =
            SessionName::parse(&format!("tauminus-agent-{}", &token[..8])).map_err(failed)?;
        let connections = self.app.state::<Arc<tauminus_app::Connections>>();
        let tmux = self.app.state::<Arc<TmuxSessions>>();
        let vault = self.app.state::<Arc<tauminus_app::vault::Vault>>();
        let gate = self.app.state::<crate::sync::Gate>();
        check_saved_host(&hosts, host).await.map_err(refused)?;
        let dial = connections
            .reserve_dial(host)
            .await
            .map_err(|e| refused(tauminus_app::SshOpenError::from(e).into()))?;
        let login = login(&hosts, &vault, &gate, host.as_str())
            .await
            .map_err(refused)?;
        let executable = match start.cli {
            AgentCli::Custom => start.executable.clone().unwrap_or_default(),
            cli => self.found(&login, cli).await?,
        };
        let command = session_command(start, &executable, agent.clone())?;
        let access = ssh_hosts(&self.app).map_err(refused)?;
        let (key, _witness) = tmux
            .create_running(
                dial,
                &login,
                &name,
                start.folder.as_deref(),
                &token,
                &command,
                prompter,
                &access,
                &CreateProgress::default(),
            )
            .await
            .map_err(|e| refused(e.into()))?;
        Ok(AgentStarted { key, agent })
    }

    /// The executable the last check of the host found for `cli`.
    async fn found(
        &self,
        login: &tauminus_app::Login,
        cli: AgentCli,
    ) -> Result<String, AgentRuntimeError> {
        let found = match self.app.try_state::<PreflightState>() {
            Some(preflight) => preflight.saved_agent(login, cli).await,
            None => None,
        };
        found.ok_or_else(|| not_installed(cli))
    }
}

impl<R: tauri::Runtime> AgentRuntime for TmuxAgentRuntime<R> {
    fn start<'a>(
        &'a self,
        start: &'a AgentStart,
        prompter: Arc<dyn Prompter>,
    ) -> BoxFuture<'a, Result<AgentStarted, AgentRuntimeError>> {
        Box::pin(self.launch(start, prompter))
    }

    fn cancel<'a>(&'a self, _key: &'a SessionKey) -> BoxFuture<'a, Result<(), AgentRuntimeError>> {
        Box::pin(async {
            Err(AgentRuntimeError::Unavailable(
                "the cancel key of each agent CLI is not verified yet; stop the turn in the session"
                    .into(),
            ))
        })
    }
}

/// The program a session runs for `start`: the planned argv and the
/// launch's environment. `TAUMINUS_SESSION` is the create's token, which
/// the create sets itself. O(n) in the arguments.
pub(crate) fn session_command(
    start: &AgentStart,
    executable: &str,
    agent: LaunchToken,
) -> Result<SessionCommand, AgentRuntimeError> {
    let mut args = resume_args(start.cli, start.resume.as_ref())?;
    args.extend(start.args.iter().cloned());
    let plan = plan(
        executable,
        &LaunchRequest {
            cli: start.cli,
            args,
            agent,
            session: None,
            // The journal hook comes with the status reports of M4-07.
            hook: None,
            // A tmux host runs POSIX commands.
            family: OsFamily::Posix,
            executable: start.executable.clone(),
        },
    )
    .map_err(failed)?;
    let env = plan
        .env
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .collect();
    SessionCommand::new(plan.argv, env).map_err(failed)
}

/// The arguments that resume `conversation`. Only Claude Code's resume is
/// known; the others say so rather than start a new conversation.
fn resume_args(
    cli: AgentCli,
    conversation: Option<&AgentRef>,
) -> Result<Vec<String>, AgentRuntimeError> {
    match (cli, conversation) {
        (_, None) => Ok(Vec::new()),
        // An id the CLI would read as an option is not resumed.
        (AgentCli::ClaudeCode, Some(id)) if !id.as_str().starts_with('-') => {
            Ok(vec!["--resume".to_owned(), id.as_str().to_owned()])
        }
        (AgentCli::ClaudeCode, Some(_)) => Err(AgentRuntimeError::Failed(
            "the conversation id starts with a dash".into(),
        )),
        (cli, Some(_)) => Err(AgentRuntimeError::Unavailable(format!(
            "resuming a {} conversation is not supported yet",
            cli.name()
        ))),
    }
}

/// 32 hex digits from the operating system's randomness.
fn new_token(hosts: &crate::hosts::Hosts) -> Result<String, AgentRuntimeError> {
    let book = hosts.book().map_err(refused)?;
    Ok(book.new_host_id().map_err(failed)?.to_string())
}

fn not_installed(cli: AgentCli) -> AgentRuntimeError {
    AgentRuntimeError::Failed(format!(
        "{} was not found on this host, or the host has not been checked. Check the host in Settings, then start again.",
        cli.name()
    ))
}

fn failed(error: impl std::fmt::Display) -> AgentRuntimeError {
    AgentRuntimeError::Failed(error.to_string())
}

fn refused(error: CommandError) -> AgentRuntimeError {
    AgentRuntimeError::Failed(error.message)
}
