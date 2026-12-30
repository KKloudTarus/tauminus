// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

#![allow(
    clippy::disallowed_methods,
    reason = "the hooks run inside Git requests and use blocking calls on purpose"
)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use tauminus_app::ports::{
    BoundHostExec, BoxFuture, DirIdentity, ExecError, ExecOutput, ExecRequest, FolderProblem,
    FolderScan, GitIndexFingerprint, HostExec, HostFolders, HostStore, LocalSetupDispatch, PathPin,
    PinnedFile, ProjectStore, StoreError, StoreLock, StoreVersion,
};
use tauminus_app::{HostBook, Projects, TaskWorktreeError};
use tauminus_domain::{
    Host, HostId, HostName, HostPath, HostRef, Inventory, Label, OsFamily, Project, ProjectId,
    ProjectList, ProjectOrigin,
};
use tauminus_pty::LocalHost;
use tokio::sync::watch;

#[derive(Default)]
struct MemoryProjects {
    saved: Mutex<ProjectList>,
    next: AtomicUsize,
}

impl ProjectStore for MemoryProjects {
    fn read_committed(&self) -> BoxFuture<'_, Result<ProjectList, StoreError>> {
        Box::pin(async { Ok(self.saved.lock().unwrap().clone()) })
    }

    fn hold_project<'a>(
        &'a self,
        id: &'a ProjectId,
    ) -> BoxFuture<'a, Result<(StoreLock, Option<Project>), StoreError>> {
        let project = self.saved.lock().unwrap().get(id).cloned();
        Box::pin(async move { Ok((Box::new(()) as _, project)) })
    }

    fn hold_membership<'a>(
        &'a self,
        id: &'a ProjectId,
    ) -> BoxFuture<'a, Result<(StoreLock, bool), StoreError>> {
        let present = self.saved.lock().unwrap().get(id).is_some();
        Box::pin(async move { Ok((Box::new(()) as _, present)) })
    }

    fn load(&self) -> BoxFuture<'_, Result<ProjectList, StoreError>> {
        Box::pin(async { Ok(self.saved.lock().unwrap().clone()) })
    }

    fn save<'a>(&'a self, projects: &'a ProjectList) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            *self.saved.lock().unwrap() = projects.clone();
            Ok(())
        })
    }

    fn new_id(&self) -> String {
        format!("p{}", self.next.fetch_add(1, Ordering::Relaxed))
    }
}

struct SavedHost;

impl HostStore for SavedHost {
    fn load(&self) -> BoxFuture<'_, Result<(Inventory, StoreVersion), StoreError>> {
        let host = Host::new(
            HostId::parse("saved").unwrap(),
            Label::parse("saved").unwrap(),
            HostName::parse("saved.example.com").unwrap(),
        );
        Box::pin(async move {
            Ok((
                Inventory::new(vec![], vec![host]).unwrap(),
                StoreVersion(None),
            ))
        })
    }

    fn save<'a>(
        &'a self,
        _: &'a Inventory,
        _: StoreVersion,
    ) -> BoxFuture<'a, Result<StoreVersion, StoreError>> {
        Box::pin(async { Ok(StoreVersion(None)) })
    }

    fn new_id(&self) -> String {
        "x".to_owned()
    }
}

fn family() -> OsFamily {
    if cfg!(windows) {
        OsFamily::Windows
    } else {
        OsFamily::Posix
    }
}

struct AnyFolder;

impl HostFolders for AnyFolder {
    fn family<'a>(&'a self, _: &'a HostRef) -> BoxFuture<'a, Result<OsFamily, FolderProblem>> {
        Box::pin(async { Ok(family()) })
    }

    fn probe<'a>(
        &'a self,
        _: &'a HostRef,
        path: &'a HostPath,
    ) -> BoxFuture<'a, Result<(), FolderProblem>> {
        let found = Path::new(path.as_str()).is_dir();
        Box::pin(async move { found.then_some(()).ok_or(FolderProblem::Missing) })
    }

    fn home<'a>(&'a self, _: &'a HostRef) -> BoxFuture<'a, Result<HostPath, FolderProblem>> {
        Box::pin(async { Err(FolderProblem::Missing) })
    }

    fn list<'a>(
        &'a self,
        _: &'a HostRef,
        _: &'a HostPath,
    ) -> BoxFuture<'a, Result<FolderScan, FolderProblem>> {
        Box::pin(async { Ok(FolderScan::default()) })
    }
}

type Hook = Arc<dyn Fn(&ExecRequest) + Send + Sync>;

struct Watched {
    inner: LocalHost,
    hook: Hook,
}

impl HostExec for Watched {
    fn run<'a>(
        &'a self,
        host: &'a HostRef,
        request: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecOutput, ExecError>> {
        (self.hook)(&request);
        self.inner.run(host, request)
    }

    fn bind<'a>(
        &'a self,
        host: &'a HostRef,
        live_only: bool,
    ) -> BoxFuture<'a, Result<Arc<dyn BoundHostExec>, ExecError>> {
        Box::pin(async move {
            let inner = self.inner.bind(&HostRef::Local, live_only).await?;
            let generation = (*host != HostRef::Local).then_some(1);
            let hook = Arc::clone(&self.hook);
            Ok(Arc::new(WatchedBound {
                generation,
                inner,
                hook,
            }) as Arc<dyn BoundHostExec>)
        })
    }
}

/// This computer checks a saved host's config pin as a file's.
fn locally_pinned(mut request: ExecRequest) -> ExecRequest {
    for pin in &mut request.pins {
        if let PathPin::RemoteGitConfig { path, id, sha256 } = pin {
            *pin = PathPin::FileSnapshot {
                path: path.clone(),
                id: *id,
                sha256: sha256.clone(),
            };
        }
    }
    request
}

struct WatchedBound {
    generation: Option<u64>,
    inner: Arc<dyn BoundHostExec>,
    hook: Hook,
}

impl BoundHostExec for WatchedBound {
    fn ssh_connection_generation(&self) -> Option<u64> {
        self.generation
    }

    fn run_worktree_setup_guarded(
        &self,
        request: ExecRequest,
        directory: String,
        identity: DirIdentity,
        dispatch: LocalSetupDispatch,
    ) -> BoxFuture<'_, Result<ExecOutput, ExecError>> {
        (self.hook)(&request);
        self.inner.run_worktree_setup_guarded(
            locally_pinned(request),
            directory,
            identity,
            dispatch,
        )
    }

    fn default_git_ignore(&self) -> BoxFuture<'_, Result<Option<String>, ExecError>> {
        self.inner.default_git_ignore()
    }

    fn dir_identity<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Option<DirIdentity>, ExecError>> {
        self.inner.dir_identity(path)
    }

    fn fingerprint_git_index<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<GitIndexFingerprint, ExecError>> {
        self.inner.fingerprint_git_index(path)
    }

    fn git_config_pin<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<PathPin, ExecError>> {
        (self.hook)(&ExecRequest::new(vec!["pin-config".into()]));
        Box::pin(async move {
            let file = self.inner.inspect_file(path).await?.unwrap();
            Ok(PathPin::RemoteGitConfig {
                path: path.into(),
                id: file.id,
                sha256: tauminus_app::ports::sha256_hex(&file.bytes),
            })
        })
    }

    fn inspect_file<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Option<PinnedFile>, ExecError>> {
        self.inner.inspect_file(path)
    }

    fn path_absent<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<bool, ExecError>> {
        self.inner.path_absent(path)
    }

    fn run_cancellable(
        &self,
        request: ExecRequest,
        cancel: Option<watch::Receiver<bool>>,
    ) -> BoxFuture<'_, Result<ExecOutput, ExecError>> {
        (self.hook)(&request);
        Box::pin(async move {
            self.inner
                .run_cancellable(locally_pinned(request), cancel)
                .await
        })
    }
}

fn git_sync(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

async fn git(dir: &Path, args: &[&str]) -> String {
    let dir = dir.to_owned();
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    tokio::task::spawn_blocking(move || {
        git_sync(&dir, &args.iter().map(String::as_str).collect::<Vec<_>>())
    })
    .await
    .unwrap()
}

fn has(request: &ExecRequest, word: &str) -> bool {
    request.argv.iter().any(|arg| arg == word)
}

struct Fixture {
    _scratch: tempfile::TempDir,
    repo: PathBuf,
    folder: HostPath,
    projects: Projects,
    project: ProjectId,
}

async fn registered(repo: &Path, path: &Path) -> bool {
    let line = format!("worktree {}", path.to_str().unwrap().replace('\\', "/"));
    git(repo, &["worktree", "list", "--porcelain"])
        .await
        .lines()
        .any(|found| found == line)
}

async fn fixture(hook: impl Fn(&ExecRequest) + Send + Sync + 'static) -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let scratch = std::fs::canonicalize(tmp.path()).unwrap();
    // Git does not take the `\\?\` form Windows gives.
    let scratch = PathBuf::from(scratch.to_str().unwrap().trim_start_matches(r"\\?\"));
    let repo = scratch.join("repo");
    std::fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]).await;
    std::fs::write(repo.join(".gitignore"), ".env\n").unwrap();
    std::fs::write(repo.join("file.txt"), "one\n").unwrap();
    git(&repo, &["add", "."]).await;
    git(&repo, &["commit", "-qm", "base"]).await;
    let hosts = Arc::new(HostBook::open(Arc::new(SavedHost)).await.unwrap());
    let projects = Projects::open(
        Arc::new(MemoryProjects::default()),
        Arc::new(AnyFolder),
        Arc::new(Watched {
            inner: LocalHost::new(),
            hook: Arc::new(hook),
        }),
        hosts,
        None,
    )
    .await
    .unwrap();
    let folder = HostPath::parse(family(), repo.to_str().unwrap()).unwrap();
    let added = projects
        .add(
            HostRef::Local,
            repo.to_str().unwrap(),
            None,
            ProjectOrigin::Manual,
        )
        .await
        .unwrap();
    Fixture {
        _scratch: tmp,
        repo,
        folder,
        projects,
        project: added.project.id,
    }
}

#[tokio::test]
async fn a_saved_host_runs_approved_setup_only_while_its_commands_stay() {
    for changed in [false, true] {
        let created = Arc::new(Mutex::new(None::<PathBuf>));
        let ran = Arc::new(AtomicBool::new(false));
        let hook = {
            let (created, ran) = (Arc::clone(&created), Arc::clone(&ran));
            move |request: &ExecRequest| {
                if has(request, "worktree") && has(request, "add") {
                    *created.lock().unwrap() = Some(folder_of(request));
                } else if has(request, "pin-config")
                    && let Some(repo) = created.lock().unwrap().take()
                    && changed
                {
                    git_sync(&repo, &["config", "tauminus.worktreeSetup", "[]"]);
                }
                if has(request, "setup-marker") {
                    ran.store(true, Ordering::SeqCst);
                }
            }
        };
        let f = fixture(hook).await;
        let host = HostRef::Saved(HostId::parse("saved").unwrap());
        let root = f.folder.as_str();
        let saved = f
            .projects
            .add(host.clone(), root, None, ProjectOrigin::Manual)
            .await
            .unwrap()
            .project;
        let command = if cfg!(windows) {
            r#"["C:/unused.exe","setup-marker"]"#
        } else {
            r#"["/unused","setup-marker"]"#
        };
        git(&f.repo, &["config", "tauminus.worktreeSetup", command]).await;
        git(&f.repo, &["branch", "source"]).await;
        git(&f.repo, &["branch", "--set-upstream-to=source"]).await;
        git(&f.repo, &["config", "branch.autoSetupMerge", "inherit"]).await;
        let (origin, commands) = f
            .projects
            .remote_worktree_setup(&saved.id, root, &host)
            .await
            .unwrap();
        let commands = commands.unwrap();
        let (tree, setup) = f
            .projects
            .create_remote_with_setup(&saved.id, root, &host, "review", &origin, Some(&commands))
            .await
            .unwrap();
        // The command does not exist, so it fails also when it is run.
        assert!(setup.is_err());
        assert_eq!(ran.load(Ordering::SeqCst), !changed, "{setup:?}");
        let path = Path::new(tree.path.as_str());
        assert!(registered(&f.repo, path).await);
        assert!(tree.identity.is_some());
        assert_eq!(git(path, &["branch", "--show-current"]).await, tree.branch);
        let upstream = ["rev-parse", "--abbrev-ref", "@{upstream}"];
        assert_eq!(git(path, &upstream).await, "source");
    }
}

#[tokio::test]
async fn a_saved_host_names_the_new_folder_when_its_source_switched() {
    for switched in [false, true] {
        let created = Arc::new(Mutex::new(None::<PathBuf>));
        let hook = {
            let created = Arc::clone(&created);
            move |request: &ExecRequest| {
                if has(request, "worktree") && has(request, "add") {
                    *created.lock().unwrap() = Some(folder_of(request));
                } else if has(request, "--git-dir")
                    && let Some(repo) = created.lock().unwrap().take()
                    && switched
                {
                    git_sync(&repo, &["switch", "-q", "source"]);
                }
            }
        };
        let f = fixture(hook).await;
        let host = HostRef::Saved(HostId::parse("saved").unwrap());
        let root = f.folder.as_str();
        let saved = f
            .projects
            .add(host.clone(), root, None, ProjectOrigin::Manual)
            .await
            .unwrap()
            .project;
        git(&f.repo, &["branch", "source"]).await;
        git(&f.repo, &["branch", "--set-upstream-to=source"]).await;
        git(&f.repo, &["config", "branch.autoSetupMerge", "inherit"]).await;
        let origin = f
            .projects
            .remote_worktree_source(&saved.id, root, &host)
            .await
            .unwrap();
        let made = f
            .projects
            .create_remote_task_worktree(&saved.id, root, &host, "plain", &origin)
            .await;
        assert!(created.lock().unwrap().is_none(), "the check did not run");
        let path = match made {
            Ok(tree) if !switched => tree.path.to_string(),
            Err(TaskWorktreeError::Interrupted { path, .. }) if switched => path,
            other => panic!("{switched}: {other:?}"),
        };
        assert!(registered(&f.repo, Path::new(&path)).await);
    }
}

#[tokio::test]
async fn a_symbolic_ref_made_after_the_name_check_is_not_written_through() {
    let checked = Arc::new(AtomicBool::new(false));
    let repo = Arc::new(Mutex::new(PathBuf::new()));
    let hook = {
        let (checked, repo) = (Arc::clone(&checked), Arc::clone(&repo));
        move |request: &ExecRequest| {
            if checked.swap(false, Ordering::SeqCst) {
                let repo = repo.lock().unwrap().clone();
                git_sync(
                    &repo,
                    &["symbolic-ref", "refs/heads/task/cart", "refs/heads/victim"],
                );
            }
            if has(request, "branch") && has(request, "--list") {
                checked.store(true, Ordering::SeqCst);
            }
        }
    };
    let f = fixture(hook).await;
    repo.lock().unwrap().clone_from(&f.repo);

    let made = f
        .projects
        .create_agent_worktree(&f.folder, Some("cart"), "1a2b3c4d")
        .await;

    assert!(made.is_err(), "{made:?}");
    let victim = std::process::Command::new("git")
        .current_dir(&f.repo)
        .args(["show-ref", "--verify", "--quiet", "refs/heads/victim"])
        .status()
        .unwrap();
    assert!(
        !victim.success(),
        "the ref was written through the symbolic ref"
    );
}

fn folder_of(request: &ExecRequest) -> PathBuf {
    let mut words = request.argv.iter().skip_while(|word| *word != "-C");
    words.nth(1).unwrap().into()
}

#[tokio::test]
async fn a_new_branch_switched_to_before_its_checkout_is_added_stays() {
    let f = fixture(|request| {
        if has(request, "worktree") && has(request, "add") {
            git_sync(&folder_of(request), &["switch", "-q", "-c", "task/taken"]);
        }
    })
    .await;
    let base = git(&f.repo, &["rev-parse", "HEAD"]).await;
    let made = f
        .projects
        .create_agent_worktree(&f.folder, Some("taken"), "1a2b3c4d")
        .await;

    let Err(error @ TaskWorktreeError::Interrupted { .. }) = made else {
        panic!("{made:?}");
    };
    assert!(error.to_string().contains("task/taken"), "{error}");
    assert_eq!(
        git(&f.repo, &["symbolic-ref", "HEAD"]).await,
        "refs/heads/task/taken"
    );
    assert_eq!(git(&f.repo, &["rev-parse", "--verify", "HEAD"]).await, base);
}

async fn fixture_with_history(hook: impl Fn(&ExecRequest) + Send + Sync + 'static) -> Fixture {
    let f = fixture(hook).await;
    for message in ["second", "third"] {
        git(&f.repo, &["commit", "-qm", message, "--allow-empty"]).await;
    }
    f
}

#[tokio::test]
async fn a_branch_moved_before_its_checkout_is_made_stops_both_callers() {
    let armed = Arc::new(Mutex::new(None::<(PathBuf, String)>));
    let hook = {
        let armed = Arc::clone(&armed);
        move |request: &ExecRequest| {
            if has(request, "worktree")
                && has(request, "add")
                && let Some((repo, branch)) = armed.lock().unwrap().take()
            {
                git_sync(&repo, &["branch", "-f", &branch, "HEAD~2"]);
            }
        }
    };
    let f = fixture_with_history(hook).await;
    let older = git(&f.repo, &["rev-parse", "HEAD~2"]).await;
    for name in ["agent", "task"] {
        let branch = format!("task/{name}");
        *armed.lock().unwrap() = Some((f.repo.clone(), branch.clone()));
        let made = if name == "agent" {
            f.projects
                .create_agent_worktree(&f.folder, Some(name), "1a2b3c4d")
                .await
                .map(|made| made.tree)
        } else {
            f.projects
                .create_task_worktree(&f.project, f.folder.as_str(), name)
                .await
        };

        let Err(TaskWorktreeError::Interrupted {
            branch: reported,
            path,
            ..
        }) = made
        else {
            panic!("{name}: {made:?}");
        };
        assert_eq!(reported, branch);
        assert!(!Path::new(&path).exists());
        assert_eq!(git(&f.repo, &["rev-parse", &branch]).await, older);
        assert!(!registered(&f.repo, Path::new(&path)).await);
    }
}

#[tokio::test]
async fn b1228_a_checkout_detached_at_its_commit_is_not_reported_made() {
    let armed = Arc::new(AtomicBool::new(false));
    let hook = {
        let armed = Arc::clone(&armed);
        move |request: &ExecRequest| {
            if has(request, "--symbolic-full-name") && armed.swap(false, Ordering::SeqCst) {
                git_sync(&folder_of(request), &["switch", "-q", "--detach", "HEAD"]);
            }
        }
    };
    let f = fixture(hook).await;
    armed.store(true, Ordering::SeqCst);

    let made = f
        .projects
        .create_agent_worktree(&f.folder, Some("loose"), "1a2b3c4d")
        .await;

    assert!(!armed.load(Ordering::SeqCst), "the hook did not run");
    let Err(TaskWorktreeError::Interrupted { branch, .. }) = made else {
        panic!("{made:?}");
    };
    assert_eq!(branch, "task/loose");
    assert_eq!(
        git(&f.repo, &["rev-parse", "--verify", "refs/heads/task/loose"]).await,
        git(&f.repo, &["rev-parse", "HEAD"]).await
    );
}

#[tokio::test]
async fn upstream_settings_written_as_the_agent_checkout_is_added_stop_it() {
    let f = fixture(|request| {
        if has(request, "worktree") && has(request, "add") && has(request, "task/late") {
            let repo = folder_of(request);
            for (key, value) in [("remote", "."), ("merge", "refs/heads/main")] {
                git_sync(
                    &repo,
                    &["config", &format!("branch.task/late.{key}"), value],
                );
            }
        }
    })
    .await;
    let made = f
        .projects
        .create_agent_worktree(&f.folder, Some("late"), "1a2b3c4d")
        .await;
    let Err(TaskWorktreeError::Interrupted { branch, path, .. }) = made else {
        panic!("{made:?}")
    };
    assert_eq!(branch, "task/late");
    assert!(registered(&f.repo, Path::new(&path)).await);
}

#[tokio::test]
async fn upstream_settings_only_the_new_branch_includes_stop_an_agent() {
    let f = fixture(|_| {}).await;
    let included = f.repo.join(".git/cart.config");
    std::fs::write(
        &included,
        "[branch \"task/cart\"]\n\tremote = .\n\tmerge = refs/heads/main\n",
    )
    .unwrap();
    let key = "includeIf.onbranch:task/cart.path";
    git(&f.repo, &["config", key, "cart.config"]).await;

    let made = f
        .projects
        .create_agent_worktree(&f.folder, Some("cart"), "1a2b3c4d")
        .await;

    let Err(error) = made else { panic!("{made:?}") };
    let TaskWorktreeError::Interrupted { branch, path, .. } = &error else {
        panic!("{error:?}")
    };
    assert_eq!(branch, "task/cart");
    assert!(registered(&f.repo, Path::new(path)).await);
    let message = error.to_string();
    assert!(
        message.contains(branch) && message.contains(path),
        "{message}"
    );
    f.projects
        .create_agent_worktree(&f.folder, Some("other"), "1a2b3c4d")
        .await
        .unwrap();
}
