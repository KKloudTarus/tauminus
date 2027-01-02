// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Per-launch integrations for local agent calls. The launcher resolves private
//! file names and adds checked user arguments exactly once. Place subcommands
//! immediately after the entire pinned program prefix, before any options.

mod claude;
mod codex;

pub use claude::Claude;
pub use codex::{Codex, ServerIo};

use serde_json::json;
use tauminus_app::ports::{Hook, HookReply};
use tauminus_domain::agent_call::{AgentEvent, Reason};

fn reply(hook: &Hook, intro: &str) -> Result<HookReply, String> {
    let mut reply = HookReply::default();
    if hook.event == "SessionStart" {
        reply.stdout = json!({"hookSpecificOutput":{
            "hookEventName":"SessionStart","additionalContext":intro
        }})
        .to_string();
        if hook.payload["source"] != "compact" {
            let id = hook.payload["session_id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or("Missing conversation ID")?;
            reply.event = Some(AgentEvent::Started(id.to_owned()));
        }
    } else {
        let event = match hook.event.as_str() {
            "UserPromptSubmit" => AgentEvent::Working,
            "Stop" => AgentEvent::Stopped(
                Reason::Finished,
                hook.payload["last_assistant_message"]
                    .as_str()
                    .map(str::to_owned),
            ),
            "Interrupt" => AgentEvent::Stopped(Reason::Esc, None),
            _ => return Ok(reply),
        };
        reply.event = Some(event);
        reply.turn = turn(hook);
    }
    Ok(reply)
}

fn turn(hook: &Hook) -> Option<String> {
    hook.payload["turn_id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}
