// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The explicit Herdr actions, run with the `hc` command installed on the
//! host (ADR 0044, "The Herdr adapter"): Rescan, Start core, the check after
//! an attach, and the attach itself in a PTY.
//!
//! Unlike the background snapshot ([`super::herdr_scan`]), every command here
//! can start a stopped core on Unix: only a person's click sends one.
//!
//! One exec call runs [`SCRIPT`], a fixed script with no host-derived text.
//! It finds the binary as the ADR says: `herdr-core` first, which the
//! installer always installs, and `hc` only when `hc --version` names it
//! (`hc <version>`). It then runs `"$c" --json <args>` once or twice and
//! frames each answer so no output can pass for another:
//!
//! ```text
//! #client herdr-core
//! #out <exit status> <bytes>
//! <that many bytes of the command's stdout and stderr>
//! ```
//!
//! A host with neither binary prints `#absent` and nothing else.
//!
//! The JSON read here follows herdr-core's v0.1.22 `OpenRPC` schema
//! (`StatusResult`, `ListResult`, `Terminal`) and `cli.rs` ("JSON when piped
//! or `--json`"). It was not recorded from a running core (ADR 0044,
//! unverified item 3), so the reader asks only for the fields the schema
//! marks required and that the check needs.

use serde::Deserialize;
use tauminus_domain::{RuntimeId, RuntimeInstance, shown_text};

use crate::tmux::herdr::HerdrError;

use super::{
    Arc, ExecError, ExecOutput, ExecRequest, HostId, OpenClass, SshConnection, SshHosts,
    remote_command, run_command,
};

/// The fixed script. `$1` is the action: `rescan` (status, then the
/// listing, in one call, so the core id and the terminals come from the same
/// core), `status` or `start`. The locale is C, so `${#o}` counts bytes.
pub(crate) const SCRIPT: &str = concat!(
    r#"c=; if command -v herdr-core >/dev/null 2>&1; then c=herdr-core; "#,
    r#"elif command -v hc >/dev/null 2>&1; then case $(hc --version 2>/dev/null) in "hc "[0-9]*.[0-9]*.[0-9]*) c=hc;; esac; fi; "#,
    r#"if [ -z "$c" ]; then printf '#absent\n'; exit 0; fi; "#,
    r#"printf '#client %s\n' "$c"; "#,
    r#"run() { o=$("$c" --json "$@" 2>&1); s=$?; printf '#out %s %s\n%s\n' "$s" "${#o}" "$o"; return $s; }; "#,
    r#"case $1 in rescan) run server status && run ls;; status) run server status;; start) run server start;; *) exit 2;; esac; "#,
    r#"exit 0"#,
);

/// The PTY command of an attach: the same binary lookup, then `attach tN` in
/// place of the shell. A host with neither binary says so and exits 127.
const ATTACH_SCRIPT: &str = concat!(
    r#"c=; if command -v herdr-core >/dev/null 2>&1; then c=herdr-core; "#,
    r#"elif command -v hc >/dev/null 2>&1; then case $(hc --version 2>/dev/null) in "hc "[0-9]*.[0-9]*.[0-9]*) c=hc;; esac; fi; "#,
    r#"if [ -z "$c" ]; then printf 'Herdr is not installed on this host.\r\n'; exit 127; fi; "#,
    r#"exec "$c" attach "$1" 2>&1"#,
);

/// Environment a command inherits from a terminal inside Herdr or tmux, which
/// would point it at another core or server than the account's default.
const ENV_REMOVE: [&str; 5] = [
    "TMUX",
    "TMUX_PANE",
    "HC_SESSION",
    "HC_SOCKET",
    "HC_TERMINAL_ID",
];

/// How long one action may take. A start waits for the core to come up.
const ACTION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
/// The listing of 20 000 terminals fits well within this.
const MAX_OUTPUT: usize = 8 * 1024 * 1024;
/// Most terminals read from one listing, as the snapshot reads.
const MAX_TERMINALS: usize = 20_000;
/// Most characters of a message from `hc` that are shown.
const MAX_MESSAGE: usize = 200;

/// An explicit Herdr action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HerdrAction {
    /// `server status`, then `ls`: what a Rescan reads.
    Rescan,
    /// `server status`: the check after an attach.
    Status,
    /// `server start`: Start core.
    Start,
}

impl HerdrAction {
    fn word(self) -> &'static str {
        match self {
            Self::Rescan => "rescan",
            Self::Status => "status",
            Self::Start => "start",
        }
    }
}

/// What `server status` says of the core that answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HerdrStatus {
    pub instance: RuntimeInstance,
    pub version: String,
    pub uptime_ms: u64,
}

/// One terminal of the listing, as the check needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HerdrTerminal {
    pub id: RuntimeId,
    /// `state` is `live`: the program still runs.
    pub live: bool,
    pub created_ms: Option<u64>,
}

/// What a Rescan read: the core, and its terminals at that moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HerdrRescan {
    pub status: HerdrStatus,
    pub terminals: Vec<HerdrTerminal>,
}

#[derive(Deserialize)]
struct StatusJson {
    core: CoreJson,
    version: String,
    uptime_ms: u64,
}

#[derive(Deserialize)]
struct CoreJson {
    id: String,
}

#[derive(Deserialize)]
struct ListJson {
    terminals: Vec<TerminalJson>,
}

#[derive(Deserialize)]
struct TerminalJson {
    address: String,
    state: String,
    #[serde(default)]
    created_ms: Option<u64>,
}

#[derive(Deserialize)]
struct ErrorJson {
    error: ErrorBody,
}

#[derive(Deserialize)]
struct ErrorBody {
    message: String,
}

impl SshHosts {
    /// Runs `action` with the host's Herdr command. Every action can start a
    /// stopped core: only a person's click calls this.
    ///
    /// # Errors
    /// [`HerdrError::NotInstalled`], [`HerdrError::NeedsUpdate`] for a core
    /// outside the supported range, [`HerdrError::Refused`] with what `hc`
    /// said, and [`HerdrError::CheckFailed`] when the host could not be asked
    /// or the answer cannot be read.
    pub(crate) async fn run_herdr(
        &self,
        host: &HostId,
        connection: &Arc<dyn SshConnection>,
        action: HerdrAction,
    ) -> Result<HerdrReply, HerdrError> {
        let command = herdr_command(action).map_err(|e| exec_failure(&e))?;
        let channels = self.exec_channels(host, connection);
        let output = tokio::time::timeout(
            ACTION_TIMEOUT,
            run_command(
                &channels,
                OpenClass::Regular,
                connection,
                &command,
                MAX_OUTPUT,
                ACTION_TIMEOUT,
            ),
        )
        .await
        .unwrap_or(Err(ExecError::TimedOut))
        .map_err(|e| exec_failure(&e))?;
        parse(action, &output)
    }
}

/// What an action answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HerdrReply {
    Status(HerdrStatus),
    Rescan(HerdrRescan),
}

/// The exec command of `action`.
pub(crate) fn herdr_command(action: HerdrAction) -> Result<String, ExecError> {
    let mut request = ExecRequest::new(
        ["sh", "-c", SCRIPT, "sh", action.word()]
            .map(str::to_owned)
            .to_vec(),
    );
    request.env = vec![("LC_ALL".into(), "C".into())];
    request.env_remove = ENV_REMOVE.map(str::to_owned).to_vec();
    remote_command(&request)
}

/// The PTY command that attaches terminal `id`. The id is `t` and digits,
/// checked here again, so it needs no quoting; the user's locale stays, for
/// the screen the client draws.
pub(crate) fn herdr_attach_command(id: &RuntimeId) -> Result<String, HerdrError> {
    if !terminal_id(id.as_str()) {
        return Err(HerdrError::CheckFailed(
            "The session id is not a Herdr terminal address.".into(),
        ));
    }
    let mut request = ExecRequest::new(
        ["sh", "-c", ATTACH_SCRIPT, "sh", id.as_str()]
            .map(str::to_owned)
            .to_vec(),
    );
    request.env_remove = ENV_REMOVE.map(str::to_owned).to_vec();
    remote_command(&request).map_err(|e| exec_failure(&e))
}

/// Reads the framed output of [`SCRIPT`]. O(output).
pub(crate) fn parse(action: HerdrAction, output: &ExecOutput) -> Result<HerdrReply, HerdrError> {
    if output.truncated || output.code != Some(0) {
        return Err(unreadable());
    }
    let mut rest = output.stdout.as_slice();
    let first = take_line(&mut rest).ok_or_else(unreadable)?;
    if first == b"#absent" && rest.is_empty() {
        return Err(HerdrError::NotInstalled);
    }
    if first != b"#client herdr-core" && first != b"#client hc" {
        return Err(unreadable());
    }
    let status = block(&mut rest)?;
    let status: StatusJson = serde_json::from_slice(status).map_err(|_| unreadable())?;
    let status = read_status(&status)?;
    match action {
        HerdrAction::Status | HerdrAction::Start => {
            if !rest.is_empty() {
                return Err(unreadable());
            }
            Ok(HerdrReply::Status(status))
        }
        HerdrAction::Rescan => {
            let listing = block(&mut rest)?;
            if !rest.is_empty() {
                return Err(unreadable());
            }
            let listing: ListJson = serde_json::from_slice(listing).map_err(|_| unreadable())?;
            Ok(HerdrReply::Rescan(HerdrRescan {
                status,
                terminals: read_terminals(listing)?,
            }))
        }
    }
}

fn read_status(status: &StatusJson) -> Result<HerdrStatus, HerdrError> {
    let version = shown_text(&status.version, 32).trim().to_owned();
    if !super::herdr_scan::supported_version(&status.version) {
        return Err(HerdrError::NeedsUpdate(if version.is_empty() {
            "unknown".into()
        } else {
            version
        }));
    }
    let instance = RuntimeInstance::herdr(&status.core.id).map_err(|_| {
        HerdrError::CheckFailed("The Herdr core identity could not be verified.".into())
    })?;
    Ok(HerdrStatus {
        instance,
        version,
        uptime_ms: status.uptime_ms,
    })
}

fn read_terminals(listing: ListJson) -> Result<Vec<HerdrTerminal>, HerdrError> {
    if listing.terminals.len() > MAX_TERMINALS {
        return Err(unreadable());
    }
    let mut seen = std::collections::HashSet::new();
    let mut terminals = Vec::new();
    for terminal in listing.terminals {
        // A core can relay other machines' terminals: they are not this core's.
        if terminal.address.contains('/') {
            continue;
        }
        if !terminal_id(&terminal.address) {
            return Err(unreadable());
        }
        let id = RuntimeId::parse(&terminal.address).map_err(|_| unreadable())?;
        if !seen.insert(id.clone()) {
            return Err(unreadable());
        }
        terminals.push(HerdrTerminal {
            id,
            live: terminal.state == "live",
            created_ms: terminal.created_ms,
        });
    }
    Ok(terminals)
}

/// One `#out <status> <bytes>` block. A command that failed gives what it
/// said, as [`HerdrError::Refused`].
fn block<'a>(rest: &mut &'a [u8]) -> Result<&'a [u8], HerdrError> {
    let header = take_line(rest).ok_or_else(unreadable)?;
    let header = std::str::from_utf8(header).map_err(|_| unreadable())?;
    let mut words = header.split(' ');
    let (Some("#out"), Some(status), Some(len), None) =
        (words.next(), words.next(), words.next(), words.next())
    else {
        return Err(unreadable());
    };
    let status: u8 = number(status).ok_or_else(unreadable)?;
    let len: usize = number(len).ok_or_else(unreadable)?;
    if rest.len() < len + 1 || rest[len] != b'\n' {
        return Err(unreadable());
    }
    let (body, after) = rest.split_at(len);
    *rest = &after[1..];
    if status != 0 {
        return Err(HerdrError::Refused(message(body)));
    }
    Ok(body)
}

/// What `hc` said when it failed: the JSON error's message, or its first
/// line, shown safely.
pub(crate) fn message(body: &[u8]) -> String {
    let text = serde_json::from_slice::<ErrorJson>(body).map_or_else(
        |_| {
            let text = String::from_utf8_lossy(body);
            text.lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .map(|line| line.strip_prefix("error: ").unwrap_or(line).to_owned())
                .unwrap_or_default()
        },
        |e| e.error.message,
    );
    let shown = shown_text(&text, MAX_MESSAGE).trim().to_owned();
    if shown.is_empty() {
        "the Herdr command failed with no message".into()
    } else {
        shown
    }
}

fn take_line<'a>(rest: &mut &'a [u8]) -> Option<&'a [u8]> {
    let at = rest.iter().position(|&b| b == b'\n')?;
    let line = &rest[..at];
    *rest = &rest[at + 1..];
    Some(line)
}

/// A decimal with no sign and no leading zero.
fn number<T: std::str::FromStr>(text: &str) -> Option<T> {
    let plain = !text.is_empty()
        && text.bytes().all(|b| b.is_ascii_digit())
        && (text == "0" || !text.starts_with('0'));
    if plain { text.parse().ok() } else { None }
}

pub(crate) fn terminal_id(address: &str) -> bool {
    address.strip_prefix('t').is_some_and(|id| {
        !id.is_empty()
            && !id.starts_with('0')
            && id.bytes().all(|byte| byte.is_ascii_digit())
            && id.parse::<u64>().is_ok()
    })
}

fn unreadable() -> HerdrError {
    HerdrError::CheckFailed("The reply of the Herdr command could not be read.".into())
}

fn exec_failure(error: &ExecError) -> HerdrError {
    HerdrError::CheckFailed(match error {
        ExecError::Unreachable(_) => "The host could not be reached.".to_owned(),
        ExecError::TimedOut => "The host did not answer within 15 s.".to_owned(),
        ExecError::Spawn(_) => "The command could not start on the host.".to_owned(),
        ExecError::ScopeChanged(_) => "The host changed during the check.".to_owned(),
        ExecError::Cancelled => "The check was cancelled.".to_owned(),
        ExecError::Unresolved(_) => "The check did not receive a final result.".to_owned(),
    })
}

#[cfg(test)]
mod tests;
