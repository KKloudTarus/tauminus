// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Offers once, at the first start of a build with a new data folder, to
//! copy the data of another Tauminus build (Studio or the official app) on
//! this computer: settings, hosts, projects, the vault, saved tabs and
//! layouts, history and recordings. The other build keeps its own copy.
//!
//! It runs before any store opens. The source folder's lock is taken for the
//! copy, so a running build is never copied mid-write. Files this build
//! already made move to `before-import`, so a fresh `state.db` and an
//! imported WAL are never mixed; a failed copy puts them back.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use tauri::{AppHandle, Runtime};

use crate::lifecycle::{DataFolder, claim_data_folder};

/// Data folders of the builds this one may import from, newest first by use.
const KNOWN: [(&str, &str); 2] = [
    ("io.github.auzema.tauminus.studio", "Tauminus Studio"),
    ("io.github.kkloudtarus.tauminus", "Tauminus"),
];
/// Written once the offer is answered, so it is made only once.
const MARKER: &str = "data-import.txt";
const BACKUP: &str = "before-import";
/// What a used data folder holds; a folder without any of them is fresh.
const USED: [&str; 4] = ["hosts.json", "projects.json", "settings.json", "vault.json"];
/// Never copied: the cloud sync device identity must stay one per install.
const SKIP_DIRS: [&str; 1] = ["sync"];
/// Local-data folders worth copying (full command outputs, with history).
const LOCAL_DIRS: [&str; 1] = ["outputs"];

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Source {
    pub config: PathBuf,
    pub local: PathBuf,
    pub name: &'static str,
}

fn is_used(dir: &Path) -> bool {
    USED.iter().any(|name| dir.join(name).is_file())
}

fn last_use(dir: &Path) -> Option<std::time::SystemTime> {
    [
        "state.db-wal",
        "state.db",
        "projects.json",
        "settings.json",
        "hosts.json",
    ]
    .iter()
    .filter_map(|name| fs::metadata(dir.join(name)).and_then(|m| m.modified()).ok())
    .max()
}

/// The folder to offer, if this build's folder is fresh and was never asked.
pub(crate) fn source_for(config_dir: &Path, local_dir: &Path) -> Option<Source> {
    if config_dir.join(MARKER).exists() || is_used(config_dir) {
        return None;
    }
    let own = config_dir.file_name()?;
    KNOWN
        .iter()
        .filter(|(id, _)| own.to_str() != Some(*id))
        .map(|(id, name)| Source {
            config: config_dir.with_file_name(id),
            local: local_dir.with_file_name(id),
            name,
        })
        .filter(|s| is_used(&s.config) || s.config.join("state.db").is_file())
        .max_by_key(|s| last_use(&s.config))
}

/// Locks belong to a process; SQLite rebuilds a `-shm` index from the WAL.
fn skipped(name: &str) -> bool {
    is_lock(name) || name.ends_with("-shm") || name == MARKER || name == BACKUP
}

fn is_lock(name: &str) -> bool {
    Path::new(name)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("lock"))
}

/// Copies regular files and folders only: a link could point anywhere.
fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let name = entry.file_name();
        let kind = entry.file_type()?;
        if name.to_str().is_some_and(skipped) {
            continue;
        }
        if kind.is_dir() {
            copy_tree(&entry.path(), &to.join(&name))?;
        } else if kind.is_file() {
            fs::copy(entry.path(), to.join(&name))?;
        }
    }
    Ok(())
}

fn entries(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| !(n == BACKUP || is_lock(n)))
        {
            out.push(path);
        }
    }
    Ok(out)
}

fn copy_config(source: &Path, config_dir: &Path) -> io::Result<()> {
    fs::create_dir_all(config_dir)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name();
        let kind = entry.file_type()?;
        if name
            .to_str()
            .is_some_and(|n| skipped(n) || SKIP_DIRS.contains(&n))
        {
            continue;
        }
        if kind.is_dir() {
            copy_tree(&entry.path(), &config_dir.join(&name))?;
        } else if kind.is_file() {
            fs::copy(entry.path(), config_dir.join(&name))?;
        }
    }
    Ok(())
}

/// Copies `source` into this build's folders, which the caller holds.
pub(crate) fn import(source: &Source, config_dir: &Path, local_dir: &Path) -> io::Result<()> {
    let backup = config_dir.join(BACKUP);
    if backup.exists() {
        fs::remove_dir_all(&backup)?;
    }
    fs::create_dir_all(&backup)?;
    let own = entries(config_dir)?;
    for path in &own {
        fs::rename(path, backup.join(path.file_name().unwrap_or_default()))?;
    }
    let copied = copy_config(&source.config, config_dir).and_then(|()| {
        for dir in LOCAL_DIRS {
            let from = source.local.join(dir);
            if from.is_dir() {
                copy_tree(&from, &local_dir.join(dir))?;
            }
        }
        Ok(())
    });
    if let Err(error) = copied {
        // Back to this build's own files: no half-copied state is opened.
        for path in entries(config_dir)? {
            if path.is_dir() {
                fs::remove_dir_all(&path)?;
            } else {
                fs::remove_file(&path)?;
            }
        }
        for path in entries(&backup)? {
            fs::rename(&path, config_dir.join(path.file_name().unwrap_or_default()))?;
        }
        return Err(error);
    }
    fs::write(
        config_dir.join(MARKER),
        format!("imported from {}\n", source.config.display()),
    )
}

fn mark_declined(config_dir: &Path) {
    if let Err(error) = fs::write(config_dir.join(MARKER), "declined\n") {
        tracing::warn!(%error, "could not record the declined data import");
    }
}

/// Shows the offer when there is one; `true` then, and the launch waits for
/// the answer, after which the app restarts on its (imported) data.
pub(crate) fn offer<R: Runtime>(app: &AppHandle<R>, config_dir: &Path, local_dir: &Path) -> bool {
    use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};

    let Some(source) = source_for(config_dir, local_dir) else {
        return false;
    };
    let lock = match claim_data_folder(&source.config) {
        DataFolder::Held(lock) => lock,
        DataFolder::Taken => {
            app.dialog()
                .message(format!(
                    "{0} is open. To bring its settings, hosts, projects and saved tabs here, close {0} and open Tauminus again.",
                    source.name
                ))
                .title("Import from another Tauminus")
                .kind(MessageDialogKind::Info)
                .show(|_| {});
            return false;
        }
        DataFolder::Unlockable(error) => {
            tracing::warn!(%error, path = %source.config.display(), "cannot lock the data to import");
            return false;
        }
    };
    let (config_dir, local_dir) = (config_dir.to_owned(), local_dir.to_owned());
    let handle = app.clone();
    app.dialog()
        .message(format!(
            "Tauminus found the data of {} on this computer. Import its settings, hosts, projects, vault, saved tabs, history and recordings? {} keeps its own copy.",
            source.name, source.name
        ))
        .title("Import from another Tauminus")
        .kind(MessageDialogKind::Info)
        .buttons(MessageDialogButtons::OkCancelCustom(
            "Import".into(),
            "Start fresh".into(),
        ))
        .show(move |yes| {
            if yes {
                if let Err(error) = import(&source, &config_dir, &local_dir) {
                    tracing::error!(%error, "data import failed; this build's own data stays");
                    mark_declined(&config_dir);
                }
            } else {
                mark_declined(&config_dir);
            }
            drop(lock);
            handle.restart();
        });
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn a_fresh_folder_takes_the_studio_data_and_keeps_its_own_aside() {
        let root = tempfile::tempdir().unwrap();
        let (roaming, local) = (root.path().join("roaming"), root.path().join("local"));
        let studio = roaming.join("io.github.auzema.tauminus.studio");
        let own = roaming.join("io.github.kkloudtarus.tauminus");
        let own_local = local.join("io.github.kkloudtarus.tauminus");
        write(&studio.join("state.db"), "studio db");
        write(&studio.join("state.db-wal"), "studio wal");
        write(&studio.join("projects.json"), "{}");
        write(&studio.join("projects.json.lock"), "");
        write(&studio.join("instance.lock"), "");
        write(&studio.join("worktree-machines/a/b.json"), "nested");
        write(&studio.join("sync/device"), "identity");
        write(
            &local.join("io.github.auzema.tauminus.studio/outputs/1.out"),
            "out",
        );
        write(
            &local.join("io.github.auzema.tauminus.studio/EBWebView/x"),
            "cache",
        );
        write(&own.join("state.db"), "fresh db");
        write(&own.join("state.db-shm"), "fresh shm");
        write(&own.join("instance.lock"), "");

        let source = source_for(&own, &own_local).expect("the Studio folder is offered");
        assert_eq!(source.name, "Tauminus Studio");
        import(&source, &own, &own_local).unwrap();

        let read = |p: PathBuf| fs::read_to_string(p).unwrap();
        assert_eq!(read(own.join("state.db")), "studio db");
        assert_eq!(read(own.join("state.db-wal")), "studio wal");
        // The fresh WAL index must not sit beside the imported database.
        assert!(!own.join("state.db-shm").exists());
        assert_eq!(read(own.join("before-import/state.db")), "fresh db");
        assert_eq!(read(own.join("worktree-machines/a/b.json")), "nested");
        assert_eq!(read(own_local.join("outputs/1.out")), "out");
        assert!(!own.join("projects.json.lock").exists());
        assert!(!own.join("sync").exists());
        assert!(!own_local.join("EBWebView").exists());
        assert!(own.join("instance.lock").exists());
        // Asked once: the marker and the imported data both stop a second offer.
        assert!(source_for(&own, &own_local).is_none());
        assert!(
            studio.join("state.db").exists(),
            "the source keeps its copy"
        );
    }

    #[test]
    fn a_used_or_answered_folder_or_one_with_nothing_to_import_gets_no_offer() {
        let root = tempfile::tempdir().unwrap();
        let studio = root.path().join("io.github.auzema.tauminus.studio");
        let own = root.path().join("io.github.kkloudtarus.tauminus");
        let local = root.path().join("local");
        fs::create_dir_all(&own).unwrap();
        assert!(source_for(&own, &local).is_none(), "nothing to import");
        write(&studio.join("settings.json"), "{}");
        assert!(source_for(&own, &local).is_some());
        mark_declined(&own);
        assert!(source_for(&own, &local).is_none(), "declined once");
        fs::remove_file(own.join(MARKER)).unwrap();
        write(&own.join("hosts.json"), "{}");
        assert!(source_for(&own, &local).is_none(), "already used");
        // Studio is offered the official app's data the same way.
        let fresh_studio = studio.with_file_name("io.github.auzema.tauminus.studio");
        fs::remove_dir_all(&fresh_studio).unwrap();
        fs::create_dir_all(&fresh_studio).unwrap();
        assert_eq!(
            source_for(&fresh_studio, &local).map(|s| s.name),
            Some("Tauminus")
        );
    }
}
