// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The Git changes of a project (spec 12, ADR 0036): status, the diff of one
//! file against HEAD, and stage, unstage and commit as separate actions.
//!
//! Every call runs `git` through [`HostExec`] on the project's host, as an
//! argv: nothing is ever put into a shell line, and file paths go after `--`
//! with `--literal-pathspecs`, so a name such as `:(glob)*` or `-rf` is a
//! name. Status and diff only read: optional locks are off
//! (`GIT_OPTIONAL_LOCKS=0`), and the repository's settings that run
//! programs (fsmonitor, hooks, external diff, textconv) are off, so viewing
//! changes nothing and runs nothing the repository names (spec 12-R6, 25.6).
//! Stage and unstage keep fsmonitor off. A commit is the user's own action
//! and runs the repository's hooks, as `git commit` in a terminal would.
//!
//! Git state is kept apart from session and agent state: nothing here reads
//! or changes a session.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tauminus_domain::{
    DiffError, FileDiff, GitStatus, GitStatusError, HostPath, HostRef, MAX_DIFF_BYTES,
    MAX_STATUS_BYTES, MAX_STATUS_ENTRIES, OsFamily, Project, ProjectId, parse_diff, parse_numstat,
    parse_status,
};
use thiserror::Error;

use crate::ports::{ExecError, ExecOutput, ExecRequest, FolderProblem, HostExec};
use crate::projects::{GIT_SCRUB, ProjectsError, parse_root};

#[cfg(test)]
mod tests;

/// Bytes of a failed command's stderr shown to the user.
pub const STDERR_CAP: usize = 4 * 1024;
/// Longest commit message accepted.
pub const MAX_MESSAGE: usize = 64 * 1024;
/// Quiet time after the last change before the Changes list refreshes.
pub const REFRESH_DEBOUNCE: Duration = Duration::from_millis(500);
/// Deadline of a read: status, diff, finding the repository.
const READ_TIMEOUT: Duration = Duration::from_secs(15);
/// Deadline of stage, unstage and commit; a commit runs the user's hooks.
const WRITE_TIMEOUT: Duration = Duration::from_secs(120);
/// Output kept from a command whose output is not read.
const SMALL_OUTPUT: usize = 64 * 1024;

#[derive(Debug, Error)]
pub enum GitError {
    #[error(transparent)]
    Project(#[from] ProjectsError),
    #[error("the project folder is not in a Git repository")]
    NotARepository,
    /// Git reports a root that does not hold the project folder: a
    /// symlinked folder, or a `core.worktree` that points elsewhere.
    #[error("Git's repository root {0} does not hold the project folder")]
    RootElsewhere(String),
    #[error("git could not be started on the host: {0}")]
    GitMissing(String),
    #[error("the host could not be reached: {0}")]
    Unreachable(String),
    #[error("git did not finish in time")]
    TimedOut,
    /// Git exited with a failure. `stderr` holds at most [`STDERR_CAP`]
    /// bytes of what it wrote, as text.
    #[error("git failed: {stderr}")]
    Failed { code: Option<i32>, stderr: String },
    #[error("nothing is staged to commit")]
    NothingStaged,
    #[error("a commit needs a message")]
    EmptyMessage,
    #[error("the commit message is longer than {MAX_MESSAGE} bytes")]
    MessageTooLong,
    #[error("the commit message holds a NUL character")]
    BadMessage,
    #[error("no file was given")]
    NoPaths,
    #[error("more than {MAX_STATUS_ENTRIES} files at once")]
    TooManyPaths,
    #[error("not a path inside the repository: {0:?}")]
    BadPath(String),
    #[error(transparent)]
    Status(#[from] GitStatusError),
    #[error(transparent)]
    Diff(#[from] DiffError),
}

/// Looks up a project by id; the desktop passes `Projects::find`.
pub type FindProject = Arc<dyn Fn(&ProjectId) -> Result<Project, ProjectsError> + Send + Sync>;

/// The repository a project folder is in.
#[derive(Debug, Clone)]
struct Repo {
    host: HostRef,
    root: HostPath,
}

/// Whether a command only reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Access {
    Read,
    Write,
    /// A commit: writes, and runs the repository's hooks.
    Commit,
}

/// The Git changes of projects on any host.
pub struct GitChanges {
    exec: Arc<dyn HostExec>,
    find: FindProject,
}

impl std::fmt::Debug for GitChanges {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitChanges").finish_non_exhaustive()
    }
}

impl GitChanges {
    pub fn new(exec: Arc<dyn HostExec>, find: FindProject) -> Self {
        Self { exec, find }
    }

    /// The branch and the changed files of the project's repository,
    /// untracked files listed one by one. O(output), at most
    /// [`MAX_STATUS_BYTES`] read and [`MAX_STATUS_ENTRIES`] kept.
    pub async fn status(&self, id: &ProjectId) -> Result<GitStatus, GitError> {
        let repo = self.repo(id).await?;
        let output = self
            .git(
                &repo,
                Access::Read,
                &[
                    "status",
                    "--porcelain=v2",
                    "-z",
                    "--branch",
                    "--untracked-files=all",
                ],
                MAX_STATUS_BYTES,
                &[0],
            )
            .await?;
        if output.truncated {
            return Err(GitStatusError::TooLarge.into());
        }
        Ok(parse_status(&output.stdout)?)
    }

    /// The diff of one file against HEAD: staged and unstaged changes
    /// together. An untracked file, or any file before the first commit,
    /// shows as new. A diff over [`MAX_DIFF_BYTES`] is
    /// [`FileDiff::TooLarge`] with the counts `--numstat` gives; a binary
    /// file is [`FileDiff::Binary`], with no bytes.
    pub async fn diff(
        &self,
        id: &ProjectId,
        path: &str,
        untracked: bool,
    ) -> Result<FileDiff, GitError> {
        check_path(path)?;
        let repo = self.repo(id).await?;
        let as_new = untracked || !self.has_head(&repo).await?;
        let common = ["--no-color", "--no-ext-diff", "--no-textconv"];
        let (head, codes): (Vec<&str>, &[i32]) = if as_new {
            // --no-index exits 1 when the files differ.
            (vec!["diff", "--no-index"], &[0, 1])
        } else {
            (vec!["diff", "HEAD"], &[0])
        };
        let target: Vec<&str> = if as_new {
            vec!["--", "/dev/null", path]
        } else {
            vec!["--", path]
        };
        let args: Vec<&str> = head.iter().chain(&common).chain(&target).copied().collect();
        let output = self
            .git(&repo, Access::Read, &args, MAX_DIFF_BYTES + 1, codes)
            .await?;
        // --no-index also exits 1 when it cannot read the file, with
        // nothing on stdout: a real difference always prints a header.
        if as_new && output.code == Some(1) && output.stdout.is_empty() {
            return Err(failure(&output));
        }
        if !output.truncated && output.stdout.len() <= MAX_DIFF_BYTES {
            return Ok(parse_diff(&output.stdout)?);
        }
        let args: Vec<&str> = head
            .iter()
            .chain(&["--numstat", "-z"])
            .chain(&common)
            .chain(&target)
            .copied()
            .collect();
        let stats = self
            .git(&repo, Access::Read, &args, SMALL_OUTPUT, codes)
            .await?;
        Ok(match parse_numstat(&stats.stdout) {
            Some((None, None)) => FileDiff::Binary,
            Some((added, removed)) => FileDiff::TooLarge { added, removed },
            None => FileDiff::TooLarge {
                added: None,
                removed: None,
            },
        })
    }

    /// Stages the files as they are in the working tree, deletions
    /// included.
    pub async fn stage(&self, id: &ProjectId, paths: &[String]) -> Result<(), GitError> {
        check_paths(paths)?;
        let repo = self.repo(id).await?;
        let args = with_paths(&["add", "-A"], paths);
        self.git(&repo, Access::Write, &args, SMALL_OUTPUT, &[0])
            .await
            .map(drop)
    }

    /// Takes the files out of the index, keeping the working tree. Works
    /// before the first commit too. A staged rename given by its new path
    /// is undone whole: its old path is reset with it.
    pub async fn unstage(&self, id: &ProjectId, paths: &[String]) -> Result<(), GitError> {
        check_paths(paths)?;
        let repo = self.repo(id).await?;
        let mut all = paths.to_vec();
        for source in self.rename_sources(&repo, paths).await? {
            if !all.contains(&source) {
                all.push(source);
            }
        }
        let args = with_paths(&["reset", "-q"], &all);
        self.git(&repo, Access::Write, &args, SMALL_OUTPUT, &[0])
            .await
            .map(drop)
    }

    /// Records the staged files with `message`. Refused without a message
    /// or without staged files, with the reason.
    pub async fn commit(&self, id: &ProjectId, message: &str) -> Result<(), GitError> {
        if message.trim().is_empty() {
            return Err(GitError::EmptyMessage);
        }
        if message.len() > MAX_MESSAGE {
            return Err(GitError::MessageTooLong);
        }
        if message.contains('\0') {
            return Err(GitError::BadMessage);
        }
        let repo = self.repo(id).await?;
        // Exits 1 when the index differs from HEAD (or, before the first
        // commit, from the empty tree). Reads the index only, so a large
        // working tree does not stop a commit.
        let staged = self
            .git(
                &repo,
                Access::Read,
                &[
                    "diff",
                    "--cached",
                    "--quiet",
                    "--no-ext-diff",
                    "--no-textconv",
                ],
                SMALL_OUTPUT,
                &[0, 1],
            )
            .await?;
        if staged.code == Some(0) {
            return Err(GitError::NothingStaged);
        }
        self.git(
            &repo,
            Access::Commit,
            &["commit", "-q", "-m", message],
            SMALL_OUTPUT,
            &[0],
        )
        .await
        .map(drop)
    }

    /// The repository of the project folder, from `git rev-parse
    /// --show-toplevel` run in the folder. The root must hold the folder.
    async fn repo(&self, id: &ProjectId) -> Result<Repo, GitError> {
        let project = (self.find)(id)?;
        let folder = Repo {
            host: project.host.clone(),
            root: project.path.clone(),
        };
        let output = self
            .git(
                &folder,
                Access::Read,
                &["rev-parse", "--show-toplevel"],
                SMALL_OUTPUT,
                &[0],
            )
            .await
            .map_err(|e| match e {
                // With LC_ALL=C the message is Git's English one.
                GitError::Failed { ref stderr, .. } if stderr.contains("not a git repository") => {
                    GitError::NotARepository
                }
                // The folder is gone or is not a directory.
                GitError::Failed { ref stderr, .. } if stderr.contains("cannot change to") => {
                    GitError::Project(ProjectsError::Folder(FolderProblem::Missing))
                }
                other => other,
            })?;
        let text = String::from_utf8_lossy(&output.stdout);
        let line = text
            .lines()
            .next()
            .unwrap_or_default()
            .trim_end_matches('\r');
        let root = parse_root(project.path.family(), line)
            .ok_or_else(|| GitError::RootElsewhere(line.to_owned()))?;
        if !project.path.within(&root) {
            return Err(GitError::RootElsewhere(root.as_str().to_owned()));
        }
        Ok(Repo {
            host: project.host,
            root,
        })
    }

    /// Whether HEAD names a commit; `false` before the first commit.
    async fn has_head(&self, repo: &Repo) -> Result<bool, GitError> {
        match self
            .git(
                repo,
                Access::Read,
                &["rev-parse", "--verify", "-q", "HEAD^{commit}"],
                SMALL_OUTPUT,
                &[0],
            )
            .await
        {
            Ok(_) => Ok(true),
            Err(GitError::Failed { code: Some(1), .. }) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Runs `git -C <root> <args>` on the repository's host. An exit code
    /// outside `codes` is [`GitError::Failed`] with the start of stderr.
    async fn git(
        &self,
        repo: &Repo,
        access: Access,
        args: &[&str],
        max_output: usize,
        codes: &[i32],
    ) -> Result<ExecOutput, GitError> {
        let request = git_request(repo, access, args, max_output);
        let output = self
            .exec
            .run(&repo.host, request)
            .await
            .map_err(|e| match e {
                ExecError::Spawn(why) => GitError::GitMissing(why),
                ExecError::Unreachable(why) => GitError::Unreachable(why),
                ExecError::TimedOut => GitError::TimedOut,
            })?;
        if output.code.is_some_and(|c| codes.contains(&c)) {
            return Ok(output);
        }
        Err(failure(&output))
    }

    /// The old paths of staged renames whose new path is in `paths`. Reads
    /// the staged changes only; a rename needs a first commit.
    async fn rename_sources(&self, repo: &Repo, paths: &[String]) -> Result<Vec<String>, GitError> {
        if !self.has_head(repo).await? {
            return Ok(Vec::new());
        }
        let output = self
            .git(
                repo,
                Access::Read,
                &[
                    "diff",
                    "--cached",
                    "--name-status",
                    "-z",
                    "-M",
                    "--diff-filter=R",
                    "--no-ext-diff",
                    "--no-textconv",
                ],
                MAX_STATUS_BYTES,
                &[0],
            )
            .await?;
        Ok(parse_renames(&output.stdout)
            .into_iter()
            .filter(|(_, new)| paths.contains(new))
            .map(|(old, _)| old)
            .collect())
    }
}

/// [`GitError::Failed`] from a command's exit code and the start of its
/// stderr.
fn failure(output: &ExecOutput) -> GitError {
    let stderr = &output.stderr[..output.stderr.len().min(STDERR_CAP)];
    GitError::Failed {
        code: output.code,
        stderr: String::from_utf8_lossy(stderr).trim_end().to_owned(),
    }
}

/// `(old, new)` pairs from `diff --name-status -z --diff-filter=R`:
/// `R<score>\0old\0new\0` per rename. A record cut short or not UTF-8 is
/// skipped.
fn parse_renames(bytes: &[u8]) -> Vec<(String, String)> {
    let mut fields = bytes.split(|b| *b == 0);
    let mut renames = Vec::new();
    while let Some(kind) = fields.next() {
        if !kind.starts_with(b"R") {
            continue;
        }
        let (Some(old), Some(new)) = (fields.next(), fields.next()) else {
            break;
        };
        if let (Ok(old), Ok(new)) = (std::str::from_utf8(old), std::str::from_utf8(new)) {
            renames.push((old.to_owned(), new.to_owned()));
        }
    }
    renames
}

/// The command and environment of one git call.
fn git_request(repo: &Repo, access: Access, args: &[&str], max_output: usize) -> ExecRequest {
    let null_device = match repo.root.family() {
        OsFamily::Posix => "/dev/null",
        OsFamily::Windows => "NUL",
    };
    let hooks = format!("core.hooksPath={null_device}");
    let mut command: Vec<&str> = vec!["git", "-c", "core.fsmonitor=false"];
    if access == Access::Read {
        command.extend(["-c", &hooks, "--no-optional-locks"]);
    }
    // The root is absolute, so it can never be read as an option.
    command.extend(["--literal-pathspecs", "-C", repo.root.as_str()]);
    command.extend(args);
    let timeout = if access == Access::Read {
        READ_TIMEOUT
    } else {
        WRITE_TIMEOUT
    };
    let mut request = ExecRequest::new(command.iter().map(|a| (*a).to_owned()).collect())
        .limited(max_output, timeout);
    request.env = vec![
        ("GIT_TERMINAL_PROMPT".to_owned(), "0".to_owned()),
        // Git's own messages, so a failure reads the same on every host.
        ("LC_ALL".to_owned(), "C".to_owned()),
    ];
    if access == Access::Read {
        request
            .env
            .push(("GIT_OPTIONAL_LOCKS".to_owned(), "0".to_owned()));
    }
    request.env_remove = GIT_SCRUB.iter().map(|n| (*n).to_owned()).collect();
    request.stderr = STDERR_CAP;
    request
}

fn with_paths<'a>(head: &[&'a str], paths: &'a [String]) -> Vec<&'a str> {
    head.iter()
        .copied()
        .chain(std::iter::once("--"))
        .chain(paths.iter().map(String::as_str))
        .collect()
}

fn check_paths(paths: &[String]) -> Result<(), GitError> {
    if paths.is_empty() {
        return Err(GitError::NoPaths);
    }
    if paths.len() > MAX_STATUS_ENTRIES {
        return Err(GitError::TooManyPaths);
    }
    paths.iter().try_for_each(|p| check_path(p))
}

/// A path as status gives it: relative to the root, `/` separated, without
/// `..`, NUL or a drive. Anything else is refused before git runs.
fn check_path(path: &str) -> Result<(), GitError> {
    let bad = || GitError::BadPath(path.to_owned());
    let bytes = path.as_bytes();
    if path.is_empty()
        || path.len() > tauminus_domain::MAX_PATH
        || path.contains('\0')
        || path.starts_with('/')
        || path.starts_with('\\')
        || (bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic())
    {
        return Err(bad());
    }
    if path.split(['/', '\\']).any(|part| part == "..") {
        return Err(bad());
    }
    Ok(())
}

/// Coalesces change events into one refresh per project, after
/// [`REFRESH_DEBOUNCE`] with no new event. The events that call
/// [`notify`](Self::notify): a file saved, created, renamed or copied in the
/// project, an agent's turn ending there, the window getting focus. After
/// stage, unstage or commit the caller refreshes at once instead. Pure: the
/// caller owns the timer and passes the time. O(log p) per event for p
/// projects waiting.
#[derive(Debug, Default)]
pub struct RefreshDebounce {
    due: BTreeMap<ProjectId, Instant>,
}

impl RefreshDebounce {
    /// A change in `project` at `now` restarts its quiet time.
    pub fn notify(&mut self, project: ProjectId, now: Instant) {
        self.due.insert(project, now + REFRESH_DEBOUNCE);
    }

    /// When the next refresh is due, for the caller's timer.
    pub fn next(&self) -> Option<Instant> {
        self.due.values().min().copied()
    }

    /// The projects whose quiet time ended by `now`; each is returned once.
    pub fn take_due(&mut self, now: Instant) -> Vec<ProjectId> {
        let due: Vec<ProjectId> = self
            .due
            .iter()
            .filter(|(_, at)| **at <= now)
            .map(|(id, _)| id.clone())
            .collect();
        for id in &due {
            self.due.remove(id);
        }
        due
    }
}
