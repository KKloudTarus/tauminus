// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::BTreeMap;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use tauminus_domain::{Forward, Host, HostName, Inventory, Label, ProjectList, ProjectOrigin};
use tokio::sync::{mpsc, watch};

use crate::fakes::login;
use crate::ports::{
    ConnectError, Download, ForwardHandle, HostStore, ProjectStore, RemoteEntry, SftpPort,
    SshConnector, StoreError, TerminalInput, TerminalStream, Terminator, TransferProgress,
    TunnelError, Upload,
};
use crate::projects::Projects;

use super::*;

/// What the fake server answers for a path.
type Stat = Result<EntryKind, &'static str>;

#[derive(Default)]
struct FakeSftp {
    home: StdMutex<String>,
    stats: StdMutex<BTreeMap<String, Stat>>,
    lists: StdMutex<BTreeMap<String, &'static str>>,
    stat_calls: StdMutex<Vec<String>>,
    canonicalized: AtomicUsize,
    stall_canonicalize: std::sync::atomic::AtomicBool,
}

fn entry(kind: EntryKind) -> RemoteEntry {
    RemoteEntry {
        name: "x".into(),
        kind,
        size: 0,
        modified: None,
        mode: None,
    }
}

impl SftpPort for FakeSftp {
    fn list<'a>(&'a self, dir: &'a str) -> BoxFuture<'a, Result<Vec<RemoteEntry>, SftpError>> {
        let refused = self.lists.lock().unwrap().get(dir).copied();
        Box::pin(async move {
            match refused {
                Some(why) => Err(SftpError::Server(why.to_owned())),
                None => Ok(Vec::new()),
            }
        })
    }
    fn stat<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<RemoteEntry, SftpError>> {
        self.stat_calls.lock().unwrap().push(path.to_owned());
        let found = self.stats.lock().unwrap().get(path).copied();
        Box::pin(async move {
            match found {
                Some(Ok(kind)) => Ok(entry(kind)),
                Some(Err(why)) => Err(SftpError::Server(why.to_owned())),
                None => Err(SftpError::Server("No such file".to_owned())),
            }
        })
    }
    fn canonicalize<'a>(&'a self, _path: &'a str) -> BoxFuture<'a, Result<String, SftpError>> {
        self.canonicalized.fetch_add(1, Ordering::SeqCst);
        let home = self.home.lock().unwrap().clone();
        let stall = self.stall_canonicalize.load(Ordering::SeqCst);
        Box::pin(async move {
            if stall {
                std::future::pending::<()>().await;
            }
            Ok(home)
        })
    }
    fn mkdir<'a>(&'a self, _p: &'a str) -> BoxFuture<'a, Result<(), SftpError>> {
        Box::pin(async { Err(SftpError::Closed) })
    }
    fn remove_file<'a>(&'a self, _p: &'a str) -> BoxFuture<'a, Result<(), SftpError>> {
        Box::pin(async { Err(SftpError::Closed) })
    }
    fn remove_dir<'a>(&'a self, _p: &'a str) -> BoxFuture<'a, Result<(), SftpError>> {
        Box::pin(async { Err(SftpError::Closed) })
    }
    fn rename<'a>(&'a self, _f: &'a str, _t: &'a str) -> BoxFuture<'a, Result<(), SftpError>> {
        Box::pin(async { Err(SftpError::Closed) })
    }
    fn chmod<'a>(&'a self, _p: &'a str, _m: u32) -> BoxFuture<'a, Result<(), SftpError>> {
        Box::pin(async { Err(SftpError::Closed) })
    }
    fn download<'a>(
        &'a self,
        _j: &'a Download,
        _p: watch::Sender<TransferProgress>,
        _c: watch::Receiver<()>,
    ) -> BoxFuture<'a, Result<u64, SftpError>> {
        Box::pin(async { Err(SftpError::Closed) })
    }
    fn upload<'a>(
        &'a self,
        _j: &'a Upload,
        _p: watch::Sender<TransferProgress>,
        _c: watch::Receiver<()>,
    ) -> BoxFuture<'a, Result<u64, SftpError>> {
        Box::pin(async { Err(SftpError::Closed) })
    }
}

/// What a command prints, by a word in it.
#[derive(Clone)]
enum Reply {
    Out(&'static str, u32),
    Lost,
    Hang,
    /// The channel never opens.
    StallOpen,
    /// The channel opens after this long, whoever still waits.
    LateOpen(Duration),
}

struct Killer(Arc<AtomicUsize>);

impl Terminator for Killer {
    fn terminate(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[derive(Default)]
struct FakeConn {
    sftp: Arc<FakeSftp>,
    commands: StdMutex<Vec<String>>,
    replies: StdMutex<Vec<(&'static str, Reply)>>,
    kills: Arc<AtomicUsize>,
}

impl SshConnection for FakeConn {
    fn open_shell<'a>(
        &'a self,
        _size: tauminus_domain::TerminalSize,
        _options: &'a tauminus_domain::SessionOptions,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
        Box::pin(async { Err(ConnectError::Cancelled) })
    }
    fn start_forward<'a>(
        &'a self,
        _forward: &'a Forward,
    ) -> BoxFuture<'a, Result<ForwardHandle, TunnelError>> {
        Box::pin(async { Err(TunnelError::Closed) })
    }
    fn open_control<'a>(
        &'a self,
        command: &'a str,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
        self.commands.lock().unwrap().push(command.to_owned());
        let reply = self
            .replies
            .lock()
            .unwrap()
            .iter()
            .find(|(word, _)| command.contains(word))
            .map(|(_, r)| r.clone());
        let kills = Arc::clone(&self.kills);
        Box::pin(async move {
            if matches!(reply, Some(Reply::StallOpen)) {
                std::future::pending::<()>().await;
            }
            if let Some(Reply::LateOpen(after)) = reply {
                tokio::time::sleep(after).await;
            }
            let (events_tx, events) = mpsc::channel(8);
            let (input, _unused) = mpsc::channel::<TerminalInput>(1);
            match reply {
                None => return Err(ConnectError::Cancelled),
                Some(Reply::Out(text, code)) => {
                    events_tx
                        .send(TerminalEvent::Output(text.as_bytes().to_vec()))
                        .await
                        .unwrap();
                    events_tx
                        .send(TerminalEvent::Exited { code: Some(code) })
                        .await
                        .unwrap();
                }
                Some(Reply::Lost) => events_tx.send(TerminalEvent::Lost).await.unwrap(),
                Some(Reply::Hang | Reply::StallOpen | Reply::LateOpen(_)) => {
                    // Keep the sender alive so the stream never ends.
                    std::mem::forget(events_tx);
                }
            }
            Ok(TerminalStream {
                input,
                events,
                terminator: Box::new(Killer(kills)),
            })
        })
    }
    fn open_sftp(&self) -> BoxFuture<'_, Result<Arc<dyn SftpPort>, ConnectError>> {
        let sftp = Arc::clone(&self.sftp) as Arc<dyn SftpPort>;
        Box::pin(async move { Ok(sftp) })
    }
    fn is_open(&self) -> bool {
        true
    }
    fn closed(&self) -> BoxFuture<'_, ()> {
        Box::pin(std::future::pending())
    }
}

struct FakeSsh {
    conn: Arc<FakeConn>,
    logins: AtomicUsize,
}

impl SshConnector for FakeSsh {
    fn connection<'a>(
        &'a self,
        _target: &'a tauminus_domain::SshTarget,
        _prompter: Arc<dyn Prompter>,
        _credentials: Arc<crate::ports::Credentials>,
        _forward_agent: bool,
    ) -> BoxFuture<'a, Result<Arc<dyn SshConnection>, ConnectError>> {
        self.logins.fetch_add(1, Ordering::SeqCst);
        let conn = Arc::clone(&self.conn) as Arc<dyn SshConnection>;
        Box::pin(async move { Ok(conn) })
    }
    fn run_script<'a>(
        &'a self,
        _target: &'a tauminus_domain::SshTarget,
        _prompter: Arc<dyn Prompter>,
        _credentials: Arc<crate::ports::Credentials>,
        _script: &'a str,
    ) -> BoxFuture<'a, Result<crate::ports::ScriptOutcome, ConnectError>> {
        Box::pin(async { Err(ConnectError::Cancelled) })
    }
}

struct FixedLogins {
    missing: bool,
    stall: std::sync::atomic::AtomicBool,
}

impl LoginSource for FixedLogins {
    fn login<'a>(&'a self, host: &'a HostId) -> BoxFuture<'a, Result<Login, String>> {
        let missing = self.missing;
        let stall = self.stall.load(Ordering::SeqCst);
        let id = host.to_string();
        Box::pin(async move {
            if stall {
                std::future::pending::<()>().await;
            }
            if missing {
                return Err(format!("no saved host {id}"));
            }
            Ok(login(&id, "web.internal"))
        })
    }
}

struct Rig {
    logins: Arc<FixedLogins>,
    conn: Arc<FakeConn>,
    connector: Arc<FakeSsh>,
    hosts: SshHosts,
    web: HostRef,
}

fn rig_with(missing: bool) -> Rig {
    let conn = Arc::new(FakeConn::default());
    *conn.sftp.home.lock().unwrap() = "/home/ops".to_owned();
    let connector = Arc::new(FakeSsh {
        conn: Arc::clone(&conn),
        logins: AtomicUsize::new(0),
    });
    let connections = Arc::new(Connections::new(
        Arc::clone(&connector) as Arc<dyn SshConnector>
    ));
    let logins = Arc::new(FixedLogins {
        missing,
        stall: std::sync::atomic::AtomicBool::default(),
    });
    Rig {
        hosts: SshHosts::new(Arc::clone(&logins) as Arc<dyn LoginSource>, connections),
        logins,
        conn,
        connector,
        web: HostRef::Saved(HostId::parse("web").unwrap()),
    }
}

fn rig() -> Rig {
    rig_with(false)
}

fn path(family: OsFamily, text: &str) -> HostPath {
    HostPath::parse(family, text).unwrap()
}

impl Rig {
    fn dir(&self, p: &str) {
        self.conn
            .sftp
            .stats
            .lock()
            .unwrap()
            .insert(p.to_owned(), Ok(EntryKind::Dir));
    }
    fn reply(&self, word: &'static str, reply: Reply) {
        self.conn.replies.lock().unwrap().push((word, reply));
    }
}

#[tokio::test]
async fn the_family_comes_from_the_login_directory_and_is_asked_once() {
    let r = rig();
    assert_eq!(r.hosts.family(&r.web).await, Ok(OsFamily::Posix));
    assert_eq!(r.hosts.family(&r.web).await, Ok(OsFamily::Posix));
    assert_eq!(r.conn.sftp.canonicalized.load(Ordering::SeqCst), 1);
    assert_eq!(
        r.connector.logins.load(Ordering::SeqCst),
        1,
        "one connection reused"
    );
    let w = rig();
    *w.conn.sftp.home.lock().unwrap() = "/C:/Users/me".to_owned();
    assert_eq!(w.hosts.family(&w.web).await, Ok(OsFamily::Windows));
    assert_eq!(family_of_login_dir("C:/Users/me"), OsFamily::Windows);
    assert_eq!(family_of_login_dir("/Users/me"), OsFamily::Posix);
}

#[tokio::test]
async fn a_folder_is_missing_a_file_unreadable_or_fine() {
    let r = rig();
    r.reply("cd --", Reply::Out("/srv/api\n", 0));
    r.dir("/srv/api");
    let p = path(OsFamily::Posix, "/srv/api");
    assert_eq!(r.hosts.probe(&r.web, &p).await, Ok(()));
    let gone = path(OsFamily::Posix, "/srv/gone");
    assert_eq!(
        r.hosts.probe(&r.web, &gone).await,
        Err(FolderProblem::Missing)
    );
    r.conn
        .sftp
        .stats
        .lock()
        .unwrap()
        .insert("/srv/file".into(), Ok(EntryKind::File));
    assert_eq!(
        r.hosts
            .probe(&r.web, &path(OsFamily::Posix, "/srv/file"))
            .await,
        Err(FolderProblem::NotADirectory)
    );
    r.dir("/srv/locked");
    r.conn
        .sftp
        .lists
        .lock()
        .unwrap()
        .insert("/srv/locked".into(), "Permission denied");
    let locked = r
        .hosts
        .probe(&r.web, &path(OsFamily::Posix, "/srv/locked"))
        .await;
    assert!(matches!(locked, Err(FolderProblem::Unreadable(m)) if m.contains("Permission denied")));
}

#[tokio::test]
async fn a_folder_that_lists_but_cannot_be_entered_is_unreadable() {
    let r = rig();
    r.dir("/srv/noexec");
    r.reply("cd --", Reply::Out("", 1));
    let out = r
        .hosts
        .probe(&r.web, &path(OsFamily::Posix, "/srv/noexec"))
        .await;
    assert!(matches!(out, Err(FolderProblem::Unreadable(m)) if m.contains("search")));
    let commands = r.conn.commands.lock().unwrap().clone();
    assert_eq!(commands, ["sh -c 'cd -- \"$1\" && pwd' sh '/srv/noexec'"]);
}

#[tokio::test]
async fn an_sftp_only_account_skips_the_enter_check() {
    let r = rig();
    r.dir("/srv/api");
    // No reply scripted: opening the channel is refused.
    assert_eq!(
        r.hosts
            .probe(&r.web, &path(OsFamily::Posix, "/srv/api"))
            .await,
        Ok(())
    );
}

#[tokio::test]
async fn a_path_with_a_quote_reaches_the_shell_as_one_word() {
    let r = rig();
    r.dir("/srv/it's");
    r.reply("cd --", Reply::Out("", 0));
    r.hosts
        .probe(&r.web, &path(OsFamily::Posix, "/srv/it's"))
        .await
        .unwrap();
    let commands = r.conn.commands.lock().unwrap().clone();
    assert_eq!(
        commands[0],
        r#"sh -c 'cd -- "$1" && pwd' sh '/srv/it'\''s'"#
    );
}

#[tokio::test]
async fn a_windows_folder_is_checked_over_sftp_only_with_a_drive_path() {
    let r = rig();
    r.dir("/C:/Work/App");
    let p = path(OsFamily::Windows, r"C:\Work\App");
    assert_eq!(r.hosts.probe(&r.web, &p).await, Ok(()));
    assert_eq!(
        r.conn.sftp.stat_calls.lock().unwrap().clone(),
        ["/C:/Work/App"]
    );
    assert!(
        r.conn.commands.lock().unwrap().is_empty(),
        "no shell is guessed"
    );
}

#[tokio::test]
async fn an_unusable_login_is_unreachable_and_names_the_cause() {
    let r = rig_with(true);
    let out = r.hosts.probe(&r.web, &path(OsFamily::Posix, "/a")).await;
    assert!(matches!(out, Err(FolderProblem::Unreachable(m)) if m.contains("no saved host web")));
    assert!(matches!(
        r.hosts.family(&r.web).await,
        Err(FolderProblem::Unreachable(_))
    ));
    let run = r
        .hosts
        .run(&r.web, ExecRequest::new(vec!["true".into()]))
        .await;
    assert!(matches!(run, Err(ExecError::Unreachable(_))));
    // This computer is not this adapter's.
    assert!(matches!(
        r.hosts
            .probe(&HostRef::Local, &path(OsFamily::Posix, "/a"))
            .await,
        Err(FolderProblem::Unreachable(_))
    ));
}

#[tokio::test]
async fn a_command_runs_as_one_quoted_line_without_stderr() {
    let r = rig();
    r.reply("exec", Reply::Out("/srv/api\n", 0));
    let mut request = ExecRequest::new(vec![
        "git".into(),
        "-C".into(),
        "/srv/it's".into(),
        "rev-parse".into(),
    ]);
    request.env = vec![("GIT_TERMINAL_PROMPT".into(), "0".into())];
    request.env_remove = vec!["GIT_DIR".into(), "GIT_CONFIG*".into()];
    let out = r.hosts.run(&r.web, request).await.unwrap();
    assert_eq!(out.stdout, b"/srv/api\n");
    assert_eq!(out.code, Some(0));
    let commands = r.conn.commands.lock().unwrap().clone();
    assert_eq!(
        commands.last().unwrap(),
        r#"sh -c 'exec "$@" 2>/dev/null' sh 'env' '-u' 'GIT_DIR' '-u' 'GIT_CONFIG' 'GIT_TERMINAL_PROMPT=0' 'git' '-C' '/srv/it'\''s' 'rev-parse'"#
    );
}

#[tokio::test]
async fn output_is_capped_a_lost_link_reported_and_a_hang_times_out() {
    let r = rig();
    r.reply("big", Reply::Out("0123456789", 0));
    let request = ExecRequest::new(vec!["big".into()]).limited(4, Duration::from_secs(5));
    let out = r.hosts.run(&r.web, request).await.unwrap();
    assert!(out.truncated);
    assert_eq!(out.stdout, b"0123");
    assert_eq!(r.conn.kills.load(Ordering::SeqCst), 1);
    r.reply("lost", Reply::Lost);
    let lost = r
        .hosts
        .run(&r.web, ExecRequest::new(vec!["lost".into()]))
        .await;
    assert!(matches!(lost, Err(ExecError::Unreachable(_))));
    r.reply("hang", Reply::Hang);
    let request = ExecRequest::new(vec!["hang".into()]).limited(10, Duration::from_millis(50));
    assert_eq!(r.hosts.run(&r.web, request).await, Err(ExecError::TimedOut));
    assert_eq!(
        r.conn.kills.load(Ordering::SeqCst),
        2,
        "the channel is ended"
    );
}

#[tokio::test]
async fn a_windows_host_runs_no_commands() {
    let r = rig();
    *r.conn.sftp.home.lock().unwrap() = "/C:/Users/me".to_owned();
    let out = r
        .hosts
        .run(&r.web, ExecRequest::new(vec!["git".into()]))
        .await;
    assert!(matches!(out, Err(ExecError::Spawn(m)) if m.contains("Windows")));
    assert!(r.conn.commands.lock().unwrap().is_empty());
}

struct Tag(&'static str);

impl HostExec for Tag {
    fn run<'a>(
        &'a self,
        _host: &'a HostRef,
        _request: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecOutput, ExecError>> {
        let tag = self.0;
        Box::pin(async move {
            Ok(ExecOutput {
                code: Some(0),
                stdout: tag.as_bytes().to_vec(),
                truncated: false,
            })
        })
    }
}

impl HostFolders for Tag {
    fn family<'a>(&'a self, _host: &'a HostRef) -> BoxFuture<'a, Result<OsFamily, FolderProblem>> {
        let family = if self.0 == "local" {
            OsFamily::Posix
        } else {
            OsFamily::Windows
        };
        Box::pin(async move { Ok(family) })
    }
    fn probe<'a>(
        &'a self,
        _host: &'a HostRef,
        _path: &'a HostPath,
    ) -> BoxFuture<'a, Result<(), FolderProblem>> {
        let tag = self.0;
        Box::pin(async move { Err(FolderProblem::Unreachable(tag.to_owned())) })
    }
}

#[tokio::test]
async fn the_router_sends_each_host_to_its_adapter() {
    let routed = Routed {
        local: Arc::new(Tag("local")),
        saved: Arc::new(Tag("saved")),
    };
    let web = HostRef::Saved(HostId::parse("web").unwrap());
    let call = |host: HostRef| {
        let routed = &routed;
        async move {
            routed
                .run(&host, ExecRequest::new(vec![]))
                .await
                .unwrap()
                .stdout
        }
    };
    assert_eq!(call(HostRef::Local).await, b"local");
    assert_eq!(call(web.clone()).await, b"saved");
    assert_eq!(routed.family(&HostRef::Local).await, Ok(OsFamily::Posix));
    assert_eq!(routed.family(&web).await, Ok(OsFamily::Windows));
    let p = path(OsFamily::Posix, "/a");
    assert_eq!(
        routed.probe(&web, &p).await,
        Err(FolderProblem::Unreachable("saved".into()))
    );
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

#[derive(Default)]
struct MemoryProjects(AtomicUsize);

impl ProjectStore for MemoryProjects {
    fn load(&self) -> BoxFuture<'_, Result<ProjectList, StoreError>> {
        Box::pin(async { Ok(ProjectList::default()) })
    }
    fn save<'a>(&'a self, _p: &'a ProjectList) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async { Ok(()) })
    }
    fn new_id(&self) -> String {
        format!("p{}", self.0.fetch_add(1, Ordering::SeqCst))
    }
}

#[tokio::test]
async fn a_project_is_added_on_a_saved_host_end_to_end() {
    let r = rig();
    r.dir("/srv/api");
    r.reply("cd --", Reply::Out("/srv/api\n", 0));
    r.reply("rev-parse", Reply::Out("/srv/api\n", 0));
    r.reply("symbolic-ref", Reply::Out("main\n", 0));
    let book = Arc::new(
        HostBook::open(Arc::new(MemoryHosts::default()))
            .await
            .unwrap(),
    );
    let host = Host::new(
        HostId::parse("web").unwrap(),
        Label::parse("web").unwrap(),
        HostName::parse("web.internal").unwrap(),
    );
    book.edit(|i| i.put_host(host)).await.unwrap();
    let ssh = Arc::new(r.hosts);
    let projects = Projects::open(
        Arc::new(MemoryProjects::default()),
        Arc::clone(&ssh) as Arc<dyn HostFolders>,
        ssh as Arc<dyn HostExec>,
        book,
        None,
    )
    .await
    .unwrap();
    let added = projects
        .add(r.web.clone(), "/srv/api/", None, ProjectOrigin::Manual)
        .await
        .unwrap();
    assert_eq!(added.project.path.as_str(), "/srv/api");
    assert_eq!(added.project.name.as_str(), "api");
    let git = added.git.unwrap();
    assert_eq!(git.root.as_str(), "/srv/api");
    assert_eq!(git.branch.as_deref(), Some("main"));
    assert!(git.confirmed);
    // A missing folder on the host is a path error and adds nothing.
    let err = projects
        .add(r.web.clone(), "/srv/gone", None, ProjectOrigin::Manual)
        .await
        .unwrap_err();
    assert_eq!(err.field(), Some("path"));
    assert_eq!(projects.list().await.len(), 1);
    assert_eq!(r.connector.logins.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn a_stalled_login_ends_every_call_at_its_deadline() {
    let r = rig();
    r.logins.stall.store(true, Ordering::SeqCst);
    let request = ExecRequest::new(vec!["true".into()]).limited(10, Duration::from_secs(3));
    assert_eq!(r.hosts.run(&r.web, request).await, Err(ExecError::TimedOut));
    let p = path(OsFamily::Posix, "/srv/api");
    assert_eq!(
        r.hosts.probe(&r.web, &p).await,
        Err(FolderProblem::Unreachable("did not answer".into()))
    );
    assert_eq!(
        r.hosts.family(&r.web).await,
        Err(FolderProblem::Unreachable("did not answer".into()))
    );
}

#[tokio::test(start_paused = true)]
async fn stalled_os_discovery_ends_at_the_deadline() {
    let r = rig();
    r.conn.sftp.stall_canonicalize.store(true, Ordering::SeqCst);
    let request = ExecRequest::new(vec!["true".into()]).limited(10, Duration::from_secs(3));
    let started = tokio::time::Instant::now();
    assert_eq!(r.hosts.run(&r.web, request).await, Err(ExecError::TimedOut));
    assert_eq!(started.elapsed(), Duration::from_secs(3));
    assert_eq!(
        r.hosts.family(&r.web).await,
        Err(FolderProblem::Unreachable("did not answer".into()))
    );
}

#[tokio::test(start_paused = true)]
async fn a_channel_that_never_opens_ends_at_the_deadline() {
    let r = rig();
    r.reply("hangopen", Reply::StallOpen);
    let request = ExecRequest::new(vec!["hangopen".into()]).limited(10, Duration::from_secs(3));
    let started = tokio::time::Instant::now();
    assert_eq!(r.hosts.run(&r.web, request).await, Err(ExecError::TimedOut));
    assert_eq!(
        started.elapsed(),
        Duration::from_secs(3),
        "the whole request, not a part"
    );
    // A folder check whose enter-check channel never opens ends too.
    r.dir("/srv/api");
    r.reply("cd --", Reply::StallOpen);
    assert_eq!(
        r.hosts
            .probe(&r.web, &path(OsFamily::Posix, "/srv/api"))
            .await,
        Err(FolderProblem::Unreachable("did not answer".into()))
    );
}

#[tokio::test(start_paused = true)]
async fn an_add_whose_git_never_answers_still_ends_saved_with_no_git() {
    let r = rig();
    r.dir("/srv/api");
    // The folder check passes; both git calls then stall at the channel.
    r.reply("cd --", Reply::Out("/srv/api\n", 0));
    r.reply("rev-parse", Reply::StallOpen);
    r.reply("symbolic-ref", Reply::StallOpen);
    let book = Arc::new(
        HostBook::open(Arc::new(MemoryHosts::default()))
            .await
            .unwrap(),
    );
    let host = Host::new(
        HostId::parse("web").unwrap(),
        Label::parse("web").unwrap(),
        HostName::parse("web.internal").unwrap(),
    );
    book.edit(|i| i.put_host(host)).await.unwrap();
    let ssh = Arc::new(r.hosts);
    let projects = Projects::open(
        Arc::new(MemoryProjects::default()),
        Arc::clone(&ssh) as Arc<dyn HostFolders>,
        ssh as Arc<dyn HostExec>,
        book,
        None,
    )
    .await
    .unwrap();
    let started = tokio::time::Instant::now();
    let added = projects
        .add(r.web.clone(), "/srv/api", None, ProjectOrigin::Manual)
        .await
        .unwrap();
    assert_eq!(added.git, None);
    assert!(
        started.elapsed() <= Duration::from_secs(11),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(projects.list().await.len(), 1, "the project is saved");
}

#[tokio::test(start_paused = true)]
async fn a_channel_confirmed_after_the_deadline_is_closed_and_its_slot_freed() {
    let r = rig();
    r.reply("late", Reply::LateOpen(Duration::from_secs(10)));
    let request = ExecRequest::new(vec!["late".into()]).limited(10, Duration::from_secs(3));
    assert_eq!(r.hosts.run(&r.web, request).await, Err(ExecError::TimedOut));
    let slots = r.hosts.slots(&HostId::parse("web").unwrap());
    // The caller is gone, the open is still outstanding, and holds its slot.
    assert_eq!(r.conn.kills.load(Ordering::SeqCst), 0);
    assert_eq!(slots.available_permits(), OPENS_PER_HOST - 1);
    tokio::time::sleep(Duration::from_secs(8)).await;
    // The channel arrived at 10 s: it was ended, and the slot came back.
    assert_eq!(
        r.conn.kills.load(Ordering::SeqCst),
        1,
        "the late channel was closed"
    );
    assert_eq!(slots.available_permits(), OPENS_PER_HOST);
}

#[tokio::test(start_paused = true)]
async fn outstanding_opens_are_capped_per_host_and_a_dead_peer_lets_go() {
    let r = rig();
    r.reply("dead", Reply::StallOpen);
    let slots = r.hosts.slots(&HostId::parse("web").unwrap());
    for _ in 0..OPENS_PER_HOST {
        let request = ExecRequest::new(vec!["dead".into()]).limited(10, Duration::from_secs(1));
        assert_eq!(r.hosts.run(&r.web, request).await, Err(ExecError::TimedOut));
    }
    assert_eq!(slots.available_permits(), 0);
    let opened = r.conn.commands.lock().unwrap().len();
    // A fifth waits for a slot inside its own deadline and opens nothing.
    let request = ExecRequest::new(vec!["dead".into()]).limited(10, Duration::from_secs(1));
    assert_eq!(r.hosts.run(&r.web, request).await, Err(ExecError::TimedOut));
    assert_eq!(r.conn.commands.lock().unwrap().len(), opened);
    // The open ceiling ends the stuck tasks and frees the slots.
    tokio::time::sleep(OPEN_CEILING + Duration::from_secs(1)).await;
    assert_eq!(slots.available_permits(), OPENS_PER_HOST);
    // Another host has slots of its own.
    assert_eq!(
        r.hosts
            .slots(&HostId::parse("db").unwrap())
            .available_permits(),
        OPENS_PER_HOST
    );
}
