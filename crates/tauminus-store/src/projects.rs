// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The `projects.json` format, version 1 (ADR 0042). As with hosts, an older
//! build refuses a newer file instead of dropping what it does not know.
//!
//! A path carries its OS family in its first character, so the file holds no
//! separate field for it: `/` is POSIX, a drive letter or `\\` is Windows.

use serde::{Deserialize, Serialize};
use tauminus_domain::{
    HOME_ID, HostId, HostPath, HostRef, Label, Project, ProjectId, ProjectList, ProjectOrigin,
};

pub(crate) const VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    version: u32,
    #[serde(default)]
    projects: Vec<ProjectRecord>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProjectRecord {
    id: String,
    host: HostRecord,
    path: String,
    name: String,
    origin: OriginRecord,
    order: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
enum HostRecord {
    Local,
    Saved { id: String },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
enum OriginRecord {
    Manual,
    Herdr { space: String },
    AssignSession,
}

/// O(n + total path length).
pub(crate) fn to_json(list: &ProjectList) -> Result<Vec<u8>, serde_json::Error> {
    let file = File {
        version: VERSION,
        projects: list
            .iter()
            .map(|p| ProjectRecord {
                id: p.id.to_string(),
                host: match &p.host {
                    HostRef::Local => HostRecord::Local,
                    HostRef::Saved(id) => HostRecord::Saved { id: id.to_string() },
                },
                path: p.path.as_str().to_owned(),
                name: p.name.as_str().to_owned(),
                origin: match &p.origin {
                    ProjectOrigin::Manual => OriginRecord::Manual,
                    ProjectOrigin::Herdr { space } => OriginRecord::Herdr {
                        space: space.clone(),
                    },
                    ProjectOrigin::AssignSession => OriginRecord::AssignSession,
                },
                order: p.order,
            })
            .collect(),
    };
    let mut bytes = serde_json::to_vec_pretty(&file)?;
    bytes.push(b'\n');
    Ok(bytes)
}

/// Checks every project as the domain does: ids, paths, names, limits.
/// O(n log n + total path length).
pub(crate) fn from_json(bytes: &[u8]) -> Result<ProjectList, String> {
    let file: File = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    if file.version != VERSION {
        return Err(format!(
            "it is version {}, and this build reads version {VERSION}; update Tauminus",
            file.version
        ));
    }
    let err = |what: &str, e: &dyn std::fmt::Display| format!("{what}: {e}");
    let projects = file
        .projects
        .into_iter()
        .map(|r| {
            let id = ProjectId::parse(&r.id).map_err(|e| err("project id", &e))?;
            if id.as_str() == HOME_ID {
                return Err(err("project id", &"home is reserved"));
            }
            let host = match r.host {
                HostRecord::Local => HostRef::Local,
                HostRecord::Saved { id } => {
                    HostRef::Saved(HostId::parse(&id).map_err(|e| err("project host", &e))?)
                }
            };
            Ok(Project {
                id,
                host,
                path: HostPath::parse_stored(&r.path).map_err(|e| err("project path", &e))?,
                name: Label::parse(&r.name).map_err(|e| err("project name", &e))?,
                origin: match r.origin {
                    OriginRecord::Manual => ProjectOrigin::Manual,
                    OriginRecord::Herdr { space } => {
                        ProjectOrigin::herdr(&space).map_err(|e| err("project origin", &e))?
                    }
                    OriginRecord::AssignSession => ProjectOrigin::AssignSession,
                },
                order: r.order,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    ProjectList::new(projects).map_err(|e| e.to_string())
}
