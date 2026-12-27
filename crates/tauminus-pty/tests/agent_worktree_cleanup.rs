// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The end of an agent's task checkout, on real repositories: what it keeps, and when.

#![cfg(unix)]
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
use tauminus_app::{AgentWorktreeEnd, HostBook, Projects, TaskWorktreeError};
use tauminus_domain::{
    HostPath, HostRef, Inventory, OsFamily, Project, ProjectId, ProjectList, ProjectOrigin,
};
use tauminus_pty::LocalHost;
use tokio::process::Command;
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

struct NoHosts;

impl HostStore for NoHosts {
    fn load(&self) -> BoxFuture<'_, Result<(Inventory, StoreVersion), StoreError>> {
        Box::pin(async { Ok((Inventory::default(), StoreVersion(None))) })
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

/// Every folder on this computer is there and readable.
struct AnyFolder;

impl HostFolders for AnyFolder {
    fn family<'a>(&'a self, _: &'a HostRef) -> BoxFuture<'a, Result<OsFamily, FolderProblem>> {
        Box::pin(async { Ok(OsFamily::Posix) })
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

/// This computer, with `hook` called as each request is about to run: a writer that acts
/// at the moment Git is dispatched.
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
            let inner = self.inner.bind(host, live_only).await?;
            let hook = Arc::clone(&self.hook);
            Ok(Arc::new(WatchedBound { inner, hook }) as Arc<dyn BoundHostExec>)
        })
    }
}

struct WatchedBound {
    inner: Arc<dyn BoundHostExec>,
    hook: Hook,
}

impl BoundHostExec for WatchedBound {
    fn ssh_connection_generation(&self) -> Option<u64> {
        self.inner.ssh_connection_generation()
    }

    fn run_worktree_setup_guarded(
        &self,
        request: ExecRequest,
        directory: String,
        identity: DirIdentity,
        dispatch: LocalSetupDispatch,
    ) -> BoxFuture<'_, Result<ExecOutput, ExecError>> {
        (self.hook)(&request);
        self.inner
            .run_worktree_setup_guarded(request, directory, identity, dispatch)
    }

    fn default_git_ignore(&self) -> BoxFuture<'_, Result<Option<String>, ExecError>> {
        self.inner.default_git_ignore()
    }

    fn pending_resolution(&self) -> Option<watch::Receiver<bool>> {
        self.inner.pending_resolution()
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
        self.inner.git_config_pin(path)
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

    fn has_folder_links<'a>(&'a self, folder: &'a str) -> BoxFuture<'a, Result<bool, ExecError>> {
        self.inner.has_folder_links(folder)
    }

    fn run_cancellable(
        &self,
        request: ExecRequest,
        cancel: Option<watch::Receiver<bool>>,
    ) -> BoxFuture<'_, Result<ExecOutput, ExecError>> {
        (self.hook)(&request);
        self.inner.run_cancellable(request, cancel)
    }

    fn run_cancellable_guarded(
        &self,
        request: ExecRequest,
        cancel: Option<watch::Receiver<bool>>,
        dispatch: LocalSetupDispatch,
    ) -> BoxFuture<'_, Result<ExecOutput, ExecError>> {
        (self.hook)(&request);
        self.inner
            .run_cancellable_guarded(request, cancel, dispatch)
    }

    fn run_git_branch_merge(
        &self,
        request: ExecRequest,
        common: String,
        destination: String,
    ) -> BoxFuture<'_, Result<ExecOutput, ExecError>> {
        (self.hook)(&request);
        self.inner
            .run_git_branch_merge(request, common, destination)
    }

    fn run_git_branch_merge_guarded(
        &self,
        request: ExecRequest,
        common: String,
        destination: String,
        dispatch: LocalSetupDispatch,
    ) -> BoxFuture<'_, Result<ExecOutput, ExecError>> {
        (self.hook)(&request);
        self.inner
            .run_git_branch_merge_guarded(request, common, destination, dispatch)
    }

    fn run_git_transport(
        &self,
        request: ExecRequest,
        common: String,
        sha256: bool,
        dispatch: Option<LocalSetupDispatch>,
    ) -> BoxFuture<'_, Result<ExecOutput, ExecError>> {
        (self.hook)(&request);
        self.inner
            .run_git_transport(request, common, sha256, dispatch)
    }

    fn run_worktree_move(
        &self,
        request: ExecRequest,
        git_dir: String,
    ) -> BoxFuture<'_, Result<ExecOutput, ExecError>> {
        (self.hook)(&request);
        self.inner.run_worktree_move(request, git_dir)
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
    scratch: PathBuf,
    repo: PathBuf,
    folder: HostPath,
    projects: Projects,
}

/// A saved project of a repository with one commit that ignores `.env`, and `Projects`
/// that run Git through `hook`.
async fn fixture(hook: impl Fn(&ExecRequest) + Send + Sync + 'static) -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let scratch = std::fs::canonicalize(tmp.path()).unwrap();
    let repo = scratch.join("repo");
    std::fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]).await;
    std::fs::write(repo.join(".gitignore"), ".env\n").unwrap();
    std::fs::write(repo.join("file.txt"), "one\n").unwrap();
    git(&repo, &["add", "."]).await;
    git(&repo, &["commit", "-qm", "base"]).await;
    let projects = Projects::open(
        Arc::new(MemoryProjects::default()),
        Arc::new(AnyFolder),
        Arc::new(Watched {
            inner: LocalHost::new(),
            hook: Arc::new(hook),
        }),
        Arc::new(HostBook::open(Arc::new(NoHosts)).await.unwrap()),
        None,
    )
    .await
    .unwrap();
    let folder = HostPath::parse(OsFamily::Posix, repo.to_str().unwrap()).unwrap();
    projects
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
        scratch,
        repo,
        folder,
        projects,
    }
}

#[tokio::test]
async fn an_ignored_file_written_as_the_removal_starts_keeps_the_checkout() {
    let armed = Arc::new(AtomicBool::new(false));
    let late = Arc::new(Mutex::new(PathBuf::new()));
    let hook = {
        let (armed, late) = (Arc::clone(&armed), Arc::clone(&late));
        move |request: &ExecRequest| {
            let moves = has(request, "move") || has(request, "remove");
            if has(request, "worktree") && moves && armed.swap(false, Ordering::SeqCst) {
                let checkout = late.lock().unwrap().clone();
                std::fs::write(checkout.join(".env"), "SECRET=1\n").unwrap();
            }
        }
    };
    let f = fixture(hook).await;
    let made = f
        .projects
        .create_agent_worktree(&f.folder, Some("late"), "1a2b3c4d")
        .await
        .unwrap();
    let checkout = PathBuf::from(made.tree.path.as_str());
    *late.lock().unwrap() = checkout.clone();
    armed.store(true, Ordering::SeqCst);

    let end = f.projects.finish_agent_worktree(&made).await;

    match end {
        AgentWorktreeEnd::Kept { path, branch, why } => {
            assert_eq!(path, made.tree.path);
            assert_eq!(branch, "task/late");
            assert!(matches!(why, TaskWorktreeError::Dirty), "{why}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        std::fs::read_to_string(checkout.join(".env")).unwrap(),
        "SECRET=1\n"
    );
    assert_eq!(
        git(
            &f.repo,
            &["branch", "--format=%(refname:short)", "--list", "task/late"]
        )
        .await,
        "task/late"
    );
    assert!(
        git(&f.repo, &["worktree", "list"])
            .await
            .contains(checkout.to_str().unwrap())
    );
}

#[tokio::test]
async fn a_branch_checked_out_in_another_worktree_is_kept() {
    let f = fixture(|_| {}).await;
    let made = f
        .projects
        .create_agent_worktree(&f.folder, Some("shared"), "1a2b3c4d")
        .await
        .unwrap();
    let other = f.scratch.join("other");
    git(
        &f.repo,
        &[
            "worktree",
            "add",
            "--force",
            other.to_str().unwrap(),
            "task/shared",
        ],
    )
    .await;

    let end = f.projects.finish_agent_worktree(&made).await;

    match end {
        AgentWorktreeEnd::Kept { path, branch, why } => {
            assert_eq!(path, made.tree.path);
            assert_eq!(branch, "task/shared");
            assert!(matches!(why, TaskWorktreeError::BranchInUse), "{why}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        git(&other, &["rev-parse", "--verify", "HEAD"]).await,
        made.base
    );
    assert_eq!(
        git(
            &f.repo,
            &[
                "branch",
                "--format=%(refname:short)",
                "--list",
                "task/shared"
            ]
        )
        .await,
        "task/shared"
    );
}

#[tokio::test]
async fn a_branch_switched_to_just_before_its_deletion_is_kept() {
    let armed = Arc::new(AtomicBool::new(false));
    let repo = Arc::new(Mutex::new(PathBuf::new()));
    let hook = {
        let (armed, repo) = (Arc::clone(&armed), Arc::clone(&repo));
        move |request: &ExecRequest| {
            let delete = has(request, "branch") || has(request, "update-ref");
            if delete && has(request, "-d") && armed.swap(false, Ordering::SeqCst) {
                let repo = repo.lock().unwrap().clone();
                git_sync(&repo, &["switch", "-q", "task/switch"]);
            }
        }
    };
    let f = fixture(hook).await;
    let made = f
        .projects
        .create_agent_worktree(&f.folder, Some("switch"), "1a2b3c4d")
        .await
        .unwrap();
    repo.lock().unwrap().clone_from(&f.repo);
    armed.store(true, Ordering::SeqCst);

    let end = f.projects.finish_agent_worktree(&made).await;

    match end {
        AgentWorktreeEnd::BranchLeft { branch, .. } => assert_eq!(branch, "task/switch"),
        other => panic!("{other:?}"),
    }
    let head = git(&f.repo, &["symbolic-ref", "HEAD"]).await;
    assert_eq!(head, "refs/heads/task/switch");
    assert_eq!(
        git(&f.repo, &["rev-parse", "--verify", "HEAD"]).await,
        made.base
    );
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
