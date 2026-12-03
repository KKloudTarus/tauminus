// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The one boundary between what a probed program or host printed and what the inventory
//! stores and shows. A reason comes only from the closed [`Reason`] set, each with a fixed
//! message. The only free text that survives is a version token and a shell path after a
//! strict shape filter, and short labels (a tool name, a user name, an architecture)
//! after a label filter. [`merge_probe`] is the single place that decides what happens to
//! a previously verified fact when a check is conclusive or not.

use tauminus_domain::preflight::{CheckStatus, Discovery, ProbeResult, SignIn};

/// Every reason the inventory can state, as a code with a fixed message. Nothing a host or
/// a program wrote can become part of one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    Timeout,
    Overflow,
    ToolOverflow,
    ToolTimeout,
    NotRunnable,
    NotStarted,
    PolicyRefused,
    AccountFailed,
    AccountOverflow,
    AccountMissing,
    VersionFailed,
    ProbeExited,
    Unreachable,
    ConnectFailed,
    NotConnected,
    LeaseTimeout,
    NotUtf8,
    BadRecord,
    BadState,
    FactsMissing,
    NotInstalled,
    Unsupported,
    WindowsSsh,
}

impl Reason {
    /// Every code, for the tests that check the closed set.
    #[cfg(test)]
    pub(super) const ALL: [Self; 23] = [
        Self::Timeout,
        Self::Overflow,
        Self::ToolOverflow,
        Self::ToolTimeout,
        Self::NotRunnable,
        Self::NotStarted,
        Self::PolicyRefused,
        Self::AccountFailed,
        Self::AccountOverflow,
        Self::AccountMissing,
        Self::VersionFailed,
        Self::ProbeExited,
        Self::Unreachable,
        Self::ConnectFailed,
        Self::NotConnected,
        Self::LeaseTimeout,
        Self::NotUtf8,
        Self::BadRecord,
        Self::BadState,
        Self::FactsMissing,
        Self::NotInstalled,
        Self::Unsupported,
        Self::WindowsSsh,
    ];

    pub const fn message(self) -> &'static str {
        match self {
            Self::Timeout => "probe exceeded 15 s",
            Self::Overflow => "probe output exceeded 1 MiB",
            Self::ToolOverflow => "tool output exceeded the capture limit",
            Self::ToolTimeout => "tool did not answer within the 10 s deadline",
            Self::NotRunnable => "tool cannot be run: unsupported file type or path",
            Self::NotStarted => "tool could not be started",
            Self::PolicyRefused => {
                "the PowerShell execution policy did not allow running this script shim"
            }
            Self::AccountFailed => "the account lookup failed",
            Self::AccountOverflow => "account lookup output exceeded the capture limit",
            Self::AccountMissing => "no account entry: the login shell is unverified",
            Self::VersionFailed => "a version check did not complete",
            Self::ProbeExited => "the probe exited with an error",
            Self::Unreachable => "the host could not be reached",
            Self::ConnectFailed => "the connection could not be opened",
            Self::NotConnected => "not connected",
            Self::LeaseTimeout => "preflight lease acquisition exceeded 15 s",
            Self::NotUtf8 => "probe output is not UTF-8",
            Self::BadRecord => "invalid probe record",
            Self::BadState => "invalid sign-in or login state",
            Self::FactsMissing => "required host facts were not reported",
            Self::NotInstalled => "not installed",
            Self::Unsupported => "not supported on this host",
            Self::WindowsSsh => "SSH execution on a Windows login shell is not supported",
        }
    }
}

/// The result of reading one probe group's output.
#[derive(Debug)]
pub(super) struct Parsed {
    pub(super) status: CheckStatus,
    /// A fixed note on a conclusive result, such as an unverified login shell.
    pub(super) note: Option<Reason>,
    pub(super) data: Vec<Discovery>,
}

/// Characters that reorder or hide text: bidirectional controls and zero-width marks.
fn hides_text(c: char) -> bool {
    matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}' | '\u{061c}')
}

/// The first version-shaped token of a tool's output: digits and dots, then letters,
/// hyphens and plus signs, 64 characters at most. A leading `v` is dropped. Anything else
/// the tool printed is discarded.
pub(super) fn version(text: &str) -> Option<String> {
    for word in text.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))) {
        let word = word.strip_prefix('v').unwrap_or(word);
        if word.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            return Some(word.chars().take(64).collect());
        }
    }
    None
}

/// A short label: letters, digits, dot, underscore and hyphen, 64 characters at most.
pub(super) fn label(text: &str) -> Option<String> {
    let ok = !text.is_empty()
        && text.chars().count() <= 64
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    ok.then(|| text.to_owned())
}

/// A program path: absolute POSIX or drive-letter Windows, 512 characters at most, and no
/// control, bidirectional or zero-width character.
pub(super) fn tool_path(text: &str) -> Option<String> {
    let rooted = text.starts_with('/')
        || (text.len() > 2
            && text.as_bytes()[0].is_ascii_alphabetic()
            && text[1..].starts_with(":\\"));
    let ok = rooted
        && text.chars().count() <= 512
        && !text.chars().any(|c| c.is_control() || hides_text(c));
    ok.then(|| text.to_owned())
}

/// Digits separated by single spaces, as `id -G` prints them.
pub(super) fn numbers(text: &str) -> Option<String> {
    let ok = !text.is_empty()
        && text.len() <= 256
        && text
            .split(' ')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
    ok.then(|| text.to_owned())
}

/// The inventory's rule for an observation that did not conclude: it never drops or
/// replaces a previously verified fact. Only a conclusive observation can.
///
/// | outcome of the check | what happens to the previous facts of the group |
/// |---|---|
/// | found, conclusive | replaced by the new facts; a version or a sign-in state the check could not read keeps the old value; an unverified login shell keeps the old login shell, even one no longer listed |
/// | not found, confirmed by a clean check | dropped |
/// | unsupported | kept with the old observation time |
/// | missing, failed, overflow, timeout | kept with the old observation time; the group reads Failed with a fixed reason |
pub(super) fn merge_probe(
    group: &str,
    previous: Option<&ProbeResult>,
    outcome: Result<Parsed, Reason>,
    checked_ms: i64,
) -> ProbeResult {
    let kept = || previous.map(|p| p.data.clone()).unwrap_or_default();
    let observed = previous.and_then(|p| p.observed_ms);
    let (status, reason, data, observed_ms) = match outcome {
        Err(reason) => (CheckStatus::Failed, Some(reason), kept(), observed),
        Ok(Parsed {
            status: CheckStatus::Unsupported,
            ..
        }) => (
            CheckStatus::Unsupported,
            Some(Reason::Unsupported),
            kept(),
            observed,
        ),
        Ok(Parsed {
            status: CheckStatus::NotFound,
            ..
        }) => (
            CheckStatus::NotFound,
            Some(Reason::NotInstalled),
            Vec::new(),
            Some(checked_ms),
        ),
        Ok(Parsed { status, note, data }) => (
            status,
            note,
            carry_over(group, previous, data, note),
            Some(checked_ms),
        ),
    };
    ProbeResult {
        group: group.to_owned(),
        status,
        reason: reason.map(|r| r.message().to_owned()),
        checked_ms,
        observed_ms,
        data,
    }
}

/// Facts a conclusive check could not read keep their verified value.
fn carry_over(
    group: &str,
    previous: Option<&ProbeResult>,
    mut data: Vec<Discovery>,
    note: Option<Reason>,
) -> Vec<Discovery> {
    let Some(previous) = previous else {
        return data;
    };
    for fact in &mut data {
        let Some(old) = previous.data.iter().find(|old| old.path == fact.path) else {
            continue;
        };
        if fact.version.is_none() {
            fact.version.clone_from(&old.version);
        }
        if fact.signed_in == SignIn::Unknown {
            fact.signed_in = old.signed_in;
        }
        if note == Some(Reason::AccountMissing) {
            fact.login = old.login;
        }
    }
    if group == "shells" && note == Some(Reason::AccountMissing) {
        // The verified login shell stays in the inventory even when this check did not
        // list it, so the next terminal starts the same shell as before.
        for old in previous.data.iter().filter(|old| old.login) {
            if !data.iter().any(|fact| fact.path == old.path) {
                data.push(old.clone());
            }
        }
        for fact in &mut data {
            if note == Some(Reason::AccountMissing)
                && !previous.data.iter().any(|old| old.path == fact.path)
            {
                fact.login = false;
            }
        }
    }
    data
}
