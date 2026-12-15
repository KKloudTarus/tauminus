// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use tauminus_domain::settings::Registry;

use super::*;
use crate::ports::{BoxFuture, ExecOutput};
use crate::settings::MemorySettingsStore;
use crate::state::MemoryStateStore;

const RUNTIME: &str = "agents.defaultRuntime";

/// One saved host: its settings file, and whether a connection to it is
/// open. It answers only the two scripts of this module, and only over an
/// open connection, as `live_only` asks. A write replaces the file only
/// while it still has the checksum the writer read, as the script does.
#[derive(Default)]
struct Host {
    file: Mutex<Option<Vec<u8>>>,
    offline: AtomicBool,
    requests: Mutex<Vec<ExecRequest>>,
    /// Reads answered so far.
    reads: AtomicUsize,
    /// Another device's writes: after the read numbered first (from 1), the
    /// file becomes the bytes.
    others: Mutex<Vec<(usize, Vec<u8>)>>,
}

/// What `cksum` stands for in the fake: any value that changes with the file.
fn checksum(file: Option<&[u8]>) -> String {
    file.map_or_else(
        || NO_FILE.to_owned(),
        |bytes| {
            let mut hasher = DefaultHasher::new();
            bytes.hash(&mut hasher);
            format!("{} {}", hasher.finish(), bytes.len())
        },
    )
}

impl Host {
    /// Another device stores `settings` on the host right after read `after`.
    fn other_writes_after(&self, after: usize, settings: &str) {
        let bytes = format!(r#"{{"version":1,"settings":{settings}}}"#).into_bytes();
        self.others.lock().unwrap().push((after, bytes));
    }

    fn writes(&self) -> usize {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.argv.get(2).map(String::as_str) == Some(WRITE))
            .count()
    }

    fn file(&self) -> Option<String> {
        self.file
            .lock()
            .unwrap()
            .as_ref()
            .map(|bytes| String::from_utf8(bytes.clone()).unwrap())
    }
}

fn finished(stdout: Vec<u8>) -> ExecOutput {
    ExecOutput {
        code: Some(0),
        post_pin_error: None,
        stdout,
        stderr: Vec::new(),
        truncated: false,
        stopped_at_cap: false,
    }
}

struct Exec(Arc<Host>);

impl HostExec for Exec {
    fn run<'a>(
        &'a self,
        host: &'a HostRef,
        request: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecOutput, ExecError>> {
        Box::pin(async move {
            assert_eq!(host, &HostRef::Saved(id()));
            assert!(request.live_only, "a setting never logs in to a host");
            self.0.requests.lock().unwrap().push(request.clone());
            if self.0.offline.load(Ordering::SeqCst) {
                return Err(ExecError::Unreachable("not connected".into()));
            }
            let script = request.argv.get(2).map(String::as_str);
            match script {
                Some(READ) => {
                    let mut file = self.0.file.lock().unwrap();
                    let mut out = checksum(file.as_deref()).into_bytes();
                    out.push(b'\n');
                    out.extend(file.clone().unwrap_or_default());
                    let read = self.0.reads.fetch_add(1, Ordering::SeqCst) + 1;
                    let mut others = self.0.others.lock().unwrap();
                    if let Some(at) = others.iter().position(|(after, _)| *after == read) {
                        *file = Some(others.remove(at).1);
                    }
                    Ok(finished(out))
                }
                Some(WRITE) => {
                    let mut file = self.0.file.lock().unwrap();
                    if request.argv.get(4) != Some(&checksum(file.as_deref())) {
                        return Ok(ExecOutput {
                            code: Some(MOVED),
                            ..finished(Vec::new())
                        });
                    }
                    *file = request.stdin.clone();
                    Ok(finished(Vec::new()))
                }
                other => panic!("unexpected script {other:?}"),
            }
        })
    }
}

fn id() -> HostId {
    HostId::parse("build").unwrap()
}

/// A device: its own settings book, over its own files.
async fn device() -> SettingsBook {
    SettingsBook::open(
        Registry::builtin(),
        Arc::new(MemorySettingsStore::new()),
        Arc::new(MemoryStateStore::new()),
    )
    .await
    .unwrap()
}

fn runtime(book: &SettingsBook) -> (Value, ValueSource) {
    book.get(RUNTIME, Some(&id())).unwrap()
}

#[tokio::test]
async fn a_second_device_reads_the_runtime_the_first_stored_on_the_host() {
    let host = Arc::new(Host::default());
    let settings = HostSettings::new(Arc::new(Exec(Arc::clone(&host))));
    let (first, second) = (device().await, device().await);

    settings
        .write(&first, &id(), RUNTIME, Some(Value::Text("tmux".into())))
        .await
        .unwrap();
    assert_eq!(
        runtime(&first),
        (Value::Text("tmux".into()), ValueSource::Host)
    );
    let saved: Json = serde_json::from_str(&host.file().unwrap()).unwrap();
    assert_eq!(saved["version"], 1);
    assert_eq!(saved["settings"][RUNTIME], "tmux");

    // The second device has never seen the edit until it reads the host.
    assert_eq!(runtime(&second).1, ValueSource::Default);
    settings.refresh(&second, &id()).await.unwrap();
    assert_eq!(
        runtime(&second),
        (Value::Text("tmux".into()), ValueSource::Host)
    );

    // Removing the host's value reaches the other device the same way.
    settings.write(&second, &id(), RUNTIME, None).await.unwrap();
    assert_eq!(runtime(&second).1, ValueSource::Default);
    settings.refresh(&first, &id()).await.unwrap();
    assert_eq!(
        runtime(&first),
        (Value::Text("plain".into()), ValueSource::Default)
    );
}

#[tokio::test]
async fn an_offline_write_is_refused_and_changes_neither_the_host_nor_the_device() {
    let host = Arc::new(Host::default());
    let settings = HostSettings::new(Arc::new(Exec(Arc::clone(&host))));
    let book = device().await;
    settings
        .write(&book, &id(), RUNTIME, Some(Value::Text("tmux".into())))
        .await
        .unwrap();
    let before = host.file();

    host.offline.store(true, Ordering::SeqCst);
    let refused = settings
        .write(&book, &id(), RUNTIME, Some(Value::Text("plain".into())))
        .await
        .unwrap_err();
    assert!(matches!(refused, HostSettingsError::Offline), "{refused}");
    let cleared = settings
        .write(&book, &id(), RUNTIME, None)
        .await
        .unwrap_err();
    assert!(matches!(cleared, HostSettingsError::Offline), "{cleared}");
    let reset = settings
        .reset_group(&book, &id(), "agents")
        .await
        .unwrap_err();
    assert!(matches!(reset, HostSettingsError::Offline), "{reset}");
    assert_eq!(host.file(), before);
    assert_eq!(
        runtime(&book),
        (Value::Text("tmux".into()), ValueSource::Host)
    );

    // A refresh while offline keeps the last value read.
    let stale = settings.refresh(&book, &id()).await.unwrap_err();
    assert!(matches!(stale, HostSettingsError::Offline), "{stale}");
    assert_eq!(
        runtime(&book),
        (Value::Text("tmux".into()), ValueSource::Host)
    );
}

#[tokio::test]
async fn other_settings_and_bad_values_ask_nothing_of_the_host() {
    let host = Arc::new(Host::default());
    let settings = HostSettings::new(Arc::new(Exec(Arc::clone(&host))));
    let book = device().await;
    let other = settings
        .write(
            &book,
            &id(),
            "agents.claudeArgs",
            Some(Value::Text("-v".into())),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(other, HostSettingsError::NotStoredOnHost(_)),
        "{other}"
    );
    let bad = settings
        .write(&book, &id(), RUNTIME, Some(Value::Text("screen".into())))
        .await
        .unwrap_err();
    assert!(matches!(bad, HostSettingsError::Book(_)), "{bad}");
    // A group without a setting stored on the host has nothing to reset there.
    settings
        .reset_group(&book, &id(), "notifications")
        .await
        .unwrap();
    assert!(host.requests.lock().unwrap().is_empty());
    assert_eq!(host.file(), None);
}

#[tokio::test]
async fn keys_of_a_newer_build_survive_and_unfit_values_are_left_out() {
    let host = Arc::new(Host::default());
    *host.file.lock().unwrap() = Some(
        br#"{"version":1,"settings":{"agents.defaultRuntime":"screen","agents.future":7}}"#
            .to_vec(),
    );
    let settings = HostSettings::new(Arc::new(Exec(Arc::clone(&host))));
    let book = device().await;
    settings.refresh(&book, &id()).await.unwrap();
    assert_eq!(runtime(&book).1, ValueSource::Default);

    settings
        .write(&book, &id(), RUNTIME, Some(Value::Text("tmux".into())))
        .await
        .unwrap();
    let saved: Json = serde_json::from_str(&host.file().unwrap()).unwrap();
    assert_eq!(saved["settings"]["agents.future"], 7);
    assert_eq!(saved["settings"][RUNTIME], "tmux");

    *host.file.lock().unwrap() = Some(br#"{"version":2,"settings":{}}"#.to_vec());
    let newer = settings
        .write(&book, &id(), RUNTIME, None)
        .await
        .unwrap_err();
    assert!(matches!(newer, HostSettingsError::Unreadable(_)), "{newer}");
    assert_eq!(
        runtime(&book),
        (Value::Text("tmux".into()), ValueSource::Host)
    );
}

#[tokio::test]
async fn an_upgrade_moves_an_existing_override_to_the_host_and_a_later_clear_still_clears() {
    let host = Arc::new(Host::default());
    let settings = HostSettings::new(Arc::new(Exec(Arc::clone(&host))));
    let (upgraded, other, late) = (device().await, device().await, device().await);
    // Before settings moved to the host, each device kept its own override.
    for (book, value) in [(&upgraded, "tmux"), (&late, "plain")] {
        book.write(&Scope::Host(id()), RUNTIME, Value::Text(value.into()))
            .await
            .unwrap();
    }

    // The first read of a host that has no file keeps the override and
    // stores it on the host.
    settings.refresh(&upgraded, &id()).await.unwrap();
    assert_eq!(
        runtime(&upgraded),
        (Value::Text("tmux".into()), ValueSource::Host)
    );
    let saved: Json = serde_json::from_str(&host.file().unwrap()).unwrap();
    assert_eq!(saved["settings"][RUNTIME], "tmux");
    settings.refresh(&other, &id()).await.unwrap();
    assert_eq!(
        runtime(&other),
        (Value::Text("tmux".into()), ValueSource::Host)
    );

    // A deliberate clear from another device reaches the upgraded one.
    settings.write(&other, &id(), RUNTIME, None).await.unwrap();
    let saved: Json = serde_json::from_str(&host.file().unwrap()).unwrap();
    assert!(saved["settings"][RUNTIME].is_null());
    settings.refresh(&upgraded, &id()).await.unwrap();
    assert_eq!(
        runtime(&upgraded),
        (Value::Text("plain".into()), ValueSource::Default)
    );

    // A device upgraded after that clear drops its old override rather than
    // moving it to the host.
    settings.refresh(&late, &id()).await.unwrap();
    assert_eq!(runtime(&late).1, ValueSource::Default);
    let saved: Json = serde_json::from_str(&host.file().unwrap()).unwrap();
    assert!(saved["settings"][RUNTIME].is_null());
}

#[tokio::test]
async fn a_refresh_that_moves_an_override_while_offline_keeps_it_on_the_device() {
    let host = Arc::new(Host::default());
    let settings = HostSettings::new(Arc::new(Exec(Arc::clone(&host))));
    let book = device().await;
    book.write(&Scope::Host(id()), RUNTIME, Value::Text("tmux".into()))
        .await
        .unwrap();
    host.offline.store(true, Ordering::SeqCst);
    let refused = settings.refresh(&book, &id()).await.unwrap_err();
    assert!(matches!(refused, HostSettingsError::Offline), "{refused}");
    assert_eq!(
        runtime(&book),
        (Value::Text("tmux".into()), ValueSource::Host)
    );
    assert_eq!(host.file(), None);
}

/// A device with its own override from before settings moved to the host,
/// on a host that has never held the setting.
async fn upgraded(value: &str) -> (Arc<Host>, HostSettings, SettingsBook) {
    let host = Arc::new(Host::default());
    let settings = HostSettings::new(Arc::new(Exec(Arc::clone(&host))));
    let book = device().await;
    book.write(&Scope::Host(id()), RUNTIME, Value::Text(value.into()))
        .await
        .unwrap();
    (host, settings, book)
}

#[tokio::test]
async fn a_clear_between_the_reads_of_a_move_wins_over_the_device_override() {
    let (host, settings, book) = upgraded("tmux").await;
    // Another device clears the setting after the refresh's first read and
    // before the read the move is made on.
    host.other_writes_after(1, r#"{"agents.defaultRuntime":null}"#);
    settings.refresh(&book, &id()).await.unwrap();
    assert_eq!(
        runtime(&book),
        (Value::Text("plain".into()), ValueSource::Default),
        "the same refresh drops the override"
    );
    let saved: Json = serde_json::from_str(&host.file().unwrap()).unwrap();
    assert!(saved["settings"][RUNTIME].is_null());
    assert_eq!(host.writes(), 0, "nothing was moved, so nothing is written");
}

#[tokio::test]
async fn a_value_stored_between_the_reads_of_a_move_wins_over_the_device_override() {
    let (host, settings, book) = upgraded("tmux").await;
    host.other_writes_after(1, r#"{"agents.defaultRuntime":"plain"}"#);
    settings.refresh(&book, &id()).await.unwrap();
    assert_eq!(
        runtime(&book),
        (Value::Text("plain".into()), ValueSource::Host)
    );
    let saved: Json = serde_json::from_str(&host.file().unwrap()).unwrap();
    assert_eq!(saved["settings"][RUNTIME], "plain");
    assert_eq!(host.writes(), 0);
}

#[tokio::test]
async fn a_clear_between_the_last_read_and_the_write_of_a_move_still_wins() {
    let (host, settings, book) = upgraded("tmux").await;
    // The move reads a host with no value, and another device clears it
    // before the write lands: the host refuses the write, and the read
    // after it finds the clear.
    host.other_writes_after(2, r#"{"agents.defaultRuntime":null}"#);
    settings.refresh(&book, &id()).await.unwrap();
    assert_eq!(
        runtime(&book),
        (Value::Text("plain".into()), ValueSource::Default)
    );
    let saved: Json = serde_json::from_str(&host.file().unwrap()).unwrap();
    assert!(saved["settings"][RUNTIME].is_null());
    assert_eq!(host.writes(), 1, "the one write was refused");
}

#[tokio::test]
async fn a_write_keeps_a_setting_another_device_stored_after_its_read() {
    let host = Arc::new(Host::default());
    let settings = HostSettings::new(Arc::new(Exec(Arc::clone(&host))));
    let book = device().await;
    host.other_writes_after(1, r#"{"agents.future":7}"#);
    settings
        .write(&book, &id(), RUNTIME, Some(Value::Text("tmux".into())))
        .await
        .unwrap();
    let saved: Json = serde_json::from_str(&host.file().unwrap()).unwrap();
    assert_eq!(saved["settings"]["agents.future"], 7);
    assert_eq!(saved["settings"][RUNTIME], "tmux");
    assert_eq!(host.writes(), 2);

    // A host that changes under every attempt refuses the change, and the
    // device keeps what it had.
    let done = host.reads.load(Ordering::SeqCst);
    for after in done + 1..=done + ATTEMPTS {
        host.other_writes_after(after, &format!(r#"{{"agents.future":{after}}}"#));
    }
    let busy = settings
        .write(&book, &id(), RUNTIME, None)
        .await
        .unwrap_err();
    assert!(matches!(busy, HostSettingsError::Unwritable(_)), "{busy}");
    assert_eq!(
        runtime(&book),
        (Value::Text("tmux".into()), ValueSource::Host)
    );
}
