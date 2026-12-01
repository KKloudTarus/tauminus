// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::BTreeMap;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use tauminus_domain::{Host, HostName, Inventory, OsFamily};

use crate::ports::{BoxFuture, ExecError, ExecOutput, HostStore};

use super::*;

#[derive(Default)]
struct MemoryProjects {
    saved: StdMutex<Option<ProjectList>>,
    saves: AtomicUsize,
    fail: AtomicBool,
    /// The next save reports that another window changed the file.
    conflict: AtomicBool,
    /// What another window left behind, loaded after a conflict.
    other: StdMutex<Option<ProjectList>>,
    next: AtomicUsize,
}

impl ProjectStore for MemoryProjects {
    fn load(&self) -> BoxFuture<'_, Result<ProjectList, StoreError>> {
        let list = self
            .other
            .lock()
            .unwrap()
            .take()
            .or_else(|| self.saved.lock().unwrap().clone())
            .unwrap_or_default();
        Box::pin(async move { Ok(list) })
    }

    fn save<'a>(&'a self, projects: &'a ProjectList) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            if self.fail.load(Ordering::Relaxed) {
                return Err(StoreError::Io(std::io::Error::other("disk full")));
            }
            if self.conflict.swap(false, Ordering::Relaxed) {
                return Err(StoreError::Conflict);
            }
            self.saves.fetch_add(1, Ordering::Relaxed);
            *self.saved.lock().unwrap() = Some(projects.clone());
            Ok(())
        })
    }

    fn new_id(&self) -> String {
        format!("p{}", self.next.fetch_add(1, Ordering::Relaxed))
    }
}

#[derive(Default)]
struct MemoryHosts(StdMutex<Option<Inventory>>);

impl HostStore for MemoryHosts {
    fn load(&self) -> BoxFuture<'_, Result<Inventory, StoreError>> {
        let inventory = self.0.lock().unwrap().clone().unwrap_or_default();
        Box::pin(async move { Ok(inventory) })
    }

    fn save<'a>(&'a self, inventory: &'a Inventory) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            *self.0.lock().unwrap() = Some(inventory.clone());
            Ok(())
        })
    }

    fn new_id(&self) -> String {
        "x".to_owned()
    }
}

/// Folders per host, as a map from the normalised path text. A path not in
/// the map is missing. The family is per host too.
#[derive(Default)]
struct FakeFolders {
    folders: StdMutex<BTreeMap<(HostRef, String), Result<(), FolderProblem>>>,
    windows: StdMutex<Vec<HostRef>>,
    probes: AtomicUsize,
}

impl FakeFolders {
    fn set(&self, host: &HostRef, path: &str, state: Result<(), FolderProblem>) {
        self.folders
            .lock()
            .unwrap()
            .insert((host.clone(), path.to_owned()), state);
    }

    fn remove(&self, host: &HostRef, path: &str) {
        self.folders
            .lock()
            .unwrap()
            .remove(&(host.clone(), path.to_owned()));
    }
}

impl HostFolders for FakeFolders {
    fn family<'a>(&'a self, host: &'a HostRef) -> BoxFuture<'a, Result<OsFamily, FolderProblem>> {
        let family = if self.windows.lock().unwrap().contains(host) {
            OsFamily::Windows
        } else {
            OsFamily::Posix
        };
        Box::pin(async move { Ok(family) })
    }

    fn probe<'a>(
        &'a self,
        host: &'a HostRef,
        path: &'a HostPath,
    ) -> BoxFuture<'a, Result<(), FolderProblem>> {
        self.probes.fetch_add(1, Ordering::Relaxed);
        let found = self
            .folders
            .lock()
            .unwrap()
            .get(&(host.clone(), path.as_str().to_owned()))
            .cloned()
            .unwrap_or(Err(FolderProblem::Missing));
        Box::pin(async move { found })
    }
}

/// Answers by argv suffix and records every call.
#[derive(Default)]
struct FakeExec {
    calls: StdMutex<Vec<(HostRef, ExecRequest)>>,
    /// Keyed by the git subcommand (the argument after `-C <path>`).
    answers: StdMutex<BTreeMap<String, Result<ExecOutput, ExecError>>>,
}

impl FakeExec {
    fn answer(&self, subcommand: &str, answer: Result<ExecOutput, ExecError>) {
        self.answers
            .lock()
            .unwrap()
            .insert(subcommand.to_owned(), answer);
    }

    fn repo(&self, root: &str, branch: Option<&str>) {
        self.answer("rev-parse", Ok(ok(0, &format!("{root}\n"))));
        match branch {
            Some(b) => self.answer("symbolic-ref", Ok(ok(0, &format!("{b}\n")))),
            None => self.answer("symbolic-ref", Ok(ok(1, ""))),
        }
    }

    fn count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }
}

fn ok(code: i32, out: &str) -> ExecOutput {
    ExecOutput {
        code: Some(code),
        stdout: out.as_bytes().to_vec(),
        truncated: false,
    }
}

impl HostExec for FakeExec {
    fn run<'a>(
        &'a self,
        host: &'a HostRef,
        request: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecOutput, ExecError>> {
        let sub = request.argv.get(3).cloned().unwrap_or_default();
        self.calls.lock().unwrap().push((host.clone(), request));
        let answer = self
            .answers
            .lock()
            .unwrap()
            .get(&sub)
            .cloned()
            .unwrap_or_else(|| Err(ExecError::Spawn("git: not found".into())));
        Box::pin(async move { answer })
    }
}

struct Rig {
    store: Arc<MemoryProjects>,
    folders: Arc<FakeFolders>,
    exec: Arc<FakeExec>,
    hosts: Arc<HostBook>,
    projects: Projects,
    web: HostRef,
}

async fn rig() -> Rig {
    let store = Arc::new(MemoryProjects::default());
    let folders = Arc::new(FakeFolders::default());
    let exec = Arc::new(FakeExec::default());
    let hosts = Arc::new(
        HostBook::open(Arc::new(MemoryHosts::default()))
            .await
            .unwrap(),
    );
    let id = HostId::parse("web").unwrap();
    let host = Host::new(
        id.clone(),
        Label::parse("web").unwrap(),
        HostName::parse("web.example.com").unwrap(),
    );
    hosts.edit(|i| i.put_host(host)).await.unwrap();
    let home = HostPath::parse(OsFamily::Posix, "/home/me").unwrap();
    let projects = Projects::open(
        Arc::clone(&store) as Arc<dyn ProjectStore>,
        Arc::clone(&folders) as Arc<dyn HostFolders>,
        Arc::clone(&exec) as Arc<dyn HostExec>,
        Arc::clone(&hosts),
        Some(home),
    )
    .await
    .unwrap();
    let web = HostRef::Saved(id);
    folders.set(&web, "/srv/api", Ok(()));
    folders.set(&web, "/srv/web", Ok(()));
    folders.set(&HostRef::Local, "/srv/api", Ok(()));
    folders.set(&HostRef::Local, "/home/me", Ok(()));
    Rig {
        store,
        folders,
        exec,
        hosts,
        projects,
        web,
    }
}

async fn add(rig: &Rig, host: &HostRef, path: &str) -> Result<AddedProject, ProjectsError> {
    rig.projects
        .add(host.clone(), path, None, ProjectOrigin::Manual)
        .await
}

#[tokio::test]
async fn an_added_project_is_saved_named_after_its_folder_and_listed_after_home() {
    let r = rig().await;
    let added = add(&r, &r.web, "/srv//api/").await.unwrap();
    assert_eq!(added.project.name.as_str(), "api");
    assert_eq!(added.project.path.as_str(), "/srv/api");
    assert_eq!(added.project.order, 0);
    assert_eq!(r.store.saves.load(Ordering::Relaxed), 1);
    let second = r
        .projects
        .add(
            r.web.clone(),
            "/srv/web",
            Some("  Site "),
            ProjectOrigin::herdr("work").unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(second.project.name.as_str(), "Site");
    assert_eq!(second.project.order, 1);
    let list = r.projects.list().await;
    let listed: Vec<_> = list.iter().map(|e| e.project.name.as_str()).collect();
    assert_eq!(listed, ["Home", "api", "Site"]);
    assert!(list.iter().all(|e| e.host_known));
    assert_eq!(
        r.store.saved.lock().unwrap().as_ref().unwrap().len(),
        2,
        "Home is not stored"
    );
}

#[tokio::test]
async fn adding_the_same_folder_twice_names_the_existing_project() {
    let r = rig().await;
    add(&r, &r.web, "/srv/api").await.unwrap();
    let probes = r.folders.probes.load(Ordering::Relaxed);
    let err = add(&r, &r.web, "/srv/api/../api/").await.unwrap_err();
    assert!(
        matches!(&err, ProjectsError::Project(ProjectError::Duplicate { name }) if name == "api"),
        "{err}"
    );
    assert_eq!(err.field(), Some("path"));
    assert!(err.to_string().contains("\"api\""));
    assert_eq!(
        r.folders.probes.load(Ordering::Relaxed),
        probes,
        "refused before the host is asked"
    );
    assert_eq!(r.projects.list().await.len(), 2);
}

#[tokio::test]
async fn the_same_repository_path_on_two_hosts_gives_two_projects() {
    let r = rig().await;
    add(&r, &r.web, "/srv/api").await.unwrap();
    add(&r, &HostRef::Local, "/srv/api").await.unwrap();
    let list = r.projects.list().await;
    // Home, the local project, then the saved host's.
    assert_eq!(list.len(), 3);
    assert_eq!(list[1].project.host, HostRef::Local);
    assert_eq!(list[2].project.host, r.web);
}

#[tokio::test]
async fn a_missing_or_unreadable_folder_is_a_field_error_and_nothing_is_saved() {
    let r = rig().await;
    let err = add(&r, &r.web, "/srv/gone").await.unwrap_err();
    assert!(matches!(err, ProjectsError::Folder(FolderProblem::Missing)));
    assert_eq!(err.field(), Some("path"));
    r.folders.set(
        &r.web,
        "/srv/secret",
        Err(FolderProblem::Unreadable("permission denied".into())),
    );
    let err = add(&r, &r.web, "/srv/secret").await.unwrap_err();
    assert_eq!(err.field(), Some("path"));
    assert!(err.to_string().contains("permission denied"), "{err}");
    r.folders
        .set(&r.web, "/srv/file", Err(FolderProblem::NotADirectory));
    assert!(matches!(
        add(&r, &r.web, "/srv/file").await,
        Err(ProjectsError::Folder(FolderProblem::NotADirectory))
    ));
    assert_eq!(r.store.saves.load(Ordering::Relaxed), 0);
    assert_eq!(
        r.exec.count(),
        0,
        "no git for a folder that failed the check"
    );
}

#[tokio::test]
async fn a_bad_path_or_name_is_a_field_error() {
    let r = rig().await;
    for bad in ["", "relative", "/a\0b"] {
        let err = add(&r, &r.web, bad).await.unwrap_err();
        assert_eq!(err.field(), Some("path"), "{bad:?}");
    }
    let err = r
        .projects
        .add(
            r.web.clone(),
            "/srv/api",
            Some("a\nb"),
            ProjectOrigin::Manual,
        )
        .await
        .unwrap_err();
    assert_eq!(err.field(), Some("name"));
    assert_eq!(r.folders.probes.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn windows_hosts_read_paths_by_their_family() {
    let r = rig().await;
    r.folders.windows.lock().unwrap().push(r.web.clone());
    r.folders.set(&r.web, r"C:\Work", Ok(()));
    let added = add(&r, &r.web, "c:/Work/").await.unwrap();
    assert_eq!(added.project.path.as_str(), r"C:\Work");
    assert_eq!(added.project.name.as_str(), "Work");
    let err = add(&r, &r.web, r"C:\WORK").await.unwrap_err();
    assert!(matches!(
        err,
        ProjectsError::Project(ProjectError::Duplicate { .. })
    ));
}

#[tokio::test]
async fn a_saved_host_that_does_not_exist_cannot_get_a_project() {
    let r = rig().await;
    let ghost = HostRef::Saved(HostId::parse("ghost").unwrap());
    r.folders.set(&ghost, "/srv/api", Ok(()));
    assert!(matches!(
        add(&r, &ghost, "/srv/api").await,
        Err(ProjectsError::NoSuchHost(_))
    ));
}

#[tokio::test]
async fn git_root_and_branch_are_read_through_the_host() {
    let r = rig().await;
    r.exec.repo("/srv/api", Some("main"));
    let added = add(&r, &r.web, "/srv/api").await.unwrap();
    let git = added.git.unwrap();
    assert_eq!(git.root.as_str(), "/srv/api");
    assert_eq!(git.branch.as_deref(), Some("main"));
    let calls = r.exec.calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].0, r.web);
    assert_eq!(
        calls[0].1.argv,
        ["git", "-C", "/srv/api", "rev-parse", "--show-toplevel"]
    );
    assert!(calls[0].1.max_output <= 16 * 1024);
    assert!(calls[0].1.timeout <= Duration::from_secs(15));
}

#[tokio::test]
async fn a_subfolder_reports_the_repository_root_and_a_detached_head_no_branch() {
    let r = rig().await;
    r.folders.set(&r.web, "/srv/api/src", Ok(()));
    r.exec.repo("/srv/api", None);
    let git = add(&r, &r.web, "/srv/api/src").await.unwrap().git.unwrap();
    assert_eq!(git.root.as_str(), "/srv/api");
    assert_eq!(git.branch, None);
}

#[tokio::test]
async fn a_folder_without_git_still_adds_and_works() {
    let r = rig().await;
    // Every way git can fail: not installed (the default answer), not a
    // repository, a timeout, truncated or garbage output, an unreachable
    // host.
    let cases: Vec<Result<ExecOutput, ExecError>> = vec![
        Err(ExecError::Spawn("git: not found".into())),
        Ok(ok(128, "fatal: not a git repository\n")),
        Err(ExecError::TimedOut),
        Err(ExecError::Unreachable("link down".into())),
        Ok(ExecOutput {
            code: Some(0),
            stdout: b"/srv/api\n".to_vec(),
            truncated: true,
        }),
        Ok(ok(0, "")),
        Ok(ok(0, "relative/root\n")),
        Ok(ok(0, "/srv/\u{1b}[31mx\n")),
    ];
    for (i, case) in cases.into_iter().enumerate() {
        let r2 = rig().await;
        r2.exec.answer("rev-parse", case);
        let added = add(&r2, &r2.web, "/srv/api").await.unwrap();
        assert_eq!(added.git, None, "case {i}");
        assert_eq!(r2.projects.list().await.len(), 2, "case {i}");
    }
    let added = add(&r, &r.web, "/srv/api").await.unwrap();
    assert_eq!(added.git, None);
    assert_eq!(r.projects.git_of(&added.project.id).await.unwrap(), None);
    assert!(
        r.projects
            .problem(&added.project.id)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn remove_runs_nothing_on_the_host_and_deletes_only_the_entry() {
    let r = rig().await;
    r.exec.repo("/srv/api", Some("main"));
    let a = add(&r, &r.web, "/srv/api").await.unwrap().project;
    let b = add(&r, &r.web, "/srv/web").await.unwrap().project;
    let calls = r.exec.count();
    let probes = r.folders.probes.load(Ordering::Relaxed);
    r.projects.remove(&a.id).await.unwrap();
    assert_eq!(r.exec.count(), calls, "no command ran on the host");
    assert_eq!(r.folders.probes.load(Ordering::Relaxed), probes);
    let list = r.projects.list().await;
    assert_eq!(list.len(), 2);
    assert_eq!(list[1].project.id, b.id);
    assert_eq!(list[1].project.order, 0, "order closes up");
    assert!(matches!(
        r.projects.remove(&a.id).await,
        Err(ProjectsError::Project(ProjectError::NoSuch(_)))
    ));
}

#[tokio::test]
async fn home_cannot_be_removed_renamed_moved_or_repointed() {
    let r = rig().await;
    let home = ProjectId::home();
    for result in [
        r.projects.remove(&home).await,
        r.projects.rename(&home, "x").await,
        r.projects.move_to(&home, 0).await,
        r.projects.set_path(&home, "/tmp").await.map(drop),
    ] {
        assert!(matches!(
            result,
            Err(ProjectsError::Project(ProjectError::Home))
        ));
    }
    assert_eq!(r.store.saves.load(Ordering::Relaxed), 0);
    // Home still reports on its folder.
    assert_eq!(r.projects.problem(&home).await.unwrap(), None);
    r.folders.remove(&HostRef::Local, "/home/me");
    assert_eq!(
        r.projects.problem(&home).await.unwrap(),
        Some(FolderProblem::Missing)
    );
}

#[tokio::test]
async fn home_stays_first_while_other_local_projects_reorder() {
    let r = rig().await;
    r.folders.set(&HostRef::Local, "/w/a", Ok(()));
    r.folders.set(&HostRef::Local, "/w/b", Ok(()));
    add(&r, &HostRef::Local, "/w/a").await.unwrap();
    let b = add(&r, &HostRef::Local, "/w/b").await.unwrap().project;
    r.projects.move_to(&b.id, 0).await.unwrap();
    let names: Vec<_> = r
        .projects
        .list()
        .await
        .iter()
        .map(|e| e.project.name.as_str().to_owned())
        .collect();
    assert_eq!(names, ["Home", "b", "a"]);
}

#[tokio::test]
async fn reorder_touches_only_the_projects_of_that_host() {
    let r = rig().await;
    let a = add(&r, &r.web, "/srv/api").await.unwrap().project;
    let b = add(&r, &r.web, "/srv/web").await.unwrap().project;
    let other = add(&r, &HostRef::Local, "/srv/api").await.unwrap().project;
    r.projects.move_to(&b.id, 0).await.unwrap();
    let list = r.projects.list().await;
    let on_web: Vec<_> = list
        .iter()
        .filter(|e| e.project.host == r.web)
        .map(|e| (e.project.id.clone(), e.project.order))
        .collect();
    assert_eq!(on_web, [(b.id.clone(), 0), (a.id.clone(), 1)]);
    let local = list.iter().find(|e| e.project.id == other.id).unwrap();
    assert_eq!(local.project.order, 0);
    assert!(matches!(
        r.projects.move_to(&a.id, 2).await,
        Err(ProjectsError::Project(ProjectError::Position { .. }))
    ));
}

#[tokio::test]
async fn rename_validates_and_saves() {
    let r = rig().await;
    let a = add(&r, &r.web, "/srv/api").await.unwrap().project;
    r.projects.rename(&a.id, "  Backend ").await.unwrap();
    assert_eq!(r.projects.list().await[1].project.name.as_str(), "Backend");
    let err = r.projects.rename(&a.id, "  ").await.unwrap_err();
    assert_eq!(err.field(), Some("name"));
    assert_eq!(
        r.store
            .saved
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .iter()
            .next()
            .unwrap()
            .name
            .as_str(),
        "Backend"
    );
}

#[tokio::test]
async fn a_project_whose_folder_is_gone_reports_the_cause_and_accepts_a_new_path() {
    let r = rig().await;
    let p = add(&r, &r.web, "/srv/api").await.unwrap().project;
    assert_eq!(r.projects.problem(&p.id).await.unwrap(), None);
    r.folders.remove(&r.web, "/srv/api");
    assert_eq!(
        r.projects.problem(&p.id).await.unwrap(),
        Some(FolderProblem::Missing)
    );
    r.folders.set(
        &r.web,
        "/srv/api",
        Err(FolderProblem::Unreadable("permission denied".into())),
    );
    assert!(matches!(
        r.projects.problem(&p.id).await.unwrap(),
        Some(FolderProblem::Unreadable(_))
    ));
    // The old path is still the project's until a new one passes the check.
    let err = r
        .projects
        .set_path(&p.id, "/srv/nowhere")
        .await
        .unwrap_err();
    assert!(matches!(err, ProjectsError::Folder(FolderProblem::Missing)));
    assert_eq!(r.projects.list().await[1].project.path.as_str(), "/srv/api");
    let moved = r.projects.set_path(&p.id, "/srv//web/").await.unwrap();
    assert_eq!(moved.path.as_str(), "/srv/web");
    assert_eq!(moved.id, p.id);
    assert_eq!(r.projects.problem(&p.id).await.unwrap(), None);
}

#[tokio::test]
async fn a_new_path_that_another_project_has_is_refused_by_name() {
    let r = rig().await;
    let a = add(&r, &r.web, "/srv/api").await.unwrap().project;
    add(&r, &r.web, "/srv/web").await.unwrap();
    let err = r.projects.set_path(&a.id, "/srv/web").await.unwrap_err();
    assert!(
        matches!(&err, ProjectsError::Project(ProjectError::Duplicate { name }) if name == "web")
    );
    // Its own path again passes without asking the host.
    let probes = r.folders.probes.load(Ordering::Relaxed);
    r.projects.set_path(&a.id, "/srv/api/").await.unwrap();
    assert_eq!(r.folders.probes.load(Ordering::Relaxed), probes);
}

#[tokio::test]
async fn a_project_whose_host_is_gone_stays_and_is_not_changed() {
    let r = rig().await;
    let p = add(&r, &r.web, "/srv/api").await.unwrap().project;
    let HostRef::Saved(id) = r.web.clone() else {
        unreachable!()
    };
    r.hosts
        .edit(|i| i.remove_host(&id).map(drop))
        .await
        .unwrap();
    let saves = r.store.saves.load(Ordering::Relaxed);
    let list = r.projects.list().await;
    assert_eq!(list.len(), 2);
    assert!(!list[1].host_known);
    assert_eq!(list[1].project, p);
    assert_eq!(
        r.store.saves.load(Ordering::Relaxed),
        saves,
        "nothing rewritten"
    );
    // It can still be renamed and removed by the user.
    r.projects.rename(&p.id, "kept").await.unwrap();
    assert_eq!(r.projects.list().await[1].project.name.as_str(), "kept");
}

#[tokio::test]
async fn a_failed_save_leaves_the_list_as_it_was() {
    let r = rig().await;
    add(&r, &r.web, "/srv/api").await.unwrap();
    r.store.fail.store(true, Ordering::Relaxed);
    let err = add(&r, &r.web, "/srv/web").await.unwrap_err();
    assert!(matches!(err, ProjectsError::Store(StoreError::Io(_))));
    assert_eq!(r.projects.list().await.len(), 2);
}

#[tokio::test]
async fn a_conflict_reloads_the_other_windows_list() {
    let r = rig().await;
    add(&r, &r.web, "/srv/api").await.unwrap();
    let mut theirs = r.store.saved.lock().unwrap().clone().unwrap();
    theirs
        .add(
            ProjectId::parse("theirs").unwrap(),
            r.web.clone(),
            HostPath::parse(OsFamily::Posix, "/srv/other").unwrap(),
            Label::parse("theirs").unwrap(),
            ProjectOrigin::Manual,
        )
        .unwrap();
    *r.store.other.lock().unwrap() = Some(theirs);
    r.store.conflict.store(true, Ordering::Relaxed);
    let changes = r.projects.changes();
    let err = add(&r, &r.web, "/srv/web").await.unwrap_err();
    assert!(matches!(err, ProjectsError::Store(StoreError::Conflict)));
    assert!(changes.has_changed().unwrap());
    let names: Vec<_> = r
        .projects
        .list()
        .await
        .iter()
        .map(|e| e.project.name.as_str().to_owned())
        .collect();
    assert_eq!(names, ["Home", "api", "theirs"]);
    // The next try builds on it.
    add(&r, &r.web, "/srv/web").await.unwrap();
    assert_eq!(r.projects.list().await.len(), 4);
}

#[tokio::test]
async fn concurrent_adds_of_one_folder_save_once() {
    let r = Arc::new(rig().await);
    let tasks: Vec<_> = (0..8)
        .map(|_| {
            let r = Arc::clone(&r);
            tokio::spawn(async move { add(&r, &r.web, "/srv/api").await.is_ok() })
        })
        .collect();
    let mut won = 0;
    for t in tasks {
        won += usize::from(t.await.unwrap());
    }
    assert_eq!(won, 1);
    assert_eq!(r.projects.list().await.len(), 2);
}

#[tokio::test]
async fn limits_come_back_as_typed_errors() {
    let r = rig().await;
    for i in 0..tauminus_domain::MAX_PROJECTS_PER_HOST {
        r.folders.set(&r.web, &format!("/p/{i}"), Ok(()));
        add(&r, &r.web, &format!("/p/{i}")).await.unwrap();
    }
    r.folders.set(&r.web, "/p/extra", Ok(()));
    assert!(matches!(
        add(&r, &r.web, "/p/extra").await,
        Err(ProjectsError::Project(ProjectError::TooManyOnHost))
    ));
    let long = format!("/{}", "a".repeat(tauminus_domain::MAX_PATH));
    assert_eq!(
        add(&r, &r.web, &long).await.unwrap_err().field(),
        Some("path")
    );
}
