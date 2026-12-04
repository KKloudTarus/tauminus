// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Explicit, bounded, read-only Inspector Git metadata. Never connects a host.

use crate::{
    ProjectFiles, ProjectScope, ReadOutcome,
    ports::{ExecRequest, HostExec},
};
use std::fmt::Write as _;
use std::{collections::BTreeSet, sync::Arc, time::Duration};
use tauminus_domain::{HostPath, OsFamily};

/// Device-state key includes the exact project/root/host generation so late writes
/// from a former target cannot overwrite another target's expansion state.
#[must_use]
pub fn tree_state_key(project: &str, scope: &ProjectScope, context: &str) -> String {
    use sha2::{Digest, Sha256};
    let bytes = serde_json::to_vec(&(
        project,
        format!("{:?}", scope.host),
        scope.root.as_str(),
        context,
    ))
    .unwrap_or_default();
    Sha256::digest(bytes)
        .iter()
        .fold(String::from("inspector.tree."), |mut text, byte| {
            write!(text, "{byte:02x}").expect("formatting a String cannot fail");
            text
        })
}

const TIMEOUT: Duration = Duration::from_secs(15);
const STATUS_LIMIT: usize = 8 * 1024 * 1024;
const DIFF_LIMIT: usize = 2 * 1024 * 1024;

/// Shared repository-discovery guard; callers choose whether a connection is required.
pub(crate) fn request(
    path: &HostPath,
    args: &[&str],
    cap: usize,
    timeout: Duration,
) -> ExecRequest {
    let null = if path.family() == OsFamily::Windows {
        "NUL"
    } else {
        "/dev/null"
    };
    let mut command = vec![
        "git".into(),
        "-c".into(),
        "core.fsmonitor=false".into(),
        "-c".into(),
        format!("core.hooksPath={null}"),
        "--no-optional-locks".into(),
        "-C".into(),
        path.as_str().into(),
    ];
    command.extend(args.iter().map(|s| (*s).into()));
    let mut request = ExecRequest::new(command).limited(cap, timeout);
    request.env = [("GIT_TERMINAL_PROMPT", "0"), ("GIT_OPTIONAL_LOCKS", "0")]
        .map(|(k, v)| (k.into(), v.into()))
        .into();
    request.env_remove = [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
        "GIT_PREFIX",
        "GIT_CONFIG*",
        "GIT_CONFIG",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
        "GIT_SSH",
        "GIT_SSH_COMMAND",
        "GIT_EXTERNAL_DIFF",
        "GIT_ASKPASS",
        "GIT_EXEC_PATH",
        "GIT_GLOB_PATHSPECS",
        "GIT_NOGLOB_PATHSPECS",
        "GIT_LITERAL_PATHSPECS",
        "GIT_ICASE_PATHSPECS",
    ]
    .map(str::to_owned)
    .into();
    request
}

/// A project-relative, exact filename and porcelain status letters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    pub path: String,
    pub status: String,
}

/// Verified repository status. Missing branch means detached HEAD.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitStatus {
    pub changes: Vec<Change>,
    pub branch: Option<String>,
}

/// Bounded metadata reader. Errors deliberately omit command output/config values.
pub struct ProjectGit {
    exec: Arc<dyn HostExec>,
    files: Arc<ProjectFiles>,
}

impl std::fmt::Debug for ProjectGit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProjectGit").finish_non_exhaustive()
    }
}

impl ProjectGit {
    #[must_use]
    pub fn new(exec: Arc<dyn HostExec>, files: Arc<ProjectFiles>) -> Self {
        Self { exec, files }
    }

    async fn run(
        &self,
        scope: &ProjectScope,
        args: &[String],
        cap: usize,
        accept_one: bool,
    ) -> Result<Vec<u8>, String> {
        let refs: Vec<_> = args.iter().map(String::as_str).collect();
        let mut req = request(&scope.root, &refs, cap, TIMEOUT);
        req.argv.splice(
            1..1,
            [
                "--no-pager".into(),
                "--literal-pathspecs".into(),
                "--no-lazy-fetch".into(),
            ],
        );
        req.env.extend([
            ("GIT_NO_LAZY_FETCH".into(), "1".into()),
            ("GIT_ALLOW_PROTOCOL".into(), String::new()),
        ]);
        req.live_only = true;
        let out = self.exec.run(&scope.host, req).await.map_err(|_| {
            "Git needs an available connection and a supported Git installation.".to_owned()
        })?;
        if out.truncated {
            return Err("Git output exceeded the Inspector limit.".into());
        }
        if out.code != Some(0) && !(accept_one && out.code == Some(1)) {
            return Err(
                "No Git repository could be verified for this folder. Files are still available."
                    .into(),
            );
        }
        Ok(out.stdout)
    }

    async fn supported(&self, scope: &ProjectScope) -> Result<(), String> {
        let mut req = request(&scope.root, &["--version"], 1024, TIMEOUT);
        req.live_only = true;
        let output = self
            .exec
            .run(&scope.host, req)
            .await
            .map_err(|_| "Git is unavailable on this connection.".to_owned())?;
        let text = std::str::from_utf8(&output.stdout)
            .map_err(|_| "Git version could not be verified.")?;
        let release = text
            .trim()
            .strip_prefix("git version ")
            .ok_or("Git version could not be verified.")?;
        let mut parts = release.split('.');
        let major = parts.next().and_then(|p| p.parse::<u32>().ok());
        let minor = parts.next().and_then(|p| p.parse::<u32>().ok());
        if output.code != Some(0) || output.truncated {
            return Err("Git version could not be verified.".into());
        }
        match (major, minor) {
            (Some(major), Some(minor)) if major > 2 || (major == 2 && minor >= 45) => Ok(()),
            _ => Err(
                "Read-only Git inspection requires Git 2.45 or newer. Files are still available."
                    .into(),
            ),
        }
    }

    async fn safe_config(&self, scope: &ProjectScope) -> Result<Vec<String>, String> {
        let names = self
            .run(
                scope,
                &[
                    "config".into(),
                    "--null".into(),
                    "--name-only".into(),
                    "--get-regexp".into(),
                    "^filter\\..*\\.(clean|smudge|process|required)$".into(),
                ],
                64 * 1024,
                true,
            )
            .await?;
        let text =
            std::str::from_utf8(&names).map_err(|_| "Unsupported Git filter configuration.")?;
        let mut drivers = BTreeSet::new();
        for key in text.split('\0').filter(|s| !s.is_empty()) {
            let Some(rest) = key.strip_prefix("filter.") else {
                return Err("Unsupported Git filter configuration.".into());
            };
            let Some((driver, _)) = rest.rsplit_once('.') else {
                return Err("Unsupported Git filter configuration.".into());
            };
            if driver.is_empty()
                || !driver
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            {
                return Err("Unsupported Git filter configuration.".into());
            }
            drivers.insert(driver);
        }
        let mut args = Vec::new();
        for driver in drivers {
            for (key, value) in [
                ("clean", ""),
                ("smudge", ""),
                ("process", ""),
                ("required", "false"),
            ] {
                args.extend(["-c".into(), format!("filter.{driver}.{key}={value}")]);
            }
        }
        Ok(args)
    }

    /// Status is requested explicitly, never as a side effect of listing Files.
    pub async fn status(&self, scope: &ProjectScope) -> Result<GitStatus, String> {
        tokio::time::timeout(TIMEOUT, async {
            self.supported(scope).await?;
            let mut args = self.safe_config(scope).await?;
            let prefix = self
                .run(
                    scope,
                    &["rev-parse".into(), "--show-prefix".into()],
                    4096,
                    false,
                )
                .await?;
            let prefix = std::str::from_utf8(&prefix)
                .map_err(|_| "Unsupported Git path encoding.")?
                .strip_suffix('\n')
                .ok_or("Invalid Git project prefix.")?
                .trim_end_matches('\r');
            if !prefix.is_empty()
                && (!prefix.ends_with('/')
                    || prefix.chars().any(char::is_control)
                    || prefix.split('/').any(|p| p == ".."))
            {
                return Err("Invalid Git project prefix.".into());
            }
            args.extend(
                [
                    "status",
                    "--porcelain=v1",
                    "-z",
                    "--untracked-files=all",
                    "--ignore-submodules=all",
                    "--",
                    ".",
                ]
                .map(str::to_owned),
            );
            let bytes = self.run(scope, &args, STATUS_LIMIT, false).await?;
            let changes = parse_status(&bytes, prefix)?;
            let branch = self
                .run(
                    scope,
                    &[
                        "symbolic-ref".into(),
                        "--short".into(),
                        "--quiet".into(),
                        "HEAD".into(),
                    ],
                    4096,
                    true,
                )
                .await?;
            let branch = std::str::from_utf8(&branch)
                .map_err(|_| "Unsupported Git branch encoding.")?
                .trim_end_matches(['\r', '\n']);
            if branch.chars().any(char::is_control) {
                return Err("Invalid Git branch output.".into());
            }
            Ok(GitStatus {
                changes,
                branch: (!branch.is_empty()).then(|| branch.to_owned()),
            })
        })
        .await
        .map_err(|_| "Git did not finish in time.".to_owned())?
    }

    /// A single file's read-only comparison. Both complete snapshots are classified
    /// before a byte leaves the backend; a patch alone can omit a key header.
    pub async fn diff(
        &self,
        scope: &ProjectScope,
        path: &str,
        staged: bool,
    ) -> Result<Vec<u8>, String> {
        let name = path.rsplit('/').next().unwrap_or(path);
        if !relative(path) || tauminus_domain::project_files::is_private_key(name, &[]) {
            return Err("This file cannot be previewed.".into());
        }
        let lexical = tauminus_domain::project_files::resolve_lexical(&scope.root, path)
            .map_err(|_| "Invalid project-relative path.")?;
        if lexical == scope.root {
            return Err("Choose a file.".into());
        }
        tokio::time::timeout(TIMEOUT, async {
            self.supported(scope).await?;
            let pathspec = format!("./{path}");
            let config = self.safe_config(scope).await?;
            let mut args = config.clone();
            args.extend([
                "ls-files".into(),
                "--stage".into(),
                "-z".into(),
                "--".into(),
                pathspec.clone(),
            ]);
            let index = self.run(scope, &args, 16 * 1024, false).await?;
            let index_oid = object_id(&index, false, path)?;
            let (old, new) = if staged {
                let head = self
                    .run(
                        scope,
                        &[
                            "rev-parse".into(),
                            "--verify".into(),
                            "--quiet".into(),
                            "HEAD".into(),
                        ],
                        128,
                        true,
                    )
                    .await?;
                let old = if head.is_empty() {
                    Vec::new()
                } else {
                    let mut args = config;
                    args.extend([
                        "ls-tree".into(),
                        "-z".into(),
                        "HEAD".into(),
                        "--".into(),
                        pathspec,
                    ]);
                    let tree = self.run(scope, &args, 16 * 1024, false).await?;
                    self.blob(scope, object_id(&tree, true, path)?).await?
                };
                (old, self.blob(scope, index_oid).await?)
            } else {
                let old = self.blob(scope, index_oid).await?;
                let new = match self.files.live_only().read(scope, path, None).await {
                    Ok(ReadOutcome::Text { bytes, .. }) => bytes,
                    Err(crate::ProjectFilesError::Fs(crate::ports::FsError::NotFound(_))) => {
                        Vec::new()
                    }
                    _ => return Err("This file cannot be previewed as text.".into()),
                };
                (old, new)
            };
            text_diff(name, &old, &new)
        })
        .await
        .map_err(|_| "Git did not finish in time.".to_owned())?
    }

    async fn blob(&self, scope: &ProjectScope, oid: Option<&str>) -> Result<Vec<u8>, String> {
        match oid {
            None => Ok(Vec::new()),
            Some(oid) => {
                self.run(
                    scope,
                    &["cat-file".into(), "blob".into(), oid.into()],
                    DIFF_LIMIT,
                    false,
                )
                .await
            }
        }
    }
}

fn text_diff(name: &str, old: &[u8], new: &[u8]) -> Result<Vec<u8>, String> {
    for bytes in [old, new] {
        if bytes.len() > DIFF_LIMIT
            || tauminus_domain::project_files::is_private_key(name, bytes)
            || bytes.contains(&0)
        {
            return Err("This file cannot be previewed.".into());
        }
    }
    let old = std::str::from_utf8(old).map_err(|_| "The original file is not UTF-8 text.")?;
    let new = std::str::from_utf8(new).map_err(|_| "The file is not UTF-8 text.")?;
    if old == new {
        return Ok(Vec::new());
    }
    let old_lines: Vec<_> = old.split_inclusive('\n').collect();
    let new_lines: Vec<_> = new.split_inclusive('\n').collect();
    let prefix = old_lines
        .iter()
        .zip(&new_lines)
        .take_while(|(a, b)| a == b)
        .count();
    let suffix = old_lines[prefix..]
        .iter()
        .rev()
        .zip(new_lines[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let old_span = &old_lines[prefix..old_lines.len() - suffix];
    let new_span = &new_lines[prefix..new_lines.len() - suffix];
    let mut diff = format!(
        "--- original\n+++ current\n@@ -{},{} +{},{} @@\n",
        if old_span.is_empty() {
            prefix
        } else {
            prefix + 1
        },
        old_span.len(),
        if new_span.is_empty() {
            prefix
        } else {
            prefix + 1
        },
        new_span.len()
    );
    for (sign, lines) in [('-', old_span), ('+', new_span)] {
        for line in lines {
            diff.push(sign);
            diff.push_str(line);
            if !line.ends_with('\n') {
                diff.push_str("\n\\ No newline at end of file\n");
            }
            if diff.len() > DIFF_LIMIT {
                return Err("Diff exceeded 2 MiB.".into());
            }
        }
    }
    Ok(diff.into_bytes())
}

fn object_id<'a>(bytes: &'a [u8], tree: bool, path: &str) -> Result<Option<&'a str>, String> {
    if bytes.is_empty() {
        return Ok(None);
    }
    let record = bytes
        .strip_suffix(&[0])
        .ok_or("Invalid Git object metadata.")?;
    if record.contains(&0) {
        return Err("Ambiguous Git object metadata.".into());
    }
    let tab = record
        .iter()
        .position(|b| *b == b'\t')
        .ok_or("Invalid Git object metadata.")?;
    let (metadata, name) = (&record[..tab], &record[tab + 1..]);
    if name != path.as_bytes() {
        return Err("Git returned a different file.".into());
    }
    let fields = std::str::from_utf8(metadata)
        .map_err(|_| "Invalid Git object metadata.")?
        .split(' ')
        .collect::<Vec<_>>();
    if !matches!(fields.first(), Some(&"100644" | &"100755")) {
        return Err("Choose a regular Git file.".into());
    }
    let oid = fields
        .get(if tree { 2 } else { 1 })
        .ok_or("Invalid Git object metadata.")?;
    if ![40, 64].contains(&oid.len())
        || !oid.bytes().all(|b| b.is_ascii_hexdigit())
        || (!tree && fields.get(2) != Some(&"0"))
    {
        return Err("Unsupported Git object metadata.".into());
    }
    if tree && fields.get(1) != Some(&"blob") {
        return Err("Choose a regular Git file.".into());
    }
    Ok(Some(oid))
}

fn relative(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.contains('\\')
        && !path.contains(':')
        && !path.chars().any(char::is_control)
        && path
            .split('/')
            .all(|p| !p.is_empty() && p != "." && p != "..")
}

fn parse_status(bytes: &[u8], prefix: &str) -> Result<Vec<Change>, String> {
    let mut records = bytes.split(|b| *b == 0).filter(|r| !r.is_empty());
    let mut result = Vec::new();
    while let Some(record) = records.next() {
        if record.len() < 4 || record[2] != b' ' {
            return Err("Invalid Git status output.".into());
        }
        let status = std::str::from_utf8(&record[..2]).map_err(|_| "Invalid Git status output.")?;
        if status.contains(['R', 'C']) {
            records.next().ok_or("Incomplete Git rename output.")?;
        }
        let path =
            std::str::from_utf8(&record[3..]).map_err(|_| "Unsupported Git path encoding.")?;
        if let Some(path) = path.strip_prefix(prefix) {
            if path.is_empty() || path.starts_with('/') || path.split('/').any(|p| p == "..") {
                return Err("Unsupported Git path.".into());
            }
            result.push(Change {
                path: path.into(),
                status: status.into(),
            });
            if result.len() > 20_000 {
                return Err("Git has more than 20,000 changes.".into());
            }
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nul_status_preserves_names_and_project_scope() {
        assert_eq!(
            parse_status(b" M sub/a b\0?? outside\0R  sub/new\0sub/old\0", "sub/").unwrap(),
            vec![
                Change {
                    path: "a b".into(),
                    status: " M".into()
                },
                Change {
                    path: "new".into(),
                    status: "R ".into()
                }
            ]
        );
        assert!(parse_status(b"?? ../escape\0", "").is_err());
    }
}
