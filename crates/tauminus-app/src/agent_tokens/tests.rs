// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use tauminus_domain::{Host, HostId, HostName, Label};
use tokio::sync::Notify;

use super::*;
use crate::fakes::FakeHostStore;
use crate::ports::ExecOutput;
use crate::vault::IdentityInput;
use crate::vault::tests::{secret, vault};

const TOKEN: &str = "sk-fixtureAgentToken0123456789";

fn ok(code: i32, out: &str) -> ExecOutput {
    ExecOutput {
        post_pin_error: None,
        code: Some(code),
        stdout: out.as_bytes().to_vec(),
        stderr: Vec::new(),
        stopped_at_cap: false,
        truncated: false,
    }
}

/// One host: answers the account probe with `users` and the write with
/// `write_code`, and records every request.
#[derive(Default)]
struct FakeHost {
    users: StdMutex<String>,
    write_code: StdMutex<i32>,
    generation: AtomicU64,
    unreachable: AtomicBool,
    no_shell: AtomicBool,
    requests: StdMutex<Vec<ExecRequest>>,
    binds: StdMutex<Vec<bool>>,
}

impl FakeHost {
    fn writes(&self) -> Vec<ExecRequest> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.argv.get(2).is_some_and(|s| s == WRITE))
            .cloned()
            .collect()
    }

    fn set_users(&self, users: &[&str]) {
        let mut text = String::new();
        for user in users {
            text.push_str(user);
            text.push('\n');
        }
        text.push_str("tauminus-users-end\n");
        *self.users.lock().unwrap() = text;
    }
}

struct Bound {
    host: Arc<FakeHost>,
    generation: u64,
}

impl BoundHostExec for Bound {
    fn ssh_connection_generation(&self) -> Option<u64> {
        Some(self.generation)
    }

    fn run_cancellable(
        &self,
        request: ExecRequest,
        cancel: Option<watch::Receiver<bool>>,
    ) -> BoxFuture<'_, Result<ExecOutput, ExecError>> {
        let host = Arc::clone(&self.host);
        let alive = self.generation == host.generation.load(Ordering::SeqCst);
        Box::pin(async move {
            host.requests.lock().unwrap().push(request.clone());
            if host.no_shell.load(Ordering::SeqCst) {
                return Err(ExecError::Spawn("sh: not found".into()));
            }
            if !alive {
                return Err(ExecError::Unreachable("the connection was lost".into()));
            }
            if cancel.as_ref().is_some_and(|c| *c.borrow()) {
                return Err(ExecError::Cancelled);
            }
            if request.argv[2] == PROBE {
                Ok(ok(0, &host.users.lock().unwrap()))
            } else {
                Ok(ok(*host.write_code.lock().unwrap(), ""))
            }
        })
    }
}

impl HostExec for FakeHost {
    fn run<'a>(
        &'a self,
        _host: &'a HostRef,
        _request: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecOutput, ExecError>> {
        Box::pin(async { Err(ExecError::Unreachable("bind first".into())) })
    }
}

/// Binds through the shared host, so the rig can hand out bindings.
struct Exec(Arc<FakeHost>);

impl HostExec for Exec {
    fn run<'a>(
        &'a self,
        host: &'a HostRef,
        request: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecOutput, ExecError>> {
        self.0.run(host, request)
    }

    fn bind<'a>(
        &'a self,
        _host: &'a HostRef,
        live_only: bool,
    ) -> BoxFuture<'a, Result<Arc<dyn BoundHostExec>, ExecError>> {
        self.0.binds.lock().unwrap().push(live_only);
        let host = Arc::clone(&self.0);
        Box::pin(async move {
            if host.unreachable.load(Ordering::SeqCst) {
                return Err(ExecError::Unreachable("down".into()));
            }
            let generation = host.generation.load(Ordering::SeqCst);
            Ok(Arc::new(Bound { host, generation }) as Arc<dyn BoundHostExec>)
        })
    }
}

/// The native dialog: records each question and gives `answer`, after
/// `hold` is notified when it is set.
#[derive(Default)]
struct Consent {
    answer: AtomicBool,
    asked: StdMutex<Vec<String>>,
    hold: StdMutex<Option<Arc<Notify>>>,
    entered: Notify,
}

impl CopyConsent for Consent {
    fn confirm(&self, question: String) -> BoxFuture<'_, bool> {
        self.asked.lock().unwrap().push(question);
        let hold = self.hold.lock().unwrap().clone();
        Box::pin(async move {
            self.entered.notify_one();
            if let Some(hold) = hold {
                hold.notified().await;
            }
            self.answer.load(Ordering::SeqCst)
        })
    }
}

struct Rig {
    tokens: AgentTokens,
    host: Arc<FakeHost>,
    consent: Arc<Consent>,
    vault: Arc<Vault>,
    record: String,
    web: HostRef,
}

async fn rig() -> Rig {
    let (_, vault) = vault();
    vault.create(secret("fixture master 2")).await.unwrap();
    let record = vault
        .save_identity(IdentityInput {
            name: "Codex key".into(),
            password: Some(secret(TOKEN)),
            ..IdentityInput::default()
        })
        .await
        .unwrap();
    let hosts = Arc::new(
        HostBook::open(Arc::new(FakeHostStore::default()))
            .await
            .unwrap(),
    );
    let id = HostId::parse("web").unwrap();
    hosts
        .edit(|i| {
            i.put_host(Host::new(
                id.clone(),
                Label::parse("build-01").unwrap(),
                HostName::parse("build.example.com").unwrap(),
            ))
        })
        .await
        .unwrap();
    let host = Arc::new(FakeHost::default());
    host.set_users(&[]);
    *host.write_code.lock().unwrap() = 0;
    let consent = Arc::new(Consent::default());
    consent.answer.store(true, Ordering::SeqCst);
    let tokens = AgentTokens::new(
        Arc::clone(&vault),
        Arc::new(Exec(Arc::clone(&host))),
        hosts,
        Arc::clone(&consent) as Arc<dyn CopyConsent>,
        Arc::new(|| [7; 16]),
    );
    Rig {
        tokens,
        host,
        consent,
        vault,
        record,
        web: HostRef::Saved(id),
    }
}

fn no_token_in(request: &ExecRequest) {
    assert!(request.argv.iter().all(|a| !a.contains(TOKEN)));
    assert!(request.env.iter().all(|(_, v)| !v.contains(TOKEN)));
}

#[tokio::test]
async fn a_review_names_the_host_and_file_and_writes_nothing() {
    let r = rig().await;
    let review = r
        .tokens
        .review(r.web.clone(), AgentCli::Codex, &r.record)
        .await
        .unwrap();
    assert_eq!(review.host_label, "build-01");
    assert_eq!(review.record_name, "Codex key");
    assert_eq!(review.destination, "~/.codex/auth.json");
    assert_eq!(
        review.others,
        OtherUsers::Known {
            count: 0,
            names: vec![]
        }
    );
    assert_eq!(review.review, "07".repeat(16));
    assert!(!format!("{review:?}").contains(TOKEN));
    assert_eq!(r.host.writes(), Vec::<ExecRequest>::new());
    assert!(
        r.consent.asked.lock().unwrap().is_empty(),
        "no copy asked yet"
    );
}

#[tokio::test]
async fn a_confirmed_copy_writes_the_token_once_through_stdin() {
    let r = rig().await;
    let review = r
        .tokens
        .review(r.web.clone(), AgentCli::Codex, &r.record)
        .await
        .unwrap();
    r.tokens
        .copy(&review.review, &r.web, AgentCli::Codex)
        .await
        .unwrap();
    let asked = r.consent.asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 1);
    assert!(asked[0].contains("build-01"), "{}", asked[0]);
    assert!(asked[0].contains("~/.codex/auth.json"));
    assert!(asked[0].contains("No other accounts"));
    assert!(!asked[0].contains(TOKEN));
    let writes = r.host.writes();
    assert_eq!(writes.len(), 1);
    let write = &writes[0];
    assert_eq!(
        write.stdin.as_deref(),
        Some(format!("{{\"OPENAI_API_KEY\":\"{TOKEN}\"}}\n").as_bytes())
    );
    assert!(write.atomic_stdin);
    let length = format!("{{\"OPENAI_API_KEY\":\"{TOKEN}\"}}\n")
        .len()
        .to_string();
    assert_eq!(write.argv[4..], [".codex", "auth.json", length.as_str()]);
    for request in r.host.requests.lock().unwrap().iter() {
        no_token_in(request);
    }
    assert!(!format!("{write:?}").contains(TOKEN));
    // The review is spent.
    assert_eq!(
        r.tokens.copy(&review.review, &r.web, AgentCli::Codex).await,
        Err(AgentTokenError::Expired)
    );
    assert_eq!(r.host.writes().len(), 1);
}

#[tokio::test]
async fn a_shared_host_is_named_in_the_warning() {
    let r = rig().await;
    r.host.set_users(&["alice", "bob", "x\u{1b}[31m"]);
    let review = r
        .tokens
        .review(r.web.clone(), AgentCli::GeminiCli, &r.record)
        .await
        .unwrap();
    assert_eq!(
        review.others,
        OtherUsers::Known {
            count: 3,
            names: vec!["alice".into(), "bob".into()]
        }
    );
    assert!(review.others.shared());
    let question = review.question();
    assert!(
        question.contains("Warning: this host has 3 other accounts: alice, bob and 1 more"),
        "{question}"
    );
    assert!(!question.contains('\u{1b}'));
    r.tokens
        .copy(&review.review, &r.web, AgentCli::GeminiCli)
        .await
        .unwrap();
    assert_eq!(r.consent.asked.lock().unwrap()[0], question);
    assert_eq!(
        r.host.writes()[0].stdin.as_deref(),
        Some(format!("GEMINI_API_KEY={TOKEN}\n").as_bytes())
    );
}

#[tokio::test]
async fn an_unreadable_account_list_warns_as_unknown() {
    let r = rig().await;
    *r.host.users.lock().unwrap() = "alice\n".into();
    let review = r
        .tokens
        .review(r.web.clone(), AgentCli::Codex, &r.record)
        .await
        .unwrap();
    assert_eq!(review.others, OtherUsers::Unknown);
    assert!(review.others.shared());
    assert!(
        review
            .question()
            .contains("could not tell whether other people")
    );
}

#[tokio::test]
async fn cancelling_a_review_writes_nothing() {
    let r = rig().await;
    let review = r
        .tokens
        .review(r.web.clone(), AgentCli::Codex, &r.record)
        .await
        .unwrap();
    assert!(r.tokens.cancel(&review.review));
    assert!(!r.tokens.cancel(&review.review));
    assert_eq!(
        r.tokens.copy(&review.review, &r.web, AgentCli::Codex).await,
        Err(AgentTokenError::Expired)
    );
    assert_eq!(r.host.writes(), Vec::<ExecRequest>::new());
    assert!(r.consent.asked.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_no_in_the_native_dialog_writes_nothing() {
    let r = rig().await;
    r.consent.answer.store(false, Ordering::SeqCst);
    let review = r
        .tokens
        .review(r.web.clone(), AgentCli::Codex, &r.record)
        .await
        .unwrap();
    assert_eq!(
        r.tokens.copy(&review.review, &r.web, AgentCli::Codex).await,
        Err(AgentTokenError::Cancelled)
    );
    assert_eq!(r.host.writes(), Vec::<ExecRequest>::new());
}

#[tokio::test]
async fn a_cancel_while_the_dialog_is_open_writes_nothing() {
    let r = rig().await;
    let hold = Arc::new(Notify::new());
    *r.consent.hold.lock().unwrap() = Some(Arc::clone(&hold));
    let review = r
        .tokens
        .review(r.web.clone(), AgentCli::Codex, &r.record)
        .await
        .unwrap();
    let copy = r.tokens.copy(&review.review, &r.web, AgentCli::Codex);
    let cancel = async {
        r.consent.entered.notified().await;
        assert!(r.tokens.cancel(&review.review));
        // The person then says yes in the dialog.
        hold.notify_one();
    };
    let (outcome, ()) = tokio::join!(copy, cancel);
    assert_eq!(outcome, Err(AgentTokenError::Cancelled));
    assert_eq!(r.host.writes(), Vec::<ExecRequest>::new());
}

#[tokio::test]
async fn a_reconnect_after_the_review_writes_nothing() {
    let r = rig().await;
    let review = r
        .tokens
        .review(r.web.clone(), AgentCli::Codex, &r.record)
        .await
        .unwrap();
    r.host.generation.fetch_add(1, Ordering::SeqCst);
    assert_eq!(
        r.tokens.copy(&review.review, &r.web, AgentCli::Codex).await,
        Err(AgentTokenError::Changed)
    );
    assert_eq!(r.host.writes(), Vec::<ExecRequest>::new());
    // The copy only checks the connection it reviewed: it never logs in again.
    assert_eq!(r.host.binds.lock().unwrap().as_slice(), [false, true]);
}

#[tokio::test]
async fn a_new_account_after_the_review_writes_nothing() {
    let r = rig().await;
    let review = r
        .tokens
        .review(r.web.clone(), AgentCli::Codex, &r.record)
        .await
        .unwrap();
    r.host.set_users(&["mallory"]);
    assert_eq!(
        r.tokens.copy(&review.review, &r.web, AgentCli::Codex).await,
        Err(AgentTokenError::Changed)
    );
    assert_eq!(r.host.writes(), Vec::<ExecRequest>::new());
}

#[tokio::test]
async fn a_copy_must_name_the_reviewed_host_and_cli() {
    let r = rig().await;
    let review = r
        .tokens
        .review(r.web.clone(), AgentCli::Codex, &r.record)
        .await
        .unwrap();
    assert_eq!(
        r.tokens
            .copy(&review.review, &HostRef::Local, AgentCli::Codex)
            .await,
        Err(AgentTokenError::Changed)
    );
    assert_eq!(
        r.tokens.copy(&review.review, &r.web, AgentCli::Codex).await,
        Err(AgentTokenError::Expired),
        "a mismatched copy spends the review"
    );
    assert_eq!(r.host.writes(), Vec::<ExecRequest>::new());
}

#[tokio::test(start_paused = true)]
async fn an_old_review_expires() {
    let r = rig().await;
    let review = r
        .tokens
        .review(r.web.clone(), AgentCli::Codex, &r.record)
        .await
        .unwrap();
    tokio::time::advance(REVIEW_LIFETIME).await;
    assert_eq!(
        r.tokens.copy(&review.review, &r.web, AgentCli::Codex).await,
        Err(AgentTokenError::Expired)
    );
    assert_eq!(r.host.writes(), Vec::<ExecRequest>::new());
}

#[tokio::test]
async fn a_locked_vault_reviews_and_copies_nothing() {
    let r = rig().await;
    let review = r
        .tokens
        .review(r.web.clone(), AgentCli::Codex, &r.record)
        .await
        .unwrap();
    r.vault.lock().await;
    assert_eq!(
        r.tokens
            .review(r.web.clone(), AgentCli::Codex, &r.record)
            .await,
        Err(AgentTokenError::Locked)
    );
    assert_eq!(
        r.tokens.copy(&review.review, &r.web, AgentCli::Codex).await,
        Err(AgentTokenError::Locked)
    );
    assert_eq!(r.host.writes(), Vec::<ExecRequest>::new());
}

#[tokio::test]
async fn a_synced_record_never_reaches_a_host() {
    let r = rig().await;
    let review = r
        .tokens
        .review(r.web.clone(), AgentCli::Codex, &r.record)
        .await
        .unwrap();
    // Sync turned on between the review and the copy.
    r.vault
        .save_identity(IdentityInput {
            id: Some(r.record.clone()),
            name: "Codex key".into(),
            sync: Some(true),
            ..IdentityInput::default()
        })
        .await
        .unwrap();
    assert_eq!(
        r.tokens.copy(&review.review, &r.web, AgentCli::Codex).await,
        Err(AgentTokenError::Synced)
    );
    assert_eq!(
        r.tokens
            .review(r.web.clone(), AgentCli::Codex, &r.record)
            .await,
        Err(AgentTokenError::Synced)
    );
    assert_eq!(r.host.writes(), Vec::<ExecRequest>::new());
}

#[tokio::test]
async fn a_copied_token_stays_out_of_sync() {
    let r = rig().await;
    let review = r
        .tokens
        .review(r.web.clone(), AgentCli::Codex, &r.record)
        .await
        .unwrap();
    r.tokens
        .copy(&review.review, &r.web, AgentCli::Codex)
        .await
        .unwrap();
    let synced = r.vault.synced_identities().await.unwrap();
    assert!(synced.iter().all(|identity| identity.id != r.record));
    assert!(!r.vault.peek(&r.record).await.unwrap().unwrap().sync);
    assert!(
        r.tokens.reviews().is_empty(),
        "nothing about the copy is kept"
    );
}

#[tokio::test]
async fn an_existing_file_is_never_replaced() {
    let r = rig().await;
    *r.host.write_code.lock().unwrap() = 72;
    let review = r
        .tokens
        .review(r.web.clone(), AgentCli::Codex, &r.record)
        .await
        .unwrap();
    let error = r
        .tokens
        .copy(&review.review, &r.web, AgentCli::Codex)
        .await
        .unwrap_err();
    assert_eq!(error, AgentTokenError::Exists("~/.codex/auth.json".into()));
    assert!(!error.to_string().contains(TOKEN));
}

#[tokio::test]
async fn unsupported_clis_and_bad_records_are_refused_before_the_host() {
    let r = rig().await;
    for cli in [AgentCli::ClaudeCode, AgentCli::OpenCode, AgentCli::Custom] {
        assert_eq!(
            r.tokens.review(r.web.clone(), cli, &r.record).await,
            Err(AgentTokenError::Unsupported(cli))
        );
    }
    assert_eq!(
        r.tokens
            .review(r.web.clone(), AgentCli::Codex, "no-such-record")
            .await,
        Err(AgentTokenError::Missing)
    );
    let quoted = r
        .vault
        .save_identity(IdentityInput {
            name: "Two words".into(),
            password: Some(secret("fixture two words")),
            ..IdentityInput::default()
        })
        .await
        .unwrap();
    let review = r
        .tokens
        .review(r.web.clone(), AgentCli::Codex, &quoted)
        .await
        .unwrap();
    let error = r
        .tokens
        .copy(&review.review, &r.web, AgentCli::Codex)
        .await
        .unwrap_err();
    assert_eq!(error, AgentTokenError::NotToken);
    assert!(!error.to_string().contains("two words"));
    assert_eq!(r.host.writes(), Vec::<ExecRequest>::new());
    assert!(
        r.host.requests.lock().unwrap().len() <= 3,
        "only probes ran"
    );
}

#[tokio::test]
async fn a_host_without_a_shell_or_connection_is_reported() {
    let r = rig().await;
    r.host.no_shell.store(true, Ordering::SeqCst);
    assert_eq!(
        r.tokens
            .review(HostRef::Local, AgentCli::Codex, &r.record)
            .await,
        Err(AgentTokenError::NoShell)
    );
    r.host.no_shell.store(false, Ordering::SeqCst);
    r.host.unreachable.store(true, Ordering::SeqCst);
    assert_eq!(
        r.tokens
            .review(r.web.clone(), AgentCli::Codex, &r.record)
            .await,
        Err(AgentTokenError::Unreachable)
    );
}

#[test]
fn the_account_list_is_parsed_only_when_complete() {
    assert_eq!(
        parse_users(b"tauminus-users-end\n"),
        OtherUsers::Known {
            count: 0,
            names: vec![]
        }
    );
    assert_eq!(parse_users(b"alice\n"), OtherUsers::Unknown);
    assert_eq!(
        parse_users(b"\xff\ntauminus-users-end\n"),
        OtherUsers::Unknown
    );
    let many = (0..30).fold(String::new(), |mut text, n| {
        let _ = writeln!(text, "user{n}");
        text
    });
    let OtherUsers::Known { count, names } =
        parse_users(format!("{many}tauminus-users-end\n").as_bytes())
    else {
        panic!("known");
    };
    assert_eq!(count, 30);
    assert_eq!(names.len(), MAX_LISTED_USERS);
}

/// The write script itself, under `sh` with a scratch home.
#[cfg(unix)]
#[test]
fn the_write_script_creates_a_private_file_and_never_replaces_one() {
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;
    let home = tempfile::tempdir().unwrap();
    let run = |contents: &str, length: usize| {
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", WRITE, SCRIPT_NAME, ".codex", "auth.json"])
            .arg(length.to_string())
            .env("HOME", home.path())
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(contents.as_bytes())
            .unwrap();
        child.wait().unwrap().code()
    };
    let file = home.path().join(".codex/auth.json");
    let contents = format!("{{\"OPENAI_API_KEY\":\"{TOKEN}\"}}\n");
    // A short stdin publishes nothing.
    assert_eq!(run(&contents[..10], contents.len()), Some(73));
    assert!(!file.exists());
    assert_eq!(run(&contents, contents.len()), Some(0));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), contents);
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&file), 0o600);
    assert_eq!(mode(&home.path().join(".codex")), 0o700);
    // A second copy leaves the first file as it was.
    assert_eq!(run("{\"OPENAI_API_KEY\":\"other\"}\n", 27), Some(72));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), contents);
    let left: Vec<_> = std::fs::read_dir(home.path().join(".codex"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(left, ["auth.json"], "no temporary file is left");
}

/// The account probe under `sh` on this machine ends with its marker.
#[cfg(unix)]
#[tokio::test]
async fn the_probe_script_runs_under_sh() {
    let out = tokio::process::Command::new("/bin/sh")
        .args(["-c", PROBE, SCRIPT_NAME])
        .output()
        .await
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(matches!(parse_users(&out.stdout), OtherUsers::Known { .. }));
}
