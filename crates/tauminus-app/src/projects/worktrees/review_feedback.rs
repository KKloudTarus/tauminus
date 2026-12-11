// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::fmt::Write as _;
use std::time::Duration;

use serde::Deserialize;

use super::{TaskCheckout, TaskWorktreeError, pinned_read};
use crate::forge_credentials::{ForgeService, ForgeToken};
use crate::ports::{ExecRequest, HostExec};
use tauminus_domain::HostRef;
use tauminus_domain::forge::github_repository;

const QUERY: &str = include_str!("review_feedback.graphql");

#[cfg(test)]
mod tests;

#[derive(Debug, PartialEq, Eq)]
struct ReviewSource {
    origin: String,
    branch: String,
    head: String,
}

impl TaskCheckout {
    /// Read PR feedback only for the selected checkout, including after the network wait.
    pub async fn review_feedback(
        self,
        projects: &crate::Projects,
        root: &str,
        branch: &str,
        head: &str,
        pr: &str,
    ) -> Result<String, TaskWorktreeError> {
        // Before any process starts: a locked vault runs nothing.
        let token = projects
            .forge_token(ForgeService::Github, &self.project)
            .await?;
        let before = self.review_source(branch, head).await?;
        let (id, path, identity) = (
            self.project.clone(),
            self.scope.root.clone(),
            self.identity.clone(),
        );
        drop(self);
        let text = before
            .feedback(projects.exec.as_ref(), pr, token.as_ref())
            .await?;
        let after = projects
            .task_checkout(&id, root, branch, path.as_str(), &identity)
            .await?;
        if after.review_source(branch, head).await? != before {
            return Err(TaskWorktreeError::ReviewChanged);
        }
        Ok(text)
    }

    /// Capture the checked-out branch, commit and GitHub repository under the existing checkout pins.
    async fn review_source(
        &self,
        branch: &str,
        head: &str,
    ) -> Result<ReviewSource, TaskWorktreeError> {
        let read = async |args: &[&str]| {
            let out = pinned_read(
                self.bound.as_ref(),
                &self.scope.root,
                args,
                4096,
                &self.pins,
            )
            .await?;
            String::from_utf8(out.stdout)
                .map(|s| s.trim_end().to_owned())
                .map_err(|_| TaskWorktreeError::Selection)
        };
        if read(&["rev-parse", "--verify", "HEAD^{commit}"]).await? != head
            || read(&["symbolic-ref", "--short", "HEAD"]).await? != branch
        {
            return Err(TaskWorktreeError::ReviewChanged);
        }
        let remote = read(&["remote", "get-url", "origin"]).await?;
        let origin = github_repository(&remote).ok_or(TaskWorktreeError::ReviewOrigin)?;
        self.confirm_identity()
            .await
            .map_err(TaskWorktreeError::Policy)?;
        Ok(ReviewSource {
            origin,
            branch: branch.to_owned(),
            head: head.to_owned(),
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Pull {
    number: u32,
    head_ref_name: String,
    head_ref_oid: String,
    head_repository: Option<RepositoryName>,
    base_repository: RepositoryName,
    commits: Nodes<PullCommit>,
    review_threads: Page<Thread>,
    reviews: Page<Review>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RepositoryName {
    name_with_owner: String,
}
#[derive(Deserialize)]
struct Nodes<T> {
    nodes: Vec<T>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page<T> {
    nodes: Vec<T>,
    page_info: PageInfo,
}
#[derive(Deserialize)]
struct PageInfo {
    more: bool,
}
#[derive(Deserialize)]
struct PullCommit {
    commit: Commit,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Commit {
    oid: String,
    status_check_rollup: Option<Rollup>,
}
#[derive(Deserialize)]
struct Rollup {
    contexts: Page<Check>,
}
#[derive(Deserialize)]
#[serde(tag = "__typename")]
enum Check {
    CheckRun {
        name: String,
        conclusion: Option<String>,
    },
    StatusContext {
        context: String,
        state: String,
    },
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Thread {
    is_resolved: bool,
    is_outdated: bool,
    comments: Page<Comment>,
}
#[derive(Deserialize)]
struct Comment {
    path: String,
    line: Option<u32>,
    body: String,
}
#[derive(Deserialize)]
struct Review {
    state: String,
    body: String,
}

impl ReviewSource {
    /// Read-only GitHub query. The renderer may supply a PR number or an HTTPS GitHub PR URL.
    async fn feedback(
        &self,
        exec: &dyn HostExec,
        input: &str,
        token: Option<&ForgeToken>,
    ) -> Result<String, TaskWorktreeError> {
        let (repo, number) = if let Some(path) = input.strip_prefix("https://github.com/") {
            let (repo, digits) = path
                .trim_end_matches('/')
                .split_once("/pull/")
                .ok_or(TaskWorktreeError::ReviewInput)?;
            let canonical = github_repository(&format!("https://github.com/{repo}"))
                .filter(|r| r.eq_ignore_ascii_case(repo))
                .ok_or(TaskWorktreeError::ReviewInput)?;
            (canonical, digits)
        } else {
            (self.origin.clone(), input)
        };
        let number = number
            .parse::<u32>()
            .ok()
            .filter(|n| *n > 0 && i32::try_from(*n).is_ok())
            .ok_or(TaskWorktreeError::ReviewInput)?;
        let (owner, name) = repo.split_once('/').ok_or(TaskWorktreeError::ReviewInput)?;
        let mut request = ExecRequest::new(vec![
            "gh".into(),
            "api".into(),
            "--hostname".into(),
            "github.com".into(),
            "graphql".into(),
            "-f".into(),
            format!("query={QUERY}"),
            "-f".into(),
            format!("owner={owner}"),
            "-f".into(),
            format!("name={name}"),
            "-F".into(),
            format!("number={number}"),
        ])
        .limited(512 * 1024, Duration::from_secs(25));
        request.env.push(("GH_PROMPT_DISABLED".into(), "1".into()));
        if let Some(token) = token {
            request.env.push((
                ForgeService::Github.variable().into(),
                token.expose().to_owned(),
            ));
        }
        let output = exec
            .run(&HostRef::Local, request)
            .await
            .map_err(|_| TaskWorktreeError::ReviewRead)?;
        if output.code != Some(0) || output.truncated || output.stopped_at_cap {
            return Err(TaskWorktreeError::ReviewRead);
        }
        self.format(&repo, number, &output.stdout)
    }

    fn format(&self, repo: &str, number: u32, bytes: &[u8]) -> Result<String, TaskWorktreeError> {
        let response: serde_json::Value =
            serde_json::from_slice(bytes).map_err(|_| TaskWorktreeError::ReviewRead)?;
        if response.get("errors").is_some() {
            return Err(TaskWorktreeError::ReviewRead);
        }
        let pr: Pull = serde_json::from_value(
            response
                .pointer("/data/repository/pullRequest")
                .cloned()
                .ok_or(TaskWorktreeError::ReviewRead)?,
        )
        .map_err(|_| TaskWorktreeError::ReviewRead)?;
        let [last] = pr.commits.nodes.as_slice() else {
            return Err(TaskWorktreeError::ReviewChanged);
        };
        if pr.number != number
            || !pr
                .base_repository
                .name_with_owner
                .eq_ignore_ascii_case(repo)
            || !pr
                .head_repository
                .is_some_and(|r| r.name_with_owner.eq_ignore_ascii_case(&self.origin))
            || pr.head_ref_name != self.branch
            || pr.head_ref_oid != self.head
            || last.commit.oid != self.head
        {
            return Err(TaskWorktreeError::ReviewChanged);
        }
        let mut details = String::new();
        let mut partial = pr.review_threads.page_info.more || pr.reviews.page_info.more;
        if let Some(rollup) = &last.commit.status_check_rollup {
            partial |= rollup.contexts.page_info.more;
            for check in &rollup.contexts.nodes {
                let (name, status) = match check {
                    Check::CheckRun {
                        name,
                        conclusion: Some(status),
                    } if matches!(
                        status.as_str(),
                        "FAILURE"
                            | "TIMED_OUT"
                            | "CANCELLED"
                            | "ACTION_REQUIRED"
                            | "STARTUP_FAILURE"
                            | "STALE"
                    ) =>
                    {
                        (name, status)
                    }
                    Check::StatusContext { context, state }
                        if matches!(state.as_str(), "FAILURE" | "ERROR") =>
                    {
                        (context, state)
                    }
                    _ => continue,
                };
                let _ = writeln!(details, "\nCheck {name} ({status})");
            }
        }
        for review in pr.reviews.nodes {
            if !review.body.trim().is_empty() {
                let _ = writeln!(
                    details,
                    "\nReview ({}):\n{}",
                    review.state,
                    review.body.trim()
                );
            }
        }
        for thread in pr.review_threads.nodes {
            if thread.is_resolved || thread.is_outdated {
                continue;
            }
            partial |= thread.comments.page_info.more;
            for comment in thread.comments.nodes {
                let _ = write!(details, "\nReview comment on {}", comment.path);
                if let Some(line) = comment.line {
                    let _ = write!(details, ":{line}");
                }
                let _ = writeln!(details, "\n{}", comment.body.trim());
            }
        }
        if partial {
            details.push_str("\nGitHub returned more feedback than this preview includes.\n");
        }
        if details.is_empty() {
            return Ok(String::new());
        }
        Ok(format!(
            "GitHub review feedback for https://github.com/{repo}/pull/{number}\nBranch {} at {}\n{}",
            self.branch,
            self.head,
            details.trim_end()
        ))
    }
}
