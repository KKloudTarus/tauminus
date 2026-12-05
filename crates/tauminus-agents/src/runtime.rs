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

use std::fmt::Write as _;
use std::sync::{Arc, Mutex, PoisonError};

use tauminus_app::ports::{
    AgentInventory, AgentRuntime, AgentRuntimeError, AgentStart, AgentStarted, AgentTmux,
    AgentTmuxStart, BoxFuture, CancelKey,
};
use tauminus_domain::agent_launch::{AgentCli, LaunchToken};
use tauminus_domain::{AgentRef, HostRef, OsFamily, PaneId, SessionKey, SessionName};

use crate::launch::{LaunchError, LaunchRequest, Launcher, is_conversation_uuid};

/// 16 random bytes, or `None` when the system has none.
type Entropy = Arc<dyn Fn() -> Option<[u8; 16]> + Send + Sync>;

/// Starts agents in tmux sessions. See the module.
pub struct TmuxAgentRuntime {
    launcher: Launcher,
    tmux: Arc<dyn AgentTmux>,
    entropy: Entropy,
    /// Starts whose result is not known, oldest first. See [`Attempt`].
    pending: Mutex<Vec<Attempt>>,
}

/// Unconfirmed starts the runtime keeps at once. A start that would be one
/// more is refused until a retry settles an earlier one.
const MAX_PENDING: usize = 16;

/// What identifies a start for a retry: the same agent, with the same
/// arguments, in the same folder, on the same host, resuming the same
/// conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AttemptKey {
    host: HostRef,
    cli: AgentCli,
    args: Vec<String>,
    folder: Option<String>,
    executable: Option<String>,
    resume: Option<AgentRef>,
}

impl AttemptKey {
    fn of(start: &AgentStart) -> Self {
        Self {
            host: start.host.clone(),
            cli: start.cli,
            args: start.args.clone(),
            folder: start.folder.clone(),
            executable: start.executable.clone(),
            resume: start.resume.clone(),
        }
    }
}

/// A start that was sent and whose reply is lost, and the lookup that would
/// settle it could not be made: the host may run an agent nothing lists. It
/// keeps the launch tokens, so a retry looks for that session by its token
/// before it starts another, instead of starting a second agent while the
/// first runs on. It leaves the map only when the host answered: the session
/// was found and adopted, or none carries the token.
#[derive(Debug, Clone)]
struct Attempt {
    key: AttemptKey,
    agent: LaunchToken,
    session: LaunchToken,
    conversation: Option<AgentRef>,
}

/// What an error that leaves a session in doubt carries for the retry.
type Tokens = (LaunchToken, LaunchToken, Option<AgentRef>);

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
            pending: Mutex::default(),
        }
    }

    fn pending(&self) -> std::sync::MutexGuard<'_, Vec<Attempt>> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Settles the earlier start of the same kind, if one is unconfirmed:
    /// `Ok(Some)` adopts the session it made, `Ok(None)` finds none and the
    /// retry may start fresh, and an error leaves the start unsettled.
    async fn settle_pending(
        &self,
        key: &AttemptKey,
    ) -> Result<Option<AgentStarted>, AgentRuntimeError> {
        let Some(attempt) = self.pending().iter().find(|a| &a.key == key).cloned() else {
            return Ok(None);
        };
        match self.tmux.find(&key.host, &attempt.session).await {
            Ok(Some(created)) if created.key.host == key.host => {
                self.pending().retain(|a| &a.key != key);
                Ok(Some(AgentStarted {
                    key: created.key,
                    agent: attempt.agent,
                    conversation: attempt.conversation,
                    pane: created.pane,
                }))
            }
            Ok(Some(_)) => Err(AgentRuntimeError::Failed(
                "the runtime found the session on another host".into(),
            )),
            Ok(None) => {
                self.pending().retain(|a| &a.key != key);
                Ok(None)
            }
            Err(_) => Err(AgentRuntimeError::MayExist(
                "an earlier start of this agent is not settled and the host cannot be asked: nothing was started"
                    .into(),
            )),
        }
    }

    /// A version 4 UUID from 16 random bytes: what Claude Code takes as a
    /// conversation id.
    fn new_conversation(&self) -> Result<AgentRef, AgentRuntimeError> {
        let mut bytes = (self.entropy)()
            .ok_or_else(|| AgentRuntimeError::Failed("no source of random numbers".into()))?;
        bytes[6] = (bytes[6] & 0x0f) | 0x40;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        let mut hex = String::with_capacity(32);
        for byte in bytes {
            let _ = write!(hex, "{byte:02x}");
        }
        let id = format!(
            "{}-{}-{}-{}-{}",
            &hex[..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..]
        );
        AgentRef::parse(&id)
            .ok()
            .filter(|id| is_conversation_uuid(id.as_str()))
            .ok_or_else(|| AgentRuntimeError::Failed("the conversation id is malformed".into()))
    }

    fn token(&self) -> Result<LaunchToken, AgentRuntimeError> {
        (self.entropy)()
            .map(LaunchToken::from_bytes)
            .ok_or_else(|| AgentRuntimeError::Failed("no source of random numbers".into()))
    }

    async fn start_session(&self, start: &AgentStart) -> Result<AgentStarted, AgentRuntimeError> {
        let key = AttemptKey::of(start);
        if let Some(adopted) = self.settle_pending(&key).await? {
            return Ok(adopted);
        }
        if self.pending().len() >= MAX_PENDING {
            return Err(AgentRuntimeError::Failed(
                "too many starts are unconfirmed: reconnect the hosts and retry those first".into(),
            ));
        }
        let result = self.start_fresh(start).await;
        if let Err((AgentRuntimeError::MayExist(_), Some((agent, session, conversation)))) = &result
        {
            self.pending().push(Attempt {
                key,
                agent: agent.clone(),
                session: session.clone(),
                conversation: conversation.clone(),
            });
        }
        result.map_err(|(error, _)| error)
    }

    /// A start with tokens of its own. An error that leaves the session in
    /// doubt carries the tokens, for the retry.
    async fn start_fresh(
        &self,
        start: &AgentStart,
    ) -> Result<AgentStarted, (AgentRuntimeError, Option<Tokens>)> {
        let agent = self.token().map_err(|e| (e, None))?;
        let session = self.token().map_err(|e| (e, None))?;
        if agent == session {
            return Err((
                AgentRuntimeError::Failed("the random source repeated a token".into()),
                None,
            ));
        }
        let mut args = resume_words(start.cli, start.resume.as_ref()).map_err(|e| (e, None))?;
        args.extend(start.args.iter().cloned());
        // A new Claude Code conversation gets an id the launch chooses, so the
        // record can name it for a resume. No other agent takes one, and a
        // resume names the conversation it continues.
        let conversation = if start.cli == AgentCli::ClaudeCode && start.resume.is_none() {
            Some(self.new_conversation().map_err(|e| (e, None))?)
        } else {
            None
        };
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
            conversation: conversation.as_ref().map(|id| id.as_str().to_owned()),
        };
        let plan = self
            .launcher
            .plan(&start.host, &host_name(&start.host), &request)
            .await
            .map_err(|e| (launch_error(e), None))?;
        let expected = [
            ("TAUMINUS_AGENT", agent.to_string()),
            ("TAUMINUS_SESSION", session.to_string()),
        ];
        if plan.env != expected {
            return Err((
                AgentRuntimeError::Failed(
                    "the launch plan carries an environment the runtime did not ask for".into(),
                ),
                None,
            ));
        }
        let name = SessionName::parse(&format!("tauminus-agent-{}", &session.as_str()[..8]))
            .map_err(|error| (AgentRuntimeError::Failed(error.to_string()), None))?;
        let created = self
            .tmux
            .start(
                &start.host,
                &AgentTmuxStart {
                    name,
                    folder: start.folder.clone(),
                    session: session.clone(),
                    agent: agent.clone(),
                    argv: plan.argv,
                },
            )
            .await
            .map_err(|error| {
                let tokens = matches!(error, AgentRuntimeError::MayExist(_))
                    .then(|| (agent.clone(), session.clone(), conversation.clone()));
                (error, tokens)
            })?;
        if created.key.host != start.host {
            return Err((
                AgentRuntimeError::Failed("the runtime made the session on another host".into()),
                None,
            ));
        }
        Ok(AgentStarted {
            key: created.key,
            agent,
            conversation: conversation.or_else(|| start.resume.clone()),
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

    fn host_removed(&self, host: &HostRef) {
        self.pending().retain(|attempt| &attempt.key.host != host);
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
        // Claude Code's ids are UUIDs: anything else is not one of its own.
        AgentCli::ClaudeCode if !is_conversation_uuid(id) => Err(AgentRuntimeError::Failed(
            "the conversation id is not a UUID, which Claude Code resumes by".into(),
        )),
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
