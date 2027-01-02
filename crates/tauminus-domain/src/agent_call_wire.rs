// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What the `tauminus` command and the app say to each other (#1187). Each
//! connection carries one request and one reply, each a JSON object that ends
//! in LF. The domain takes no serde: the helper and the endpoint each write and
//! read the JSON, from these types.

use std::fmt;

/// The `v` of every request and reply.
pub const VERSION: u64 = 1;
/// Most bytes of one request or reply, the LF included.
pub const MAX_LINE: usize = 1 << 20;

/// Names the terminal a command runs in: its session's 32 hex digits.
pub const SESSION_VARIABLE: &str = "TAUMINUS_SESSION";
/// Where the app listens, as the machine of the terminal names it.
pub const ENDPOINT_VARIABLE: &str = "TAUMINUS_ENDPOINT";
/// The absolute path of the helper that serves hooks.
pub const HELPER_VARIABLE: &str = "TAUMINUS_HELPER";

/// The `op` of each request.
pub const OPS: [&str; 7] = ["ls", "start", "wait", "read", "send", "stop", "hook"];

/// What one request asks for. `Debug` leaves out tasks, texts, arguments,
/// payloads and variables, which can hold content and credentials.
#[derive(Clone, PartialEq, Eq)]
pub enum Call {
    Ls,
    Start(Start),
    /// Without an id, the caller's own workers.
    Wait {
        id: Option<String>,
    },
    Read {
        id: String,
    },
    Send {
        id: String,
        text: String,
    },
    Stop {
        id: String,
    },
    Hook(Hook),
}

impl Call {
    pub const fn op(&self) -> &'static str {
        match self {
            Self::Ls => "ls",
            Self::Start(_) => "start",
            Self::Wait { .. } => "wait",
            Self::Read { .. } => "read",
            Self::Send { .. } => "send",
            Self::Stop { .. } => "stop",
            Self::Hook(_) => "hook",
        }
    }
}

impl fmt::Debug for Call {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut out = f.debug_struct(self.op());
        match self {
            Self::Ls => {}
            Self::Start(start) => {
                out.field("cli", &start.cli)
                    .field("headless", &start.headless)
                    .field("worktree", &start.worktree);
            }
            Self::Wait { id } => {
                out.field("id", id);
            }
            Self::Read { id } | Self::Send { id, .. } | Self::Stop { id } => {
                out.field("id", id);
            }
            Self::Hook(hook) => {
                out.field("cli", &hook.cli).field("event", &hook.event);
            }
        }
        out.finish_non_exhaustive()
    }
}

/// `start`: open a worker.
#[derive(Clone, PartialEq, Eq)]
pub struct Start {
    /// A command name such as `claude` or `codex`.
    pub cli: String,
    pub headless: bool,
    /// The caller's current folder, absolute.
    pub folder: String,
    pub task: String,
    /// The words after `--`, for the CLI.
    pub args: Vec<String>,
    pub worktree: Option<Worktree>,
}

impl fmt::Debug for Start {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Start")
            .field("cli", &self.cli)
            .field("headless", &self.headless)
            .field("worktree", &self.worktree)
            .finish_non_exhaustive()
    }
}

/// Task names are single Git branch and directory components.
#[must_use]
pub fn valid_task_name(name: &str) -> bool {
    name.len() <= 64
        && name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// `--worktree`, with or without a name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Worktree {
    Unnamed,
    Named(String),
}

/// `hook`: an event a CLI reports.
#[derive(Clone, PartialEq, Eq)]
pub struct Hook {
    pub cli: String,
    pub event: String,
    /// The JSON the CLI gave the hook.
    pub payload: String,
    /// The variables the hook asked for that have a value.
    pub env: Vec<(String, String)>,
}

impl fmt::Debug for Hook {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Hook")
            .field("cli", &self.cli)
            .field("event", &self.event)
            .finish_non_exhaustive()
    }
}

/// The state of an agent, as replies name it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireState {
    Opening,
    Working,
    Asking,
    Idle,
    Ended,
}

impl WireState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Opening => "opening",
            Self::Working => "working",
            Self::Asking => "asking",
            Self::Idle => "idle",
            Self::Ended => "ended",
        }
    }
}

/// Why a turn stopped or an agent ended. What an error or an exit code says
/// more goes into [`Status::detail`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireReason {
    Finished,
    Error,
    Esc,
    ClosedByUser,
    Stopped,
    Exited,
}

impl WireReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Finished => "finished",
            Self::Error => "error",
            Self::Esc => "Esc",
            Self::ClosedByUser => "closed by the user",
            Self::Stopped => "stopped",
            Self::Exited => "exited",
        }
    }
}

/// One line of `ls`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub id: String,
    pub cli: String,
    pub state: WireState,
    /// Such as `46s` or `4m`.
    pub elapsed: Option<String>,
    pub parent: Option<String>,
}

/// What `wait` says about one agent.
#[derive(Clone, PartialEq, Eq)]
pub struct Status {
    pub id: String,
    pub state: WireState,
    pub elapsed: Option<String>,
    pub reason: Option<WireReason>,
    /// The part of the answer to show, with its note when it was cut.
    pub answer: Option<String>,
    pub detail: Option<String>,
    /// A worktree and a branch that remain.
    pub path: Option<String>,
    pub branch: Option<String>,
    /// Held messages that the end dropped.
    pub dropped: usize,
}

impl fmt::Debug for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Status")
            .field("id", &self.id)
            .field("state", &self.state)
            .field("reason", &self.reason)
            .finish_non_exhaustive()
    }
}

/// The answer to a [`Call`]. `Debug` names the kind alone: replies carry
/// answers and screens.
#[derive(Clone, PartialEq, Eq)]
pub enum Reply {
    Agents(Vec<Listed>),
    /// `start` took the task.
    Opening {
        id: String,
    },
    /// `wait`: an agent that stopped, asks or ended.
    Status(Status),
    NoneRunning,
    /// `wait` gave up; with an id, the agent as it is now.
    StillRunning(Option<Status>),
    Answer(String),
    Screen {
        state: WireState,
        elapsed: Option<String>,
        screen: String,
    },
    Delivered,
    /// `send`: kept until the target's turn ends.
    Held,
    StopRequested,
    /// What the hook writes to stdout, byte for byte.
    Hook {
        stdout: String,
    },
}

impl Reply {
    pub const NONE_RUNNING: &'static str = "none running";
    pub const STILL_RUNNING: &'static str = "still running";
    pub const DELIVERED: &'static str = "delivered";
    pub const HELD: &'static str = "held until its turn ends";
    pub const STOP_REQUESTED: &'static str = "stop requested";

    const fn kind(&self) -> &'static str {
        match self {
            Self::Agents(_) => "Agents",
            Self::Opening { .. } => "Opening",
            Self::Status(_) => "Status",
            Self::NoneRunning => "NoneRunning",
            Self::StillRunning(_) => "StillRunning",
            Self::Answer(_) => "Answer",
            Self::Screen { .. } => "Screen",
            Self::Delivered => "Delivered",
            Self::Held => "Held",
            Self::StopRequested => "StopRequested",
            Self::Hook { .. } => "Hook",
        }
    }
}

impl fmt::Debug for Reply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.kind())
    }
}

/// The `code` of an error reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    Version,
    UnknownOp,
    Invalid,
    TooLarge,
    NotInSession,
    NotFound,
    Ambiguous,
    CliUnavailable,
    Config,
    Depth,
    Children,
    NoAnswer,
    CannotReceive,
    NotRunning,
    Failed,
}

impl ErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Version => "version",
            Self::UnknownOp => "unknown_op",
            Self::Invalid => "invalid",
            Self::TooLarge => "too_large",
            Self::NotInSession => "not_in_session",
            Self::NotFound => "not_found",
            Self::Ambiguous => "ambiguous",
            Self::CliUnavailable => "cli_unavailable",
            Self::Config => "config",
            Self::Depth => "depth",
            Self::Children => "children",
            Self::NoAnswer => "no_answer",
            Self::CannotReceive => "cannot_receive",
            Self::NotRunning => "not_running",
            Self::Failed => "failed",
        }
    }
}

/// An error reply. The message names the cause for the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallError {
    pub code: ErrorCode,
    pub message: String,
}

impl CallError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_leaves_out_content_and_credentials() {
        let secret = "fixture-1187-secret";
        let calls = [
            Call::Start(Start {
                cli: "codex".into(),
                headless: false,
                folder: format!("/{secret}"),
                task: secret.into(),
                args: vec![secret.into()],
                worktree: None,
            }),
            Call::Send {
                id: "78ef105c".into(),
                text: secret.into(),
            },
            Call::Hook(Hook {
                cli: "claude".into(),
                event: "Stop".into(),
                payload: secret.into(),
                env: vec![("CLAUDE_CODE_MESSAGING_TOKEN".into(), secret.into())],
            }),
        ];
        for call in calls {
            let text = format!("{call:?}");
            assert!(!text.contains(secret), "{text}");
            assert!(text.starts_with(call.op()), "{text}");
        }
        let replies = [
            Reply::Answer(secret.into()),
            Reply::Screen {
                state: WireState::Working,
                elapsed: None,
                screen: secret.into(),
            },
            Reply::Hook {
                stdout: secret.into(),
            },
        ];
        for reply in replies {
            assert!(!format!("{reply:?}").contains(secret));
        }
    }

    #[test]
    fn a_task_name_is_one_branch_and_folder_component() {
        for name in ["a", "7", "review-42", "A_b-c", &"x".repeat(64)] {
            assert!(valid_task_name(name), "{name}");
        }
        for name in [
            "",
            "-a",
            "_a",
            "../task",
            "a/b",
            "a b",
            "a.b",
            "a\n",
            "caf\u{e9}",
            &"x".repeat(65),
        ] {
            assert!(!valid_task_name(name), "{name:?}");
        }
    }
}
