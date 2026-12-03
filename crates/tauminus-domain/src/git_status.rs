// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What Git says about a project's changes (spec 12, ADR 0036): the entries
//! of `git status --porcelain=v2 -z --branch` and the unified diff of one
//! file, parsed without I/O.
//!
//! Paths stay as Git wrote them, relative to the repository root. With `-z`
//! Git neither quotes nor escapes them, so a path with spaces, quotes or a
//! newline arrives as written and goes back to Git after `--` unchanged.
//! Git state is kept apart from session and agent state: nothing here says
//! whether an agent is working.

use thiserror::Error;

#[cfg(test)]
mod tests;

/// Most entries kept from one status. More are dropped and reported.
pub const MAX_STATUS_ENTRIES: usize = 20_000;
/// Most bytes of status output read.
pub const MAX_STATUS_BYTES: usize = 8 * 1024 * 1024;
/// Most bytes of one file's diff shown. A larger diff shows its stats only.
pub const MAX_DIFF_BYTES: usize = 2 * 1024 * 1024;

/// How a file differs on one side: staged (index against HEAD) or unstaged
/// (working tree against index).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeState {
    /// Changed content, or a changed type (`T`), such as a file that became
    /// a symlink.
    Modified,
    Added,
    Deleted,
    /// Moved or copied from [`GitEntry::source`].
    Renamed,
    /// Not tracked and not ignored.
    Untracked,
    /// Unmerged after a merge, rebase or cherry-pick that stopped.
    Conflicted,
}

/// One change of one path on one side. A path with staged and unstaged
/// changes has two entries; a conflicted path has one, unstaged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitEntry {
    /// Relative to the repository root, `/` separated, as Git wrote it.
    pub path: String,
    pub state: ChangeState,
    pub staged: bool,
    /// The path a rename or copy came from.
    pub source: Option<String>,
}

/// The branch header of a status.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitBranch {
    /// `None` on a detached HEAD.
    pub head: Option<String>,
    /// The commit of HEAD; `None` before the first commit.
    pub oid: Option<String>,
    pub upstream: Option<String>,
    /// Commits ahead of and behind the upstream, when it has one.
    pub ahead: u32,
    pub behind: u32,
}

/// A parsed status.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitStatus {
    pub branch: GitBranch,
    pub entries: Vec<GitEntry>,
    /// Entries past [`MAX_STATUS_ENTRIES`] were dropped.
    pub truncated: bool,
    /// Paths that are not UTF-8, left out because the view could not name
    /// them and a command could not send them back.
    pub skipped: usize,
}

impl GitStatus {
    /// Whether anything is staged, so a commit has something to record.
    pub fn has_staged(&self) -> bool {
        self.entries.iter().any(|e| e.staged)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum GitStatusError {
    #[error("git status printed more than {MAX_STATUS_BYTES} bytes")]
    TooLarge,
    #[error("git status printed a record this version cannot read: {0}")]
    Malformed(&'static str),
}

/// Parses `git status --porcelain=v2 -z --branch` output. O(output).
pub fn parse_status(output: &[u8]) -> Result<GitStatus, GitStatusError> {
    if output.len() > MAX_STATUS_BYTES {
        return Err(GitStatusError::TooLarge);
    }
    let mut status = GitStatus::default();
    // With -z every record ends in NUL; the last one may lack it when the
    // output was cut, which the caller reports as truncated output.
    let mut records = output.split(|b| *b == 0).filter(|r| !r.is_empty());
    while let Some(record) = records.next() {
        match record.first() {
            Some(b'#') => branch_header(&mut status.branch, record)?,
            Some(b'1') => {
                let (xy, path) = fields(record, 9, "ordinary change")?;
                push_pair(&mut status, xy, path, None);
            }
            Some(b'2') => {
                let (xy, path) = fields(record, 10, "rename")?;
                let source = records
                    .next()
                    .ok_or(GitStatusError::Malformed("rename without its source"))?;
                push_pair(&mut status, xy, path, Some(source));
            }
            Some(b'u') => {
                let (_, path) = fields(record, 11, "unmerged path")?;
                push(&mut status, path, ChangeState::Conflicted, false, None);
            }
            Some(b'?') => {
                let path = record
                    .strip_prefix(b"? ")
                    .ok_or(GitStatusError::Malformed("untracked path"))?;
                push(&mut status, path, ChangeState::Untracked, false, None);
            }
            // Ignored files are not asked for; skip them if a config asks.
            Some(b'!') => {}
            _ => return Err(GitStatusError::Malformed("unknown record")),
        }
    }
    Ok(status)
}

/// Reads `# branch.<key> <value>`. Unknown keys are skipped so a newer Git
/// still parses.
fn branch_header(branch: &mut GitBranch, record: &[u8]) -> Result<(), GitStatusError> {
    let text = std::str::from_utf8(record)
        .map_err(|_| GitStatusError::Malformed("branch header is not UTF-8"))?;
    let Some(rest) = text.strip_prefix("# branch.") else {
        return Ok(());
    };
    let (key, value) = rest.split_once(' ').unwrap_or((rest, ""));
    match key {
        "oid" => branch.oid = (value != "(initial)").then(|| value.to_owned()),
        "head" => branch.head = (value != "(detached)").then(|| value.to_owned()),
        "upstream" => branch.upstream = Some(value.to_owned()),
        "ab" => {
            let mut counts = value.split(' ');
            let ahead = counts.next().and_then(|a| a.strip_prefix('+'));
            let behind = counts.next().and_then(|b| b.strip_prefix('-'));
            let (Some(ahead), Some(behind)) = (ahead, behind) else {
                return Err(GitStatusError::Malformed("branch.ab"));
            };
            branch.ahead = ahead
                .parse()
                .map_err(|_| GitStatusError::Malformed("branch.ab"))?;
            branch.behind = behind
                .parse()
                .map_err(|_| GitStatusError::Malformed("branch.ab"))?;
        }
        _ => {}
    }
    Ok(())
}

/// Splits a record of `count` space-separated fields, the last being the
/// path (which may hold spaces), and returns the `XY` field and the path.
fn fields<'a>(
    record: &'a [u8],
    count: usize,
    what: &'static str,
) -> Result<([u8; 2], &'a [u8]), GitStatusError> {
    let parts: Vec<&[u8]> = record.splitn(count, |b| *b == b' ').collect();
    if parts.len() != count {
        return Err(GitStatusError::Malformed(what));
    }
    let (&[x, y], path) = (parts[1], parts[count - 1]) else {
        return Err(GitStatusError::Malformed(what));
    };
    if path.is_empty() {
        return Err(GitStatusError::Malformed(what));
    }
    Ok(([x, y], path))
}

/// One entry for the staged side (`X`) and one for the unstaged side (`Y`),
/// each only when that side changed (`.` is unchanged).
fn push_pair(status: &mut GitStatus, [x, y]: [u8; 2], path: &[u8], source: Option<&[u8]>) {
    if let Some(state) = side_state(x) {
        push(
            status,
            path,
            state,
            true,
            source.filter(|_| state == ChangeState::Renamed),
        );
    }
    if let Some(state) = side_state(y) {
        push(status, path, state, false, None);
    }
}

fn side_state(code: u8) -> Option<ChangeState> {
    match code {
        b'M' | b'T' => Some(ChangeState::Modified),
        b'A' => Some(ChangeState::Added),
        b'D' => Some(ChangeState::Deleted),
        b'R' | b'C' => Some(ChangeState::Renamed),
        b'U' => Some(ChangeState::Conflicted),
        _ => None,
    }
}

fn push(
    status: &mut GitStatus,
    path: &[u8],
    state: ChangeState,
    staged: bool,
    source: Option<&[u8]>,
) {
    let (Ok(path), Ok(source)) = (
        std::str::from_utf8(path),
        source.map(std::str::from_utf8).transpose(),
    ) else {
        status.skipped += 1;
        return;
    };
    if status.entries.len() >= MAX_STATUS_ENTRIES {
        status.truncated = true;
        return;
    }
    status.entries.push(GitEntry {
        path: path.to_owned(),
        state,
        staged,
        source: source.map(str::to_owned),
    });
}

/// What a line of a hunk is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    Context,
    Added,
    Removed,
}

/// One line of a hunk, with its numbers in the old and the new file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: LineKind,
    /// `None` for an added line.
    pub old: Option<u32>,
    /// `None` for a removed line.
    pub new: Option<u32>,
    /// Without the prefix and the line end. Bytes that are not UTF-8 show as
    /// U+FFFD: the diff is for reading, never written back.
    pub text: String,
    /// The line has no newline at the end of its file.
    pub no_newline: bool,
}

/// One `@@` hunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hunk {
    pub old_start: u32,
    pub old_count: u32,
    pub new_start: u32,
    pub new_count: u32,
    /// The text after the second `@@`, such as a function name.
    pub section: String,
    pub lines: Vec<DiffLine>,
}

/// The diff of one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileDiff {
    Text {
        hunks: Vec<Hunk>,
        added: u32,
        removed: u32,
    },
    /// Git found the file binary. No bytes are sent.
    Binary,
    /// The diff is larger than [`MAX_DIFF_BYTES`]; only its stats show.
    /// A count is `None` when Git did not give it.
    TooLarge {
        added: Option<u32>,
        removed: Option<u32>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DiffError {
    #[error("the diff has a malformed hunk header")]
    BadHunk,
    #[error("the diff has a line outside a hunk")]
    Stray,
}

/// Parses `git diff` output for one file. The `diff --git` header lines
/// before the first hunk are skipped. A diff longer than [`MAX_DIFF_BYTES`]
/// is [`FileDiff::TooLarge`] without counts; the caller fills them from
/// `--numstat`. O(output).
pub fn parse_diff(output: &[u8]) -> Result<FileDiff, DiffError> {
    if output.len() > MAX_DIFF_BYTES {
        return Ok(FileDiff::TooLarge {
            added: None,
            removed: None,
        });
    }
    let mut hunks: Vec<Hunk> = Vec::new();
    let (mut added, mut removed) = (0_u32, 0_u32);
    let (mut old, mut new) = (0_u32, 0_u32);
    for raw in output.split_inclusive(|b| *b == b'\n') {
        let line = raw.strip_suffix(b"\n").unwrap_or(raw);
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.starts_with(b"@@ ") {
            let hunk = hunk_header(line).ok_or(DiffError::BadHunk)?;
            old = hunk.old_start;
            new = hunk.new_start;
            hunks.push(hunk);
            continue;
        }
        let Some(hunk) = hunks.last_mut() else {
            if line.starts_with(b"Binary files ") || line == b"GIT binary patch" {
                return Ok(FileDiff::Binary);
            }
            // diff --git, index, mode, rename, ---, +++ lines.
            continue;
        };
        let (kind, text) = match line.split_first() {
            Some((b' ', text)) => (LineKind::Context, text),
            Some((b'+', text)) => (LineKind::Added, text),
            Some((b'-', text)) => (LineKind::Removed, text),
            Some((b'\\', _)) => {
                if let Some(last) = hunk.lines.last_mut() {
                    last.no_newline = true;
                }
                continue;
            }
            // An empty context line, as some tools write it.
            None => (LineKind::Context, &[][..]),
            // The header of a second file: one file is asked for, so stop.
            Some(_) if line.starts_with(b"diff ") => break,
            Some(_) => return Err(DiffError::Stray),
        };
        let (old_no, new_no) = match kind {
            LineKind::Context => (Some(old), Some(new)),
            LineKind::Added => (None, Some(new)),
            LineKind::Removed => (Some(old), None),
        };
        if old_no.is_some() {
            old = old.saturating_add(1);
        }
        if new_no.is_some() {
            new = new.saturating_add(1);
        }
        match kind {
            LineKind::Added => added = added.saturating_add(1),
            LineKind::Removed => removed = removed.saturating_add(1),
            LineKind::Context => {}
        }
        hunk.lines.push(DiffLine {
            kind,
            old: old_no,
            new: new_no,
            text: String::from_utf8_lossy(text).into_owned(),
            no_newline: false,
        });
    }
    Ok(FileDiff::Text {
        hunks,
        added,
        removed,
    })
}

/// `@@ -a[,b] +c[,d] @@[ section]`. A missing count is 1.
fn hunk_header(line: &[u8]) -> Option<Hunk> {
    let text = std::str::from_utf8(line).ok()?;
    let rest = text.strip_prefix("@@ -")?;
    let (ranges, section) = rest.split_once(" @@")?;
    let (old, new) = ranges.split_once(" +")?;
    let range = |r: &str| -> Option<(u32, u32)> {
        match r.split_once(',') {
            Some((start, count)) => Some((start.parse().ok()?, count.parse().ok()?)),
            None => Some((r.parse().ok()?, 1)),
        }
    };
    let (old_start, old_count) = range(old)?;
    let (new_start, new_count) = range(new)?;
    Some(Hunk {
        old_start,
        old_count,
        new_start,
        new_count,
        section: section.strip_prefix(' ').unwrap_or(section).to_owned(),
        lines: Vec::new(),
    })
}

/// Reads one `git diff --numstat -z` record: `added\tremoved\tpath`.
/// `None` counts for a binary file, which Git writes as `-`.
pub fn parse_numstat(output: &[u8]) -> Option<(Option<u32>, Option<u32>)> {
    let record = output.split(|b| *b == 0).next()?;
    let text = std::str::from_utf8(record).ok()?;
    let mut parts = text.splitn(3, '\t');
    let count = |c: &str| {
        if c == "-" {
            Ok(None)
        } else {
            c.parse().map(Some)
        }
    };
    let added = count(parts.next()?).ok()?;
    let removed = count(parts.next()?).ok()?;
    Some((added, removed))
}
