// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The app's side of the JSON: reads requests and writes replies.

use std::path::Path;

use serde_json::{Map, Value, json};
use tauminus_domain::SessionId;
use tauminus_domain::agent_call_wire::{
    Call, CallError, ErrorCode, Hook, Listed, OPS, Reply, Start, Status, VERSION, WireReason,
    Worktree, valid_task_name,
};

fn invalid(what: &str) -> CallError {
    CallError::new(
        ErrorCode::Invalid,
        format!("The request has no valid {what}."),
    )
}

/// A request line as the session it names and what it asks.
pub(super) fn decode(line: &[u8]) -> Result<(SessionId, Call), CallError> {
    let Ok(Value::Object(mut fields)) = serde_json::from_slice(line) else {
        return Err(CallError::new(
            ErrorCode::Invalid,
            "The request is not a JSON object.",
        ));
    };
    if fields.get("v").and_then(Value::as_u64) != Some(VERSION) {
        return Err(CallError::new(
            ErrorCode::Version,
            format!("This Tauminus takes version {VERSION} requests."),
        ));
    }
    let op = take_text(&mut fields, "op")?;
    if !OPS.contains(&op.as_str()) {
        return Err(CallError::new(ErrorCode::UnknownOp, "Unknown op."));
    }
    let session = SessionId::parse(&take_text(&mut fields, "session")?);
    let session = session.ok_or_else(|| invalid("session"))?;
    let fields = &mut fields;
    let call = match op.as_str() {
        "ls" => Call::Ls,
        "start" => Call::Start(start(fields)?),
        "wait" => Call::Wait {
            id: if fields.contains_key("id") {
                Some(take_id(fields)?)
            } else {
                None
            },
        },
        "read" => Call::Read {
            id: take_id(fields)?,
        },
        "send" => Call::Send {
            id: take_id(fields)?,
            text: take_text(fields, "text")?,
        },
        "stop" => Call::Stop {
            id: take_id(fields)?,
        },
        _ => Call::Hook(hook(fields)?),
    };
    Ok((session, call))
}

fn take_text(fields: &mut Map<String, Value>, name: &str) -> Result<String, CallError> {
    match fields.remove(name) {
        Some(Value::String(text)) => Ok(text),
        _ => Err(invalid(name)),
    }
}

/// A string that names something.
fn take_name(fields: &mut Map<String, Value>, name: &str) -> Result<String, CallError> {
    Some(take_text(fields, name)?)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| invalid(name))
}

fn take_id(fields: &mut Map<String, Value>) -> Result<String, CallError> {
    take_name(fields, "id")
}

fn start(fields: &mut Map<String, Value>) -> Result<Start, CallError> {
    let cli = take_name(fields, "cli")?;
    let headless = match fields.remove("headless") {
        None => false,
        Some(Value::Bool(headless)) => headless,
        Some(_) => return Err(invalid("headless")),
    };
    let folder = take_text(fields, "folder")?;
    // A helper on a saved host names a folder of that system.
    if !(folder.starts_with('/') || Path::new(&folder).is_absolute()) {
        return Err(invalid("folder"));
    }
    let task = take_text(fields, "task")?;
    let Some(Value::Array(words)) = fields.remove("args") else {
        return Err(invalid("args"));
    };
    let args = words
        .into_iter()
        .map(|word| match word {
            Value::String(word) => Ok(word),
            _ => Err(invalid("args")),
        })
        .collect::<Result<_, _>>()?;
    let worktree = match fields.remove("worktree") {
        None => None,
        Some(Value::Bool(true)) => Some(Worktree::Unnamed),
        Some(Value::String(name)) if valid_task_name(&name) => Some(Worktree::Named(name)),
        Some(_) => return Err(invalid("worktree")),
    };
    Ok(Start {
        cli,
        headless,
        folder,
        task,
        args,
        worktree,
    })
}

fn hook(fields: &mut Map<String, Value>) -> Result<Hook, CallError> {
    let cli = take_name(fields, "cli")?;
    let event = take_name(fields, "event")?;
    let payload = fields.remove("payload").ok_or_else(|| invalid("payload"))?;
    let env = match fields.remove("env") {
        None => Vec::new(),
        Some(Value::Object(env)) => env
            .into_iter()
            .map(|(name, value)| match value {
                Value::String(value) => Ok((name, value)),
                _ => Err(invalid("env")),
            })
            .collect::<Result<_, _>>()?,
        Some(_) => return Err(invalid("env")),
    };
    Ok(Hook {
        cli,
        event,
        payload: payload.to_string(),
        env,
    })
}

/// The reply line.
pub(super) fn encode(reply: &Result<Reply, CallError>) -> Vec<u8> {
    let mut value = match reply {
        Err(error) => {
            json!({"error": {"code": error.code.as_str(), "message": error.message}})
        }
        Ok(Reply::Agents(agents)) => {
            json!({"agents": agents.iter().map(listed).collect::<Vec<_>>()})
        }
        Ok(Reply::Opening { id }) => json!({"id": id, "state": "opening"}),
        Ok(Reply::Status(status)) => about(status),
        Ok(Reply::NoneRunning) => json!({"result": Reply::NONE_RUNNING}),
        Ok(Reply::StillRunning(status)) => {
            let mut value = status.as_ref().map_or_else(|| json!({}), about);
            value["result"] = Reply::STILL_RUNNING.into();
            value
        }
        Ok(Reply::Answer(answer)) => json!({"kind": "answer", "answer": answer}),
        Ok(Reply::Screen {
            state,
            elapsed,
            screen,
        }) => {
            let mut value = json!({"kind": "screen", "state": state.as_str(), "screen": screen});
            put(&mut value, "elapsed", elapsed.as_deref());
            value
        }
        Ok(Reply::Delivered) => json!({"result": Reply::DELIVERED}),
        Ok(Reply::Held) => json!({"result": Reply::HELD}),
        Ok(Reply::StopRequested) => json!({"result": Reply::STOP_REQUESTED}),
        Ok(Reply::Hook { stdout }) => json!({"stdout": stdout}),
    };
    value["v"] = VERSION.into();
    let mut line = value.to_string().into_bytes();
    line.push(b'\n');
    line
}

/// Writes a field only when it has a value.
fn put(value: &mut Value, name: &str, text: Option<&str>) {
    if let Some(text) = text {
        value[name] = text.into();
    }
}

fn listed(agent: &Listed) -> Value {
    let mut value = json!({
        "id": agent.id,
        "cli": agent.cli,
        "state": agent.state.as_str(),
        "parent": agent.parent,
    });
    put(&mut value, "elapsed", agent.elapsed.as_deref());
    value
}

fn about(status: &Status) -> Value {
    let mut value = json!({"id": status.id, "state": status.state.as_str()});
    put(&mut value, "elapsed", status.elapsed.as_deref());
    put(&mut value, "reason", status.reason.map(WireReason::as_str));
    put(&mut value, "answer", status.answer.as_deref());
    put(&mut value, "detail", status.detail.as_deref());
    put(&mut value, "path", status.path.as_deref());
    put(&mut value, "branch", status.branch.as_deref());
    if status.dropped > 0 {
        value["dropped"] = status.dropped.into();
    }
    value
}
