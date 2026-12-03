// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The one boundary between what a probed program or host printed and what the inventory
//! stores and shows. A reason comes only from the closed [`Reason`] set, each with a fixed
//! message. The only free text that survives is a version token and a shell path after a
//! strict shape filter, and short labels (a tool name, a user name, an architecture)
//! after a label filter. [`merge_probe`] is the single place that decides what happens to
//! a previously verified fact when a check is conclusive or not.

use tauminus_domain::preflight::{CheckStatus, Discovery, ProbeResult};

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
    NoShellsUnverified,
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
    pub(super) const ALL: [Self; 24] = [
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
        Self::NoShellsUnverified,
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
            Self::NoShellsUnverified => {
                "no shell was found and the login shell could not be verified"
            }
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
    /// What the probe found when it tested the cached login shell: `Some(true)` still
    /// executable, `Some(false)` proven gone, `None` not tested.
    pub(super) cached: Option<bool>,
}

/// Characters that reorder or hide text: bidirectional controls and zero-width marks.
fn hides_text(c: char) -> bool {
    matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}' | '\u{061c}')
}

/// A version token: it starts with a digit, holds only letters, digits, dot, hyphen, plus,
/// slash and underscore, and is 64 characters at most. `93u+m/1.0.8` is one token.
fn token_shape(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= 64
        && token.as_bytes()[0].is_ascii_digit()
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+' | b'/' | b'_'))
}

/// The token at the start of `text`, when it has the token shape and ends the text, a space
/// or an opening parenthesis. Anything else after it is ignored.
fn leading_token(text: &str) -> Option<&str> {
    let end = text.find([' ', '(']).unwrap_or(text.len());
    let token = &text[..end];
    token_shape(token).then_some(token)
}

/// A version printed alone on its line: dotted, so a bare number is never one.
fn bare_token(line: &str) -> Option<&str> {
    leading_token(line).filter(|t| t.len() == line.len() && t.contains('.'))
}

/// The first word of `line` after `lead` that has the token shape.
fn word_after<'a>(line: &'a str, lead: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(lead)?;
    rest.split(' ').find(|word| token_shape(word))
}

/// The version a recognized banner line carries, for the tool that printed it. Each tool has
/// its own patterns; a line that matches none is not a banner and is never read.
fn banner_version<'a>(tool: &str, line: &'a str, alone: bool) -> Option<&'a str> {
    let after = |lead: &str| line.strip_prefix(lead).and_then(leading_token);
    let bash = || after("GNU bash, version ");
    let zsh = || after("zsh ");
    let fish = || after("fish, version ");
    let tcsh = || after("tcsh ");
    let pwsh = || after("PowerShell ");
    let xonsh = || after("xonsh/");
    let yash = || after("Yet another shell, version ");
    let ksh = || {
        // ksh93 prints `  version         sh (AT&T Research) 93u+m/1.0.8` or
        // `Version AJM 93u+ 2012-08-01`; mksh prints `@(#)MIRBSD KSH R59 2020/10/31`.
        let trimmed = line.trim_start();
        word_after(trimmed, "version")
            .or_else(|| word_after(trimmed, "Version"))
            .or_else(|| {
                let rest = line
                    .strip_prefix("@(#)MIRBSD KSH ")
                    .or_else(|| line.strip_prefix("@(#)LEGACY KSH "))?;
                let word = rest.split(' ').next()?;
                let digits = word.strip_prefix('R')?;
                (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then_some(word)
            })
    };
    match tool.strip_suffix(".exe").unwrap_or(tool) {
        "bash" | "rbash" => bash(),
        "zsh" => zsh(),
        "fish" => fish(),
        "tcsh" | "csh" => tcsh(),
        "pwsh" => pwsh(),
        "xonsh" => xonsh(),
        "yash" => yash(),
        "ksh" | "mksh" | "pdksh" | "oksh" => ksh(),
        // These print the bare version and nothing else, so it counts only as the one line.
        "nu" | "elvish" | "powershell" => bare_token(line).filter(|_| alone),
        "sh" => bash().or_else(zsh).or_else(tcsh).or_else(ksh).or_else(yash),
        "cmd" => line
            .strip_prefix("Microsoft Windows [Version ")
            .and_then(|rest| rest.strip_suffix(']'))
            .filter(|token| token_shape(token)),
        "claude" => line
            .strip_suffix(" (Claude Code)")
            .filter(|token| token_shape(token)),
        "codex" => after("codex-cli ").or_else(|| after("codex ")),
        "opencode" | "gemini" => {
            after(&format!("{tool} ")).or_else(|| bare_token(line).filter(|_| alone))
        }
        "herdr-core" => after("herdr-core ").or_else(|| bare_token(line).filter(|_| alone)),
        "tmux" => after("tmux "),
        _ => None,
    }
}

/// The version of a tool from its output (lines joined by U+001E or newlines): the version of
/// the first line that is the tool's banner. A line that is not a banner is discarded, so
/// text a program prints around its banner never reaches the inventory. No banner, no version.
pub(super) fn version(tool: &str, output: &str) -> Option<String> {
    let lines: Vec<_> = output
        .split(['\u{1e}', '\n'])
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let alone = lines.len() == 1;
    lines
        .into_iter()
        .find_map(|line| banner_version(tool, line, alone))
        .map(str::to_owned)
}

/// A kernel release printed by a fixed script: the whole value must have the token shape.
pub(super) fn release(text: &str) -> Option<String> {
    let text = text.trim();
    token_shape(text).then(|| text.to_owned())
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

/// Facts a group may hold; the shells group lists every candidate, and the app never writes
/// more than its own decoder reads.
pub const MAX_RECORDS: usize = 64;

/// What the inventory shows for a fact, by what the current check read of it.
///
/// | what the current check read | what is shown |
/// |---|---|
/// | a value (found) | the value, observed now |
/// | nothing by its answer (no banner, no sign-in check, a shell with no version command) | unknown, observed now: an old value is never put back |
/// | nothing because the check was inconclusive (failed, overflow, timeout, unsupported) | the old facts with their own old observation times; the group reads Failed |
/// | the login shell, with an unverified account lookup | the old login flag; an old login shell the scan no longer lists stays only when the probe found it executable or could not test it |
/// | confirmed absent by a clean check | dropped |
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
        Ok(Parsed {
            status,
            note,
            data,
            cached,
        }) => (
            status,
            note,
            keep_login(group, previous, stamp(data, checked_ms), note, cached),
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

/// Every fact the current check read is observed now.
fn stamp(mut data: Vec<Discovery>, checked_ms: i64) -> Vec<Discovery> {
    for fact in &mut data {
        fact.observed_ms = Some(checked_ms);
    }
    data
}

/// The login flag under an unverified account lookup, and the record limit on the result.
fn keep_login(
    group: &str,
    previous: Option<&ProbeResult>,
    mut data: Vec<Discovery>,
    note: Option<Reason>,
    cached: Option<bool>,
) -> Vec<Discovery> {
    if let Some(previous) = previous
        && group == "shells"
        && note == Some(Reason::AccountMissing)
    {
        for fact in &mut data {
            fact.login = previous
                .data
                .iter()
                .any(|old| old.path == fact.path && old.login);
        }
        if cached != Some(false) {
            for old in previous.data.iter().filter(|old| old.login) {
                if !data.iter().any(|fact| fact.path == old.path) {
                    data.push(old.clone());
                }
            }
        }
    }
    cap_records(data)
}

/// At most [`MAX_RECORDS`] facts, in a deterministic order: login shells stay, and the other
/// facts are dropped from the end.
fn cap_records(data: Vec<Discovery>) -> Vec<Discovery> {
    if data.len() <= MAX_RECORDS {
        return data;
    }
    let logins = data.iter().filter(|fact| fact.login).count();
    let mut room = MAX_RECORDS.saturating_sub(logins);
    data.into_iter()
        .filter(|fact| {
            fact.login || {
                let keep = room > 0;
                room = room.saturating_sub(1);
                keep
            }
        })
        .collect()
}
