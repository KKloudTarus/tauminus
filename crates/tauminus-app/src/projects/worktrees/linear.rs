// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::time::Duration;

use serde::Deserialize;
use tauminus_domain::{HostPath, HostRef, ProjectId};

use super::{Projects, TaskWorktreeError};
use crate::forge_credentials::ForgeService;
use crate::ports::ExecRequest;

type LinearIssuePage = (String, Vec<(String, String)>, Option<String>);

const QUERY: &str = "query TauminusProjectIssues($id: String!, $after: String) {
  project(id: $id) {
    id
    issues(first: 50, after: $after) {
      nodes { identifier title url state { type } }
      pageInfo { hasNextPage endCursor }
    }
  }
}";

#[derive(Deserialize)]
struct Envelope {
    data: Data,
}

#[derive(Deserialize)]
struct Data {
    project: LinearProject,
}

#[derive(Deserialize)]
struct LinearProject {
    id: String,
    issues: Connection,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Connection {
    nodes: Vec<Issue>,
    page_info: PageInfo,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
}

#[derive(Deserialize)]
struct Issue {
    identifier: String,
    title: String,
    url: String,
    state: IssueState,
}

#[derive(Deserialize)]
struct IssueState {
    #[serde(rename = "type")]
    kind: String,
}

fn project_id(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

fn cursor(value: &str) -> bool {
    !value.is_empty() && value.len() <= 1024 && value.bytes().all(|byte| byte.is_ascii_graphic())
}

fn issue_link(issue: &Issue) -> Option<String> {
    let (team, number) = issue.identifier.split_once('-')?;
    if team.is_empty()
        || team.len() > 31
        || !team.as_bytes()[0].is_ascii_alphabetic()
        || !team.bytes().all(|b| b.is_ascii_alphanumeric())
        || number.is_empty()
        || number.len() > 19
        || number.starts_with('0')
        || !number.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let url = url::Url::parse(&issue.url).ok()?;
    if url.origin().ascii_serialization() != "https://linear.app"
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let mut path = url.path_segments()?;
    let workspace = path.next()?;
    if workspace.is_empty()
        || workspace.len() > 100
        || !workspace
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        || path.next()? != "issue"
        || !path.next()?.eq_ignore_ascii_case(&issue.identifier)
    {
        return None;
    }
    Some(format!(
        "https://linear.app/{workspace}/issue/{}",
        issue.identifier
    ))
}

impl Projects {
    pub(super) async fn linear_project(
        &self,
        root: &HostPath,
    ) -> Result<String, TaskWorktreeError> {
        self.git_line_or_unreachable(
            &HostRef::Local,
            root,
            &[
                "config",
                "--local",
                "--no-includes",
                "--get",
                "tauminus.linearProject",
            ],
            true,
        )
        .await
        .ok()
        .flatten()
        .filter(|id| project_id(id))
        .map(|id| id.to_ascii_lowercase())
        .ok_or(TaskWorktreeError::LinearProject)
    }

    /// List one page for the selected local repository through the Linear CLI, signed in with the
    /// vault record chosen on this device or, with none, with the CLI's own sign-in.
    pub async fn linear_issues(
        &self,
        id: &ProjectId,
        expected_path: &str,
        expected_project: Option<&str>,
        after: Option<&str>,
    ) -> Result<LinearIssuePage, TaskWorktreeError> {
        if after.is_some_and(|v| expected_project.is_none() || !cursor(v)) {
            return Err(TaskWorktreeError::LinearIssues);
        }
        // Before any process starts: a locked vault runs nothing.
        let token = self.forge_token(ForgeService::Linear, id).await?;
        let root = self.local_task_root(id, Some(expected_path)).await?;
        drop(self.hold_task_project(id, &root).await?);
        let configured = self.linear_project(&root).await?;
        if expected_project.is_some_and(|id| id != configured) {
            return Err(TaskWorktreeError::ProjectChanged);
        }
        let vars = serde_json::json!({"id":configured,"after":after}).to_string();
        let mut request = ExecRequest::new(vec![
            "linear".to_owned(),
            "api".to_owned(),
            QUERY.to_owned(),
            "--variables-json".to_owned(),
            vars,
        ])
        .limited(256 * 1024, Duration::from_secs(25));
        request.env.push((
            "LINEAR_GRAPHQL_ENDPOINT".into(),
            "https://api.linear.app/graphql".into(),
        ));
        // The chosen vault record reaches the CLI only in its environment.
        if let Some(token) = &token {
            request.env.push((
                ForgeService::Linear.variable().into(),
                token.expose().to_owned(),
            ));
        }
        let output = self
            .exec
            .run(&HostRef::Local, request)
            .await
            .map_err(|_| TaskWorktreeError::LinearIssues)?;
        if output.code != Some(0) || output.truncated || output.stopped_at_cap {
            return Err(TaskWorktreeError::LinearIssues);
        }
        let response: Envelope =
            serde_json::from_slice(&output.stdout).map_err(|_| TaskWorktreeError::LinearIssues)?;
        let project = response.data.project;
        if project.id != configured || project.issues.nodes.len() > 50 {
            return Err(TaskWorktreeError::LinearIssues);
        }
        let mut rows = Vec::new();
        for issue in project.issues.nodes {
            if matches!(issue.state.kind.as_str(), "completed" | "canceled") {
                continue;
            }
            if issue.title.trim().is_empty()
                || issue.title.len() > 4096
                || issue.title.chars().any(char::is_control)
            {
                return Err(TaskWorktreeError::LinearIssues);
            }
            rows.push((
                issue_link(&issue).ok_or(TaskWorktreeError::LinearIssues)?,
                issue.title,
            ));
        }
        let next = if project.issues.page_info.has_next_page {
            Some(
                project
                    .issues
                    .page_info
                    .end_cursor
                    .filter(|s| cursor(s) && Some(s.as_str()) != after)
                    .ok_or(TaskWorktreeError::LinearIssues)?,
            )
        } else {
            None
        };
        let _guard = self.hold_task_project(id, &root).await?;
        if self.linear_project(&root).await? != configured {
            return Err(TaskWorktreeError::ProjectChanged);
        }
        Ok((configured, rows, next))
    }
}
