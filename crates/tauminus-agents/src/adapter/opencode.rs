// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::fmt;

use serde_json::Value;
use tauminus_app::ports::{
    AgentAdapter, AgentEvents, BoxFuture, Delivery, Hook, HookReply, LaunchCtx, LaunchParts,
};

use super::ServerIo;

const MAX_BODY: usize = 2 * 1024 * 1024;
const MAX_LINE: usize = 256 * 1024;
type Starter = dyn Fn(&[String], &str, &str) -> Result<ServerIo, String> + Send + Sync;

/// One OpenCode launch.
pub struct OpenCode {
    events: AgentEvents,
    start: Box<Starter>,
}

impl fmt::Debug for OpenCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenCode").finish_non_exhaustive()
    }
}

impl OpenCode {
    /// The starter takes server arguments, working directory and the password for the environment.
    pub fn new(
        events: AgentEvents,
        start: impl Fn(&[String], &str, &str) -> Result<ServerIo, String> + Send + Sync + 'static,
    ) -> Self {
        Self {
            events,
            start: Box::new(start),
        }
    }
}

fn session_id(id: &str) -> bool {
    id.len() <= 128
        && id.strip_prefix("ses_").is_some_and(|s| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        })
}

impl AgentAdapter for OpenCode {
    fn launch<'a>(&'a self, ctx: &'a LaunchCtx) -> BoxFuture<'a, Result<LaunchParts, String>> {
        Box::pin(async move {
            if !ctx.headless {
                return Err("OpenCode server is unavailable".into());
            }
            let mut args = vec!["run".into()];
            if let Some(id) = &ctx.resume {
                if !session_id(id) {
                    return Err("Invalid OpenCode session ID".into());
                }
                args.extend(["--session".into(), id.clone()]);
            }
            args.extend([
                "--format".into(),
                "json".into(),
                ctx.task.clone().ok_or("Missing headless task")?,
            ]);
            Ok(LaunchParts {
                args,
                task_in_args: true,
                ..LaunchParts::default()
            })
        })
    }

    fn headless_output(
        &self,
        output: Option<String>,
    ) -> Result<(Option<String>, Option<String>), String> {
        const INVALID: &str = "Missing, incomplete or invalid OpenCode JSON output";
        let output = output.filter(|s| s.len() <= MAX_BODY).ok_or(INVALID)?;
        let mut session = None;
        let mut parts = Vec::new();
        for line in output.lines().filter(|line| !line.trim().is_empty()) {
            if line.len() > MAX_LINE {
                return Err(INVALID.into());
            }
            let event: Value = serde_json::from_str(line).map_err(|_| INVALID)?;
            if event["type"].as_str().ok_or(INVALID)? != "text" {
                continue;
            }
            let id = event["sessionID"]
                .as_str()
                .filter(|id| session_id(id))
                .ok_or(INVALID)?;
            if session.get_or_insert_with(|| id.to_owned()) != id {
                return Err(INVALID.into());
            }
            parts.push(event["part"]["text"].as_str().ok_or(INVALID)?.to_owned());
        }
        Ok((Some(session.ok_or(INVALID)?), Some(parts.join("\n"))))
    }

    fn hook(&self, _: &Hook, _: &str, _: &[String]) -> Result<HookReply, String> {
        Ok(HookReply::default())
    }

    fn deliver<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<Delivery, String>> {
        Box::pin(async { Err("OpenCode server is unavailable".into()) })
    }
}
