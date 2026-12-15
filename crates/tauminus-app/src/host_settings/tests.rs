// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use tauminus_domain::settings::Registry;

use super::*;
use crate::ports::{BoxFuture, ExecOutput};
use crate::settings::MemorySettingsStore;
use crate::state::MemoryStateStore;

const RUNTIME: &str = "agents.defaultRuntime";

/// One saved host: its settings file, and whether a connection to it is
/// open. It answers only the two scripts of this module, and only over an
/// open connection, as `live_only` asks.
#[derive(Default)]
struct Host {
    file: Mutex<Option<Vec<u8>>>,
    offline: AtomicBool,
    requests: Mutex<Vec<ExecRequest>>,
}

impl Host {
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
                Some(READ) => Ok(finished(
                    self.0.file.lock().unwrap().clone().unwrap_or_default(),
                )),
                Some(WRITE) => {
                    *self.0.file.lock().unwrap() = request.stdin.clone();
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
