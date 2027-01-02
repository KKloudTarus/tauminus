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
    BoundHostExec, BoxFuture, CheckoutFiles, CheckoutOutcome, CheckoutRemoval, DirIdentity,
    ExecError, ExecOutput, ExecRequest, FolderProblem, FolderScan, GitIndexFingerprint, HostExec,
    HostFolders, HostStore, LocalSetupDispatch, PathPin, PinnedFile, ProjectStore, StoreError,
    StoreLock, StoreVersion,
};
use tauminus_app::{AgentWorktree, AgentWorktreeEnd, HostBook, Projects, TaskWorktreeError};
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
    writers: Arc<tokio::sync::Mutex<()>>,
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
        Box::pin(async move {
            Ok((
                Box::new(Arc::clone(&self.writers).lock_owned().await) as _,
                project,
            ))
        })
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
type Recovery = Arc<Mutex<Option<BoxFuture<'static, Result<(), ExecError>>>>>;

const REMOVING: &str = "remove-checkout";
const LOCKED: &str = "lock-index";

struct Watched {
    inner: LocalHost,
    hook: Hook,
    recovery: Recovery,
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
                recovery: Arc::clone(&self.recovery),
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
    recovery: Recovery,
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
            let file = self
                .inner
                .inspect_file(path)
                .await?
                .ok_or_else(|| ExecError::ScopeChanged("Missing Git config".into()))?;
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

    fn idle_checkout<'a>(
        &'a self,
        admin: &'a str,
        made: (&'a str, Option<&'a str>),
    ) -> BoxFuture<'a, Result<bool, ExecError>> {
        self.inner.idle_checkout(admin, made)
    }

    fn checkout_files<'a>(
        &'a self,
        folder: &'a str,
        listed: Vec<u8>,
    ) -> BoxFuture<'a, Result<CheckoutFiles, ExecError>> {
        self.inner.checkout_files(folder, listed)
    }

    fn remove_checkout<'a>(
        &'a self,
        removal: CheckoutRemoval<'a>,
    ) -> BoxFuture<'a, (usize, Result<CheckoutOutcome, ExecError>)> {
        if let Some(recover) = self.recovery.lock().unwrap().take() {
            assert_eq!(removal.files[0].0, b".gitignore");
            std::fs::remove_file(Path::new(removal.folder).join(".gitignore")).unwrap();
            return Box::pin(async move { (1, Ok(CheckoutOutcome::Recover(recover))) });
        }
        (self.hook)(&ExecRequest::new(vec![
            REMOVING.into(),
            removal.folder.into(),
        ]));
        self.inner.remove_checkout(removal)
    }

    fn remove_lock_file<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), ExecError>> {
        self.inner.remove_lock_file(path)
    }

    fn run_cancellable(
        &self,
        request: ExecRequest,
        cancel: Option<watch::Receiver<bool>>,
    ) -> BoxFuture<'_, Result<ExecOutput, ExecError>> {
        (self.hook)(&request);
        Box::pin(async move {
            tokio::task::yield_now().await;
            let request = locally_pinned(request);
            let renamed = renaming(&request);
            let output = self.inner.run_cancellable(request, cancel).await?;
            if renamed {
                (self.hook)(&ExecRequest::new(vec!["renamed".into()]));
                tokio::task::yield_now().await;
            }
            Ok(output)
        })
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

    fn run_worktree_move(
        &self,
        request: ExecRequest,
        git_dir: String,
    ) -> BoxFuture<'_, Result<ExecOutput, ExecError>> {
        (self.hook)(&request);
        Box::pin(async move {
            let output = self.inner.run_worktree_move(request, git_dir).await?;
            (self.hook)(&ExecRequest::new(vec!["moved".into()]));
            tokio::task::yield_now().await;
            Ok(output)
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

fn renaming(request: &ExecRequest) -> bool {
    has(request, "branch")
        && has(request, "-m")
        && request
            .argv
            .last()
            .is_some_and(|name| name.starts_with("tauminus-removing/"))
}

fn deleting_private(request: &ExecRequest) -> Option<&str> {
    let input = std::str::from_utf8(request.stdin.as_deref()?).ok()?;
    let line = input
        .lines()
        .find_map(|s| s.strip_prefix("delete refs/heads/"))?;
    Some(line.split_once(' ')?.0)
}

struct Fixture {
    recovery: Recovery,
    _scratch: tempfile::TempDir,
    scratch: PathBuf,
    repo: PathBuf,
    folder: HostPath,
    projects: Projects,
    project: ProjectId,
}

impl Fixture {
    async fn create(&self, name: &str) -> AgentWorktree {
        self.projects
            .create_agent_worktree(&self.folder, Some(name), "1a2b3c4d")
            .await
            .unwrap()
    }
}

async fn registered(repo: &Path, path: &Path) -> bool {
    let line = format!("worktree {}", path.to_str().unwrap().replace('\\', "/"));
    git(repo, &["worktree", "list", "--porcelain"])
        .await
        .lines()
        .any(|found| found == line)
}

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
    let hosts = Arc::new(HostBook::open(Arc::new(SavedHost)).await.unwrap());
    let recovery = Recovery::default();
    let projects = Projects::open(
        Arc::new(MemoryProjects::default()),
        Arc::new(AnyFolder),
        Arc::new(Watched {
            inner: LocalHost::new(),
            hook: Arc::new(hook),
            recovery: Arc::clone(&recovery),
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
        recovery,
        _scratch: tmp,
        scratch,
        repo,
        folder,
        projects,
        project: added.project.id,
    }
}

#[tokio::test]
async fn a_saved_host_runs_approved_setup_only_while_its_commands_stay() {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Setup {
        Skipped,
        Approved,
        Changed,
        Invalid,
        MissingConfig,
    }
    use Setup::{Approved, Changed, Invalid, MissingConfig, Skipped};

    let command = if cfg!(windows) {
        r#"["C:/unused.exe","setup-marker"]"#
    } else {
        r#"["/unused","setup-marker"]"#
    };
    for case in [Skipped, Approved, Changed, Invalid, MissingConfig] {
        let created = Arc::new(Mutex::new(None::<PathBuf>));
        let ran = Arc::new(AtomicBool::new(false));
        let hook = {
            let (created, ran) = (Arc::clone(&created), Arc::clone(&ran));
            move |request: &ExecRequest| {
                if has(request, "worktree") && has(request, "add") {
                    *created.lock().unwrap() = Some(folder_of(request));
                } else if has(request, "pin-config")
                    && let Some(repo) = created.lock().unwrap().take()
                {
                    match case {
                        Skipped => panic!("config refreshed without setup approval"),
                        Approved => {}
                        Changed => {
                            git_sync(
                                &repo,
                                &["config", "--add", "tauminus.worktreeSetup", command],
                            );
                        }
                        Invalid => {
                            git_sync(&repo, &["config", "tauminus.worktreeSetup", "[]"]);
                        }
                        MissingConfig => {
                            std::fs::rename(repo.join(".git/config"), repo.join(".git/saved"))
                                .unwrap();
                        }
                    }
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
        let approved = (case != Skipped).then_some(commands.as_slice());
        let (tree, setup) = f
            .projects
            .create_remote_with_setup(&saved.id, root, &host, "review", &origin, approved)
            .await
            .unwrap();
        assert_eq!(ran.load(Ordering::SeqCst), case == Approved, "{setup:?}");
        match case {
            Skipped => assert_eq!(setup, Ok(())),
            Approved => assert!(setup.is_err()), // The command does not exist.
            Changed => assert_eq!(setup, Err(TaskWorktreeError::SetupChanged.to_string())),
            Invalid => assert_eq!(setup, Err(TaskWorktreeError::SetupConfig.to_string())),
            MissingConfig => {
                assert!(setup.is_err());
                std::fs::rename(f.repo.join(".git/saved"), f.repo.join(".git/config")).unwrap();
            }
        }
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
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn an_ignored_file_written_as_the_removal_starts_keeps_the_checkout() {
    let f = fixture(|request| {
        if has(request, "move") {
            let from = Path::new(&request.argv[request.argv.len() - 2]);
            std::fs::write(from.join(".env"), "SECRET=1\n").unwrap();
        }
    })
    .await;
    let made = f.create("late").await;

    let end = f.projects.finish_agent_worktree(&made).await;

    let AgentWorktreeEnd::Kept { path, branch, why } = end else {
        panic!("{end:?}")
    };
    assert_ne!(path, made.tree.path);
    let checkout = PathBuf::from(path.as_str());
    assert_eq!(branch, "task/late");
    assert_eq!(git(&checkout, &["branch", "--show-current"]).await, branch);
    assert!(matches!(why, TaskWorktreeError::Dirty), "{why}");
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
    let made = f.create("shared").await;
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
    let made = f.create("cart").await;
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
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn a_switch_before_rename_keeps_both_checkouts_at_the_original_commit() {
    let f = fixture(|request| {
        if renaming(request) {
            git_sync(
                folder_of(request).parent().unwrap(),
                &["switch", "--ignore-other-worktrees", "task/switch"],
            );
        }
    })
    .await;
    let made = f.create("switch").await;
    let end = f.projects.finish_agent_worktree(&made).await;
    let AgentWorktreeEnd::Kept { path, branch, why } = end else {
        panic!("{end:?}")
    };
    assert!(matches!(why, TaskWorktreeError::BranchInUse), "{why}");
    assert!(branch.starts_with("tauminus-removing/switch-"));
    for dir in [f.repo.as_path(), Path::new(path.as_str())] {
        assert_eq!(git(dir, &["branch", "--show-current"]).await, branch);
        assert_eq!(
            git(dir, &["rev-parse", "--verify", "HEAD"]).await,
            made.base
        );
        assert!(dir.join("file.txt").is_file());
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
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn an_ignored_file_written_at_any_step_of_the_removal_survives() {
    type Step = fn(&ExecRequest) -> bool;
    let steps: [(&str, Step); 8] = [
        ("moved", |request| has(request, "moved")),
        ("renamed", |request| has(request, "renamed")),
        ("rename", renaming),
        ("refresh", |request| has(request, "update-index")),
        ("tracked-files", |request| has(request, "read-tree")),
        ("lock", |request| has(request, LOCKED)),
        ("index", |request| has(request, "index-checked")),
        ("folder", |request| has(request, REMOVING)),
    ];
    for (name, step) in steps {
        let hidden = Mutex::new(PathBuf::new());
        let armed = Arc::new(AtomicBool::new(false));
        let hook = {
            let armed = Arc::clone(&armed);
            move |request: &ExecRequest| {
                if has(request, "move") {
                    *hidden.lock().unwrap() = request.argv.last().unwrap().into();
                }
                if step(request) && armed.swap(false, Ordering::SeqCst) {
                    let folder = hidden.lock().unwrap().clone();
                    std::fs::write(folder.join(".env"), "SECRET=1\n").unwrap();
                }
            }
        };
        let f = fixture(hook).await;
        let made = f.create(name).await;
        armed.store(true, Ordering::SeqCst);

        let end = f.projects.finish_agent_worktree(&made).await;

        assert!(
            !armed.load(Ordering::SeqCst),
            "{name}: the step did not run"
        );
        let AgentWorktreeEnd::Kept { path, branch, why } = end else {
            panic!("{name}: {end:?}");
        };
        assert_ne!(path, made.tree.path);
        let checkout = PathBuf::from(path.as_str());
        assert_eq!(git(&checkout, &["branch", "--show-current"]).await, branch);
        if name == "moved" {
            assert_eq!(branch, "task/moved");
        } else {
            assert!(branch.starts_with(&format!("tauminus-removing/{name}-")));
        }
        assert!(matches!(why, TaskWorktreeError::Dirty), "{why}");
        assert_eq!(
            std::fs::read_to_string(checkout.join(".env")).unwrap(),
            "SECRET=1\n",
            "{name}"
        );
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
        assert_eq!(std::fs::read_dir(&f.scratch).unwrap().count(), 2);
    }
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn a_checkout_without_work_is_removed_whatever_its_files_are_like() {
    for format in ["sha1", "sha256"] {
        let f = fixture_of(format, |_| {}).await;
        std::fs::create_dir(f.repo.join("sub")).unwrap();
        std::fs::write(f.repo.join("sub").join("in.txt"), "two\n").unwrap();
        git(&f.repo, &["add", "sub"]).await;
        let base = git(&f.repo, &["rev-parse", "HEAD"]).await;
        let link = format!("160000,{base},module");
        git(&f.repo, &["update-index", "--add", "--cacheinfo", &link]).await;
        git(&f.repo, &["commit", "-qm", "more"]).await;
        let made = f.create("clean").await;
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
    let made = f.create("module").await;
    let checkout = PathBuf::from(made.tree.path.as_str());
    // Git's status says nothing about it.
    let kept = checkout.join("module").join("notes.txt");
    std::fs::write(&kept, "work").unwrap();

    let end = f.projects.finish_agent_worktree(&made).await;

    let AgentWorktreeEnd::Kept { path, .. } = end else {
        panic!("{end:?}")
    };
    let checkout = PathBuf::from(path.as_str());
    assert_eq!(
        std::fs::read_to_string(checkout.join("module/notes.txt")).unwrap(),
        "work"
    );
    assert!(checkout.join("file.txt").is_file());
    assert!(registered(&f.repo, &checkout).await);
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn a_branch_moved_back_just_before_its_deletion_is_kept() {
    let f = fixture_with_history(|request| {
        if let Some(private) = deleting_private(request) {
            git_sync(&folder_of(request), &["branch", "-f", private, "HEAD~1"]);
        }
    })
    .await;
    let made = f.create("back").await;

    let end = f.projects.finish_agent_worktree(&made).await;

    let AgentWorktreeEnd::BranchLeft { branch, .. } = end else {
        panic!("{end:?}");
    };
    assert!(branch.starts_with("tauminus-removing/back-"), "{branch}");
    assert_eq!(
        git(&f.repo, &["rev-parse", "--verify", &branch]).await,
        git(&f.repo, &["rev-parse", "--verify", "HEAD~1"]).await
    );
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
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn the_host_removes_a_checkout_and_no_file_it_was_not_given() {
    let tmp = tempfile::tempdir().unwrap();
    let folder = tmp.path().join("checkout");
    let deeper = folder.join("empty").join("deeper");
    std::fs::create_dir_all(&deeper).unwrap();
    std::fs::write(folder.join(".git"), "gitdir: elsewhere\n").unwrap();
    let target = tmp.path().join("target");
    std::fs::create_dir(&target).unwrap();
    let (admin, aside) = (tmp.path().join("record"), tmp.path().join("aside"));
    std::fs::create_dir(&admin).unwrap();
    std::fs::write(admin.join("HEAD"), "head").unwrap();
    std::fs::write(admin.join("index.lock"), "").unwrap();
    let record = (admin.to_str().unwrap(), aside.to_str().unwrap());
    let files = CheckoutFiles::new();
    let host = LocalHost::new().bind(&HostRef::Local, false).await.unwrap();
    let path = folder.to_str().unwrap();
    let remove = async |pins: &[PathPin]| {
        host.remove_checkout(CheckoutRemoval {
            folder: path,
            admin: record.0,
            aside: record.1,
            files: &files,
            made: ("", None),
            pins,
        })
        .await
        .1
    };
    let identity = host.dir_identity(path).await.unwrap().unwrap();
    let another = host
        .dir_identity(target.to_str().unwrap())
        .await
        .unwrap()
        .unwrap();
    let whole = || std::fs::read_to_string(folder.join(".git")).unwrap() == "gitdir: elsewhere\n";

    let recorded = host.dir_identity(record.0).await.unwrap().unwrap();
    let pins = async |id| {
        let link = folder.join(".git").to_str().unwrap().to_owned();
        let file = host.inspect_file(&link).await.unwrap().unwrap();
        [
            PathPin::Dir {
                path: path.to_owned(),
                id,
            },
            PathPin::Dir {
                path: record.0.to_owned(),
                id: recorded,
            },
            PathPin::FileSnapshot {
                path: link,
                id: file.id,
                sha256: tauminus_app::ports::sha256_hex(&file.bytes),
            },
        ]
    };
    let refused = remove(&pins(another).await).await;
    assert!(refused.is_err(), "{refused:?}");
    assert!(whole() && deeper.is_dir());
    let previous = pins(identity).await;
    std::fs::write(folder.join(".git"), "replacement").unwrap();
    assert!(remove(&previous).await.is_err());
    assert_eq!(std::fs::read(folder.join(".git")).unwrap(), b"replacement");
    std::fs::write(folder.join(".git"), "gitdir: elsewhere\n").unwrap();

    let file = deeper.join("late");
    std::fs::write(&file, "late").unwrap();
    let held = remove(&pins(identity).await).await;
    assert!(matches!(held.unwrap(), CheckoutOutcome::Kept));
    assert!(whole() && file.is_file());
    std::fs::remove_file(&file).unwrap();

    std::fs::create_dir_all(target.join("inside")).unwrap();
    let link = folder.join("link");
    link_folder(&target, &link);
    let held = remove(&pins(identity).await).await;
    assert!(matches!(held.unwrap(), CheckoutOutcome::Kept));
    assert!(whole() && target.join("inside").is_dir());
    assert!(admin.join("index.lock").is_file() && !aside.exists());
    #[cfg(unix)]
    std::fs::remove_file(&link).unwrap();
    #[cfg(windows)]
    std::fs::remove_dir(&link).unwrap();

    assert!(matches!(
        remove(&pins(identity).await).await.unwrap(),
        CheckoutOutcome::Removed
    ));
    assert!(!folder.exists());
}

fn git_status(dir: &Path, args: &[&str]) -> std::process::Output {
    std::process::Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap()
}

async fn fixture_with_history(hook: impl Fn(&ExecRequest) + Send + Sync + 'static) -> Fixture {
    let f = fixture(hook).await;
    for message in ["second", "third"] {
        git(&f.repo, &["commit", "-qm", message, "--allow-empty"]).await;
    }
    f
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn a_change_staged_after_the_files_are_compared_keeps_the_checkout() {
    let state = Arc::new(AtomicUsize::new(0));
    let folder = Arc::new(Mutex::new(PathBuf::new()));
    let hook = {
        let (state, folder) = (Arc::clone(&state), Arc::clone(&folder));
        move |request: &ExecRequest| {
            if has(request, "read-tree") {
                if state
                    .compare_exchange(1, 2, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    *folder.lock().unwrap() = folder_of(request);
                }
            } else if has(request, LOCKED)
                && state
                    .compare_exchange(2, 3, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
            {
                let checkout = folder.lock().unwrap().clone();
                std::fs::write(checkout.join("file.txt"), "edit\n").unwrap();
                git_sync(&checkout, &["add", "file.txt"]);
                std::fs::remove_file(checkout.join("file.txt")).unwrap();
            }
        }
    };
    let f = fixture(hook).await;
    let made = f.create("staged").await;
    state.store(1, Ordering::SeqCst);

    let end = f.projects.finish_agent_worktree(&made).await;

    assert_eq!(state.load(Ordering::SeqCst), 3, "the change was not staged");
    let AgentWorktreeEnd::Kept { path, branch, why } = end else {
        panic!("{end:?}");
    };
    let checkout = PathBuf::from(path.as_str());
    assert_eq!(git(&checkout, &["branch", "--show-current"]).await, branch);
    assert!(branch.starts_with("tauminus-removing/staged-"));
    assert!(matches!(why, TaskWorktreeError::Dirty), "{why}");
    assert_eq!(git(&checkout, &["show", ":file.txt"]).await, "edit");
    git(&checkout, &["add", "--all"]).await;
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn nothing_can_be_staged_while_the_checkout_is_removed() {
    let armed = Arc::new(AtomicBool::new(false));
    let refused = Arc::new(Mutex::new(String::new()));
    let hook = {
        let (armed, refused) = (Arc::clone(&armed), Arc::clone(&refused));
        move |request: &ExecRequest| {
            if has(request, REMOVING) && armed.swap(false, Ordering::SeqCst) {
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
    let made = f.create("held").await;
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
        assert!(!Path::new(&path).exists());
        assert_eq!(git(&f.repo, &["rev-parse", &branch]).await, older);
        assert!(!registered(&f.repo, Path::new(&path)).await);
    }
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn a_branch_bisected_just_before_its_deletion_is_kept() {
    let f = fixture_with_history(|request| {
        if let Some(private) = deleting_private(request) {
            let common = folder_of(request);
            let repo = common.parent().unwrap();
            git_sync(repo, &["switch", "-q", private]);
            git_sync(repo, &["bisect", "start", "HEAD", "HEAD~2"]);
        }
    })
    .await;
    let made = f.create("triage").await;

    let end = f.projects.finish_agent_worktree(&made).await;

    let AgentWorktreeEnd::BranchLeft { branch, .. } = end else {
        panic!("{end:?}");
    };
    assert!(branch.starts_with("tauminus-removing/triage-"));
    git(&f.repo, &["bisect", "reset"]).await;
    let head = git(&f.repo, &["symbolic-ref", "HEAD"]).await;
    assert_eq!(head, format!("refs/heads/{branch}"));
    assert_eq!(git(&f.repo, &["rev-parse", "HEAD"]).await, made.base);
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn a_branch_switched_to_whose_name_cannot_come_back_keeps_its_commit() {
    let f = fixture(|request| {
        if let Some(private) = deleting_private(request) {
            let common = folder_of(request);
            git_sync(common.parent().unwrap(), &["switch", "-q", private]);
            let refs = common.join("refs/heads/task");
            std::fs::create_dir_all(&refs).unwrap();
            std::fs::write(refs.join("taken.lock"), "").unwrap();
        }
    })
    .await;
    let made = f.create("taken").await;
    let end = f.projects.finish_agent_worktree(&made).await;
    let AgentWorktreeEnd::BranchLeft { branch, error } = end else {
        panic!("{end:?}")
    };
    assert!(branch.starts_with("tauminus-removing/taken-"), "{branch}");
    assert!(error.to_string().contains(&branch), "{error}");
    assert_eq!(
        git(&f.repo, &["rev-parse", "--verify", "HEAD"]).await,
        made.base
    );
    assert_eq!(git(&f.repo, &["branch", "--show-current"]).await, branch);
    assert_eq!(git(&f.repo, &["status", "--porcelain"]).await, "");
    std::fs::remove_file(f.repo.join(".git/refs/heads/task/taken.lock")).unwrap();
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn a_new_task_of_the_same_name_inherits_no_branch_config() {
    let f = fixture(|_| {}).await;
    let first = f.create("cart").await;
    let upstream = [
        ("branch.task/cart.remote", "."),
        ("branch.task/cart.merge", "refs/heads/main"),
    ];
    for (key, value) in upstream {
        git(&f.repo, &["config", key, value]).await;
    }

    let end = f.projects.finish_agent_worktree(&first).await;
    assert!(matches!(end, AgentWorktreeEnd::Kept { .. }), "{end:?}");
    for (key, value) in upstream {
        assert_eq!(git(&f.repo, &["config", key]).await, value);
    }
    git(&f.repo, &["config", "--remove-section", "branch.task/cart"]).await;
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
    let second = f.create("cart").await;

    let config = git_status(
        &f.repo,
        &["config", "--get-regexp", "^branch\\.task/cart\\."],
    );
    assert_eq!(String::from_utf8_lossy(&config.stdout), "");
    let checkout = PathBuf::from(second.tree.path.as_str());
    let upstream = git_status(&checkout, &["rev-parse", "--abbrev-ref", "@{upstream}"]);
    assert!(!upstream.status.success());
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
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
                git_sync(&repo, &["branch", "-c", "task/stolen", "task/copy"]);
            }
        }
    };
    let f = fixture(hook).await;
    let made = f.create("away").await;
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

    git(&f.repo, &["branch", "task/unrelated", "main"]).await;
    for name in ["task/stolen", "elsewhere"] {
        if name != branch {
            git(&f.repo, &["branch", "-m", &branch, name]).await;
        }
        let rows = f.projects.task_worktrees(&f.project).await.unwrap();
        let [row] = rows.as_slice() else {
            panic!("{name}: {rows:?}");
        };
        assert_eq!(row.branch, name);
        assert!(row.identity.is_none());
        let note = row.recovery.as_deref().unwrap();
        assert!(note.contains(name) && note.contains(&made.base), "{note}");
    }
    git(&f.repo, &["branch", "-D", "elsewhere"]).await;
    let rows = f.projects.task_worktrees(&f.project).await.unwrap();
    assert_eq!(rows, []);
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn b1228_a_private_branch_checked_out_before_its_deletion_is_kept() {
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
    let made = f.create("held").await;
    let other = f.scratch.join("other");
    repo.lock().unwrap().clone_from(&f.repo);
    other_dir.lock().unwrap().clone_from(&other);
    armed.store(true, Ordering::SeqCst);

    let end = f.projects.finish_agent_worktree(&made).await;

    assert!(!armed.load(Ordering::SeqCst), "the hook did not run");
    let AgentWorktreeEnd::BranchLeft { branch, .. } = end else {
        panic!("{end:?}");
    };
    assert!(branch.starts_with("tauminus-removing/held-"), "{branch}");
    assert_eq!(git(&other, &["rev-parse", "HEAD"]).await, made.base);
    assert_eq!(
        git(&other, &["symbolic-ref", "HEAD"]).await,
        format!("refs/heads/{branch}")
    );
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn an_edited_notes_merge_can_be_committed_in_the_kept_checkout() {
    for step in ["before", "index-checked", REMOVING] {
        notes_merge_is_kept(step).await;
    }
}

fn conflicting_notes_merge(dir: &Path, base: &str) {
    let conflict = git_status(
        dir,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "notes",
            "--ref=one",
            "merge",
            "two",
        ],
    );
    assert!(!conflict.status.success());
    let admin = PathBuf::from(git_sync(dir, &["rev-parse", "--absolute-git-dir"]).trim());
    let edit = admin.join("NOTES_MERGE_WORKTREE").join(base);
    assert!(edit.is_file());
    std::fs::write(&edit, "combined\n").unwrap();
}

async fn notes_merge_is_kept(step: &'static str) {
    let place = Arc::new(Mutex::new(None::<(PathBuf, String)>));
    let f = {
        let place = Arc::clone(&place);
        fixture_with_history(move |request| {
            let mut place = place.lock().unwrap();
            if let Some((dir, _)) = place.as_mut()
                && has(request, "read-tree")
            {
                *dir = folder_of(request);
            } else if has(request, step)
                && let Some((dir, base)) = place.take()
            {
                conflicting_notes_merge(&dir, &base);
            }
        })
        .await
    };
    let made = f.create("notes").await;
    let dir = Path::new(made.tree.path.as_str());
    git(dir, &["notes", "--ref=one", "add", "-m", "base", "HEAD~1"]).await;
    git(dir, &["update-ref", "refs/notes/two", "refs/notes/one"]).await;
    for name in ["one", "two"] {
        git(dir, &["notes", &format!("--ref={name}"), "add", "-m", name]).await;
    }
    if step == "before" {
        conflicting_notes_merge(dir, &made.base);
    } else {
        *place.lock().unwrap() = Some((dir.to_owned(), made.base.clone()));
    }
    let end = f.projects.finish_agent_worktree(&made).await;
    let AgentWorktreeEnd::Kept { path, branch, why } = end else {
        panic!("{end:?}")
    };
    assert!(matches!(why, TaskWorktreeError::Operation), "{step}: {why}");
    assert!(place.lock().unwrap().is_none());
    let untouched = (&path, &branch) == (&made.tree.path, &made.tree.branch);
    assert_eq!(untouched, step == "before");
    let kept = Path::new(path.as_str());
    assert!(kept.join("file.txt").is_file());
    assert_eq!(git(kept, &["rev-parse", "HEAD"]).await, made.base);
    git(kept, &["notes", "--ref=one", "merge", "--commit"]).await;
    assert_eq!(git(kept, &["notes", "--ref=one", "show"]).await, "combined");
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn unexpected_admin_files_are_kept_at_each_check() {
    for step in ["before", "moved", "renamed"] {
        let admin = Arc::new(Mutex::new(PathBuf::new()));
        let observed = Arc::clone(&admin);
        let f = fixture(move |request| {
            if has(request, step) {
                std::fs::write(observed.lock().unwrap().join("unknown"), "work").unwrap();
            }
        })
        .await;
        let made = f.create("operation").await;
        let path = Path::new(made.tree.path.as_str());
        let folder = PathBuf::from(git(path, &["rev-parse", "--absolute-git-dir"]).await);
        admin.lock().unwrap().clone_from(&folder);
        if step == "before" {
            std::fs::write(folder.join("unknown"), "work").unwrap();
        }
        let end = f.projects.finish_agent_worktree(&made).await;
        let AgentWorktreeEnd::Kept { path, branch, why } = end else {
            panic!("{step}: {end:?}")
        };
        assert!(matches!(why, TaskWorktreeError::Operation), "{step}: {why}");
        assert_eq!(std::fs::read(folder.join("unknown")).unwrap(), b"work");
        let kept = Path::new(path.as_str());
        assert!(kept.join("file.txt").is_file());
        assert_eq!(git(kept, &["branch", "--show-current"]).await, branch);
    }
}

#[tokio::test]
async fn bisect_without_checkout_keeps_the_operation_and_branch() {
    let f = fixture_with_history(|_| {}).await;
    for message in ["fourth", "fifth"] {
        git(&f.repo, &["commit", "-qm", message, "--allow-empty"]).await;
    }
    let made = f.create("bisect").await;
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
    let made = f.create("cart").await;
    let old = Path::new(made.tree.path.as_str());
    let new = f.scratch.join("relocated");
    git(old, &["commit", "--allow-empty", "-qm", "work"]).await;
    let tip = git(old, &["rev-parse", "HEAD"]).await;
    git(old, &["branch", "-m", "task/newname"]).await;
    git(&f.repo, &["branch", "task/cart"]).await;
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
        assert_eq!(git(expected, &["rev-parse", "HEAD"]).await, tip);
    }
}

#[tokio::test]
async fn removing_the_checkout_with_git_leaves_only_the_branch() {
    let f = fixture(|_| {}).await;
    let made = f.create("cart").await;
    git(&f.repo, &["worktree", "remove", made.tree.path.as_str()]).await;
    let end = f.projects.finish_agent_worktree(&made).await;
    let AgentWorktreeEnd::BranchLeft { branch, .. } = end else {
        panic!("{end:?}")
    };
    assert_eq!(branch, made.tree.branch);
    assert_eq!(git(&f.repo, &["rev-parse", &branch]).await, made.base);
    git(&f.repo, &["branch", "-d", &branch]).await;
    assert!(matches!(
        f.projects.finish_agent_worktree(&made).await,
        AgentWorktreeEnd::CleanupFailed { .. }
    ));
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn a_commit_after_the_private_tip_read_is_kept() {
    let pending = Mutex::new(None::<String>);
    let f = fixture(move |request| {
        if let Some(private) = request.argv.iter().find_map(|arg| {
            arg.strip_prefix("refs/heads/")?
                .strip_suffix("^{commit}")
                .filter(|name| name.starts_with("tauminus-removing/"))
        }) {
            *pending.lock().unwrap() = Some(private.to_owned());
        } else if let Some(private) = pending.lock().unwrap().take() {
            let common = folder_of(request);
            let repo = common.parent().unwrap();
            git_sync(repo, &["switch", "-q", &private]);
            git_sync(repo, &["commit", "--allow-empty", "-qm", "late"]);
            git_sync(repo, &["switch", "-q", "main"]);
        }
    })
    .await;
    let made = f.create("cart").await;
    let end = f.projects.finish_agent_worktree(&made).await;
    let AgentWorktreeEnd::BranchLeft { branch, .. } = end else {
        panic!("{end:?}")
    };
    assert_eq!(
        git(&f.repo, &["log", "-1", "--format=%s", &branch]).await,
        "late"
    );
    git(&f.repo, &["branch", "task/unrelated"]).await;
    let tip = git(&f.repo, &["rev-parse", &branch]).await;
    let rows = f.projects.task_worktrees(&f.project).await.unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].branch, branch);
    assert!(rows[0].recovery.as_deref().unwrap().contains(&tip));
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn a_switch_with_the_private_ref_locked_preserves_head() {
    let f = fixture(|request| {
        if let Some(private) = deleting_private(request) {
            let common = folder_of(request);
            let lock = common.join(format!("refs/heads/{private}.lock"));
            std::fs::write(lock, "held").unwrap();
            git_sync(common.parent().unwrap(), &["switch", "-q", private]);
        }
    })
    .await;
    let made = f.create("locked").await;
    let end = f.projects.finish_agent_worktree(&made).await;
    let AgentWorktreeEnd::BranchLeft { branch, .. } = end else {
        panic!("{end:?}")
    };
    assert_eq!(git(&f.repo, &["rev-parse", "HEAD"]).await, made.base);
    assert_eq!(git(&f.repo, &["branch", "--show-current"]).await, branch);
    assert!(branch.starts_with("tauminus-removing/locked-"));
    assert_eq!(
        std::fs::read(f.repo.join(format!(".git/refs/heads/{branch}.lock"))).unwrap(),
        b"held"
    );
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn git_cannot_remove_a_recreated_sibling_when_it_drops_the_record() {
    let emptied = Arc::new(Mutex::new(PathBuf::new()));
    let observed = Arc::clone(&emptied);
    let f = fixture(move |request| {
        if has(request, REMOVING) {
            *observed.lock().unwrap() = PathBuf::from(&request.argv[1]);
        }
        if has(request, "worktree") && has(request, "remove") {
            let old = observed.lock().unwrap().clone();
            assert_eq!(Path::new(request.argv.last().unwrap()), old);
            std::fs::create_dir(&old).unwrap();
            std::fs::write(old.join(".env"), b"late").unwrap();
        }
    })
    .await;
    let made = f.create("late").await;
    let end = f.projects.finish_agent_worktree(&made).await;
    let AgentWorktreeEnd::BranchLeft { branch, error } = end else {
        panic!("{end:?}")
    };
    assert!(branch.starts_with("tauminus-removing/late-"));
    assert_eq!(git(&f.repo, &["rev-parse", &branch]).await, made.base);
    let old = emptied.lock().unwrap().clone();
    assert_eq!(std::fs::read(old.join(".env")).unwrap(), b"late");
    assert!(!old.join(".git").exists());
    assert!(error.to_string().contains(&branch));
    let folder = old.file_name().unwrap().to_str().unwrap();
    assert!(error.to_string().contains(folder), "{error}");
    let rows = f.projects.task_worktrees(&f.project).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].branch, branch);
    let note = rows[0].recovery.as_deref().unwrap();
    assert!(note.ends_with("Unverified folder"), "{note}");
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn cancelling_cleanup_lists_the_artifact_and_releases_our_index_lock() {
    for step in [
        "moved",
        "renamed",
        "index-checked",
        "folder-gone",
        "record-gone",
    ] {
        let reached = Arc::new(tokio::sync::Notify::new());
        let signal = Arc::clone(&reached);
        let f = fixture(move |request| {
            let stop = match step {
                "folder-gone" => has(request, "worktree") && has(request, "remove"),
                "record-gone" => {
                    has(request, "rev-parse")
                        && request
                            .argv
                            .iter()
                            .any(|arg| arg.starts_with("refs/heads/tauminus-removing/"))
                }
                _ => has(request, step),
            };
            if stop {
                signal.notify_one();
            }
        })
        .await;
        let made = f.create("cart").await;
        let admin = PathBuf::from(
            git(
                Path::new(made.tree.path.as_str()),
                &["rev-parse", "--absolute-git-dir"],
            )
            .await,
        );
        tokio::select! {
            biased;
            () = reached.notified() => {},
            result = f.projects.finish_agent_worktree(&made) => panic!("{step}: {result:?}"),
        }
        if step == "index-checked" {
            // The step still held our lock, which goes with the detached work.
            for _ in 0..1500 {
                if !admin.join("index.lock").exists() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }
        let rows = f.projects.task_worktrees(&f.project).await.unwrap();
        assert_eq!(rows.len(), 1, "{step}: {rows:?}");
        let row = &rows[0];
        assert!(row.identity.is_none());
        let note = row.recovery.as_deref().unwrap();
        assert!(
            note.contains(&row.branch) && note.contains(&made.base),
            "{step}: {note}"
        );
        assert_eq!(git(&f.repo, &["rev-parse", &row.branch]).await, made.base);
        if step != "moved" {
            assert!(row.branch.starts_with("tauminus-removing/cart-"));
        }
        assert_eq!(
            admin.exists(),
            !matches!(step, "folder-gone" | "record-gone")
        );
        if admin.exists() {
            assert!(!std::fs::read_dir(&admin).unwrap().any(|entry| {
                entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".lock")
            }));
        }
        if !matches!(step, "folder-gone" | "record-gone") {
            let checkout = Path::new(row.path.as_str());
            assert!(
                checkout
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(".repo-task-cart-removing-")
            );
            assert_eq!(
                git(checkout, &["branch", "--show-current"]).await,
                row.branch
            );
            assert_eq!(git(checkout, &["status", "--porcelain"]).await, "");
            git(checkout, &["commit", "--allow-empty", "-qm", "kept"]).await;
        }
    }
}

#[tokio::test]
async fn interrupted_checkout_and_private_branch_are_listed_without_actions() {
    let f = fixture(|_| {}).await;
    let made = f.create("aside").await;
    let old = f.scratch.join(".repo-task-aside-removing-0123456789abcdef");
    let from = made.tree.path.as_str();
    git(&f.repo, &["worktree", "move", from, old.to_str().unwrap()]).await;
    let private = "tauminus-removing/other-0123456789abcdef";
    git(&f.repo, &["branch", private]).await;
    git(&f.repo, &["branch", "task/unrelated"]).await;
    let other = f.scratch.join("linked");
    git(
        &f.repo,
        &["worktree", "add", "-b", "linked", other.to_str().unwrap()],
    )
    .await;
    let linked = f
        .projects
        .add(
            HostRef::Local,
            other.to_str().unwrap(),
            None,
            ProjectOrigin::Manual,
        )
        .await
        .unwrap();
    let rows = f.projects.task_worktrees(&linked.project.id).await.unwrap();
    assert_eq!(rows.len(), 2);
    for row in rows {
        assert!(!row.path.as_str().contains("linked-task"));
        let note = row.recovery.unwrap();
        assert!(!note.contains("linked-task"));
        assert!(note.contains(&row.branch) && note.contains(&made.base));
    }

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
            assert!(note.contains(private), "{note}");
        } else {
            assert_eq!(row.branch, "task/aside");
            assert_eq!(Path::new(row.path.as_str()), old);
            assert!(!note.contains(from), "{note}");
        }
    }
    git(&old, &["switch", "--detach"]).await;
    let rows = f.projects.task_worktrees(&f.project).await.unwrap();
    let checkout = rows
        .iter()
        .find(|r| Path::new(r.path.as_str()) == old)
        .unwrap();
    let note = checkout.recovery.as_deref().unwrap();
    assert!(note.contains("detached HEAD"), "{note}");
    assert!(note.contains(&made.base));

    std::fs::write(old.join(".env"), "late").unwrap();
    std::fs::remove_file(old.join(".git")).unwrap();
    let rows = f.projects.task_worktrees(&f.project).await.unwrap();
    assert!(
        rows.iter().any(|row| Path::new(row.path.as_str()) == old),
        "{rows:?}"
    );
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn b1228_a_ref_in_the_way_of_the_private_name_leaves_the_task_branch() {
    let f = fixture(|_| {}).await;
    let made = f.create("cart").await;
    git(&f.repo, &["branch", "tauminus-removing"]).await;

    let end = f.projects.finish_agent_worktree(&made).await;

    let AgentWorktreeEnd::Kept { path, branch, .. } = end else {
        panic!("{end:?}");
    };
    assert_eq!(branch, "task/cart");
    assert_eq!(
        git(&f.repo, &["rev-parse", "--verify", "refs/heads/task/cart"]).await,
        made.base
    );
    assert!(Path::new(path.as_str()).join("file.txt").is_file());
    assert_ne!(path, made.tree.path);
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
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
    let made = f.create("locked").await;
    let checkout = PathBuf::from(made.tree.path.as_str());
    let before = std::fs::read_to_string(checkout.join("file.txt")).unwrap();
    armed.store(true, Ordering::SeqCst);

    let end = f.projects.finish_agent_worktree(&made).await;

    assert!(!armed.load(Ordering::SeqCst), "the hook did not run");
    let AgentWorktreeEnd::Kept { path, why, .. } = end else {
        panic!("{end:?}");
    };
    assert!(matches!(why, TaskWorktreeError::Operation), "{why}");
    let checkout = PathBuf::from(path.as_str());
    assert!(lock.lock().unwrap().is_file());
    assert_eq!(
        std::fs::read_to_string(checkout.join("file.txt")).unwrap(),
        before
    );
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn b1228_a_removal_that_keeps_the_checkout_gives_back_the_index_lock() {
    let armed = Arc::new(AtomicBool::new(false));
    let hook = {
        let armed = Arc::clone(&armed);
        move |request: &ExecRequest| {
            if has(request, REMOVING) && armed.swap(false, Ordering::SeqCst) {
                std::fs::write(Path::new(&request.argv[1]).join(".env"), "secret\n").unwrap();
            }
        }
    };
    let f = fixture(hook).await;
    let made = f.create("unlock").await;
    armed.store(true, Ordering::SeqCst);

    let end = f.projects.finish_agent_worktree(&made).await;

    assert!(!armed.load(Ordering::SeqCst), "the hook did not run");
    let AgentWorktreeEnd::Kept { path, .. } = end else {
        panic!("{end:?}")
    };
    let checkout = PathBuf::from(path.as_str());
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

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn a_branch_renamed_during_the_removal_is_listed_with_its_folder() {
    let f = fixture(|request| {
        if has(request, "branch") && has(request, "-m") {
            git_sync(
                &folder_of(request),
                &["branch", "-m", "task/cart", "task/next"],
            );
        }
    })
    .await;
    let made = f.create("cart").await;
    let end = f.projects.finish_agent_worktree(&made).await;
    let AgentWorktreeEnd::Kept { path, branch, .. } = end else {
        panic!("{end:?}")
    };
    assert_eq!(branch, "task/next");
    let rows = f.projects.task_worktrees(&f.project).await.unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!((&rows[0].path, &rows[0].branch), (&path, &branch));
    let note = rows[0].recovery.as_deref().unwrap();
    assert!(note.contains(&made.base), "{note}");
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn a_folder_left_without_its_link_is_reported_with_its_branch() {
    let f = fixture(|request| {
        if has(request, REMOVING) {
            let folder = Path::new(&request.argv[1]);
            std::fs::write(folder.join(".env"), "late").unwrap();
            std::fs::remove_file(folder.join(".git")).unwrap();
        }
    })
    .await;
    let made = f.create("cart").await;
    let end = f.projects.finish_agent_worktree(&made).await;
    let AgentWorktreeEnd::Kept { path, branch, .. } = end else {
        panic!("{end:?}")
    };
    assert!(branch.starts_with("tauminus-removing/cart-"), "{branch}");
    let kept = Path::new(path.as_str());
    assert_eq!(std::fs::read(kept.join(".env")).unwrap(), b"late");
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

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn an_edit_saved_while_the_files_are_deleted_survives() {
    let saved = Arc::new(Mutex::new(None::<std::thread::JoinHandle<()>>));
    let f = {
        let saved = Arc::clone(&saved);
        fixture(move |request| {
            if has(request, REMOVING) {
                let folder = PathBuf::from(&request.argv[1]);
                *saved.lock().unwrap() = Some(std::thread::spawn(move || {
                    while folder.join(".gitignore").exists() {
                        std::hint::spin_loop();
                    }
                    let last = folder.join("many/1999");
                    std::fs::write(&last, "saved by the agent").unwrap();
                }));
            }
        })
        .await
    };
    std::fs::create_dir(f.repo.join("many")).unwrap();
    for index in 0..2000 {
        std::fs::write(f.repo.join(format!("many/{index:04}")), "base").unwrap();
    }
    git(&f.repo, &["add", "."]).await;
    git(&f.repo, &["commit", "-qm", "many"]).await;
    let made = f.create("edit").await;

    let end = f.projects.finish_agent_worktree(&made).await;

    let writer = saved.lock().unwrap().take().unwrap();
    writer.join().unwrap();
    let AgentWorktreeEnd::Kept { path, why, .. } = end else {
        panic!("{end:?}");
    };
    assert!(matches!(why, TaskWorktreeError::Dirty), "{why}");
    let kept = Path::new(path.as_str());
    let last = std::fs::read_to_string(kept.join("many/1999")).unwrap();
    assert_eq!(last, "saved by the agent");
    assert_eq!(
        git(kept, &["status", "--porcelain", "--ignored"]).await,
        "M many/1999"
    );
    let rows = f.projects.task_worktrees(&f.project).await.unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].path, path);
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn an_edit_with_the_old_size_and_time_keeps_the_checkout() {
    let f = fixture(|_| {}).await;
    git(&f.repo, &["config", "core.trustctime", "false"]).await;
    let made = f.create("quiet").await;
    let file = Path::new(made.tree.path.as_str()).join("file.txt");
    let time = std::fs::metadata(&file).unwrap().modified().unwrap();
    // Git reads a file again when its index is not newer than the file.
    let old = time - std::time::Duration::from_secs(3600);
    let touch = |time| {
        let file = std::fs::File::options().write(true).open(&file).unwrap();
        file.set_modified(time).unwrap();
    };
    touch(old);
    let checkout = Path::new(made.tree.path.as_str());
    git(checkout, &["update-index", "--refresh"]).await;
    // Git can have written the line with a carriage return.
    let edit = std::fs::read_to_string(&file)
        .unwrap()
        .replace("one", "two");
    std::fs::write(&file, &edit).unwrap();
    touch(old);
    assert_eq!(git(checkout, &["status", "--porcelain"]).await, "");

    let end = f.projects.finish_agent_worktree(&made).await;

    let AgentWorktreeEnd::Kept { path, why, .. } = end else {
        panic!("{end:?}");
    };
    assert!(matches!(why, TaskWorktreeError::Dirty), "{why}");
    let kept = Path::new(path.as_str()).join("file.txt");
    assert_eq!(std::fs::read_to_string(kept).unwrap(), edit);
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn only_worktree_settings_the_agent_changed_keep_the_checkout() {
    let f = fixture(|_| {}).await;
    git(&f.repo, &["config", "extensions.worktreeConfig", "true"]).await;
    git(&f.repo, &["config", "--worktree", "core.autocrlf", "false"]).await;
    let made = f.create("same").await;
    assert!(made.settings.is_some());
    let end = f.projects.finish_agent_worktree(&made).await;
    assert!(matches!(end, AgentWorktreeEnd::Removed), "{end:?}");

    let made = f.create("changed").await;
    let checkout = Path::new(made.tree.path.as_str());
    git(checkout, &["config", "--worktree", "user.name", "agent"]).await;
    let end = f.projects.finish_agent_worktree(&made).await;
    let AgentWorktreeEnd::Kept { path, why, .. } = end else {
        panic!("{end:?}");
    };
    assert!(matches!(why, TaskWorktreeError::Operation), "{why}");
    let kept = Path::new(path.as_str());
    let name = git(kept, &["config", "--worktree", "user.name"]).await;
    assert_eq!(name, "agent");
}

#[tokio::test]
async fn an_ordinary_task_of_a_dotted_repository_is_listed_once() {
    let f = fixture(|_| {}).await;
    let dotted = f.scratch.join(".repo");
    let to = dotted.to_str().unwrap();
    git(&f.scratch, &["clone", "-q", "repo", to]).await;
    let added = f
        .projects
        .add(HostRef::Local, to, None, ProjectOrigin::Manual)
        .await
        .unwrap();
    let made = f
        .projects
        .create_task_worktree(&added.project.id, to, "cart-removing-0123456789abcdef")
        .await
        .unwrap();

    let rows = f.projects.task_worktrees(&added.project.id).await.unwrap();

    let [row] = rows.as_slice() else {
        panic!("{rows:?}");
    };
    assert_eq!(row.path, made.path);
    assert!(row.identity.is_some() && row.recovery.is_none());
}

#[tokio::test]
async fn a_checkout_switched_as_its_settings_are_read_is_not_reported_made() {
    let armed = Arc::new(AtomicBool::new(false));
    let hook = {
        let armed = Arc::clone(&armed);
        move |request: &ExecRequest| {
            if has(request, "--get-regexp") {
                let folder = folder_of(request);
                if folder.ends_with("repo-task-cart") && armed.swap(false, Ordering::SeqCst) {
                    std::fs::write(folder.join(".env"), "SECRET=1\n").unwrap();
                    std::fs::write(folder.join("new.txt"), "new\n").unwrap();
                    git_sync(&folder, &["switch", "-q", "side"]);
                }
            }
        }
    };
    let f = fixture_with_history(hook).await;
    git(&f.repo, &["branch", "side", "HEAD~1"]).await;
    std::fs::write(
        f.repo.join(".git/cart.config"),
        "[branch \"task/cart\"]\n\tremote = .\n\tmerge = refs/heads/main\n",
    )
    .unwrap();
    let key = "includeIf.onbranch:task/cart.path";
    git(&f.repo, &["config", key, "cart.config"]).await;
    let base = git(&f.repo, &["rev-parse", "HEAD"]).await;
    armed.store(true, Ordering::SeqCst);

    let made = f
        .projects
        .create_agent_worktree(&f.folder, Some("cart"), "1a2b3c4d")
        .await;

    assert!(!armed.load(Ordering::SeqCst), "the hook did not run");
    let Err(TaskWorktreeError::Interrupted { branch, path, .. }) = made else {
        panic!("{made:?}");
    };
    assert_eq!(branch, "task/cart");
    assert_eq!(git(&f.repo, &["rev-parse", "task/cart"]).await, base);
    let kept = Path::new(&path);
    assert!(registered(&f.repo, kept).await);
    assert_eq!(git(kept, &["branch", "--show-current"]).await, "side");
    assert_eq!(std::fs::read(kept.join(".env")).unwrap(), b"SECRET=1\n");
    assert_eq!(std::fs::read(kept.join("new.txt")).unwrap(), b"new\n");
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn waiting_for_a_save_does_not_block_another_checkout() {
    let f = fixture(|_| {}).await;
    let made = f.create("late").await;
    let admin = git(
        Path::new(made.tree.path.as_str()),
        &["rev-parse", "--absolute-git-dir"],
    )
    .await;
    let lock = Path::new(&admin).join("index.lock");
    let (waiting, ready) = tokio::sync::oneshot::channel();
    let (release, writer) = tokio::sync::oneshot::channel();
    *f.recovery.lock().unwrap() = Some(Box::pin(async move {
        waiting.send(()).unwrap();
        writer.await.unwrap();
        Ok(())
    }));
    let finish = f.projects.finish_agent_worktree(&made);
    tokio::pin!(finish);
    tokio::select! {
        result = &mut finish => panic!("{result:?}"),
        result = ready => result.unwrap(),
    }
    assert!(lock.is_file());
    let gitdir = std::fs::read_to_string(Path::new(&admin).join("gitdir")).unwrap();
    let checkout = Path::new(gitdir.trim()).parent().unwrap();
    let restored = std::fs::read(checkout.join(".gitignore"));
    let other = tokio::time::timeout(std::time::Duration::from_secs(5), f.create("other")).await;
    release.send(()).unwrap();
    let end = finish.await;
    assert_eq!(restored.unwrap(), b".env\n");
    assert!(matches!(end, AgentWorktreeEnd::Kept { .. }), "{end:?}");
    assert!(!lock.exists());
    assert!(other.is_ok(), "waiting for a save blocked another checkout");
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn a_failed_restore_still_runs_recovery_and_reports_both_errors() {
    let restores = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&restores);
    let f = fixture(move |request| {
        if has(request, "checkout-index") {
            count.fetch_add(1, Ordering::SeqCst);
            std::fs::write(folder_of(request).join(".gitignore"), "newer").unwrap();
        }
    })
    .await;
    let made = f.create("late").await;
    *f.recovery.lock().unwrap() = Some(Box::pin(async {
        Err(ExecError::ScopeChanged("save at /proc/123/fd/4".into()))
    }));

    let end = f.projects.finish_agent_worktree(&made).await;
    let AgentWorktreeEnd::Kept {
        path,
        why: TaskWorktreeError::Restore { why, error },
        ..
    } = end
    else {
        panic!("{end:?}");
    };
    assert_eq!(restores.load(Ordering::SeqCst), 1);
    assert!(why.contains("save at /proc/123/fd/4"), "{why}");
    assert!(error.contains(".gitignore"), "{error}");
    assert_eq!(
        std::fs::read(Path::new(path.as_str()).join(".gitignore")).unwrap(),
        b"newer"
    );
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn a_save_through_a_file_opened_earlier_survives() {
    for (name, early) in [("early", true), ("late", false)] {
        let open = Arc::new(Mutex::new(None::<std::fs::File>));
        let done = Arc::new(AtomicBool::new(false));
        let writer = Arc::new(Mutex::new(None::<std::thread::JoinHandle<()>>));
        let options = || std::fs::File::options().write(true).clone();
        let f = {
            let (open, done, writer) = (Arc::clone(&open), Arc::clone(&done), Arc::clone(&writer));
            fixture(move |request| {
                if has(request, REMOVING) {
                    let path = Path::new(&request.argv[1]).join("large.bin");
                    let opened = open.lock().unwrap().take();
                    let mut file = opened.unwrap_or_else(|| options().open(&path).unwrap());
                    let done = Arc::clone(&done);
                    *writer.lock().unwrap() = Some(std::thread::spawn(move || {
                        // Its first bytes are read again as soon as it has its private name.
                        while path.exists() && !done.load(Ordering::SeqCst) {
                            std::thread::yield_now();
                        }
                        std::io::Write::write_all(&mut file, b"edited").unwrap();
                        file.sync_all().unwrap();
                    }));
                }
            })
            .await
        };
        std::fs::write(f.repo.join("large.bin"), vec![0; 32 << 20]).unwrap();
        git(&f.repo, &["add", "."]).await;
        git(&f.repo, &["commit", "-qm", "large"]).await;
        let made = f.create(name).await;
        if early {
            let path = Path::new(made.tree.path.as_str()).join("large.bin");
            *open.lock().unwrap() = Some(options().open(path).unwrap());
        }

        let end = f.projects.finish_agent_worktree(&made).await;

        done.store(true, Ordering::SeqCst);
        let started = writer.lock().unwrap().take();
        if let Some(writer) = started {
            writer.join().unwrap();
        } else {
            let mut file = open.lock().unwrap().take().unwrap();
            std::io::Write::write_all(&mut file, b"edited").unwrap();
        }
        let AgentWorktreeEnd::Kept { path, .. } = end else {
            panic!("{name}: {end:?}");
        };
        let kept = std::fs::read(Path::new(path.as_str()).join("large.bin")).unwrap();
        assert_eq!((&kept[..6], kept.len()), (&b"edited"[..], 32 << 20));
    }
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn settings_someone_wrote_for_the_branch_are_never_removed() {
    let repo = Arc::new(Mutex::new(PathBuf::new()));
    let hidden = Arc::clone(&repo);
    let f = fixture(move |request| {
        let repo = hidden.lock().unwrap();
        if has(request, "worktree") && has(request, "remove") && !repo.as_os_str().is_empty() {
            let private = git_sync(
                &repo,
                &[
                    "branch",
                    "--list",
                    "--format=%(refname:short)",
                    "tauminus-removing/*",
                ],
            );
            let key = format!("branch.{private}.description");
            git_sync(&repo, &["config", &key, "late text"]);
        }
    })
    .await;
    // The first is one no list of the user's settings would name.
    for (index, key) in ["mynote", "description", "remote"].into_iter().enumerate() {
        let made = f.create(&format!("kept{index}")).await;
        let key = format!("branch.{}.{key}", made.tree.branch);
        git(&f.repo, &["config", &key, "review text"]).await;

        let end = f.projects.finish_agent_worktree(&made).await;

        let AgentWorktreeEnd::Kept { path, branch, why } = end else {
            panic!("{key}: {end:?}");
        };
        assert_eq!((&path, &branch), (&made.tree.path, &made.tree.branch));
        assert!(why.to_string().contains(&branch), "{why}");
        assert_eq!(git(&f.repo, &["config", &key]).await, "review text");
    }

    repo.lock().unwrap().clone_from(&f.repo);
    let made = f.create("late").await;
    let end = f.projects.finish_agent_worktree(&made).await;
    let AgentWorktreeEnd::BranchLeft { branch, .. } = end else {
        panic!("{end:?}");
    };
    assert!(branch.starts_with("tauminus-removing/late-"), "{branch}");
    let key = format!("branch.{branch}.description");
    assert_eq!(git(&f.repo, &["config", &key]).await, "late text");
    assert_eq!(git(&f.repo, &["rev-parse", &branch]).await, made.base);
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn a_file_someone_deletes_during_the_removal_stays_deleted() {
    let f = fixture(|request| {
        if has(request, REMOVING) {
            std::fs::remove_file(Path::new(&request.argv[1]).join("file.txt")).unwrap();
        }
    })
    .await;
    let made = f.create("gone").await;

    let end = f.projects.finish_agent_worktree(&made).await;

    let AgentWorktreeEnd::Kept { path, why, .. } = end else {
        panic!("{end:?}");
    };
    assert!(matches!(why, TaskWorktreeError::Dirty), "{why}");
    let status = git(Path::new(path.as_str()), &["status", "--porcelain"]).await;
    // `.gitignore`, which the removal had deleted before it, is back.
    assert_eq!(status, "D file.txt");
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn a_branch_renamed_during_the_removal_does_not_keep_the_files_away() {
    let f = fixture(|request| {
        if has(request, REMOVING) {
            std::fs::write(Path::new(&request.argv[1]).join(".env"), "late").unwrap();
        }
        if has(request, "checkout-index") {
            git_sync(&folder_of(request), &["branch", "-m", "mine"]);
        }
    })
    .await;
    let made = f.create("cart").await;

    let end = f.projects.finish_agent_worktree(&made).await;

    let AgentWorktreeEnd::Kept { path, branch, .. } = end else {
        panic!("{end:?}");
    };
    assert_eq!(branch, "mine");
    let status = git(
        Path::new(path.as_str()),
        &["status", "--porcelain", "--ignored"],
    );
    assert_eq!(status.await, "!! .env");
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn a_private_branch_renamed_without_reflogs_is_still_found() {
    let f = fixture(|request| {
        if let Some(private) = deleting_private(request) {
            git_sync(
                &folder_of(request),
                &["branch", "-m", private, "task/stolen"],
            );
        }
    })
    .await;
    git(&f.repo, &["config", "core.logAllRefUpdates", "false"]).await;
    let made = f.create("away").await;

    let end = f.projects.finish_agent_worktree(&made).await;

    let AgentWorktreeEnd::BranchLeft { branch, .. } = end else {
        panic!("{end:?}");
    };
    assert_eq!(branch, "task/stolen");
    for name in ["task/stolen", "elsewhere"] {
        if name != "task/stolen" {
            git(&f.repo, &["branch", "-m", "task/stolen", name]).await;
        }
        let rows = f.projects.task_worktrees(&f.project).await.unwrap();
        let [row] = rows.as_slice() else {
            panic!("{name}: {rows:?}");
        };
        assert_eq!(row.branch, name);
        assert!(row.recovery.as_deref().unwrap().contains(&made.base));
    }
}

#[tokio::test]
async fn only_the_former_name_itself_identifies_a_renamed_branch() {
    let f = fixture(|_| {}).await;
    for (from, to) in [
        ("tauminus-removing/demo", "task/unrelated"),
        ("tauminus-removing/demo-0123", "other"),
    ] {
        git(&f.repo, &["branch", from]).await;
        git(&f.repo, &["branch", "-m", from, to]).await;
    }
    let rows = f.projects.task_worktrees(&f.project).await.unwrap();
    assert_eq!(rows, []);

    let made = f.create("cart").await;
    git(&f.repo, &["worktree", "remove", made.tree.path.as_str()]).await;
    git(&f.repo, &["branch", "-D", "task/cart"]).await;
    git(&f.repo, &["branch", "task/cart2"]).await;
    git(&f.repo, &["branch", "-m", "task/cart2", "saved"]).await;
    let end = f.projects.finish_agent_worktree(&made).await;
    assert!(
        matches!(end, AgentWorktreeEnd::CleanupFailed { .. }),
        "{end:?}"
    );
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_clean_checkout_stays_where_no_call_excludes_writers() {
    let f = fixture(|_| {}).await;
    let made = f.create("clean").await;

    let end = f.projects.finish_agent_worktree(&made).await;

    let AgentWorktreeEnd::Kept { path, branch, why } = end else {
        panic!("{end:?}");
    };
    assert_eq!((path, branch), (made.tree.path, made.tree.branch));
    assert!(why.to_string().contains("cannot tell"), "{why}");
}

/// Acts right before the `at`th Git call in the checkout `repo-task-cart`, and says whether it did.
fn before_call(at: usize, act: fn(&Path)) -> (Arc<AtomicBool>, impl Fn(&ExecRequest)) {
    let (calls, acted) = (AtomicUsize::new(0), Arc::new(AtomicBool::new(false)));
    let seen = Arc::clone(&acted);
    let hook = move |request: &ExecRequest| {
        if request.argv.iter().any(|word| word == "-C") {
            let folder = folder_of(request);
            if folder.ends_with("repo-task-cart") && calls.fetch_add(1, Ordering::SeqCst) == at {
                act(&folder);
                seen.store(true, Ordering::SeqCst);
            }
        }
    };
    (acted, hook)
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn settings_saved_at_any_step_after_the_registration_survive() {
    let args = ["config", "--worktree", "user.name"];
    for copied in [true, false] {
        for at in 0.. {
            let (acted, hook) = before_call(at, |folder| {
                git_sync(folder, &["config", "--worktree", "user.name", "agent"]);
            });
            let f = fixture(hook).await;
            git(&f.repo, &["config", "extensions.worktreeConfig", "true"]).await;
            if copied {
                git(&f.repo, &["config", "--worktree", "core.autocrlf", "false"]).await;
            }
            let created = f
                .projects
                .create_agent_worktree(&f.folder, Some("cart"), "1a2b3c4d")
                .await;
            let during = acted.load(Ordering::SeqCst);
            let path = match created {
                Ok(made) => match f.projects.finish_agent_worktree(&made).await {
                    AgentWorktreeEnd::Kept { path, .. } => path.to_string(),
                    end => panic!("{at}: {end:?}"),
                },
                Err(TaskWorktreeError::Interrupted { path, .. }) => path,
                Err(error) => panic!("{at}: {error}"),
            };
            assert_eq!(git(Path::new(&path), &args).await, "agent", "{at}");
            if !during {
                assert!(at > 2, "the creation makes only {at} calls");
                break;
            }
        }
    }
}

#[tokio::test]
async fn a_checkout_switched_at_any_step_of_the_creation_is_not_reported_made() {
    for at in 0.. {
        let (acted, hook) = before_call(at, |folder| {
            std::fs::write(folder.join(".env"), "SECRET=1\n").unwrap();
            std::fs::write(folder.join("new.txt"), "new\n").unwrap();
            git_sync(folder, &["switch", "-q", "side"]);
        });
        let f = fixture_with_history(hook).await;
        git(&f.repo, &["branch", "side", "HEAD~1"]).await;
        let base = git(&f.repo, &["rev-parse", "HEAD"]).await;

        let made = f
            .projects
            .create_agent_worktree(&f.folder, Some("cart"), "1a2b3c4d")
            .await;

        if !acted.load(Ordering::SeqCst) {
            assert!(at > 2 && made.is_ok(), "{at}: {made:?}");
            break;
        }
        let Err(TaskWorktreeError::Interrupted { branch, path, .. }) = made else {
            panic!("{at}: {made:?}");
        };
        assert_eq!(branch, "task/cart");
        assert_eq!(git(&f.repo, &["rev-parse", "task/cart"]).await, base);
        let kept = Path::new(&path);
        assert!(registered(&f.repo, kept).await);
        assert_eq!(std::fs::read(kept.join(".env")).unwrap(), b"SECRET=1\n");
        assert_eq!(std::fs::read(kept.join("new.txt")).unwrap(), b"new\n");
    }
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn a_commit_that_only_a_log_names_keeps_the_worktree() {
    // Unlike `git commit`, this leaves no message file behind.
    let work = ["revert", "--no-edit", "HEAD"];
    let subject = "Revert \"base\"";
    let back = ["reset", "-q", "--hard", "HEAD~"];
    let cases: [(&str, &[&[&str]], &str); 4] = [
        ("branch", &[&work, &back], "HEAD@{1}"),
        (
            "detached",
            &[
                &["switch", "-q", "--detach"],
                &work,
                &["switch", "-q", "task/cart"],
            ],
            "HEAD@{1}",
        ),
        (
            "branch log",
            &[&work, &back, &["reflog", "expire", "--expire=now", "HEAD"]],
            "task/cart@{1}",
        ),
        (
            "no logs",
            &[
                &["config", "core.logAllRefUpdates", "false"],
                &["reflog", "expire", "--expire=now", "--all"],
                &work,
                &back,
            ],
            "ORIG_HEAD",
        ),
    ];
    for (name, steps, at) in cases {
        let f = fixture(|_| {}).await;
        let made = f.create("cart").await;
        let checkout = Path::new(made.tree.path.as_str());
        for step in steps {
            git(checkout, step).await;
        }
        assert_eq!(
            git(checkout, &["status", "--porcelain"]).await,
            "",
            "{name}"
        );
        assert_eq!(
            git(checkout, &["log", "-1", "--format=%s", at]).await,
            subject,
            "{name}"
        );

        let end = f.projects.finish_agent_worktree(&made).await;

        let AgentWorktreeEnd::Kept { path, .. } = end else {
            panic!("{name}: {end:?}");
        };
        assert_eq!(path, made.tree.path);
        assert_eq!(
            git(checkout, &["log", "-1", "--format=%s", at]).await,
            subject,
            "{name}"
        );
    }
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn a_worktree_git_was_used_in_without_work_is_removed() {
    let f = fixture_with_history(|_| {}).await;
    let made = f.create("cart").await;
    let checkout = Path::new(made.tree.path.as_str());
    git(checkout, &["fetch", "-q", f.repo.to_str().unwrap(), "main"]).await;
    std::fs::write(checkout.join("file.txt"), "set aside\n").unwrap();
    git(checkout, &["stash", "-q"]).await;
    git(checkout, &["reset", "-q", "--hard"]).await;
    git(checkout, &["switch", "-q", "--detach"]).await;
    git(checkout, &["switch", "-q", "task/cart"]).await;
    let end = f.projects.finish_agent_worktree(&made).await;
    assert!(matches!(end, AgentWorktreeEnd::Removed), "{end:?}");
    assert_eq!(
        git(&f.repo, &["show", "stash@{0}:file.txt"]).await,
        "set aside"
    );
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn lines_a_git_filter_hides_keep_the_checkout() {
    let f = fixture(|_| {}).await;
    git(&f.repo, &["config", "filter.strip.clean", "sed /^output/d"]).await;
    std::fs::write(f.repo.join(".gitattributes"), "*.nb filter=strip\n").unwrap();
    std::fs::write(f.repo.join("a.nb"), "code\n").unwrap();
    git(&f.repo, &["add", "."]).await;
    git(&f.repo, &["commit", "-qm", "notebook"]).await;
    let made = f.create("cart").await;
    let checkout = Path::new(made.tree.path.as_str());
    std::fs::write(checkout.join("a.nb"), "code\noutput\n").unwrap();
    git(checkout, &["add", "a.nb"]).await;
    assert_eq!(git(checkout, &["status", "--porcelain"]).await, "");

    let end = f.projects.finish_agent_worktree(&made).await;

    let AgentWorktreeEnd::Kept { path, .. } = end else {
        panic!("{end:?}");
    };
    let kept = Path::new(path.as_str()).join("a.nb");
    assert_eq!(std::fs::read(kept).unwrap(), b"code\noutput\n");
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn a_private_branch_renamed_back_and_forth_is_found() {
    let f = fixture(|request| {
        if let Some(private) = deleting_private(request) {
            let repo = folder_of(request).parent().unwrap().to_owned();
            for names in [[private, "saved"], ["saved", private], [private, "saved"]] {
                git_sync(&repo, &["branch", "-m", names[0], names[1]]);
            }
        }
    })
    .await;
    let made = f.create("cart").await;
    let end = f.projects.finish_agent_worktree(&made).await;
    let AgentWorktreeEnd::BranchLeft { branch, .. } = end else {
        panic!("{end:?}");
    };
    assert_eq!(branch, "saved");
}

/// A branch that is moved and put back is as before, except for its log.
fn leave_commit(repo: &Path, branch: &str) {
    let reference = format!("refs/heads/{branch}");
    let base = git_sync(repo, &["rev-parse", &reference]);
    let tree = format!("{base}^{{tree}}");
    let work = git_sync(repo, &["commit-tree", "-p", &base, "-m", "work", &tree]);
    git_sync(repo, &["update-ref", &reference, &work, &base]);
    git_sync(repo, &["update-ref", &reference, &base, &work]);
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn a_commit_that_only_the_start_of_a_log_record_names_keeps_the_checkout() {
    let f = fixture(|_| {}).await;
    let made = f.create("cart").await;
    leave_commit(&f.repo, "task/cart");
    // What remains says only where the branch came from.
    git(&f.repo, &["reflog", "delete", "task/cart@{1}"]).await;
    let end = f.projects.finish_agent_worktree(&made).await;
    let AgentWorktreeEnd::Kept { path, why, .. } = end else {
        panic!("{end:?}");
    };
    assert!(matches!(why, TaskWorktreeError::Moved), "{why}");
    assert_eq!(path, made.tree.path);
}

#[tokio::test]
async fn a_list_that_git_cannot_complete_is_an_error() {
    let f = fixture(|_| {}).await;
    let broken = f.repo.join(".git/refs/heads/broken");
    std::fs::write(&broken, format!("{}\n", "a".repeat(40))).unwrap();
    let end = f.projects.task_worktrees(&f.project).await;
    assert!(matches!(end, Err(TaskWorktreeError::List)), "{end:?}");
    std::fs::remove_file(broken).unwrap();
    // A repository without a commit has nothing to list.
    std::fs::remove_dir_all(f.repo.join(".git")).unwrap();
    git(&f.repo, &["init", "-q"]).await;
    let rows = f.projects.task_worktrees(&f.project).await.unwrap();
    assert!(rows.is_empty(), "{rows:?}");
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn a_commit_left_just_before_the_private_branch_goes_keeps_it() {
    let f = fixture(|request| {
        if let Some(private) = deleting_private(request) {
            leave_commit(folder_of(request).parent().unwrap(), private);
        }
    })
    .await;
    let made = f.create("cart").await;
    let end = f.projects.finish_agent_worktree(&made).await;
    let AgentWorktreeEnd::BranchLeft { branch, error } = end else {
        panic!("{end:?}");
    };
    assert!(error.to_string().contains("only its log names"), "{error}");
    let left = format!("{branch}@{{1}}");
    assert_eq!(
        git(&f.repo, &["log", "-1", "--format=%s", &left]).await,
        "work"
    );
    let kept = git(&f.repo, &["log", "--all", "--reflog", "--format=%s"]).await;
    assert!(kept.lines().any(|line| line == "work"), "{kept}");
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
async fn a_commit_left_again_on_the_private_branch_keeps_it() {
    let f = fixture(|request| {
        if let Some(private) = request.argv.iter().find_map(|arg| {
            arg.strip_prefix("refs/heads/tauminus-removing/")?
                .strip_suffix("^{commit}")
        }) {
            let repo = folder_of(request).parent().unwrap().to_owned();
            let private = format!("tauminus-removing/{private}");
            git_sync(&repo, &["switch", "-q", &private]);
            git_sync(&repo, &["commit", "--allow-empty", "-qm", "work"]);
            git_sync(&repo, &["reset", "-q", "--hard", "HEAD~"]);
            git_sync(&repo, &["switch", "-q", "main"]);
        }
    })
    .await;
    let made = f.create("cart").await;
    let end = f.projects.finish_agent_worktree(&made).await;
    let AgentWorktreeEnd::BranchLeft { branch, .. } = end else {
        panic!("{end:?}");
    };
    let left = format!("{branch}@{{1}}");
    assert_eq!(
        git(&f.repo, &["log", "-1", "--format=%s", &left]).await,
        "work"
    );
}
