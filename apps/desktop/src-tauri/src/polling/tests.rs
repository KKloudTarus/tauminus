// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use serde_json::{Value, json};
use std::sync::{
    Mutex as StdMutex,
    atomic::{AtomicUsize, Ordering},
};
use tauminus_app::ports::{BoxFuture, ExecError, ExecOutput, ExecRequest};
use tauri::Manager as _;

use super::*;
use crate::ipc_tests::{Scratch, app_with_builder, call};

#[derive(Default)]
pub(crate) struct AfterClaim(StdMutex<Option<Box<dyn FnOnce() + Send>>>);

impl AfterClaim {
    pub(crate) fn run(&self) {
        if let Some(action) = self.0.lock().unwrap().take() {
            action();
        }
    }
}

fn point_to(link: &std::path::Path, target: &std::path::Path) {
    #[cfg(windows)]
    assert!(
        std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .status()
            .unwrap()
            .success()
    );
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
}

fn unlink_directory_alias(link: &std::path::Path) {
    #[cfg(windows)]
    std::fs::remove_dir(link).unwrap();
    #[cfg(unix)]
    std::fs::remove_file(link).unwrap();
}

const LINEAR_PROJECT: &str = "12345678-1234-4234-8234-123456789abc";

/// The CLI boundary has no Hub, network, or credentials. Serve the same issue
/// order and forward/backward cursor arguments as each provider.
struct Fixture {
    provider: PollProvider,
    actors: StdMutex<Vec<&'static str>>,
    calls: AtomicUsize,
    reply: StdMutex<Reply>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Reply {
    Complete,
    Partial,
    Failed,
    Truncated,
    AccountChanged,
    SourceChanged,
}

impl Fixture {
    fn new(provider: PollProvider) -> Self {
        Self {
            provider,
            actors: StdMutex::new(vec!["owner"]),
            calls: AtomicUsize::new(0),
            reply: StdMutex::new(Reply::Complete),
        }
    }

    fn source(&self) -> &'static str {
        match self.provider {
            PollProvider::Github => "org/work",
            PollProvider::Linear => LINEAR_PROJECT,
        }
    }
}

impl HostExec for Fixture {
    fn run<'a>(
        &'a self,
        host: &'a HostRef,
        req: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecOutput, ExecError>> {
        Box::pin(async move {
            assert_eq!(host, &HostRef::Local);
            assert!(req.timeout.as_secs() <= 25 && req.max_output <= 256 * 1024);
            self.calls.fetch_add(1, Ordering::SeqCst);
            let gh = self.provider == PollProvider::Github;
            let (query, vars) = if gh {
                assert_eq!(
                    req.argv,
                    [
                        "gh",
                        "api",
                        "--hostname",
                        "github.com",
                        "graphql",
                        "--input",
                        "-"
                    ]
                );
                assert!(req.env.contains(&("GH_PROMPT_DISABLED".into(), "1".into())));
                let body: Value = serde_json::from_slice(&req.stdin.unwrap()).unwrap();
                assert_eq!(body["variables"]["owner"], "org");
                assert_eq!(body["variables"]["repo"], "work");
                (
                    body["query"].as_str().unwrap().to_owned(),
                    body["variables"].clone(),
                )
            } else {
                assert_eq!(&req.argv[..2], ["linear", "api"]);
                assert_eq!(req.argv.len(), 5);
                assert_eq!(req.argv[3], "--variables-json");
                assert!(req.env.contains(&(
                    "LINEAR_GRAPHQL_ENDPOINT".into(),
                    "https://api.linear.app/graphql".into()
                )));
                let vars: Value = serde_json::from_str(&req.argv[4]).unwrap();
                assert_eq!(vars["project"], LINEAR_PROJECT);
                (req.argv[2].clone(), vars)
            };
            assert!(query.starts_with("query ") && !query.contains("mutation"));
            let actors = self.actors.lock().unwrap();
            let baseline = vars[if gh { "last" } else { "first" }] == 1;
            let count = actors.len();
            let at = vars["cursor"].as_str().map_or(0, |cursor| {
                cursor.strip_prefix('c').unwrap().parse::<usize>().unwrap()
            });
            let nums: Vec<_> = if baseline {
                assert!(vars["cursor"].is_null());
                (count > 0).then_some(count).into_iter().collect()
            } else {
                if gh {
                    assert_eq!(vars["first"], 25);
                    (at + 1..=count).take(25).collect()
                } else {
                    assert_eq!(vars["last"], 1);
                    // The provider's connection is newest first; last:1 takes
                    // the oldest edge strictly before the supplied cursor.
                    (at + 1..=count).rev().next_back().into_iter().collect()
                }
            };
            let edges: Vec<_> = nums
                .into_iter()
                .map(|n| {
                    let mut node = json!({"actor":{"id":actors[n-1]}});
                    if gh {
                        node["number"] = json!(n);
                    } else {
                        node["identifier"] = json!(format!("APP-{n}"));
                    }
                    json!({"cursor":format!("c{n}"),"node":node})
                })
                .collect();
            let mut body = json!({"data":{"viewer":{"id":"owner"},"source":{"id":self.source(),"issues":{"edges":edges}}}});
            let reply = *self.reply.lock().unwrap();
            if reply == Reply::AccountChanged {
                body["data"]["viewer"]["id"] = json!("someone-else");
            }
            if reply == Reply::SourceChanged {
                body["data"]["source"]["id"] = json!("replacement");
            }
            if reply == Reply::Partial {
                body["errors"] = json!([{"message":"private failure detail"}]);
            }
            Ok(ExecOutput {
                stdout: serde_json::to_vec(&body).unwrap(),
                stderr: vec![],
                code: Some(i32::from(reply == Reply::Failed)),
                truncated: reply == Reply::Truncated,
                stopped_at_cap: false,
                post_pin_error: None,
            })
        })
    }
}

#[test]
fn provider_sources_accept_only_a_repository_or_project_id() {
    for value in ["https://github.com/a/b", "a/..", "a/b?q=x", "--owner/repo"] {
        assert!(provider::check_source(PollProvider::Github, value).is_err());
    }
    assert!(provider::check_source(PollProvider::Linear, "https://example.invalid").is_err());
}

fn seed_agent(app: &tauri::App<tauri::test::MockRuntime>, executable: &std::path::Path) {
    use tauminus_app::preflight::InventoryStore;
    use tauminus_domain::{
        agent_launch::AgentMode,
        preflight::{CheckStatus, Discovery, HostInventory, ProbeResult, SignIn},
    };
    let db = app.state::<StateDb>();
    let state = db.store.as_ref().unwrap();
    let inventory = tauminus_store::preflight::StateInventory::new(state.clone());
    tauri::async_runtime::block_on(async {
        state
            .put_setting(
                AgentMode::host_setting_key(&HostRef::Local),
                AgentMode::FullAccess.id().into(),
            )
            .await
            .unwrap();
        inventory
            .put(
                &HostRef::Local,
                &HostInventory {
                    probes: vec![ProbeResult {
                        group: "claude".into(),
                        status: CheckStatus::Found,
                        reason: None,
                        checked_ms: 1,
                        observed_ms: Some(1),
                        data: vec![Discovery {
                            name: "claude".into(),
                            path: executable.to_str().unwrap().into(),
                            version: Some("2.1.0".into()),
                            signed_in: SignIn::Unknown,
                            login: false,
                            args: vec![],
                            observed_ms: Some(1),
                        }],
                    }],
                    ..HostInventory::default()
                },
                1,
            )
            .await
            .unwrap();
    });
}

fn open(app: &tauri::App<tauri::test::MockRuntime>, request: &Value) -> Result<Value, Value> {
    call(
        app,
        "agent_open_plain",
        json!({"request":request,"size":{"cols":200,"rows":24},"onOutput":"__CHANNEL__:1","onExit":"__CHANNEL__:2"}),
    )
}

fn qualifying_issue(
    app: &tauri::App<tauri::test::MockRuntime>,
    fixture: &Fixture,
    project_id: &Value,
    path: &std::path::Path,
    next: impl Fn() -> Result<Value, Value>,
) -> Value {
    fixture.actors.lock().unwrap().push("unlisted");
    assert!(next().unwrap().is_null());
    fixture.actors.lock().unwrap().extend(["unlisted", "owner"]);
    for (reply, code) in [
        (Reply::Partial, "unavailable"),
        (Reply::Failed, "unavailable"),
        (Reply::Truncated, "unavailable"),
        (Reply::AccountChanged, "stale"),
    ] {
        *fixture.reply.lock().unwrap() = reply;
        assert_eq!(next().unwrap_err()["code"], code);
    }
    *fixture.reply.lock().unwrap() = Reply::Complete;
    if fixture.provider == PollProvider::Linear {
        assert!(next().unwrap().is_null(), "advance past the unlisted issue");
    }
    let first = next().unwrap();
    let other = tempfile::tempdir().unwrap();
    let move_project = |path: &std::path::Path| {
        call(
            app,
            "project_set_path",
            json!({"id":project_id,"path":path}),
        )
        .unwrap()
    };
    move_project(other.path());
    assert!(next().is_err());
    move_project(path);
    let offer = next().unwrap();
    assert_eq!(offer, first);
    assert_eq!(
        offer,
        next().unwrap(),
        "overlapping polls offer the same delivery"
    );
    offer
}

#[cfg(windows)]
fn install_windows_fixture(executable: &std::path::Path) {
    let compiler = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap())
        .join(r"Microsoft.NET\Framework64\v4.0.30319\csc.exe");
    let src = executable.with_extension("cs");
    std::fs::write(
        &src,
        r#"using System;
using System.Diagnostics;
using System.IO;
class Receiver {
    static void Main(string[] args) {
        using (var file = new StreamWriter("process-receipt.txt", true)) {
            file.WriteLine(Process.GetCurrentProcess().Id);
            file.WriteLine(Environment.CurrentDirectory);
            foreach (var arg in args) file.WriteLine(arg);
        }
        Console.WriteLine(String.Join(" ", args));
    }
}"#,
    )
    .unwrap();
    // The locked volume is named with a native extended path. Enable modern
    // .NET file APIs in this synthetic receiver before testing relative writes.
    std::fs::write(executable.with_extension("exe.config"), r#"<configuration><runtime><AppContextSwitchOverrides value="Switch.System.IO.UseLegacyPathHandling=false;Switch.System.IO.BlockLongPaths=false" /></runtime></configuration>"#).unwrap();
    assert!(
        std::process::Command::new(compiler)
            .arg("/nologo")
            .arg(format!("/out:{}", executable.display()))
            .arg(src)
            .status()
            .unwrap()
            .success()
    );
}

fn verify_process_receipt(project: &std::path::Path, label: &str) {
    let receipt = std::fs::read_to_string(project.join("process-receipt.txt")).unwrap();
    let lines: Vec<_> = receipt.lines().collect();
    verify_process_lines(project, label, &lines);
}

fn verify_process_lines(project: &std::path::Path, label: &str, lines: &[&str]) {
    let pid = lines[0].parse::<u32>().unwrap();
    assert!(pid > 0);
    assert_eq!(
        std::fs::canonicalize(lines[1]).unwrap(),
        project.canonicalize().unwrap()
    );
    assert!(
        lines[2..]
            .windows(2)
            .any(|w| w == ["--permission-mode", "default"])
    );
    assert_eq!(
        lines.last().copied(),
        Some(
            format!(
                "Review {} issue {label} with the user.",
                if label.contains('#') {
                    "GitHub"
                } else {
                    "Linear"
                }
            )
            .as_str()
        )
    );
    assert_eq!(lines.len(), 7, "unexpected number of process arguments");
    assert_eq!(
        &lines[2..5],
        &["--permission-mode", "default", "--session-id"]
    );
    let uuid = lines[5];
    assert_eq!(uuid.len(), 36);
    assert!(
        uuid.bytes()
            .enumerate()
            .all(|(i, c)| if matches!(i, 8 | 13 | 18 | 23) {
                c == b'-'
            } else {
                c.is_ascii_hexdigit()
            })
    );
    assert!(!lines.contains(&"bypassPermissions"));
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.parse::<u32>().is_ok())
            .count(),
        1
    );
    eprintln!(
        "synthetic supervised process pid={pid}, cwd={}, argv={:?}",
        lines[1],
        &lines[2..]
    );
}

struct Desktop {
    app: tauri::App<tauri::test::MockRuntime>,
    config: std::path::PathBuf,
    output: std::sync::mpsc::Receiver<Vec<u8>>,
    exit: std::sync::mpsc::Receiver<Value>,
    _scratch: Scratch,
}

impl Desktop {
    fn boot(name: &str, fixture: Arc<Fixture>, snapshot: Option<&std::path::Path>) -> Self {
        use tauri::ipc::{CallbackFn, InvokeResponseBody};

        let (send, output) = std::sync::mpsc::channel();
        let (exited, exit) = std::sync::mpsc::channel();
        let builder = tauri::test::mock_builder()
            .manage(Polling::new(fixture))
            .manage(AfterClaim::default())
            .channel_interceptor(move |_, CallbackFn(id), _, body| {
                if let (1, InvokeResponseBody::Raw(bytes)) = (id, body) {
                    let _ = send.send(bytes.clone());
                }
                if let (2, InvokeResponseBody::Json(data)) = (id, body) {
                    let _ = exited.send(serde_json::from_str(data).unwrap());
                }
                true
            });
        let mut config = std::path::PathBuf::new();
        let (app, scratch) = app_with_builder(
            name,
            |to| {
                config = to.to_owned();
                if let Some(from) = snapshot {
                    std::fs::create_dir_all(to).unwrap();
                    for file in ["state.db", "projects.json"] {
                        std::fs::copy(from.join(file), to.join(file)).unwrap();
                    }
                    // The reverse checkpoint can fail with committed work in the WAL.
                    let wal = from.join("state.db-wal");
                    if wal.try_exists().unwrap() {
                        std::fs::copy(wal, to.join("state.db-wal")).unwrap();
                    }
                }
            },
            builder,
        );
        Self {
            app,
            config,
            output,
            exit,
            _scratch: scratch,
        }
    }

    fn next(&self, provider: PollProvider) -> Result<Value, Value> {
        call(&self.app, "polling_next", json!({"provider":provider}))
    }
}

fn request_for(offer: &Value) -> Value {
    json!({"hostId":null,"cli":"claude-code","args":[],"projectId":offer["projectId"],
        "folder":offer["folder"],"pollTicket":offer["ticket"]})
}

fn reject_and_repair(
    desktop: &Desktop,
    #[cfg(windows)] provider: PollProvider,
    offer: &Value,
    executable: &std::path::Path,
) {
    let app = &desktop.app;
    let request = request_for(offer);
    let guarded = call(
        app,
        "host_save",
        json!({"host":{"label":"Production","address":"prod.invalid","tags":["prod"]}}),
    )
    .unwrap();
    for (field, value) in [
        ("hostId", guarded["hosts"][0]["id"].clone()),
        ("folder", json!("/")),
        ("args", json!(["--dangerously-skip-permissions"])),
        ("mode", json!("fullAccess")),
    ] {
        let mut tampered = request.clone();
        tampered[field] = value;
        open(app, &tampered).unwrap_err();
    }
    // A failed exec has no process to duplicate. Fix the installation and
    // admit the same issue again, this time through a real PTY.
    assert!(open(app, &request).is_err());
    #[cfg(unix)]
    std::os::unix::fs::symlink("/bin/echo", executable).unwrap();
    #[cfg(windows)]
    {
        let shim = executable.with_extension("cmd");
        std::fs::write(&shim, "@echo off\r\nexit /b 1\r\n").unwrap();
        seed_agent(app, &shim);
        assert!(
            open(app, &request).is_err(),
            "a script is not a native start receipt"
        );
        assert_eq!(desktop.next(provider).unwrap()["ticket"], offer["ticket"]);
        seed_agent(app, executable);
        std::fs::write(executable, b"not a Windows executable").unwrap();
        // An independent SQLite reader starts after the forward checkpoint.
        // Its snapshot blocks the reverse checkpoint, after the reverse CAS.
        let reader = Arc::new(StdMutex::new(None));
        let active = reader.clone();
        let database = desktop.config.join("state.db");
        *app.state::<AfterClaim>().0.lock().unwrap() = Some(Box::new(move || {
            let conn = rusqlite::Connection::open_with_flags(
                database,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            conn.execute_batch("BEGIN; SELECT count(*) FROM device_settings;")
                .unwrap();
            *active.lock().unwrap() = Some(conn);
        }));
        let error = open(app, &request).unwrap_err();
        assert_eq!(error["code"], "store_failed", "{error}");
        assert!(reader.lock().unwrap().take().is_some());
        assert_eq!(desktop.next(provider).unwrap()["ticket"], offer["ticket"]);
        assert!(desktop.config.join("state.db-wal").is_file());
        std::fs::remove_file(executable).unwrap();
        install_windows_fixture(executable);
    }
}

fn launch_recovered(desktop: &Desktop, fixture: &Fixture, offer: &Value, label: &str) {
    let app = &desktop.app;
    let request = request_for(offer);
    let project = std::path::Path::new(offer["folder"].as_str().unwrap());
    for reply in [Reply::AccountChanged, Reply::SourceChanged] {
        *fixture.reply.lock().unwrap() = reply;
        open(app, &request).unwrap_err();
        assert!(!project.join("process-receipt.txt").exists());
    }
    *fixture.reply.lock().unwrap() = Reply::Complete;
    let original = project.with_extension("original");
    std::fs::rename(project, &original).unwrap();
    std::fs::create_dir(project).unwrap();
    assert_eq!(open(app, &request).unwrap_err()["code"], "stale");
    assert!(!project.join("process-receipt.txt").exists());
    assert!(!original.join("process-receipt.txt").exists());
    std::fs::remove_dir(project).unwrap();
    std::fs::rename(&original, project).unwrap();
    // Swap the selector's ancestor after the durable claim and immediately
    // before the production PTY adapter receives the working directory.
    let link = project.parent().unwrap().to_owned();
    let root = link.parent().unwrap();
    let selected = root.join("first/project");
    let alternate = root.join("second");
    let replaced = alternate.join("project");
    assert_eq!(
        project.canonicalize().unwrap(),
        selected.canonicalize().unwrap()
    );
    let switch = link.clone();
    *app.state::<AfterClaim>().0.lock().unwrap() = Some(Box::new(move || {
        unlink_directory_alias(&switch);
        point_to(&switch, &alternate);
    }));
    let opened = open(app, &request).unwrap();
    assert_eq!(
        project.canonicalize().unwrap(),
        replaced.canonicalize().unwrap()
    );
    // xterm answers the inherited-cursor query in a real window. Feed its
    // reply through the session IPC even if ConPTY splits the query in chunks.
    let expected = format!("issue {label} with the user.");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(12);
    let mut bytes = Vec::new();
    while !bytes
        .windows(expected.len())
        .any(|w| w == expected.as_bytes())
    {
        let Ok(chunk) = desktop
            .output
            .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
        else {
            break;
        };
        let start = bytes.len().saturating_sub(3);
        bytes.extend(chunk);
        for _ in bytes[start..].windows(4).filter(|w| *w == b"\x1b[6n") {
            call(
                app,
                "session_write",
                json!({"id":opened["session"], "data":"\u{1b}[1;1R"}),
            )
            .unwrap();
        }
    }
    let exit = desktop
        .exit
        .recv_timeout(std::time::Duration::from_secs(5))
        .ok();
    let selected_receipt = selected.join("process-receipt.txt").is_file();
    let replacement_receipt = replaced.join("process-receipt.txt").is_file();
    eprintln!(
        "synthetic terminal {label} output_bytes={}, exit={exit:?}, selected_receipt={selected_receipt}, replacement_receipt={replacement_receipt}",
        bytes.len()
    );
    assert!(!replacement_receipt);
    #[cfg(windows)]
    verify_process_receipt(&selected, label);
    let argv = String::from_utf8(bytes).unwrap();
    assert!(
        argv.contains("--permission-mode default") && argv.contains(&expected),
        "missing supervised terminal output: {argv:?}"
    );
    assert!(!argv.contains("bypassPermissions"));
    assert_eq!(
        exit.as_ref().and_then(|v| v["exitCode"].as_u64()),
        Some(0),
        "child exit was not acknowledged"
    );
    unlink_directory_alias(&link);
    point_to(&link, selected.parent().unwrap());
    assert_eq!(open(app, &request).unwrap_err()["code"], "stale");
}

fn offline_run(provider: PollProvider, name: &str) {
    let fixture = Arc::new(Fixture::new(provider));
    let initial = Desktop::boot(name, fixture.clone(), None);
    let app = &initial.app;
    let work = tempfile::tempdir().unwrap();
    let root = work.path();
    std::fs::create_dir_all(root.join("first/project")).unwrap();
    std::fs::create_dir_all(root.join("second/project")).unwrap();
    let link = root.join("selected");
    point_to(&link, &root.join("first"));
    let path = link.join("project");
    let tools = tempfile::tempdir().unwrap();
    let executable = tools
        .path()
        .join(format!("fixture-agent{}", std::env::consts::EXE_SUFFIX));
    let project_id = call(
        app,
        "project_add",
        json!({"input":{"path":path,"name":"Work"}}),
    )
    .unwrap()["added"]["id"]
        .clone();
    let target = json!({"source":fixture.source(),"projectId":project_id});
    let next = || call(app, "polling_next", json!({"provider":provider}));
    let configure = |target: &Value| {
        call(
            app,
            "polling_configure",
            json!({"provider":provider,"target":target}),
        )
    };
    let target_read = || call(app, "polling_target", json!({"provider":provider})).unwrap();
    assert!(target_read().is_null());
    assert!(next().unwrap().is_null());
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 0);
    seed_agent(app, &executable);
    configure(&target).unwrap();
    assert_eq!(target_read(), target);
    assert!(
        next().unwrap().is_null(),
        "pre-existing issues are the baseline"
    );
    let offer = qualifying_issue(app, &fixture, &project_id, &path, next);
    let label = if provider == PollProvider::Github {
        "org/work#4"
    } else {
        "APP-4"
    };
    assert_eq!(offer["label"], label);
    reject_and_repair(
        &initial,
        #[cfg(windows)]
        provider,
        &offer,
        &executable,
    );
    let recovered = Desktop::boot(
        &format!("{name}-recovered"),
        fixture.clone(),
        Some(&initial.config),
    );
    drop(initial);
    let retry = recovered.next(provider).unwrap();
    assert_eq!(retry["label"], label);
    assert_ne!(retry["ticket"], offer["ticket"]);
    launch_recovered(&recovered, &fixture, &retry, label);
    assert!(recovered.next(provider).unwrap().is_null());

    let restarted = Desktop::boot(
        &format!("{name}-restart"),
        fixture.clone(),
        Some(&recovered.config),
    );
    drop(recovered);
    let app = &restarted.app;
    let next = || restarted.next(provider);
    let target_read = || call(app, "polling_target", json!({"provider":provider})).unwrap();
    assert_eq!(target_read(), target);
    assert!(next().unwrap().is_null());
    fixture.actors.lock().unwrap().push("owner");
    let queued = next().unwrap();
    call(
        app,
        "polling_configure",
        json!({"provider":provider,"target":null}),
    )
    .unwrap();
    assert!(target_read().is_null());
    let count = fixture.calls.load(Ordering::SeqCst);
    assert!(next().unwrap().is_null());
    assert_eq!(fixture.calls.load(Ordering::SeqCst), count);
    let stale_request = json!({
        "hostId": null, "cli": "claude-code", "args": [], "projectId": project_id,
        "folder": queued["folder"], "pollTicket": queued["ticket"]
    });
    assert!(open(app, &stale_request).is_err());
}

#[test]
fn github_offline_delivery_reaches_the_supervised_pty_once() {
    offline_run(PollProvider::Github, "poll-github");
}

#[test]
fn linear_offline_delivery_reaches_the_supervised_pty_once() {
    offline_run(PollProvider::Linear, "poll-linear");
}

#[tokio::test]
async fn failed_barrier_preserves_the_retry_cursor() {
    use tauminus_app::state::MemoryStateStore;
    let db = MemoryStateStore::new();
    let provider = PollProvider::Github;
    replace(&db, provider, None, "prior".into()).await.unwrap();
    db.fail_make_durable(true);
    assert!(
        replace(&db, provider, Some("prior".into()), "next".into())
            .await
            .is_err()
    );
    assert_eq!(
        db.setting(provider.key()).await.unwrap().as_deref(),
        Some("prior")
    );
    // A failed checkpoint records its attempted input in this test port.
    // Verify the compensated value at the next successful checkpoint.
    db.fail_make_durable(false);
    db.make_durable().await.unwrap();
    assert_eq!(db.settings_at_barrier().unwrap()[&provider.key()], "prior");
    replace(&db, provider, Some("prior".into()), "next".into())
        .await
        .unwrap();
    assert!(
        replace(&db, provider, Some("prior".into()), "next".into())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn linear_cursor_visits_each_issue_across_a_page_boundary() {
    let fixture = Fixture::new(PollProvider::Linear);
    let provider = PollProvider::Linear;
    let baseline = provider
        .read(&fixture, LINEAR_PROJECT, None, true)
        .await
        .unwrap();
    let mut cursor = baseline.issues[0].cursor.clone();
    fixture.actors.lock().unwrap().extend(["owner"; 29]);
    for number in 2..=30 {
        let page = provider
            .read(&fixture, LINEAR_PROJECT, Some(&cursor), false)
            .await
            .unwrap();
        assert_eq!(page.issues.len(), 1);
        assert_eq!(page.issues[0].label, format!("APP-{number}"));
        cursor.clone_from(&page.issues[0].cursor);
    }
    assert!(
        provider
            .read(&fixture, LINEAR_PROJECT, Some(&cursor), false)
            .await
            .unwrap()
            .issues
            .is_empty()
    );
}

#[tokio::test]
async fn failed_rollback_barrier_keeps_a_known_unstarted_issue_retryable() {
    use tauminus_app::state::MemoryStateStore;
    let db = MemoryStateStore::new();
    let provider = PollProvider::Github;
    replace(&db, provider, None, "prior".into()).await.unwrap();
    replace(&db, provider, Some("prior".into()), "claimed".into())
        .await
        .unwrap();
    db.fail_make_durable(true);
    assert!(
        restore_unstarted(&db, provider, "claimed".into(), "prior".into())
            .await
            .is_err()
    );
    assert_eq!(
        db.setting(provider.key()).await.unwrap().as_deref(),
        Some("prior")
    );
    db.fail_make_durable(false);
    db.make_durable().await.unwrap();
    assert_eq!(db.settings_at_barrier().unwrap()[&provider.key()], "prior");
    replace(&db, provider, Some("prior".into()), "claimed".into())
        .await
        .unwrap();
    assert!(
        replace(&db, provider, Some("prior".into()), "claimed".into())
            .await
            .is_err()
    );
}

#[cfg(unix)]
fn install_unix_receiver(executable: &std::path::Path) {
    let source = executable.with_extension("c");
    std::fs::write(
        &source,
        r#"#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>

int main(int argc, char **argv) {
    char *cwd = getcwd(NULL, 0);
    FILE *out = fopen("process-receipt.txt", "a");
    if (cwd == NULL || out == NULL) return 2;
    if (fprintf(out, "%ld\n%s\n", (long)getpid(), cwd) < 0) return 3;
    free(cwd);
    for (int i = 1; i < argc; i++) {
        if (fprintf(out, "%s\n", argv[i]) < 0) return 4;
    }
    if (fflush(out) || fsync(fileno(out)) || fclose(out)) return 5;
    for (int i = 1; i < argc; i++) printf("%s%s", i == 1 ? "" : " ", argv[i]);
    return puts("") < 0;
}
"#,
    )
    .unwrap();
    assert!(
        std::process::Command::new("cc")
            .arg("-o")
            .arg(executable)
            .arg(source)
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn interrupted_poll_delivery() {
    use std::io::Write as _;
    use std::path::PathBuf;
    use std::sync::mpsc;
    use tauri::ipc::{CallbackFn, InvokeResponseBody};

    // The outer driver kills this disposable receiver process and runs this
    // entry again on precisely the same profile. A normal suite needs no driver.
    let Some(root) = std::env::var_os("TAUMINUS_TEST_POLL_INTERRUPTION_ROOT").map(PathBuf::from)
    else {
        return;
    };
    let phase = std::env::var("TAUMINUS_TEST_POLL_PHASE").unwrap();
    let source = std::env::var("TAUMINUS_TEST_POLL_PROVIDER").unwrap();
    let provider = if source == "github" {
        PollProvider::Github
    } else {
        PollProvider::Linear
    };
    let fixture = Arc::new(Fixture::new(provider));
    let project = root.join("selected-project");
    let executable = root.join("fixture-agent.exe");
    let (send, output) = mpsc::channel();
    let builder = tauri::test::mock_builder()
        .manage(Polling::new(fixture.clone()))
        .manage(AfterClaim::default())
        .channel_interceptor(move |_, CallbackFn(id), _, body| {
            if let (1, InvokeResponseBody::Raw(bytes)) = (id, body) {
                let _ = send.send(bytes.clone());
            }
            true
        });
    let app = crate::ipc_tests::app_with_builder_in(&root.join("profile"), |_| {}, builder);
    let recovery = matches!(phase.as_str(), "unresolved" | "skip" | "following");
    if phase != "restart" && !recovery {
        std::fs::create_dir(&project).unwrap();
        #[cfg(windows)]
        install_windows_fixture(&executable);
        #[cfg(unix)]
        install_unix_receiver(&executable);
        seed_agent(&app, &executable);
        let info = call(
            &app,
            "project_add",
            json!({"input":{"path":project,"name":"Work"}}),
        )
        .unwrap();
        call(&app, "polling_configure", json!({"provider":provider,"target":{"projectId":info["added"]["id"],"source":fixture.source()}})).unwrap();
    }
    fixture.actors.lock().unwrap().push("owner");
    let poll = || call(&app, "polling_next", json!({"provider":provider})).unwrap();
    if recovery {
        fixture.actors.lock().unwrap().push("owner");
        if phase == "following" {
            assert!(poll().is_null());
            println!("FOLLOWING_POLL null");
            return;
        }
        let status = || call(&app, "polling_target", json!({"provider":provider})).unwrap();
        let skip = |id: &Value| {
            call(
                &app,
                "polling_skip_uncertain",
                json!({"provider":provider,"attemptId":id}),
            )
        };
        let saved = status();
        let id = &saved["recovery"]["attemptId"];
        assert!(id.is_string(), "{saved}");
        assert!(skip(&json!("stale-decision")).is_err());
        let reads = fixture.calls.load(Ordering::SeqCst);
        assert!(call(&app, "polling_next", json!({"provider":provider})).is_err());
        assert_eq!(reads, fixture.calls.load(Ordering::SeqCst));
        assert_eq!(saved, status());
        println!("RECOVERY_PENDING {}", saved["recovery"]);
        if phase == "unresolved" {
            return;
        }
        skip(id).unwrap();
        assert!(skip(id).is_err());
        let after = status();
        assert!(after["recovery"].is_null());
        assert_eq!(after["projectId"], saved["projectId"]);
        assert_eq!(after["source"], saved["source"]);
    }
    let offer = poll();
    let label = match (source.as_str(), recovery) {
        ("github", false) => "org/work#2",
        ("github", true) => "org/work#3",
        ("linear", false) => "APP-2",
        ("linear", true) => "APP-3",
        _ => unreachable!(),
    };
    let pause = || {
        println!("READY_TO_TERMINATE {}", std::process::id());
        std::io::stdout().flush().unwrap();
        loop {
            std::thread::park();
        }
    };
    if phase == "before" {
        *app.state::<AfterClaim>().0.lock().unwrap() = Some(Box::new(pause));
    }
    println!("POLL_RESULT phase={phase} issue={label} offer={offer}");
    if !offer.is_null() {
        assert_eq!(offer["label"], label);
        let file = project.join("process-receipt.txt");
        let prior = std::fs::read_to_string(&file).unwrap_or_default();
        let opened = open(&app, &request_for(&offer)).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let mut bytes = Vec::new();
        while !project.join("process-receipt.txt").exists()
            || !bytes.windows(label.len()).any(|w| w == label.as_bytes())
        {
            let chunk = output
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .unwrap();
            let start = bytes.len().saturating_sub(3);
            bytes.extend(chunk);
            for _ in bytes[start..].windows(4).filter(|w| *w == b"\x1b[6n") {
                call(
                    &app,
                    "session_write",
                    json!({"id":opened["session"],"data":"\u{1b}[1;1R"}),
                )
                .unwrap();
            }
        }
        let receipt = std::fs::read_to_string(file).unwrap();
        let added = receipt.strip_prefix(&prior).unwrap();
        verify_process_lines(&project, label, &added.lines().collect::<Vec<_>>());
        if recovery {
            assert!(poll().is_null());
            println!("RECOVERY_DELIVERED {label}");
            println!("FOLLOWING_POLL null");
        }
        if phase == "after" {
            pause();
        }
    }
    if phase == "restart" {
        println!("FOLLOWING_POLL {}", poll());
    }
}

pub(crate) fn before_poll_launch_ack(
    mut opened: Result<tauminus_app::ports::TerminalStream, tauminus_app::SessionError>,
) -> Result<tauminus_app::ports::TerminalStream, tauminus_app::SessionError> {
    use std::io::Write as _;
    use tauminus_app::ports::{TerminalEvent, TerminalInput};
    if std::env::var("TAUMINUS_TEST_POLL_PHASE").as_deref() != Ok("pending") {
        return opened;
    }
    let root =
        std::path::PathBuf::from(std::env::var_os("TAUMINUS_TEST_POLL_INTERRUPTION_ROOT").unwrap());
    let project = root.join("selected-project");
    let label = match std::env::var("TAUMINUS_TEST_POLL_PROVIDER")
        .unwrap()
        .as_str()
    {
        "github" => "org/work#2",
        "linear" => "APP-2",
        other => panic!("unexpected fixture provider {other}"),
    };
    let stream = opened.as_mut().expect("fixture agent must start");
    // No session has been returned to the window yet. Answer the actual
    // ConPTY startup query on the newly created stream so the child can run.
    tokio::runtime::Handle::current().block_on(async {
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            let mut bytes = Vec::new();
            while let Some(event) = stream.events.recv().await {
                match event {
                    TerminalEvent::Output(chunk) => {
                        let start = bytes.len().saturating_sub(3);
                        bytes.extend(chunk);
                        for _ in bytes[start..].windows(4).filter(|w| *w == b"\x1b[6n") {
                            stream
                                .input
                                .send(TerminalInput::Data(b"\x1b[1;1R".to_vec()))
                                .await
                                .unwrap();
                        }
                        if bytes.windows(label.len()).any(|w| w == label.as_bytes()) {
                            break;
                        }
                    }
                    TerminalEvent::Exited { .. } => break,
                    _ => {}
                }
            }
        })
        .await
        .expect("fixture receiver timed out");
    });
    verify_process_receipt(&project, label);
    println!("READY_TO_TERMINATE {}", std::process::id());
    std::io::stdout().flush().unwrap();
    loop {
        std::thread::park();
    }
}
