// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Local worker admission and launch. The endpoint remains disconnected.

use std::sync::{Arc, OnceLock};

use serde::Deserialize;
use tauminus_agents::adapter::{Claude, Codex};
use tauminus_agents::launch::WorkerArgs;
use tauminus_app::agent_calls::CallError;
use tauminus_app::ports::{
    AgentAdapter, AgentEvents, BoxFuture, LaunchCtx, LaunchParts, WorkerCli, WorkerLauncher,
    WorkerProgram, WorkerSlot,
};
use tauminus_app::{SessionManager, SessionSlot};
use tauminus_domain::agent_launch::{AgentCli, LaunchToken};
use tauminus_domain::{HostRef, SessionId, TerminalSize};
use tauri::Manager as _;

use super::super::{AgentsState, found_agent, plain};
use super::files::Runtime;
use crate::call_setup::Helper;

type Server =
    dyn Fn(&[String], &str) -> Result<tauminus_agents::adapter::ServerIo, String> + Send + Sync;

pub(in crate::agents) struct Workers<R: tauri::Runtime> {
    app: tauri::AppHandle<R>,
    helper: Helper,
}

impl<R: tauri::Runtime> Workers<R> {
    pub(in crate::agents) fn new(app: tauri::AppHandle<R>, helper: Helper) -> Self {
        Self { app, helper }
    }
}

#[derive(Deserialize)]
struct Setting {
    enabled: bool,
}

const SUPPORTED: [AgentCli; 2] = [AgentCli::ClaudeCode, AgentCli::Codex];

impl<R: tauri::Runtime> WorkerLauncher for Workers<R> {
    fn worker_clis<'a>(
        &'a self,
        host: &'a HostRef,
    ) -> BoxFuture<'a, Result<Vec<WorkerCli>, String>> {
        Box::pin(async move {
            let mut workers = Vec::new();
            if host != &HostRef::Local {
                return Ok(workers);
            }
            let agents = self.app.state::<AgentsState>();
            let store = agents
                .state_store
                .as_ref()
                .ok_or("Worker settings unavailable")?;
            let preflight = self.app.state::<crate::preflight::PreflightState>();
            let (book, _) = preflight.0.as_ref().ok_or("Inventory unavailable")?;
            let facts = book
                .inventory_get(host)
                .await
                .map_err(|_| "Inventory unavailable")?;
            for cli in SUPPORTED {
                let raw = store
                    .setting(format!("agents.calls.local.{}", cli.id()))
                    .await
                    .map_err(|_| "Worker settings unavailable")?;
                if raw
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<Setting>(s).ok())
                    .is_some_and(|s| s.enabled)
                    && found_agent(&facts, cli).ok().flatten().is_some()
                {
                    workers.push(WorkerCli {
                        cli,
                        tui: true,
                        headless: true,
                    });
                }
            }
            Ok(workers)
        })
    }

    fn reserve(
        &self,
        host: &HostRef,
        cli: AgentCli,
        args: &[String],
        token: Option<&LaunchToken>,
    ) -> Result<Box<dyn WorkerSlot>, CallError> {
        if host != &HostRef::Local || !SUPPORTED.contains(&cli) {
            return Err(CallError::CliUnavailable("Worker unavailable here".into()));
        }
        let settings = self.app.state::<crate::settings::Settings>();
        let book = settings
            .book()
            .map_err(|_| CallError::Failed("Worker settings unavailable".into()))?;
        let checked = WorkerArgs::from_settings(book, host.clone(), cli, args.to_vec())
            .map_err(|error| CallError::Invalid(error.to_string()))?;
        let token = match token {
            Some(token) => token.clone(),
            None => tauminus_agents::runtime::plain_launch_token()
                .map_err(|_| CallError::Failed("Cannot create launch token".into()))?,
        };
        let slot = self
            .app
            .state::<Arc<SessionManager>>()
            .reserve()
            .map_err(|_| CallError::Failed("Cannot reserve session".into()))?;
        Ok(Box::new(Slot {
            app: self.app.clone(),
            helper: Arc::clone(&self.helper),
            cli,
            token,
            id: slot.id(),
            pending: Some((checked, slot)),
            prepared: None,
            server: Arc::default(),
        }))
    }
}

struct Slot<R: tauri::Runtime> {
    app: tauri::AppHandle<R>,
    helper: Helper,
    cli: AgentCli,
    token: LaunchToken,
    id: SessionId,
    pending: Option<(WorkerArgs, SessionSlot)>,
    prepared: Option<plain::Prepared>,
    server: Arc<OnceLock<Box<Server>>>,
}

impl<R: tauri::Runtime> WorkerSlot for Slot<R> {
    fn session(&self) -> SessionId {
        self.id
    }
    fn token(&self) -> LaunchToken {
        self.token.clone()
    }

    fn adapter(&self, events: AgentEvents) -> Result<Arc<dyn AgentAdapter>, String> {
        match self.cli {
            AgentCli::ClaudeCode => Ok(Arc::new(Claude::default())),
            AgentCli::Codex => {
                let server = Arc::clone(&self.server);
                Ok(Arc::new(Codex::new(events, move |args, cwd| {
                    server.get().ok_or("Missing Codex program")?(args, cwd)
                })))
            }
            _ => Err("No worker adapter".into()),
        }
    }

    fn program<'a>(&'a mut self, folder: &'a str) -> BoxFuture<'a, Result<WorkerProgram, String>> {
        Box::pin(async move {
            let (args, slot) = self.pending.take().ok_or("Worker already prepared")?;
            let helper = Arc::clone(&self.helper);
            let helper = tauri::async_runtime::spawn_blocking(move || helper())
                .await
                .ok()
                .flatten()
                .and_then(|path| path.into_os_string().into_string().ok())
                .ok_or("Worker helper unavailable")?;
            let launch = plain::AgentLaunch::Worker {
                args,
                folder: folder.into(),
                token: self.token.clone(),
                slot,
            };
            let prepared = plain::prepare(&self.app, launch)
                .await
                .map_err(|error| error.message)?;
            let pin = prepared.program().ok_or("Missing worker program")?;
            let program = pin.argv.first().ok_or("Missing worker program")?.clone();
            if self.cli == AgentCli::Codex {
                self.server
                    .set(Box::new(super::starter(pin.clone(), prepared.env())))
                    .map_err(|_| "Worker already prepared")?;
            }
            self.prepared = Some(prepared);
            Ok(WorkerProgram { program, helper })
        })
    }

    fn open(
        self: Box<Self>,
        ctx: LaunchCtx,
        mut parts: LaunchParts,
    ) -> BoxFuture<'static, Result<(), String>> {
        Box::pin(async move {
            let prepared = self.prepared.ok_or("Worker not prepared")?;
            if !prepared.matches(&ctx) {
                return Err("Worker launch changed".into());
            }
            let paths = self.app.state::<crate::Paths>().inner().clone();
            let id = self.id;
            let (parts, files) = tauri::async_runtime::spawn_blocking(move || {
                let files = if parts.files.is_empty() {
                    None
                } else {
                    let home = paths.home.as_deref().ok_or("Missing home folder")?;
                    Runtime::open(home, &paths.local_data_dir)
                        .map_err(|_| "Cannot access worker folder")?
                        .stage(id, &mut parts)?
                };
                Ok::<_, &'static str>((parts, files))
            })
            .await
            .map_err(|_| "Cannot stage worker files")??;
            let opened =
                plain::open_agent(&self.app, prepared, Some(parts), TerminalSize::default())
                    .await
                    .inspect_err(|error| {
                        if error.code == crate::ipc::ErrorCode::Unconfirmed
                            && let Some(files) = &files
                        {
                            files.detach();
                        }
                    })
                    .map_err(|error| error.message)?;
            let sessions = self.app.state::<Arc<SessionManager>>();
            sessions.attach_kept(
                opened.session_slot,
                opened.stream,
                opened.meta,
                files.map(super::files::LaunchFiles::follow),
            );
            Ok(())
        })
    }
}
