// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! One agent calling another (#1187): the state of a call, what a stop
//! reports, how agents are named and how large a tree may grow. No I/O.
//!
//! [`CallState`] serves the commands of agents only. What the user sees comes
//! from [`crate::agent_status`].
//!
//! Tasks, messages, answers and error details are content: no `Debug` here
//! prints them.

use std::fmt;

use serde::{Deserialize, Deserializer, de};
use thiserror::Error;

use crate::agent_launch::{AgentCli, LaunchToken};
use crate::runtime::AgentRef;
use crate::{HostRef, SessionId};

/// The limits file, folder and name, below the root agent's folder.
pub const LIMITS_FILE: [&str; 2] = [".tauminus", "agents.yaml"];
/// Unicode characters of an answer a report carries.
pub const MAX_REPORT_CHARS: usize = 2_000;
/// Hex digits of a short ID.
pub const SHORT_ID: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallState {
    Opening,
    Working,
    Asking,
    Idle,
    Ended,
}

impl CallState {
    /// The word `ls`, `wait` and `read` print.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Opening => "opening",
            Self::Working => "working",
            Self::Asking => "asking",
            Self::Idle => "idle",
            Self::Ended => "ended",
        }
    }

    /// A `wait` goes on while the agent is here.
    #[must_use]
    pub fn is_busy(self) -> bool {
        matches!(self, Self::Opening | Self::Working)
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum Reason {
    Finished,
    Error(String),
    Esc,
    ClosedByUser,
    Stopped,
    Exited(Option<u32>),
}

impl Reason {
    /// The wire `reason` field and line two of a report.
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::Finished => "finished",
            Self::Error(_) => "error",
            Self::Esc => "Esc",
            Self::ClosedByUser => "closed by the user",
            Self::Stopped => "stopped",
            Self::Exited(_) => "exited",
        }
    }

    #[must_use]
    pub fn detail(&self) -> Option<String> {
        match self {
            Self::Error(detail) => (!detail.is_empty()).then(|| detail.clone()),
            Self::Exited(code) => code.map(|code| code.to_string()),
            _ => None,
        }
    }
}

impl fmt::Debug for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// What a session's adapter reports.
#[derive(Clone, PartialEq, Eq)]
pub enum AgentEvent {
    /// The CLI's conversation reference.
    Started(String),
    Working,
    Asking,
    /// The turn is over, with this turn's answer.
    Stopped(Reason, Option<String>),
    Ended(Reason),
}

impl fmt::Debug for AgentEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Started(_) => f.write_str("Started"),
            Self::Working => f.write_str("Working"),
            Self::Asking => f.write_str("Asking"),
            Self::Stopped(reason, _) => write!(f, "Stopped({reason:?})"),
            Self::Ended(reason) => write!(f, "Ended({reason:?})"),
        }
    }
}

/// The last stop of an agent, as `wait` and the opener's message show it.
#[derive(Clone, PartialEq, Eq)]
pub struct StopReport {
    pub reason: Reason,
    /// The answer, at most [`MAX_REPORT_CHARS`] characters of it.
    pub excerpt: Option<String>,
    /// The answer is longer than `excerpt`.
    pub cut: bool,
    pub detail: Option<String>,
    /// The checkout that remains.
    pub path: Option<String>,
    pub branch: Option<String>,
}

impl StopReport {
    #[must_use]
    pub fn new(reason: Reason, answer: Option<&str>) -> Self {
        let end = answer.and_then(|text| text.char_indices().nth(MAX_REPORT_CHARS));
        Self {
            detail: reason.detail(),
            reason,
            excerpt: answer.map(|text| text[..end.map_or(text.len(), |(at, _)| at)].to_owned()),
            cut: end.is_some(),
            path: None,
            branch: None,
        }
    }

    /// The answer as shown, with how to read the rest when it was cut.
    #[must_use]
    pub fn shown_answer(&self, id: &str) -> Option<String> {
        let excerpt = self.excerpt.as_ref()?;
        Some(if self.cut {
            format!("{excerpt}\ntauminus read {id}")
        } else {
            excerpt.clone()
        })
    }

    /// The message about this stop to the opener of agent `id`.
    #[must_use]
    pub fn message(&self, id: &str) -> String {
        let mut lines = vec![match &self.detail {
            Some(detail) => format!("{}: {detail}", self.reason.label()),
            None => self.reason.label().to_owned(),
        }];
        lines.extend(self.path.iter().map(|path| format!("worktree: {path}")));
        lines.extend(self.branch.iter().map(|branch| format!("branch: {branch}")));
        lines.extend(self.shown_answer(id).filter(|answer| !answer.is_empty()));
        marked(id, &lines.join("\n"))
    }
}

impl fmt::Debug for StopReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StopReport")
            .field("reason", &self.reason)
            .finish_non_exhaustive()
    }
}

/// `text` under the line that names its sender. Every task, message and
/// report gets it once.
#[must_use]
pub fn marked(from: &str, text: &str) -> String {
    format!("[tauminus from {from}]\n{text}")
}

/// The time since a turn began, as `46s` or `4m`.
#[must_use]
pub fn elapsed_text(ms: u64) -> String {
    let seconds = ms / 1_000;
    if seconds < 60 {
        format!("{seconds}s")
    } else {
        format!("{}m", seconds / 60)
    }
}

/// The ID to print for `full`: its first [`SHORT_ID`] digits, or all of it
/// when another of `all` starts the same. O(n).
#[must_use]
pub fn shown_id<'a, 'b>(full: &'a str, all: impl IntoIterator<Item = &'b str>) -> &'a str {
    match full.get(..SHORT_ID) {
        Some(short)
            if !all
                .into_iter()
                .any(|other| other != full && other.starts_with(short)) =>
        {
            short
        }
        _ => full,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum IdError {
    #[error("No agent has this ID.")]
    NotFound,
    #[error("More than one agent has this ID. Use all 32 digits.")]
    Ambiguous,
}

/// What `query`, a short or a full ID, names among `ids`. O(n).
///
/// # Errors
/// No ID or more than one starts with `query`, or it has another length.
pub fn find_id<'a, T>(
    query: &str,
    ids: impl IntoIterator<Item = (&'a str, T)>,
) -> Result<T, IdError> {
    /// Digits of a whole ID.
    const FULL_ID: usize = 32;
    if query.len() != SHORT_ID && query.len() != FULL_ID {
        return Err(IdError::NotFound);
    }
    let mut found = ids.into_iter().filter(|(full, _)| full.starts_with(query));
    match (found.next(), found.next()) {
        (Some((_, value)), None) => Ok(value),
        (Some(_), Some(_)) => Err(IdError::Ambiguous),
        (None, _) => Err(IdError::NotFound),
    }
}

/// How large the tree under one root agent may grow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// The root is at depth 0.
    pub max_depth: u32,
    /// Workers of one opener that have not ended.
    pub max_children: Option<u32>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_depth: 2,
            max_children: None,
        }
    }
}

/// Why `.tauminus/agents.yaml` cannot be used.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{why}")]
pub struct LimitsError {
    /// Counted from 1.
    pub line: Option<usize>,
    pub why: String,
}

/// A start the limits refuse.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum TreeLimit {
    #[error(
        "This agent is {depth} level{} deep. The limit is {max}.",
        if *depth == 1 { "" } else { "s" }
    )]
    Depth { depth: u32, max: u32 },
    #[error(
        "This agent has {running} worker{} that {} not ended. The limit is {max}.",
        if *running == 1 { "" } else { "s" },
        if *running == 1 { "has" } else { "have" }
    )]
    Children { running: usize, max: u32 },
}

impl Limits {
    /// A YAML mapping of the optional keys `max_depth` and `max_children`.
    /// An empty file is the defaults.
    ///
    /// # Errors
    /// Anything else, with the line when the parser knows it.
    pub fn parse(text: &str) -> Result<Self, LimitsError> {
        yaml_serde::from_str(text).map_err(|error| LimitsError {
            line: error.location().map(|at| at.line()),
            why: error.to_string(),
        })
    }

    /// Whether an opener at `depth` with `running` workers that have not
    /// ended may open one more.
    ///
    /// # Errors
    /// The limit that is reached.
    pub fn admit(self, depth: u32, running: usize) -> Result<(), TreeLimit> {
        if depth >= self.max_depth {
            return Err(TreeLimit::Depth {
                depth,
                max: self.max_depth,
            });
        }
        match self.max_children {
            Some(max) if running >= max as usize => Err(TreeLimit::Children { running, max }),
            _ => Ok(()),
        }
    }
}

/// Reads one key. A key already taken is refused while the parser is still at
/// it, so that the error has its line.
struct Key {
    depth_taken: bool,
    children_taken: bool,
}

impl<'de> de::DeserializeSeed<'de> for Key {
    /// Whether it is `max_depth`; else it is `max_children`.
    type Value = bool;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<bool, D::Error> {
        deserializer.deserialize_identifier(self)
    }
}

impl de::Visitor<'_> for Key {
    type Value = bool;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("max_depth or max_children")
    }

    fn visit_str<E: de::Error>(self, key: &str) -> Result<bool, E> {
        match key {
            "max_depth" if self.depth_taken => Err(E::duplicate_field("max_depth")),
            "max_depth" => Ok(true),
            "max_children" if self.children_taken => Err(E::duplicate_field("max_children")),
            "max_children" => Ok(false),
            _ => Err(E::unknown_field(key, &["max_depth", "max_children"])),
        }
    }
}

struct LimitsVisitor;

impl<'de> de::Visitor<'de> for LimitsVisitor {
    type Value = Limits;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a mapping of max_depth and max_children")
    }

    // An empty document.
    fn visit_none<E: de::Error>(self) -> Result<Limits, E> {
        Ok(Limits::default())
    }

    fn visit_unit<E: de::Error>(self) -> Result<Limits, E> {
        Ok(Limits::default())
    }

    fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Limits, A::Error> {
        let (mut depth, mut children) = (None, None);
        while let Some(is_depth) = map.next_key_seed(Key {
            depth_taken: depth.is_some(),
            children_taken: children.is_some(),
        })? {
            let slot = if is_depth { &mut depth } else { &mut children };
            *slot = Some(map.next_value::<u32>()?);
        }
        Ok(Limits {
            max_depth: depth.unwrap_or(Limits::default().max_depth),
            max_children: children,
        })
    }
}

impl<'de> Deserialize<'de> for Limits {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(LimitsVisitor)
    }
}

/// The checkout a worker was opened in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskTree {
    pub path: String,
    pub branch: String,
    pub base: String,
}

/// What an [`AgentEvent`] did to a node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Unchanged,
    Updated,
    /// The CLI named another conversation.
    Conversation,
    /// A turn stopped: `last_stop` holds the report.
    Stopped,
    /// The session is over: `last_stop` holds the report.
    Ended,
}

/// One agent opened with calls on.
#[derive(Clone)]
pub struct AgentNode {
    pub session: SessionId,
    pub parent: Option<SessionId>,
    pub token: LaunchToken,
    pub cli: AgentCli,
    pub host: HostRef,
    pub folder: Option<String>,
    pub conversation: Option<String>,
    pub headless: bool,
    pub first_line: Option<String>,
    pub started_ms: Option<u64>,
    pub stopped_ms: Option<u64>,
    pub state: CallState,
    pub last_stop: Option<StopReport>,
    pub answer: Option<String>,
    pub held: Vec<String>,
    pub worktree: Option<TaskTree>,
    /// Where a question came from, to go back there if no work follows.
    asked_from: CallState,
}

impl fmt::Debug for AgentNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgentNode")
            .field("session", &self.session)
            .field("parent", &self.parent)
            .field("token", &self.token)
            .field("cli", &self.cli)
            .field("headless", &self.headless)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl AgentNode {
    /// A node whose session has yet to start.
    #[must_use]
    pub fn new(
        session: SessionId,
        parent: Option<SessionId>,
        token: LaunchToken,
        cli: AgentCli,
        host: HostRef,
        folder: Option<String>,
        headless: bool,
    ) -> Self {
        Self {
            session,
            parent,
            token,
            cli,
            host,
            folder,
            conversation: None,
            headless,
            first_line: None,
            started_ms: None,
            stopped_ms: None,
            state: CallState::Opening,
            last_stop: None,
            answer: None,
            held: Vec::new(),
            worktree: None,
            asked_from: CallState::Opening,
        }
    }

    /// The first task was taken: its turn's time runs from now.
    pub fn accept_task(&mut self, task: &str, now_ms: u64) {
        self.first_line = Some(task.lines().next().unwrap_or_default().to_owned());
        self.started_ms = Some(now_ms);
    }

    /// Takes one report about the session. Nothing follows the end.
    pub fn apply(&mut self, event: AgentEvent, now_ms: u64) -> Change {
        if self.state == CallState::Ended {
            return Change::Unchanged;
        }
        match event {
            AgentEvent::Started(reference) => self.started(&reference),
            AgentEvent::Working => self.working(now_ms),
            AgentEvent::Asking if self.state == CallState::Asking => Change::Unchanged,
            AgentEvent::Asking => {
                self.asked_from = self.state;
                self.state = CallState::Asking;
                Change::Updated
            }
            AgentEvent::Stopped(reason, answer) => self.stopped(reason, answer, now_ms),
            AgentEvent::Ended(reason) => self.ended(reason, now_ms),
        }
    }

    fn started(&mut self, reference: &str) -> Change {
        let mut change = Change::Unchanged;
        // What cannot be stored cannot be resumed either.
        if AgentRef::parse(reference).is_ok() && self.conversation.as_deref() != Some(reference) {
            if self.conversation.is_some() {
                self.last_stop = None;
            }
            self.conversation = Some(reference.to_owned());
            change = Change::Conversation;
        }
        if self.state == CallState::Opening && self.first_line.is_none() {
            self.state = CallState::Idle;
            if change == Change::Unchanged {
                change = Change::Updated;
            }
        }
        change
    }

    fn working(&mut self, now_ms: u64) -> Change {
        let new_turn = match self.state {
            CallState::Working => return Change::Unchanged,
            CallState::Idle => true,
            CallState::Asking => self.asked_from == CallState::Idle,
            CallState::Opening | CallState::Ended => false,
        };
        if new_turn {
            self.last_stop = None;
            self.started_ms = Some(now_ms);
        }
        self.started_ms.get_or_insert(now_ms);
        self.stopped_ms = None;
        self.state = CallState::Working;
        Change::Updated
    }

    fn stopped(&mut self, reason: Reason, answer: Option<String>, now_ms: u64) -> Change {
        // One turn stops once.
        if self.state == CallState::Idle {
            return Change::Unchanged;
        }
        if reason == Reason::Esc
            && self.state == CallState::Asking
            && self.asked_from == CallState::Idle
        {
            self.state = CallState::Idle;
            return Change::Updated;
        }
        self.state = CallState::Idle;
        self.stopped_ms = Some(now_ms);
        self.last_stop = Some(StopReport::new(reason, answer.as_deref()));
        if answer.is_some() {
            self.answer = answer;
        }
        Change::Stopped
    }

    fn ended(&mut self, reason: Reason, now_ms: u64) -> Change {
        if self.state != CallState::Idle {
            self.stopped_ms = Some(now_ms);
        }
        self.state = CallState::Ended;
        self.held.clear();
        self.last_stop = Some(StopReport::new(reason, self.answer.as_deref()));
        Change::Ended
    }

    /// The CLI waits for input again after a question and no work, as after
    /// its trust dialog.
    pub fn question_closed(&mut self) {
        if self.state == CallState::Asking {
            self.state = self.asked_from;
        }
    }

    /// Puts the turn back as it was, when a run that was to start it did not.
    pub fn restore_turn(&mut self, before: &Self) {
        self.state = before.state;
        self.started_ms = before.started_ms;
        self.stopped_ms = before.stopped_ms;
        self.last_stop.clone_from(&before.last_stop);
    }

    /// How long the turn in progress has taken, when its start is known.
    #[must_use]
    pub fn elapsed_ms(&self, now_ms: u64) -> Option<u64> {
        let running = matches!(
            self.state,
            CallState::Opening | CallState::Working | CallState::Asking
        );
        // A question between turns belongs to no turn.
        (running && self.stopped_ms.is_none())
            .then_some(self.started_ms)?
            .map(|started| now_ms.saturating_sub(started))
    }
}

#[cfg(test)]
mod tests;
