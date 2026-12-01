// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::Arc;
use std::time::Duration;

use tauminus_domain::{
    HostId, HostPath, HostRef, HostsError, Label, Project, ProjectError, ProjectId, ProjectList,
    ProjectOrigin, default_name,
};
use thiserror::Error;
use tokio::sync::{Mutex, watch};

use crate::hosts::HostBook;
use crate::ports::{ExecRequest, FolderProblem, HostExec, HostFolders, ProjectStore, StoreError};

/// Output cap of the two `git` calls: a path and a branch name.
const GIT_OUTPUT: usize = 16 * 1024;
/// Deadline of a `git` call. A project add waits for it at most twice.
const GIT_TIMEOUT: Duration = Duration::from_secs(10);
/// Longest branch name shown.
const MAX_BRANCH: usize = 256;

#[derive(Debug, Error)]
pub enum ProjectsError {
    #[error(transparent)]
    Project(#[from] ProjectError),
    /// The folder cannot be used; the cause is in the problem.
    #[error("path: {0}")]
    Folder(FolderProblem),
    #[error("no saved host {0}")]
    NoSuchHost(HostId),
    #[error(transparent)]
    Id(#[from] HostsError),
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl ProjectsError {
    /// The form field the error belongs to.
    #[must_use]
    pub fn field(&self) -> Option<&'static str> {
        match self {
            Self::Project(e) => e.field(),
            Self::Folder(_) => Some("path"),
            _ => None,
        }
    }
}

/// A project as the list shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectEntry {
    pub project: Project,
    /// `false` when its saved host was deleted. The project is kept, and
    /// comes back to life with a host of that id.
    pub host_known: bool,
}

/// The Git root and branch of a project folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitInfo {
    pub root: HostPath,
    /// `None` on a detached HEAD.
    pub branch: Option<String>,
}

/// A project just added, with what Git said about its folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddedProject {
    pub project: Project,
    /// `None` when the folder is not in a repository or Git is not
    /// installed. The project works either way.
    pub git: Option<GitInfo>,
}

/// The projects of every host, and This computer's Home project.
///
/// The list sits behind one async mutex, held for the copy, the save and
/// the publish of a change, so changes are serialized and a failed save
/// leaves the list as it was. Calls to the host (the folder check, `git`)
/// run outside it. A change costs O(n) for n at most 2 000, plus O(path
/// length) for each path of the same host it compares.
pub struct Projects {
    store: Arc<dyn ProjectStore>,
    folders: Arc<dyn HostFolders>,
    exec: Arc<dyn HostExec>,
    hosts: Arc<HostBook>,
    home: Option<Project>,
    list: Mutex<ProjectList>,
    revision: watch::Sender<u64>,
}

impl std::fmt::Debug for Projects {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Projects").finish_non_exhaustive()
    }
}

impl Projects {
    /// `home` is the home folder of This computer; without it the Home
    /// project is not listed.
    pub async fn open(
        store: Arc<dyn ProjectStore>,
        folders: Arc<dyn HostFolders>,
        exec: Arc<dyn HostExec>,
        hosts: Arc<HostBook>,
        home: Option<HostPath>,
    ) -> Result<Self, StoreError> {
        let list = store.load().await?;
        Ok(Self {
            store,
            folders,
            exec,
            hosts,
            // "Home" is a valid label, so this never drops the project.
            home: home.and_then(|path| {
                Some(Project {
                    id: ProjectId::home(),
                    host: HostRef::Local,
                    path,
                    name: Label::parse("Home").ok()?,
                    origin: ProjectOrigin::Manual,
                    order: 0,
                })
            }),
            list: Mutex::new(list),
            revision: watch::Sender::new(0),
        })
    }

    /// Bumped on every change to the list.
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.revision.subscribe()
    }

    /// Home first, then the stored projects by host and order.
    pub async fn list(&self) -> Vec<ProjectEntry> {
        let stored = self.list.lock().await.clone();
        let inventory = self.hosts.reading().await;
        let known = |p: &Project| match &p.host {
            HostRef::Local => true,
            HostRef::Saved(id) => inventory.host(id).is_some(),
        };
        self.home
            .iter()
            .chain(stored.iter())
            .map(|p| ProjectEntry {
                host_known: known(p),
                project: p.clone(),
            })
            .collect()
    }

    /// Adds a project after checking that the folder exists and can be
    /// listed. Without a `name` the folder's last name is used.
    ///
    /// # Errors
    /// A path that is not valid for the host, a folder that is missing or
    /// unreadable (a field error on `path`), a folder the host already has
    /// as a project (naming it), or a limit.
    pub async fn add(
        &self,
        host: HostRef,
        path: &str,
        name: Option<&str>,
        origin: ProjectOrigin,
    ) -> Result<AddedProject, ProjectsError> {
        if let HostRef::Saved(id) = &host
            && self.hosts.reading().await.host(id).is_none()
        {
            return Err(ProjectsError::NoSuchHost(id.clone()));
        }
        let family = self
            .folders
            .family(&host)
            .await
            .map_err(ProjectsError::Folder)?;
        let path = HostPath::parse(family, path).map_err(ProjectError::from)?;
        let name = match name.map(str::trim).filter(|n| !n.is_empty()) {
            Some(name) => Label::parse(name).map_err(ProjectError::from)?,
            None => Label::parse(&default_name(&path)).map_err(ProjectError::from)?,
        };
        // A folder already listed needs no round trip to be refused.
        if let Some(existing) = self.list.lock().await.with_path(&host, &path) {
            return Err(ProjectError::Duplicate {
                name: existing.name.as_str().to_owned(),
            }
            .into());
        }
        self.folders
            .probe(&host, &path)
            .await
            .map_err(ProjectsError::Folder)?;
        let id = ProjectId::parse(&self.store.new_id())?;
        let added = Project {
            id: id.clone(),
            host: host.clone(),
            path: path.clone(),
            name: name.clone(),
            origin: origin.clone(),
            order: 0,
        };
        let next = self
            .edit(|list| list.add(id, host.clone(), path.clone(), name, origin))
            .await?;
        let project = next.get(&added.id).cloned().unwrap_or(added);
        let git = self.git(&host, &path).await;
        Ok(AddedProject { project, git })
    }

    pub async fn rename(&self, id: &ProjectId, name: &str) -> Result<(), ProjectsError> {
        let name = Label::parse(name).map_err(ProjectError::from)?;
        self.edit(|list| list.rename(id, name)).await?;
        Ok(())
    }

    /// Points a project at another folder of its host, after the same
    /// check as an add. Works for a project whose folder is gone, which is
    /// how the user chooses the path again.
    pub async fn set_path(&self, id: &ProjectId, path: &str) -> Result<Project, ProjectsError> {
        let project = self.find(id).await?;
        if id.is_home() {
            return Err(ProjectError::Home.into());
        }
        let path = HostPath::parse(project.path.family(), path).map_err(ProjectError::from)?;
        if path != project.path {
            if let Some(other) = self.list.lock().await.with_path(&project.host, &path)
                && other.id != *id
            {
                return Err(ProjectError::Duplicate {
                    name: other.name.as_str().to_owned(),
                }
                .into());
            }
            self.folders
                .probe(&project.host, &path)
                .await
                .map_err(ProjectsError::Folder)?;
        }
        let next = self.edit(|list| list.set_path(id, path)).await?;
        next.get(id)
            .cloned()
            .ok_or_else(|| ProjectError::NoSuch(id.clone()).into())
    }

    /// Takes a project out of the list. Nothing runs on the host and
    /// nothing is deleted there.
    pub async fn remove(&self, id: &ProjectId) -> Result<(), ProjectsError> {
        self.edit(|list| list.remove(id).map(drop)).await?;
        Ok(())
    }

    /// Moves a project to `position` among its host's projects.
    pub async fn move_to(&self, id: &ProjectId, position: usize) -> Result<(), ProjectsError> {
        self.edit(|list| list.move_to(id, position)).await?;
        Ok(())
    }

    /// Why the folder cannot be used now (moved, deleted, lost its
    /// permissions, host unreachable), or `None` when it can.
    pub async fn problem(&self, id: &ProjectId) -> Result<Option<FolderProblem>, ProjectsError> {
        let project = self.find(id).await?;
        Ok(self.folders.probe(&project.host, &project.path).await.err())
    }

    /// The Git root and branch of a project's folder. `None` for a folder
    /// outside a repository, Git missing, or a host that does not answer.
    pub async fn git_of(&self, id: &ProjectId) -> Result<Option<GitInfo>, ProjectsError> {
        let project = self.find(id).await?;
        Ok(self.git(&project.host, &project.path).await)
    }

    async fn find(&self, id: &ProjectId) -> Result<Project, ProjectsError> {
        if let Some(home) = self.home.as_ref().filter(|_| id.is_home()) {
            return Ok(home.clone());
        }
        self.list
            .lock()
            .await
            .get(id)
            .cloned()
            .ok_or_else(|| ProjectError::NoSuch(id.clone()).into())
    }

    /// Applies `change` to a copy, saves it, then publishes it.
    async fn edit(
        &self,
        change: impl FnOnce(&mut ProjectList) -> Result<(), ProjectError>,
    ) -> Result<ProjectList, ProjectsError> {
        let mut current = self.list.lock().await;
        let mut next = current.clone();
        change(&mut next)?;
        match self.store.save(&next).await {
            Ok(()) => {}
            Err(StoreError::Conflict) => {
                // Take the other window's list, so the next try builds on it.
                *current = self.store.load().await?;
                self.revision.send_modify(|r| *r += 1);
                return Err(StoreError::Conflict.into());
            }
            Err(e) => return Err(e.into()),
        }
        *current = next.clone();
        self.revision.send_modify(|r| *r += 1);
        Ok(next)
    }

    /// Two `git -C <folder>` calls: the top level, then the branch. Any
    /// failure, a missing `git` included, gives `None`.
    async fn git(&self, host: &HostRef, path: &HostPath) -> Option<GitInfo> {
        let root = self
            .git_line(host, path, &["rev-parse", "--show-toplevel"])
            .await?;
        let root = HostPath::parse(path.family(), &root).ok()?;
        let branch = self
            .git_line(host, path, &["symbolic-ref", "--short", "-q", "HEAD"])
            .await
            .filter(|b| b.chars().count() <= MAX_BRANCH);
        Some(GitInfo { root, branch })
    }

    /// The first line `git -C <path> <args>` prints, when it exits 0 with
    /// all its output and the line is text without control characters.
    async fn git_line(&self, host: &HostRef, path: &HostPath, git_args: &[&str]) -> Option<String> {
        // `path` is absolute, so it can never be read as an option.
        let mut command = vec!["git".to_owned(), "-C".to_owned(), path.as_str().to_owned()];
        command.extend(git_args.iter().map(|a| (*a).to_owned()));
        let output = self
            .exec
            .run(
                host,
                ExecRequest::new(command).limited(GIT_OUTPUT, GIT_TIMEOUT),
            )
            .await
            .ok()?;
        if output.code != Some(0) || output.truncated {
            return None;
        }
        let text = std::str::from_utf8(&output.stdout).ok()?;
        let line = text.lines().next()?.trim_end_matches('\r');
        (!line.is_empty() && !line.chars().any(char::is_control)).then(|| line.to_owned())
    }
}

#[cfg(test)]
mod tests;
