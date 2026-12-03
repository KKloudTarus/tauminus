// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The capability matrix (spec 9.1-R5, ADR 0036): per agent CLI, what
//! Tauminus can use of it. A missing capability is unavailable with its
//! reason, never faked. The values are what this build supports, measured in
//! spike `M5-01` for Claude Code and Codex (ADR 0037); the other CLIs are
//! not measured yet, so only their launch is available.

use tauminus_domain::agent_launch::AgentCli;
use tauminus_domain::agent_status::Source;

/// Whether a capability can be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Support {
    Available,
    /// The CLI has it, and it runs only after the user's yes.
    NeedsConsent(&'static str),
    Unavailable(&'static str),
}

/// What Tauminus can use of one agent CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    pub cli: AgentCli,
    /// Starting it in a terminal with a launch plan.
    pub launch: Support,
    /// The strongest status source a launch has without anyone's yes. With
    /// [`Source::Process`] alone, the status stays Unknown for the whole run
    /// (ADR 0037).
    pub status: Source,
    /// What limits the status source: why it is not the agent's own
    /// hooks, or what the hooks need.
    pub status_note: Option<&'static str>,
    /// Structured events for a chat view (ADR 0036, spec 28).
    pub structured: Support,
    /// Resuming a conversation by its own reference (spec 9.1).
    pub resume: Support,
    /// A hook that runs before each tool call and can block it (ADR 0038).
    pub pre_tool_hook: Support,
}

const NOT_MEASURED: &str = "not measured for this agent yet";
const CUSTOM: &str = "a custom command is not a known agent";

/// O(1).
#[must_use]
pub fn capabilities(cli: AgentCli) -> Capabilities {
    match cli {
        AgentCli::ClaudeCode => Capabilities {
            cli,
            launch: Support::Available,
            status: Source::Hook,
            status_note: Some(
                "hooks report only once the status hook is installed on the host; until then, OSC 7501 and screen rules",
            ),
            structured: Support::Available,
            resume: Support::Available,
            pre_tool_hook: Support::Available,
        },
        AgentCli::Codex => Capabilities {
            cli,
            launch: Support::Available,
            status: Source::Osc7501,
            status_note: Some(
                "Codex runs per-run hooks only with a flag that needs your yes for this host and folder",
            ),
            structured: Support::Available,
            resume: Support::Available,
            pre_tool_hook: Support::NeedsConsent(
                "Codex runs per-run hooks only with --dangerously-bypass-hook-trust, which also runs the hooks of your user and project settings",
            ),
        },
        AgentCli::OpenCode | AgentCli::GeminiCli => Capabilities {
            cli,
            launch: Support::Available,
            status: Source::Process,
            status_note: Some("no hook, status report or screen rule is known for this agent yet"),
            structured: Support::Unavailable(NOT_MEASURED),
            resume: Support::Unavailable(NOT_MEASURED),
            pre_tool_hook: Support::Unavailable(NOT_MEASURED),
        },
        AgentCli::Custom => Capabilities {
            cli,
            launch: Support::Available,
            status: Source::Process,
            status_note: Some("a custom command reports nothing but its process"),
            structured: Support::Unavailable(CUSTOM),
            resume: Support::Unavailable(CUSTOM),
            pre_tool_hook: Support::Unavailable(CUSTOM),
        },
    }
}

/// Every agent's capabilities, in [`AgentCli::ALL`] order.
#[must_use]
pub fn matrix() -> [Capabilities; AgentCli::ALL.len()] {
    AgentCli::ALL.map(capabilities)
}
