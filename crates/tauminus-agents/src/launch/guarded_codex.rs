// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::{AgentCli, FoundAgent, LaunchError, LaunchPlan, LaunchRequest, OsFamily, build_plan};
use tauminus_domain::{
    HostPath,
    agent_launch::{AgentMode, is_plain_path},
};

/// Plans the app-server proxy for the measured Codex CLI release.
///
/// # Errors
/// Rejects other CLIs, versions and platforms, invalid paths and reserved arguments.
pub fn plan_guarded_codex(
    found: &FoundAgent,
    request: &LaunchRequest,
    helper: &str,
    socket: &str,
    spool: &str,
) -> Result<LaunchPlan, LaunchError> {
    if request.cli != AgentCli::Codex || request.family != OsFamily::Posix {
        return Err(LaunchError::NotPosixCodex);
    }
    if request.mode != AgentMode::Supervised {
        return Err(LaunchError::NoRevocableMode);
    }
    if found.version.as_deref() != Some("0.172.0") {
        return Err(LaunchError::UnsupportedCodexVersion);
    }
    if !plain(&found.executable) {
        return Err(LaunchError::BadExecutable);
    }
    if ![helper, socket, spool].into_iter().all(plain) {
        return Err(LaunchError::BadGuardPaths);
    }
    let mut plan = build_plan(&found.executable, request, None)?;
    if let Some(flag) = request
        .args
        .iter()
        .take_while(|word| *word != "--")
        .map(|word| word.split('=').next().unwrap_or(word))
        .find(|word| reserved(word))
    {
        return Err(LaunchError::Reserved {
            cli: request.cli,
            flag: flag.to_owned(),
        });
    }
    plan.argv = [
        helper,
        "codex",
        "--socket",
        socket,
        "--spool",
        spool,
        "--codex",
        &found.executable,
        "--",
    ]
    .into_iter()
    .map(str::to_owned)
    .chain(request.args.iter().cloned())
    .collect();
    Ok(plan)
}

fn plain(path: &str) -> bool {
    is_plain_path(path)
        && HostPath::parse(OsFamily::Posix, path).is_ok_and(|path| path.file_name().is_some())
}

fn reserved(word: &str) -> bool {
    if let Some(cluster) = word.strip_prefix('-').filter(|word| !word.starts_with('-')) {
        return cluster
            .chars()
            .take_while(|c| !matches!(c, 'C' | 'i' | 'm'))
            .any(|c| matches!(c, 'a' | 's' | 'p' | 'c'));
    }
    matches!(
        word,
        "--remote"
            | "--remote-auth-token-env"
            | "--enable"
            | "--disable"
            | "--search"
            | "--approve-for-me"
            | "--full-auto"
            | "--dangerously-bypass-approvals-and-sandbox"
            | "--dangerously-bypass-hook-trust"
            | "--yolo"
            | "--ask-for-approval"
            | "--sandbox"
            | "--profile"
            | "--config"
            | "--worktree"
            | "agents"
            | "exec"
            | "e"
            | "app-server"
            | "mcp"
            | "plugin"
            | "sandbox"
            | "debug"
            | "cloud"
            | "fork"
            | "review"
            | "apply"
            | "login"
            | "logout"
            | "remote-control"
            | "exec-server"
            | "a"
            | "archive"
            | "unarchive"
            | "completion"
            | "delete"
            | "doctor"
            | "features"
            | "help"
            | "migrate-rollouts"
            | "migrate-nfs-db"
            | "queue"
            | "update"
    )
}
