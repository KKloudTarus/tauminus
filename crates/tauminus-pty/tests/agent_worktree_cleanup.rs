// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The end of an agent's task checkout, on real repositories: what it keeps, and when.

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

fn family() -> OsFamily {
    if cfg!(windows) {
        OsFamily::Windows
    } else {
        OsFamily::Posix
    }
}

/// Every folder on this computer is there and readable.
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

const EMPTIED: &str = "remove-emptied-checkout";
/// The hook's name for the host taking Git's index lock.
const LOCKED: &str = "create-lock-file";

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

    fn check_locked_index(
        &self,
        request: ExecRequest,
        lock: String,
    ) -> BoxFuture<'_, Result<(ExecOutput, StoreLock), ExecError>> {
        (self.hook)(&ExecRequest::new(vec![LOCKED.into(), lock.clone()]));
        (self.hook)(&request);
        Box::pin(async move {
            let checked = self.inner.check_locked_index(request, lock).await?;
            (self.hook)(&ExecRequest::new(vec!["index-checked".into()]));
            tokio::task::yield_now().await;
            Ok(checked)
        })
    }

    fn redirect_emptied_checkout(
        &self,
        admin: String,
        old: String,
        new: String,
        pins: Vec<PathPin>,
    ) -> BoxFuture<'_, Result<(DirIdentity, StoreLock), ExecError>> {
        self.inner.redirect_emptied_checkout(admin, old, new, pins)
    }

    fn remove_emptied_checkout<'a>(
        &'a self,
        folder: &'a str,
        identity: DirIdentity,
        aside: &'a str,
    ) -> BoxFuture<'a, Result<bool, ExecError>> {
        // No Git request: the hook is told in the form of one.
        (self.hook)(&ExecRequest::new(vec![EMPTIED.into(), folder.into()]));
        self.inner.remove_emptied_checkout(folder, identity, aside)
    }

    fn create_lock_file<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<bool, ExecError>> {
        (self.hook)(&ExecRequest::new(vec![LOCKED.into(), path.into()]));
        self.inner.create_lock_file(path)
    }

    fn remove_lock_file<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), ExecError>> {
        self.inner.remove_lock_file(path)
    }

    fn settle_checkout_link<'a>(
        &'a self,
        folder: &'a str,
        aside: &'a str,
        restore: bool,
    ) -> BoxFuture<'a, Result<(), ExecError>> {
        self.inner.settle_checkout_link(folder, aside, restore)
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

/// The first step of deleting a task branch: `update-ref -d` once, `branch -m` now.
fn deletes(request: &ExecRequest) -> bool {
    let words = |words: &[&str]| words.iter().all(|word| has(request, word));
    words(&["update-ref", "-d"]) || words(&["branch", "-m"])
}

fn deleting_private(request: &ExecRequest) -> Option<&str> {
    let input = std::str::from_utf8(request.stdin.as_deref()?).ok()?;
    let line = input
        .lines()
        .find_map(|s| s.strip_prefix("delete refs/heads/"))?;
    Some(line.split_once(' ')?.0)
}

struct Fixture {
    _scratch: tempfile::TempDir,
    scratch: PathBuf,
    repo: PathBuf,
    folder: HostPath,
    projects: Projects,
    project: ProjectId,
}

/// Whether `repo` still has a worktree at `path`. Git prints forward slashes on Windows too.
async fn registered(repo: &Path, path: &Path) -> bool {
    let line = format!("worktree {}", path.to_str().unwrap().replace('\\', "/"));
    git(repo, &["worktree", "list", "--porcelain"])
        .await
        .lines()
        .any(|found| found == line)
}

/// A saved project of a repository with one commit that ignores `.env`, and `Projects`
/// that run Git through `hook`.
async fn fixture(hook: impl Fn(&ExecRequest) + Send + Sync + 'static) -> Fixture {
    fixture_of("sha1", hook).await
}

async fn fixture_of(format: &str, hook: impl Fn(&ExecRequest) + Send + Sync + 'static) -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let scratch = std::fs::canonicalize(tmp.path()).unwrap();
    // Git does not take the `\\?\` form Windows gives.
    let scratch = PathBuf::from(scratch.to_str().unwrap().trim_start_matches(r"\\?\"));
    let repo = scratch.join("repo");
    std::fs::create_dir(&repo).unwrap();
    let format = format!("--object-format={format}");
    git(&repo, &["init", "-q", "-b", "main", &format]).await;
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
        scratch,
        repo,
        folder,
        projects,
        project: added.project.id,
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
    assert!(registered(&f.repo, &checkout).await);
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
async fn a_branch_checked_out_under_another_case_is_kept() {
    let f = fixture(|_| {}).await;
    let made = f
        .projects
        .create_agent_worktree(&f.folder, Some("cart"), "1a2b3c4d")
        .await
        .unwrap();
    let other = f.scratch.join("other");
    let other_path = other.to_str().unwrap();
    git(&f.repo, &["worktree", "add", "--detach", other_path]).await;
    // On Windows `task/Cart` is the same ref file as `task/cart`.
    git(&other, &["symbolic-ref", "HEAD", "refs/heads/task/Cart"]).await;

    let end = f.projects.finish_agent_worktree(&made).await;

    let AgentWorktreeEnd::Kept { why, .. } = end else {
        panic!("{end:?}");
    };
    assert!(matches!(why, TaskWorktreeError::BranchInUse), "{why}");
    let branch = ["rev-parse", "--verify", "refs/heads/task/cart"];
    assert_eq!(git(&f.repo, &branch).await, made.base);
    if cfg!(windows) {
        let head = ["rev-parse", "--verify", "HEAD"];
        assert_eq!(git(&other, &head).await, made.base);
    }
}

#[tokio::test]
async fn a_branch_switched_to_just_before_its_deletion_is_kept() {
    let armed = Arc::new(AtomicBool::new(false));
    let repo = Arc::new(Mutex::new(PathBuf::new()));
    let hook = {
        let (armed, repo) = (Arc::clone(&armed), Arc::clone(&repo));
        move |request: &ExecRequest| {
            if deletes(request) && armed.swap(false, Ordering::SeqCst) {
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

/// The folder a Git request runs in.
fn folder_of(request: &ExecRequest) -> PathBuf {
    let mut words = request.argv.iter().skip_while(|word| *word != "-C");
    words.nth(1).unwrap().into()
}

#[tokio::test]
async fn an_ignored_file_written_at_any_step_of_the_removal_survives() {
    // Where each step finds the checkout it works on.
    type Step = fn(&ExecRequest) -> Option<PathBuf>;
    let steps: [(&str, Step); 3] = [
        ("tracked-files", |request| {
            (has(request, "read-tree") && has(request, "-u")).then(|| folder_of(request))
        }),
        ("folder", |request| {
            has(request, EMPTIED).then(|| PathBuf::from(&request.argv[1]))
        }),
        ("record", |request| {
            (has(request, "worktree") && has(request, "remove"))
                .then(|| request.argv.last().unwrap().into())
        }),
    ];
    for (name, step) in steps {
        let armed = Arc::new(AtomicBool::new(false));
        let hook = {
            let armed = Arc::clone(&armed);
            move |request: &ExecRequest| {
                if let Some(folder) = step(request)
                    && armed.swap(false, Ordering::SeqCst)
                {
                    // The folder is gone by the last step: a writer makes it again.
                    std::fs::create_dir_all(&folder).unwrap();
                    std::fs::write(folder.join(".env"), "SECRET=1\n").unwrap();
                }
            }
        };
        let f = fixture(hook).await;
        let made = f
            .projects
            .create_agent_worktree(&f.folder, Some(name), "1a2b3c4d")
            .await
            .unwrap();
        let checkout = PathBuf::from(made.tree.path.as_str());
        armed.store(true, Ordering::SeqCst);

        let end = f.projects.finish_agent_worktree(&made).await;

        assert!(
            !armed.load(Ordering::SeqCst),
            "{name}: the step did not run"
        );
        let AgentWorktreeEnd::Kept { path, branch, why } = end else {
            panic!("{name}: {end:?}");
        };
        assert_eq!(path, made.tree.path, "{name}");
        assert_eq!(branch, format!("task/{name}"));
        let expected = if name == "record" {
            matches!(why, TaskWorktreeError::Remove)
        } else {
            matches!(why, TaskWorktreeError::Dirty)
        };
        assert!(expected, "{name}: {why:?}");
        assert_eq!(
            std::fs::read_to_string(checkout.join(".env")).unwrap(),
            "SECRET=1\n",
            "{name}"
        );
        // The checkout is whole again, at its commit and with nothing else changed.
        assert_eq!(
            git(&checkout, &["status", "--porcelain", "--ignored"]).await,
            "!! .env",
            "{name}"
        );
        assert_eq!(
            git(&checkout, &["rev-parse", "--verify", "HEAD"]).await,
            made.base
        );
        assert!(registered(&f.repo, &checkout).await, "{name}");
        let mut beside: Vec<_> = std::fs::read_dir(&f.scratch)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        beside.sort();
        assert_eq!(beside, ["repo".to_owned(), format!("repo-task-{name}")]);
    }
}

#[tokio::test]
async fn a_checkout_without_work_is_removed_whatever_its_files_are_like() {
    for format in ["sha1", "sha256"] {
        let f = fixture_of(format, |_| {}).await;
        std::fs::create_dir(f.repo.join("sub")).unwrap();
        std::fs::write(f.repo.join("sub").join("in.txt"), "two\n").unwrap();
        git(&f.repo, &["add", "sub"]).await;
        // A submodule that was never set up: an empty folder in each checkout.
        let base = git(&f.repo, &["rev-parse", "HEAD"]).await;
        let link = format!("160000,{base},module");
        git(&f.repo, &["update-index", "--add", "--cacheinfo", &link]).await;
        git(&f.repo, &["commit", "-qm", "more"]).await;
        let made = f
            .projects
            .create_agent_worktree(&f.folder, Some("clean"), "1a2b3c4d")
            .await
            .unwrap();
        let checkout = PathBuf::from(made.tree.path.as_str());
        std::fs::create_dir_all(checkout.join("empty").join("deeper")).unwrap();
        let read_only = checkout.join("sub").join("in.txt");
        let mut permissions = std::fs::metadata(&read_only).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&read_only, permissions).unwrap();
        // Written again as it was: only its time says so.
        let same = std::fs::read(checkout.join("file.txt")).unwrap();
        let written = std::fs::File::options()
            .write(true)
            .open(checkout.join("file.txt"))
            .unwrap();
        written
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(3600))
            .unwrap();
        drop(written);
        assert_eq!(std::fs::read(checkout.join("file.txt")).unwrap(), same);

        let end = f.projects.finish_agent_worktree(&made).await;

        assert!(
            matches!(end, AgentWorktreeEnd::Removed),
            "{format}: {end:?}"
        );
        assert!(!checkout.exists());
        assert!(!registered(&f.repo, &checkout).await);
        assert_eq!(git(&f.repo, &["branch", "--list", "task/clean"]).await, "");
        // The repository and nothing left beside it.
        assert_eq!(std::fs::read_dir(&f.scratch).unwrap().count(), 1);
    }
}

#[tokio::test]
async fn a_file_in_a_submodule_folder_keeps_the_checkout() {
    let f = fixture(|_| {}).await;
    let base = git(&f.repo, &["rev-parse", "HEAD"]).await;
    let link = format!("160000,{base},module");
    git(&f.repo, &["update-index", "--add", "--cacheinfo", &link]).await;
    git(&f.repo, &["commit", "-qm", "module"]).await;
    let made = f
        .projects
        .create_agent_worktree(&f.folder, Some("module"), "1a2b3c4d")
        .await
        .unwrap();
    let checkout = PathBuf::from(made.tree.path.as_str());
    // Git's status says nothing about it.
    let kept = checkout.join("module").join("notes.txt");
    std::fs::write(&kept, "work").unwrap();

    let end = f.projects.finish_agent_worktree(&made).await;

    assert!(matches!(end, AgentWorktreeEnd::Kept { .. }), "{end:?}");
    assert_eq!(std::fs::read_to_string(kept).unwrap(), "work");
    assert!(checkout.join("file.txt").is_file());
    assert!(registered(&f.repo, &checkout).await);
}

#[tokio::test]
async fn a_branch_moved_back_just_before_its_deletion_is_kept() {
    let armed = Arc::new(AtomicBool::new(false));
    let repo = Arc::new(Mutex::new(PathBuf::new()));
    let hook = {
        let (armed, repo) = (Arc::clone(&armed), Arc::clone(&repo));
        move |request: &ExecRequest| {
            if deletes(request) && armed.swap(false, Ordering::SeqCst) {
                let repo = repo.lock().unwrap().clone();
                git_sync(&repo, &["branch", "-f", "task/back", "HEAD~1"]);
            }
        }
    };
    let f = fixture(hook).await;
    git(&f.repo, &["commit", "-qm", "second", "--allow-empty"]).await;
    let made = f
        .projects
        .create_agent_worktree(&f.folder, Some("back"), "1a2b3c4d")
        .await
        .unwrap();
    repo.lock().unwrap().clone_from(&f.repo);
    armed.store(true, Ordering::SeqCst);

    let end = f.projects.finish_agent_worktree(&made).await;

    let AgentWorktreeEnd::BranchLeft { branch, .. } = end else {
        panic!("{end:?}");
    };
    assert_eq!(branch, "task/back");
    assert_eq!(
        git(&f.repo, &["rev-parse", "--verify", "refs/heads/task/back"]).await,
        git(&f.repo, &["rev-parse", "--verify", "HEAD~1"]).await
    );
}

#[tokio::test]
async fn a_new_branch_switched_to_before_its_checkout_is_added_stays() {
    let armed = Arc::new(AtomicBool::new(false));
    let repo = Arc::new(Mutex::new(PathBuf::new()));
    let hook = {
        let (armed, repo) = (Arc::clone(&armed), Arc::clone(&repo));
        move |request: &ExecRequest| {
            if has(request, "worktree")
                && has(request, "add")
                && armed.swap(false, Ordering::SeqCst)
            {
                let repo = repo.lock().unwrap().clone();
                git_sync(&repo, &["switch", "-q", "task/taken"]);
            }
        }
    };
    let f = fixture(hook).await;
    let base = git(&f.repo, &["rev-parse", "HEAD"]).await;
    repo.lock().unwrap().clone_from(&f.repo);
    armed.store(true, Ordering::SeqCst);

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

/// Another path to `target`: a junction on Windows, which needs no extra rights.
fn link_folder(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    assert!(
        std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .args([link, target])
            .status()
            .unwrap()
            .success()
    );
}

#[tokio::test]
async fn the_host_removes_only_an_emptied_checkout_and_no_file() {
    let tmp = tempfile::tempdir().unwrap();
    let folder = tmp.path().join("checkout");
    let deeper = folder.join("empty").join("deeper");
    std::fs::create_dir_all(&deeper).unwrap();
    std::fs::write(folder.join(".git"), "gitdir: elsewhere\n").unwrap();
    let target = tmp.path().join("target");
    std::fs::create_dir(&target).unwrap();
    let aside = tmp.path().join("checkout.link");
    let host = LocalHost::new().bind(&HostRef::Local, false).await.unwrap();
    let (path, kept) = (folder.to_str().unwrap(), aside.to_str().unwrap());
    let identity = host.dir_identity(path).await.unwrap().unwrap();
    let another = host
        .dir_identity(target.to_str().unwrap())
        .await
        .unwrap()
        .unwrap();
    let whole = || std::fs::read_to_string(folder.join(".git")).unwrap() == "gitdir: elsewhere\n";

    let refused = host.remove_emptied_checkout(path, another, kept).await;
    assert!(refused.is_err(), "{refused:?}");
    assert!(whole() && deeper.is_dir());

    let file = deeper.join("late");
    std::fs::write(&file, "late").unwrap();
    let held = host.remove_emptied_checkout(path, identity, kept).await;
    assert!(!held.unwrap());
    assert!(whole() && file.is_file() && !aside.exists());
    std::fs::remove_file(&file).unwrap();

    // A link stays, and nothing is removed through it.
    std::fs::create_dir_all(target.join("inside")).unwrap();
    let link = folder.join("link");
    link_folder(&target, &link);
    let held = host.remove_emptied_checkout(path, identity, kept).await;
    assert!(!held.unwrap());
    assert!(whole() && target.join("inside").is_dir());
    #[cfg(unix)]
    std::fs::remove_file(&link).unwrap();
    #[cfg(windows)]
    std::fs::remove_dir(&link).unwrap();

    std::fs::write(&aside, "someone's").unwrap();
    let refused = host.remove_emptied_checkout(path, identity, kept).await;
    assert!(refused.is_err(), "{refused:?}");
    assert!(whole());
    assert_eq!(std::fs::read_to_string(&aside).unwrap(), "someone's");
    std::fs::remove_file(&aside).unwrap();

    let removed = host.remove_emptied_checkout(path, identity, kept).await;
    assert!(removed.unwrap());
    assert!(!folder.exists() && aside.is_file());

    // A `.git` that someone made meanwhile is not replaced.
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join(".git"), "someone's").unwrap();
    let refused = host.settle_checkout_link(path, kept, true).await;
    assert!(refused.is_err(), "{refused:?}");
    assert_eq!(
        std::fs::read_to_string(folder.join(".git")).unwrap(),
        "someone's"
    );
    std::fs::remove_file(folder.join(".git")).unwrap();
    std::fs::remove_dir(&folder).unwrap();
    host.settle_checkout_link(path, kept, true).await.unwrap();
    assert!(whole() && !aside.exists());
}

/// Git without the test's identity: the answer, for a command that may fail.
fn git_status(dir: &Path, args: &[&str]) -> std::process::Output {
    std::process::Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap()
}

/// The fixture with two more commits, so `HEAD~2` exists.
async fn fixture_with_history(hook: impl Fn(&ExecRequest) + Send + Sync + 'static) -> Fixture {
    let f = fixture(hook).await;
    for message in ["second", "third"] {
        git(&f.repo, &["commit", "-qm", message, "--allow-empty"]).await;
    }
    f
}

#[tokio::test]
async fn a_change_staged_after_the_files_are_taken_out_keeps_the_checkout() {
    // 1: waiting for the request that takes the files out, 2: for the one after it.
    let state = Arc::new(AtomicUsize::new(0));
    let folder = Arc::new(Mutex::new(PathBuf::new()));
    let hook = {
        let (state, folder) = (Arc::clone(&state), Arc::clone(&folder));
        move |request: &ExecRequest| {
            if has(request, "read-tree") && has(request, "-u") {
                if state
                    .compare_exchange(1, 2, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    *folder.lock().unwrap() = folder_of(request);
                }
            } else if state
                .compare_exchange(2, 3, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                // A change staged, and its working copy gone again.
                let checkout = folder.lock().unwrap().clone();
                std::fs::write(checkout.join("file.txt"), "edit\n").unwrap();
                git_sync(&checkout, &["add", "file.txt"]);
                std::fs::remove_file(checkout.join("file.txt")).unwrap();
            }
        }
    };
    let f = fixture(hook).await;
    let made = f
        .projects
        .create_agent_worktree(&f.folder, Some("staged"), "1a2b3c4d")
        .await
        .unwrap();
    let checkout = PathBuf::from(made.tree.path.as_str());
    state.store(1, Ordering::SeqCst);

    let end = f.projects.finish_agent_worktree(&made).await;

    assert_eq!(state.load(Ordering::SeqCst), 3, "the change was not staged");
    let AgentWorktreeEnd::Kept { path, branch, why } = end else {
        panic!("{end:?}");
    };
    assert_eq!(
        (path, branch.as_str()),
        (made.tree.path.clone(), "task/staged")
    );
    assert!(matches!(why, TaskWorktreeError::Dirty), "{why}");
    assert_eq!(git(&checkout, &["show", ":file.txt"]).await, "edit");
    // The lock taken for the removal is given back.
    git(&checkout, &["add", "--all"]).await;
}

#[tokio::test]
async fn nothing_can_be_staged_while_the_checkout_is_removed() {
    let armed = Arc::new(AtomicBool::new(false));
    let refused = Arc::new(Mutex::new(String::new()));
    let hook = {
        let (armed, refused) = (Arc::clone(&armed), Arc::clone(&refused));
        move |request: &ExecRequest| {
            if has(request, EMPTIED) && armed.swap(false, Ordering::SeqCst) {
                let checkout = PathBuf::from(&request.argv[1]);
                std::fs::write(checkout.join("late.txt"), "late\n").unwrap();
                let add = git_status(&checkout, &["add", "late.txt"]);
                std::fs::remove_file(checkout.join("late.txt")).unwrap();
                *refused.lock().unwrap() = if add.status.success() {
                    "staged".into()
                } else {
                    String::from_utf8_lossy(&add.stderr).into_owned()
                };
            }
        }
    };
    let f = fixture(hook).await;
    let made = f
        .projects
        .create_agent_worktree(&f.folder, Some("held"), "1a2b3c4d")
        .await
        .unwrap();
    armed.store(true, Ordering::SeqCst);

    let end = f.projects.finish_agent_worktree(&made).await;

    let refused = refused.lock().unwrap().clone();
    assert!(refused.contains("index.lock"), "{refused}");
    assert!(matches!(end, AgentWorktreeEnd::Removed), "{end:?}");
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
        // Both stay where Git made them, at the commit the branch moved to.
        let checkout = PathBuf::from(path);
        assert_eq!(git(&checkout, &["rev-parse", "HEAD"]).await, older);
        assert!(registered(&f.repo, &checkout).await, "{name}");
    }
}

#[tokio::test]
async fn a_branch_bisected_just_before_its_deletion_is_kept() {
    let armed = Arc::new(Mutex::new(None::<PathBuf>));
    let hook = {
        let armed = Arc::clone(&armed);
        move |request: &ExecRequest| {
            if deletes(request)
                && let Some(repo) = armed.lock().unwrap().take()
            {
                git_sync(&repo, &["switch", "-q", "task/triage"]);
                git_sync(&repo, &["bisect", "start", "HEAD", "HEAD~2"]);
            }
        }
    };
    let f = fixture_with_history(hook).await;
    let made = f
        .projects
        .create_agent_worktree(&f.folder, Some("triage"), "1a2b3c4d")
        .await
        .unwrap();
    *armed.lock().unwrap() = Some(f.repo.clone());

    let end = f.projects.finish_agent_worktree(&made).await;

    let AgentWorktreeEnd::BranchLeft { branch, .. } = end else {
        panic!("{end:?}");
    };
    assert_eq!(branch, "task/triage");
    git(&f.repo, &["bisect", "reset"]).await;
    let head = git(&f.repo, &["symbolic-ref", "HEAD"]).await;
    assert_eq!(head, "refs/heads/task/triage");
    assert_eq!(git(&f.repo, &["rev-parse", "HEAD"]).await, made.base);
}

#[tokio::test]
async fn a_branch_switched_to_whose_name_cannot_come_back_keeps_its_commit() {
    // 1: waiting for the deletion, 2: for the request after it.
    let state = Arc::new(AtomicUsize::new(0));
    let repo = Arc::new(Mutex::new(PathBuf::new()));
    let hook = {
        let (state, repo) = (Arc::clone(&state), Arc::clone(&repo));
        move |request: &ExecRequest| {
            let repo = repo.lock().unwrap().clone();
            if deletes(request)
                && state
                    .compare_exchange(1, 2, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
            {
                git_sync(&repo, &["switch", "-q", "task/taken"]);
            } else if state
                .compare_exchange(2, 3, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                // Held by another Git command from now on.
                let refs = repo.join(".git/refs/heads/task");
                std::fs::create_dir_all(&refs).unwrap();
                std::fs::write(refs.join("taken.lock"), "").unwrap();
            }
        }
    };
    let f = fixture(hook).await;
    let made = f
        .projects
        .create_agent_worktree(&f.folder, Some("taken"), "1a2b3c4d")
        .await
        .unwrap();
    repo.lock().unwrap().clone_from(&f.repo);
    state.store(1, Ordering::SeqCst);

    let end = f.projects.finish_agent_worktree(&made).await;

    assert_eq!(state.load(Ordering::SeqCst), 3);
    std::fs::remove_file(f.repo.join(".git/refs/heads/task/taken.lock")).unwrap();
    // The main checkout is whole, at its commit, on the branch under the name reported.
    assert_eq!(
        git(&f.repo, &["rev-parse", "--verify", "HEAD"]).await,
        made.base
    );
    assert_eq!(git(&f.repo, &["status", "--porcelain"]).await, "");
    let AgentWorktreeEnd::BranchLeft { branch, error } = end else {
        panic!("{end:?}");
    };
    assert!(branch.starts_with("tauminus-removing/taken-"), "{branch}");
    assert!(error.to_string().contains(&branch), "{error}");
    let head = git(&f.repo, &["symbolic-ref", "HEAD"]).await;
    assert_eq!(head, format!("refs/heads/{branch}"));
}

#[tokio::test]
async fn a_new_task_of_the_same_name_inherits_no_branch_config() {
    let f = fixture(|_| {}).await;
    let first = f
        .projects
        .create_agent_worktree(&f.folder, Some("cart"), "1a2b3c4d")
        .await
        .unwrap();
    git(&f.repo, &["config", "branch.task/cart.remote", "."]).await;
    git(
        &f.repo,
        &["config", "branch.task/cart.merge", "refs/heads/main"],
    )
    .await;

    let end = f.projects.finish_agent_worktree(&first).await;
    assert!(matches!(end, AgentWorktreeEnd::Removed), "{end:?}");
    let private = git_status(
        &f.repo,
        &[
            "config",
            "--name-only",
            "--get-regexp",
            "^branch\\.tauminus-removing/",
        ],
    );
    assert_eq!(private.status.code(), Some(1));
    assert_eq!(String::from_utf8_lossy(&private.stdout), "");
    let second = f
        .projects
        .create_agent_worktree(&f.folder, Some("cart"), "1a2b3c4d")
        .await
        .unwrap();

    let config = git_status(
        &f.repo,
        &["config", "--get-regexp", "^branch\\.task/cart\\."],
    );
    assert_eq!(String::from_utf8_lossy(&config.stdout), "");
    let checkout = PathBuf::from(second.tree.path.as_str());
    let upstream = git_status(&checkout, &["rev-parse", "--abbrev-ref", "@{upstream}"]);
    assert!(!upstream.status.success());
}

// b1228: expected red if the reported name is gone
#[tokio::test]
async fn b1228_a_private_branch_renamed_away_before_its_check_is_reported_where_it_is() {
    let state = Arc::new(AtomicUsize::new(0));
    let repo = Arc::new(Mutex::new(PathBuf::new()));
    let hook = {
        let (state, repo) = (Arc::clone(&state), Arc::clone(&repo));
        move |request: &ExecRequest| {
            if has(request, "rev-parse")
                && let Some(private) = request.argv.iter().find_map(|word| {
                    word.strip_prefix("refs/heads/")?
                        .strip_suffix("^{commit}")
                        .filter(|name| name.starts_with("tauminus-removing/"))
                })
                && state
                    .compare_exchange(1, 2, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
            {
                let repo = repo.lock().unwrap().clone();
                git_sync(&repo, &["branch", "-m", private, "task/stolen"]);
            }
        }
    };
    let f = fixture(hook).await;
    let made = f
        .projects
        .create_agent_worktree(&f.folder, Some("away"), "1a2b3c4d")
        .await
        .unwrap();
    repo.lock().unwrap().clone_from(&f.repo);
    state.store(1, Ordering::SeqCst);

    let end = f.projects.finish_agent_worktree(&made).await;

    assert_eq!(state.load(Ordering::SeqCst), 2, "the hook did not run");
    let AgentWorktreeEnd::BranchLeft { branch, .. } = end else {
        panic!("{end:?}");
    };
    let check = git_status(
        &f.repo,
        &["rev-parse", "--verify", &format!("refs/heads/{branch}")],
    );
    assert!(
        check.status.success(),
        "{branch}: {}",
        String::from_utf8_lossy(&check.stderr)
    );
}

#[tokio::test]
async fn b1228_a_private_branch_checked_out_before_its_deletion_gets_its_name_back() {
    let armed = Arc::new(AtomicBool::new(false));
    let repo = Arc::new(Mutex::new(PathBuf::new()));
    let other_dir = Arc::new(Mutex::new(PathBuf::new()));
    let hook = {
        let (armed, repo, other_dir) = (
            Arc::clone(&armed),
            Arc::clone(&repo),
            Arc::clone(&other_dir),
        );
        move |request: &ExecRequest| {
            if let Some(private) = deleting_private(request)
                && armed.swap(false, Ordering::SeqCst)
            {
                let repo = repo.lock().unwrap().clone();
                let other = other_dir.lock().unwrap().clone();
                git_sync(
                    &repo,
                    &["worktree", "add", "-q", other.to_str().unwrap(), private],
                );
            }
        }
    };
    let f = fixture(hook).await;
    let made = f
        .projects
        .create_agent_worktree(&f.folder, Some("held"), "1a2b3c4d")
        .await
        .unwrap();
    let other = f.scratch.join("other");
    repo.lock().unwrap().clone_from(&f.repo);
    other_dir.lock().unwrap().clone_from(&other);
    armed.store(true, Ordering::SeqCst);

    let end = f.projects.finish_agent_worktree(&made).await;

    assert!(!armed.load(Ordering::SeqCst), "the hook did not run");
    let AgentWorktreeEnd::BranchLeft { branch, .. } = end else {
        panic!("{end:?}");
    };
    assert_eq!(branch, "task/held");
    assert_eq!(
        git(&f.repo, &["rev-parse", "--verify", "refs/heads/task/held"]).await,
        made.base
    );
    assert_eq!(
        git(&other, &["symbolic-ref", "HEAD"]).await,
        "refs/heads/task/held"
    );
}

#[tokio::test]
async fn bisect_without_checkout_keeps_the_operation_and_branch() {
    let f = fixture_with_history(|_| {}).await;
    for message in ["fourth", "fifth"] {
        git(&f.repo, &["commit", "-qm", message, "--allow-empty"]).await;
    }
    let made = f
        .projects
        .create_agent_worktree(&f.folder, Some("bisect"), "1a2b3c4d")
        .await
        .unwrap();
    let path = Path::new(made.tree.path.as_str());
    let admin = PathBuf::from(git(path, &["rev-parse", "--absolute-git-dir"]).await);
    git(
        path,
        &["bisect", "start", "--no-checkout", "HEAD", "HEAD~4"],
    )
    .await;
    for mark_good in [false, true] {
        if mark_good {
            git(path, &["bisect", "good"]).await;
        }
        let log = std::fs::read(admin.join("BISECT_LOG")).unwrap();
        let end = f.projects.finish_agent_worktree(&made).await;
        assert!(matches!(end, AgentWorktreeEnd::Kept { .. }), "{end:?}");
        assert_eq!(std::fs::read(admin.join("BISECT_LOG")).unwrap(), log);
        assert_eq!(git(&f.repo, &["rev-parse", "task/bisect"]).await, made.base);
        assert!(path.join("file.txt").is_file());
    }
    git(path, &["bisect", "reset"]).await;
}

#[tokio::test]
async fn kept_checkout_follows_its_registration_after_move_or_rename() {
    let f = fixture(|_| {}).await;
    let made = f
        .projects
        .create_agent_worktree(&f.folder, Some("cart"), "1a2b3c4d")
        .await
        .unwrap();
    let old = Path::new(made.tree.path.as_str());
    let new = f.scratch.join("relocated");
    git(old, &["branch", "-m", "task/newname"]).await;
    for expected in [old, new.as_path()] {
        if expected == new {
            git(
                &f.repo,
                &[
                    "worktree",
                    "move",
                    made.tree.path.as_str(),
                    new.to_str().unwrap(),
                ],
            )
            .await;
        }
        let end = f.projects.finish_agent_worktree(&made).await;
        let AgentWorktreeEnd::Kept { path, branch, .. } = end else {
            panic!("{end:?}");
        };
        assert_eq!(Path::new(path.as_str()), expected);
        assert_eq!(branch, "task/newname");
        assert_eq!(git(expected, &["rev-parse", "HEAD"]).await, made.base);
    }
}

#[tokio::test]
async fn finish_and_rollback_keep_a_checkout_carried_by_the_private_rename() {
    for rollback in [false, true] {
        for lock_name in [false, true] {
            let f = fixture(move |request| {
                if rollback && has(request, "worktree") && has(request, "add") {
                    std::fs::create_dir(folder_of(request).with_file_name("repo-task-cart"))
                        .unwrap();
                }
                if deletes(request)
                    && has(request, "task/cart")
                    && request
                        .argv
                        .last()
                        .unwrap()
                        .starts_with("tauminus-removing/")
                {
                    git_sync(
                        folder_of(request).parent().unwrap(),
                        &["switch", "-q", "task/cart"],
                    );
                }
                if lock_name
                    && has(request, "rev-parse")
                    && request
                        .argv
                        .iter()
                        .any(|s| s.starts_with("refs/heads/tauminus-removing/"))
                {
                    let refs = folder_of(request).join("refs/heads/task");
                    std::fs::create_dir_all(&refs).unwrap();
                    std::fs::write(refs.join("cart.lock"), "").unwrap();
                }
            })
            .await;
            let base = git(&f.repo, &["rev-parse", "HEAD"]).await;
            let made = f
                .projects
                .create_agent_worktree(&f.folder, Some("cart"), "1a2b3c4d")
                .await;
            let (name, message) = if rollback {
                let error = made.unwrap_err();
                let TaskWorktreeError::Interrupted { branch, .. } = &error else {
                    panic!("{error}");
                };
                (branch.clone(), error.to_string())
            } else {
                let end = f.projects.finish_agent_worktree(&made.unwrap()).await;
                let AgentWorktreeEnd::BranchLeft { branch, error } = end else {
                    panic!("{end:?}");
                };
                (branch, error.to_string())
            };
            if lock_name {
                std::fs::remove_file(f.repo.join(".git/refs/heads/task/cart.lock")).unwrap();
                assert!(name.starts_with("tauminus-removing/cart-"), "{name}");
            } else {
                assert_eq!(name, "task/cart");
            }
            assert_eq!(
                git(&f.repo, &["symbolic-ref", "--short", "HEAD"]).await,
                name
            );
            assert_eq!(git(&f.repo, &["rev-parse", "HEAD"]).await, base);
            let path = f.repo.to_str().unwrap().replace('\\', "/");
            for part in [name.as_str(), &base, "checked out in", &path] {
                assert!(message.contains(part), "{message}");
            }
        }
    }
}

#[tokio::test]
async fn finish_and_rollback_keep_a_commit_made_after_the_private_tip_read() {
    for rollback in [false, true] {
        let read = AtomicBool::new(false);
        let f = fixture(move |request| {
            if rollback && has(request, "worktree") && has(request, "add") {
                std::fs::create_dir(folder_of(request).with_file_name("repo-task-cart")).unwrap();
            }
            if deletes(request)
                && request
                    .argv
                    .last()
                    .unwrap()
                    .starts_with("tauminus-removing/")
            {
                git_sync(
                    folder_of(request).parent().unwrap(),
                    &["switch", "-q", "task/cart"],
                );
            }
            if has(request, "rev-parse")
                && request
                    .argv
                    .iter()
                    .any(|s| s.starts_with("refs/heads/tauminus-removing/"))
            {
                read.store(true, Ordering::SeqCst);
            } else if read.swap(false, Ordering::SeqCst) {
                let common = folder_of(request);
                let repo = common.parent().unwrap();
                git_sync(repo, &["commit", "--allow-empty", "-qm", "late"]);
                git_sync(repo, &["switch", "-q", "main"]);
            }
        })
        .await;
        let made = f
            .projects
            .create_agent_worktree(&f.folder, Some("cart"), "1a2b3c4d")
            .await;
        if rollback {
            let error = made.unwrap_err();
            assert!(
                matches!(&error, TaskWorktreeError::Interrupted { branch, .. }
                if branch == "task/cart"),
                "{error}"
            );
        } else {
            let end = f.projects.finish_agent_worktree(&made.unwrap()).await;
            assert!(
                matches!(&end, AgentWorktreeEnd::BranchLeft { branch, .. }
                if branch == "task/cart"),
                "{end:?}"
            );
        }
        assert_eq!(
            git(&f.repo, &["log", "-1", "--format=%s", "task/cart"]).await,
            "late"
        );
    }
}

#[tokio::test]
async fn a_private_ref_moved_at_deletion_survives_finish_and_rollback() {
    for rollback in [false, true] {
        let changed = Arc::new(AtomicBool::new(false));
        let hook = {
            let changed = Arc::clone(&changed);
            move |request: &ExecRequest| {
                if rollback && has(request, "worktree") && has(request, "add") {
                    let occupied = folder_of(request).with_file_name("repo-task-tip");
                    std::fs::create_dir(occupied).unwrap();
                }
                if let Some(private) = deleting_private(request) {
                    git_sync(&folder_of(request), &["branch", "-f", private, "HEAD~1"]);
                    changed.store(true, Ordering::SeqCst);
                }
            }
        };
        let f = fixture_with_history(hook).await;
        let made = f
            .projects
            .create_agent_worktree(&f.folder, Some("tip"), "1a2b3c4d")
            .await;
        if rollback {
            assert!(matches!(made, Err(TaskWorktreeError::Interrupted { .. })));
        } else {
            let end = f.projects.finish_agent_worktree(&made.unwrap()).await;
            assert!(
                matches!(end, AgentWorktreeEnd::BranchLeft { .. }),
                "{end:?}"
            );
        }
        assert!(changed.load(Ordering::SeqCst));
        assert_eq!(
            git(&f.repo, &["rev-parse", "--verify", "refs/heads/task/tip"]).await,
            git(&f.repo, &["rev-parse", "HEAD~1"]).await
        );
    }
}

#[tokio::test]
async fn git_cannot_remove_a_recreated_sibling_when_it_drops_the_record() {
    let emptied = Mutex::new(PathBuf::new());
    let f = fixture(move |request| {
        if has(request, EMPTIED) {
            *emptied.lock().unwrap() = PathBuf::from(&request.argv[1]);
        }
        if has(request, "worktree") && has(request, "remove") {
            let old = emptied.lock().unwrap().clone();
            assert_eq!(
                old,
                folder_of(request).with_file_name(".repo-task-late-removing")
            );
            assert_ne!(Path::new(request.argv.last().unwrap()), old);
            std::fs::create_dir(&old).unwrap();
            std::fs::write(old.join(".env"), b"late").unwrap();
        }
    })
    .await;
    let made = f
        .projects
        .create_agent_worktree(&f.folder, Some("late"), "1a2b3c4d")
        .await
        .unwrap();
    let end = f.projects.finish_agent_worktree(&made).await;
    assert!(matches!(end, AgentWorktreeEnd::Removed), "{end:?}");
    let old = f.scratch.join(".repo-task-late-removing");
    assert_eq!(std::fs::read(old.join(".env")).unwrap(), b"late");
    assert!(!registered(&f.repo, &old).await);
}

#[tokio::test]
async fn cancelling_cleanup_lists_the_artifact_and_releases_our_index_lock() {
    for after_rename in [false, true] {
        let reached = Arc::new(tokio::sync::Notify::new());
        let signal = Arc::clone(&reached);
        let f = fixture(move |request| {
            let renamed = has(request, "rev-parse")
                && request
                    .argv
                    .iter()
                    .any(|arg| arg.starts_with("refs/heads/tauminus-removing/"));
            if (after_rename && renamed) || (!after_rename && has(request, "index-checked")) {
                signal.notify_one();
            }
        })
        .await;
        let made = f
            .projects
            .create_agent_worktree(&f.folder, Some("cart"), "1a2b3c4d")
            .await
            .unwrap();
        tokio::select! {
            biased;
            () = reached.notified() => {},
            result = f.projects.finish_agent_worktree(&made) => panic!("{result:?}"),
        }
        let rows = f.projects.task_worktrees(&f.project).await.unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        let row = &rows[0];
        assert!(row.identity.is_none());
        let note = row.recovery.as_deref().unwrap();
        assert!(
            note.contains("task/cart") && note.contains(&made.base),
            "{note}"
        );
        if after_rename {
            assert!(row.branch.starts_with("tauminus-removing/cart-"));
            assert!(note.contains(&row.branch));
        } else {
            let checkout = Path::new(row.path.as_str());
            assert_eq!(checkout, f.scratch.join(".repo-task-cart-removing"));
            git(checkout, &["add", "--all"]).await;
        }
    }
}

#[tokio::test]
async fn interrupted_checkout_and_private_branch_are_listed_without_actions() {
    let f = fixture(|_| {}).await;
    let made = f
        .projects
        .create_agent_worktree(&f.folder, Some("aside"), "1a2b3c4d")
        .await
        .unwrap();
    let old = f.scratch.join(".repo-task-aside-removing");
    let from = made.tree.path.as_str();
    git(&f.repo, &["worktree", "move", from, old.to_str().unwrap()]).await;
    let private = "tauminus-removing/other-0123456789abcdef";
    git(&f.repo, &["branch", private]).await;

    let rows = f.projects.task_worktrees(&f.project).await.unwrap();
    assert_eq!(rows.len(), 2);
    for row in rows {
        assert!(row.identity.is_none());
        let note = row.recovery.unwrap();
        assert!(
            note.contains("Interrupted removal") && note.contains(&made.base),
            "{note}"
        );
        if row.branch == private {
            assert!(note.contains("task/other"), "{note}");
        } else {
            assert_eq!(row.branch, "task/aside");
            assert_eq!(Path::new(row.path.as_str()), old);
            assert!(note.contains(from), "{note}");
        }
    }
    git(&old, &["switch", "--detach"]).await;
    let rows = f.projects.task_worktrees(&f.project).await.unwrap();
    let checkout = rows
        .iter()
        .find(|r| Path::new(r.path.as_str()) == old)
        .unwrap();
    let note = checkout.recovery.as_deref().unwrap();
    assert!(
        note.contains("could not confirm") && note.contains("task/aside"),
        "{note}"
    );
    assert!(note.contains(&made.base));
}

#[tokio::test]
async fn b1228_a_ref_in_the_way_of_the_private_name_leaves_the_task_branch() {
    let f = fixture(|_| {}).await;
    let made = f
        .projects
        .create_agent_worktree(&f.folder, Some("cart"), "1a2b3c4d")
        .await
        .unwrap();
    git(&f.repo, &["branch", "tauminus-removing"]).await;

    let end = f.projects.finish_agent_worktree(&made).await;

    let AgentWorktreeEnd::BranchLeft { branch, .. } = end else {
        panic!("{end:?}");
    };
    assert_eq!(branch, "task/cart");
    assert_eq!(
        git(&f.repo, &["rev-parse", "--verify", "refs/heads/task/cart"]).await,
        made.base
    );
    assert!(!Path::new(made.tree.path.as_str()).exists());
}

#[tokio::test]
async fn b1228_a_lock_held_by_someone_else_is_left_to_them() {
    let armed = Arc::new(AtomicBool::new(false));
    let lock = Arc::new(Mutex::new(PathBuf::new()));
    let hook = {
        let (armed, lock) = (Arc::clone(&armed), Arc::clone(&lock));
        move |request: &ExecRequest| {
            if has(request, LOCKED) && armed.swap(false, Ordering::SeqCst) {
                let path = PathBuf::from(&request.argv[1]);
                std::fs::write(&path, "").unwrap();
                *lock.lock().unwrap() = path;
            }
        }
    };
    let f = fixture(hook).await;
    let made = f
        .projects
        .create_agent_worktree(&f.folder, Some("locked"), "1a2b3c4d")
        .await
        .unwrap();
    let checkout = PathBuf::from(made.tree.path.as_str());
    let before = std::fs::read_to_string(checkout.join("file.txt")).unwrap();
    armed.store(true, Ordering::SeqCst);

    let end = f.projects.finish_agent_worktree(&made).await;

    assert!(!armed.load(Ordering::SeqCst), "the hook did not run");
    let AgentWorktreeEnd::Kept { why, .. } = end else {
        panic!("{end:?}");
    };
    assert!(matches!(why, TaskWorktreeError::Check), "{why}");
    assert!(lock.lock().unwrap().is_file());
    assert_eq!(
        std::fs::read_to_string(checkout.join("file.txt")).unwrap(),
        before
    );
}

#[tokio::test]
async fn b1228_a_removal_that_keeps_the_checkout_gives_back_the_index_lock() {
    let armed = Arc::new(AtomicBool::new(false));
    let hook = {
        let armed = Arc::clone(&armed);
        move |request: &ExecRequest| {
            if has(request, EMPTIED) && armed.swap(false, Ordering::SeqCst) {
                std::fs::write(Path::new(&request.argv[1]).join(".env"), "secret\n").unwrap();
            }
        }
    };
    let f = fixture(hook).await;
    let made = f
        .projects
        .create_agent_worktree(&f.folder, Some("unlock"), "1a2b3c4d")
        .await
        .unwrap();
    let checkout = PathBuf::from(made.tree.path.as_str());
    armed.store(true, Ordering::SeqCst);

    let end = f.projects.finish_agent_worktree(&made).await;

    assert!(!armed.load(Ordering::SeqCst), "the hook did not run");
    assert!(matches!(end, AgentWorktreeEnd::Kept { .. }), "{end:?}");
    assert_eq!(
        std::fs::read_to_string(checkout.join(".env")).unwrap(),
        "secret\n"
    );
    let add = git_status(&checkout, &["add", "--all"]);
    assert!(
        add.status.success(),
        "{}",
        String::from_utf8_lossy(&add.stderr)
    );
    assert_eq!(git(&checkout, &["status", "--porcelain"]).await, "");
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
