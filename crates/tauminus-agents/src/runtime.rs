// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The agent runtime: starts an agent CLI in a new tmux session and stops
//! its turn by the session's verified key (spec 9.1, ADR 0037, ADR 0044).
//!
//! [`TmuxAgentRuntime`] implements [`AgentRuntime`] over two ports. The
//! [`Launcher`] plans the launch from the host's inventory: the executable,
//! the approval flags Tauminus sets, and the refusal of user arguments that
//! turn approvals off (27-R7). [`AgentTmux`] makes the session on the host.
//!
//! # What reaches the host
//!
//! Only the plan's argv, as words. No shell line is built from the user's
//! text here, and the host side checks the shape again (an absolute plain
//! executable path, no control character, no word that ends in `;` or holds
//! `\;`, which tmux reads as a command end or rewrites) before it puts the
//! words on a command line. Every other word reaches the agent as it is. The
//! environment is the two tokens the plan
//! names, `TAUMINUS_AGENT` and `TAUMINUS_SESSION`, and nothing else: no vault
//! secret, and no agent forwarding, since the session is made by an exec
//! channel and never by a shell channel that could ask for it (27-R8).
//!
//! # Identity
//!
//! The key of a started session comes from the host's tmux server: its pid
//! and start time, and the id it gave the session. The session's name is
//! `tauminus-agent-` and eight digits of its token, only a label.
//!
//! # Cost
//!
//! One start is one inventory read, one planning pass in O(n) over the
//! arguments and one create on the host. A cancel is one probe and one send.

use std::sync::Arc;

use tauminus_app::ports::{
    AgentInventory, AgentRuntime, AgentRuntimeError, AgentStart, AgentStarted, AgentTmux,
    AgentTmuxStart, BoxFuture, CancelKey,
};
use tauminus_domain::agent_launch::{AgentCli, LaunchToken};
use tauminus_domain::{AgentRef, HostRef, OsFamily, PaneId, SessionKey, SessionName};

use crate::launch::{LaunchError, LaunchRequest, Launcher};

/// 16 random bytes, or `None` when the system has none.
type Entropy = Arc<dyn Fn() -> Option<[u8; 16]> + Send + Sync>;

/// Starts agents in tmux sessions. See the module.
pub struct TmuxAgentRuntime {
    launcher: Launcher,
    tmux: Arc<dyn AgentTmux>,
    entropy: Entropy,
}

impl std::fmt::Debug for TmuxAgentRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TmuxAgentRuntime").finish_non_exhaustive()
    }
}

impl TmuxAgentRuntime {
    /// Tokens come from the operating system's random source.
    #[must_use]
    pub fn new(inventory: Arc<dyn AgentInventory>, tmux: Arc<dyn AgentTmux>) -> Self {
        Self::with_entropy(inventory, tmux, || {
            let mut bytes = [0u8; 16];
            rand::TryRng::try_fill_bytes(&mut rand::rngs::SysRng, &mut bytes)
                .ok()
                .map(|()| bytes)
        })
    }

    /// As [`Self::new`], with the source of the tokens given.
    #[must_use]
    pub fn with_entropy(
        inventory: Arc<dyn AgentInventory>,
        tmux: Arc<dyn AgentTmux>,
        entropy: impl Fn() -> Option<[u8; 16]> + Send + Sync + 'static,
    ) -> Self {
        Self {
            launcher: Launcher::new(inventory),
            tmux,
            entropy: Arc::new(entropy),
        }
    }

    fn token(&self) -> Result<LaunchToken, AgentRuntimeError> {
        (self.entropy)()
            .map(LaunchToken::from_bytes)
            .ok_or_else(|| AgentRuntimeError::Failed("no source of random numbers".into()))
    }

    async fn start_session(&self, start: &AgentStart) -> Result<AgentStarted, AgentRuntimeError> {
        let agent = self.token()?;
        let session = self.token()?;
        if agent == session {
            return Err(AgentRuntimeError::Failed(
                "the random source repeated a token".into(),
            ));
        }
        let mut args = resume_words(start.cli, start.resume.as_ref())?;
        args.extend(start.args.iter().cloned());
        let request = LaunchRequest {
            cli: start.cli,
            args,
            agent: agent.clone(),
            session: Some(session.clone()),
            // No status hook is installed on the host from here, so none is
            // planned: status comes from the other sources.
            hook: None,
            // tmux runs on POSIX hosts only.
            family: OsFamily::Posix,
            executable: start.executable.clone(),
        };
        let plan = self
            .launcher
            .plan(&start.host, &host_name(&start.host), &request)
            .await
            .map_err(launch_error)?;
        let expected = [
            ("TAUMINUS_AGENT", agent.to_string()),
            ("TAUMINUS_SESSION", session.to_string()),
        ];
        if plan.env != expected {
            return Err(AgentRuntimeError::Failed(
                "the launch plan carries an environment the runtime did not ask for".into(),
            ));
        }
        let name = SessionName::parse(&format!("tauminus-agent-{}", &session.as_str()[..8]))
            .map_err(|error| AgentRuntimeError::Failed(error.to_string()))?;
        let created = self
            .tmux
            .start(
                &start.host,
                &AgentTmuxStart {
                    name,
                    folder: start.folder.clone(),
                    session,
                    agent: agent.clone(),
                    argv: plan.argv,
                },
            )
            .await?;
        if created.key.host != start.host {
            return Err(AgentRuntimeError::Failed(
                "the runtime made the session on another host".into(),
            ));
        }
        Ok(AgentStarted {
            key: created.key,
            agent,
            pane: created.pane,
        })
    }
}

impl AgentRuntime for TmuxAgentRuntime {
    fn start<'a>(
        &'a self,
        start: &'a AgentStart,
    ) -> BoxFuture<'a, Result<AgentStarted, AgentRuntimeError>> {
        Box::pin(self.start_session(start))
    }

    fn cancel<'a>(
        &'a self,
        key: &'a SessionKey,
        cli: Option<AgentCli>,
        pane: Option<PaneId>,
    ) -> BoxFuture<'a, Result<(), AgentRuntimeError>> {
        Box::pin(async move {
            let key_name = cancel_key(cli)?;
            self.tmux.send_key(key, pane, key_name).await
        })
    }

    fn discard<'a>(&'a self, key: &'a SessionKey) -> BoxFuture<'a, Result<(), AgentRuntimeError>> {
        Box::pin(self.tmux.discard(key))
    }
}

/// The words that make a launch resume `conversation`, or none for a new
/// conversation. The id is the CLI's own, and a leading `-` would make it a
/// flag.
fn resume_words(
    cli: AgentCli,
    conversation: Option<&AgentRef>,
) -> Result<Vec<String>, AgentRuntimeError> {
    let Some(conversation) = conversation else {
        return Ok(Vec::new());
    };
    let id = conversation.as_str();
    if id.starts_with('-') {
        return Err(AgentRuntimeError::Failed(
            "the conversation id starts with '-' and would read as a flag".into(),
        ));
    }
    match cli {
        AgentCli::ClaudeCode => Ok(vec!["--resume".to_owned(), id.to_owned()]),
        AgentCli::Codex => Ok(vec!["resume".to_owned(), id.to_owned()]),
        AgentCli::OpenCode | AgentCli::GeminiCli | AgentCli::Custom => Err(
            AgentRuntimeError::Unavailable(format!("{cli} cannot resume a conversation yet")),
        ),
    }
}

/// The key that stops a turn. Cancel is a key and not an End of the session:
/// the user asked to stop the turn the agent runs, and ending the session
/// would end the process and the conversation with it. Escape is what Claude
/// Code and Codex stop on (spike `M5-01`, ADR 0037) and is assumed the same
/// for the CLIs not measured yet; it never ends a process. A custom command
/// or an unknown agent has no known cancel key, and a key sent blind could
/// end it.
fn cancel_key(cli: Option<AgentCli>) -> Result<CancelKey, AgentRuntimeError> {
    match cli {
        Some(AgentCli::ClaudeCode | AgentCli::Codex | AgentCli::OpenCode | AgentCli::GeminiCli) => {
            Ok(CancelKey::Escape)
        }
        Some(AgentCli::Custom) | None => Err(AgentRuntimeError::Unavailable(
            "this agent has no known cancel key".into(),
        )),
    }
}

fn host_name(host: &HostRef) -> String {
    match host {
        HostRef::Local => "This computer".to_owned(),
        HostRef::Saved(_) => "this host".to_owned(),
    }
}

/// A launch that cannot be planned: the agent is absent or the inventory
/// cannot say (the host cannot run it), or the request is one the planner
/// refuses (the start failed).
fn launch_error(error: LaunchError) -> AgentRuntimeError {
    match error {
        LaunchError::NotInstalled { cli, host } => {
            AgentRuntimeError::Unavailable(format!("{cli} is not installed on {host}"))
        }
        LaunchError::Inventory(error) => AgentRuntimeError::Unavailable(error.to_string()),
        other => AgentRuntimeError::Failed(other.to_string()),
    }
}

#[cfg(test)]
mod tests;
