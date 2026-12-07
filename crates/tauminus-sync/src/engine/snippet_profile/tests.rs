// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::super::{Remote, create, join};
use crate::seal::Kdf;
use crate::target::{Folder, Target as _, parse_object};
use std::fs;
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use tauminus_app::ports::{SnippetStore, SyncData, SyncPart, SyncRemote};
use tauminus_domain::{Label, Library, Snippet, SnippetId};
use tauminus_store::JsonSnippetStore;

fn previous(binary: &Path, root: &Path, profile: &Path, phase: &str) -> Command {
    let mut command = Command::new(binary);
    command
        .args([
            "--ignored",
            "--exact",
            "engine::tests::previous_snippet_client",
            "--nocapture",
        ])
        .env("TAUMINUS_SNIPPET_ROOT", root)
        .env("TAUMINUS_SNIPPET_PROFILE", profile)
        .env("TAUMINUS_SNIPPET_PHASE", phase);
    command
}

#[expect(
    clippy::disallowed_methods,
    reason = "collects the previous test binary and its assertion output"
)]
fn finish(command: &mut Command) {
    let output = command.output().unwrap();
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn hold_old_publication(binary: &Path, root: &Path, dir: &Path) -> Child {
    let mut child = previous(binary, root, dir, "hold")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    while output.read_line(&mut line).unwrap() != 0 {
        if line.contains("SNIPPET_PUBLICATION_STAGED") {
            child.stdout = Some(output.into_inner());
            return child;
        }
        line.clear();
    }
    panic!(
        "old process did not reach staged publication: {:?}",
        child.wait()
    );
}

fn snippet(id: &str, body: &str) -> Snippet {
    Snippet::new(
        SnippetId::parse(id).unwrap(),
        Label::parse(id).unwrap(),
        None,
        body.into(),
    )
    .unwrap()
}

fn assert_contents(library: &Library, description: &str) {
    let ids: Vec<_> = library.snippets().map(|s| s.id.to_string()).collect();
    assert_eq!(ids, ["described", "first"]);
    let added = library
        .get(&SnippetId::parse("described").unwrap())
        .unwrap();
    assert_eq!(added.description(), description);
    assert_eq!(added.body(), "new body");
}

async fn observe(folder: &Arc<Folder>, profile: PathBuf, description: &str) {
    let observer = Remote::new(
        folder.clone(),
        join(&**folder, "correct horse").unwrap(),
        profile,
    );
    let result = observer.merge(SyncData::default()).await.unwrap();
    assert_contents(&result.data.snippets, description);
    assert_eq!(result.data.identities.len(), 0);
}

#[tokio::test]
#[ignore = "ci/certificate-rollback.sh supplies the compiled old client"]
async fn both_clients_keep_the_upgraded_library() {
    let binary = PathBuf::from(std::env::var_os("TAUMINUS_PREVIOUS_SYNC_TEST").unwrap());
    for (case, description) in [
        ("plain", ""),
        ("description", "project note"),
        ("staged", "project note"),
        ("restored", ""),
        ("restored-description", "project note"),
        ("credential", ""),
    ] {
        let root =
            std::env::temp_dir().join(format!("tauminus-snippet-{}-{}", std::process::id(), case));
        fs::create_dir(&root).unwrap();
        let profile = root.join("profile");
        let folder = Arc::new(Folder::new(root.join("target")));
        let key = create(&*folder, "correct horse", Kdf::LEAST).unwrap();
        finish(&mut previous(
            &binary,
            &root,
            &profile,
            if case == "credential" {
                "init-credential"
            } else {
                "init"
            },
        ));
        let mut names = folder
            .list()
            .unwrap()
            .into_iter()
            .filter(|n| parse_object(n).is_some());
        let predecessor = names.next().unwrap();
        assert!(names.next().is_none());
        let restored = root.join("restored");
        if case.starts_with("restored") {
            fs::create_dir(&restored).unwrap();
            for file in fs::read_dir(&profile).unwrap() {
                let file = file.unwrap();
                fs::copy(file.path(), restored.join(file.file_name())).unwrap();
            }
        }
        let mut held = (case == "staged").then(|| hold_old_publication(&binary, &root, &profile));
        let store = JsonSnippetStore::for_config(&profile).await.unwrap();
        let seed = store.load().await.unwrap();
        assert!(seed.get(&SnippetId::parse("removed").unwrap()).is_some());
        let library = Library::new(vec![
            snippet("first", "original"),
            snippet("described", "new body")
                .with_description(description.into())
                .unwrap(),
        ])
        .unwrap();
        store.save(&library).await.unwrap();
        let remote = Remote::new(folder.clone(), key, profile.join("state"));
        let merged = remote
            .merge(SyncData {
                snippets: library,
                ..SyncData::default()
            })
            .await
            .unwrap();
        assert_contents(&merged.data.snippets, description);
        store.save(&merged.data.snippets).await.unwrap();
        let local = fs::read(profile.join("snippets-v2.json")).unwrap();
        for part in [
            SyncPart::Hosts,
            SyncPart::Projects,
            SyncPart::Snippets,
            SyncPart::Identities,
        ] {
            remote.adopt(part).await.unwrap();
        }
        remote.publish().await.unwrap();
        assert!(!folder.list().unwrap().contains(&predecessor));
        assert_eq!(fs::read(profile.join("snippets-v2.json")).unwrap(), local);
        observe(&folder, root.join("observer-before"), description).await;
        if let Some(mut child) = held.take() {
            child.stdin.take().unwrap().write_all(b"x").unwrap();
            assert!(child.wait_with_output().unwrap().status.success());
        } else {
            finish(&mut previous(
                &binary,
                &root,
                if case.starts_with("restored") {
                    &restored
                } else {
                    &profile
                },
                if description.is_empty() {
                    "edit"
                } else {
                    "refuse"
                },
            ));
        }
        assert_eq!(fs::read(profile.join("snippets-v2.json")).unwrap(), local);
        assert_contents(&store.load().await.unwrap(), description);
        observe(&folder, root.join("observer-after"), description).await;
        fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test]
async fn a_header_only_legacy_backup_recovers_its_published_snippets() {
    let root = std::env::temp_dir().join(format!("tauminus-snippet-header-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let folder = Arc::new(Folder::new(root.join("target")));
    let key = create(&*folder, "correct horse", Kdf::LEAST).unwrap();
    let path = root.join("state");
    let old = Remote::at_profile(folder.clone(), key, path.clone());
    old.merge(SyncData {
        snippets: Library::new(vec![snippet("saved", "body")]).unwrap(),
        ..SyncData::default()
    })
    .await
    .unwrap();
    for part in [
        SyncPart::Hosts,
        SyncPart::Projects,
        SyncPart::Snippets,
        SyncPart::Identities,
    ] {
        old.adopt(part).await.unwrap();
    }
    old.publish().await.unwrap();
    fs::remove_file(path.with_extension("doc")).unwrap();
    let recovered = Remote::new(
        folder.clone(),
        join(&*folder, "correct horse").unwrap(),
        path,
    );
    let merged = recovered.merge(SyncData::default()).await.unwrap();
    assert_eq!(
        merged
            .data
            .snippets
            .get(&SnippetId::parse("saved").unwrap())
            .unwrap()
            .body(),
        "body"
    );
    fs::remove_dir_all(root).unwrap();
}
