// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use tauminus_domain::settings::{
    ApplyMode, DefaultValue, Definition, Kind, Registry, Scope, SettingsDoc, SettingsError, Value,
    ValueSource,
};

use super::*;
use crate::state::MemoryStateStore;

const DEFS: &[Definition] = &[
    Definition {
        id: "term.bell",
        group: "term",
        kind: Kind::Bool,
        default: DefaultValue::Bool(false),
        apply: ApplyMode::Now,
        host: true,
        device: false,
    },
    Definition {
        id: "term.font",
        group: "term",
        kind: Kind::Int { min: 8, max: 40 },
        default: DefaultValue::Int(13),
        apply: ApplyMode::NewSessions,
        host: true,
        device: false,
    },
    Definition {
        id: "files.depth",
        group: "files",
        kind: Kind::Int { min: 1, max: 8 },
        default: DefaultValue::Int(3),
        apply: ApplyMode::Apply,
        host: false,
        device: false,
    },
    Definition {
        id: "files.cache",
        group: "files",
        kind: Kind::Bool,
        default: DefaultValue::Bool(true),
        apply: ApplyMode::Restart,
        host: false,
        device: true,
    },
];
const READERS: &[&str] = &["term.bell", "term.font", "files.depth", "files.cache"];

struct Rig {
    book: SettingsBook,
    file: Arc<MemorySettingsStore>,
    state: Arc<MemoryStateStore>,
}

async fn rig_with(registry: Registry) -> Rig {
    let file = Arc::new(MemorySettingsStore::new());
    let state = Arc::new(MemoryStateStore::new());
    let book = SettingsBook::open(registry, file.clone(), state.clone())
        .await
        .unwrap();
    Rig { book, file, state }
}

async fn rig() -> Rig {
    rig_with(Registry::new(DEFS, READERS).unwrap()).await
}

fn host(id: &str) -> HostId {
    HostId::parse(id).unwrap()
}

fn host_scope(id: &str) -> Scope {
    Scope::Host(host(id))
}

async fn value(r: &Rig, id: &str, h: Option<&str>) -> (Value, ValueSource) {
    let h = h.map(host);
    r.book.get(id, h.as_ref()).await.unwrap()
}

#[tokio::test]
async fn resolution_runs_host_then_app_then_default() {
    let r = rig().await;
    assert_eq!(
        value(&r, "term.font", Some("a")).await,
        (Value::Int(13), ValueSource::Default)
    );
    r.book
        .write(&Scope::App, "term.font", Value::Int(16))
        .await
        .unwrap();
    assert_eq!(
        value(&r, "term.font", Some("a")).await,
        (Value::Int(16), ValueSource::App)
    );
    r.book
        .write(&host_scope("a"), "term.font", Value::Int(20))
        .await
        .unwrap();
    assert_eq!(
        value(&r, "term.font", Some("a")).await,
        (Value::Int(20), ValueSource::Host)
    );
    assert_eq!(
        value(&r, "term.font", Some("b")).await,
        (Value::Int(16), ValueSource::App)
    );
    assert_eq!(
        value(&r, "term.font", None).await,
        (Value::Int(16), ValueSource::App)
    );
}

#[tokio::test]
async fn clearing_an_override_brings_the_app_value_back() {
    let r = rig().await;
    r.book
        .write(&Scope::App, "term.font", Value::Int(16))
        .await
        .unwrap();
    r.book
        .write(&host_scope("a"), "term.font", Value::Int(20))
        .await
        .unwrap();
    r.book
        .clear_override(&host("a"), "term.font")
        .await
        .unwrap();
    assert_eq!(
        value(&r, "term.font", Some("a")).await,
        (Value::Int(16), ValueSource::App)
    );
    assert!(
        r.file.contents().hosts.is_empty(),
        "an empty record is dropped"
    );
}

#[tokio::test]
async fn a_host_write_never_changes_the_app_value() {
    let r = rig().await;
    r.book
        .write(&Scope::App, "term.bell", Value::Bool(true))
        .await
        .unwrap();
    r.book
        .write(&host_scope("a"), "term.bell", Value::Bool(false))
        .await
        .unwrap();
    assert_eq!(
        value(&r, "term.bell", None).await,
        (Value::Bool(true), ValueSource::App)
    );
    assert_eq!(
        r.file.contents().app.get("term.bell"),
        Some(&Value::Bool(true))
    );
}

#[tokio::test]
async fn a_setting_without_the_host_flag_is_refused_in_host_scope() {
    let r = rig().await;
    for (id, v) in [
        ("files.depth", Value::Int(2)),
        ("files.cache", Value::Bool(true)),
    ] {
        let err = r.book.write(&host_scope("a"), id, v).await.unwrap_err();
        assert!(
            matches!(
                err,
                SettingsBookError::Settings(SettingsError::NotPerHost(_))
            ),
            "{id}"
        );
        let err = r.book.clear_override(&host("a"), id).await.unwrap_err();
        assert!(matches!(
            err,
            SettingsBookError::Settings(SettingsError::NotPerHost(_))
        ));
    }
    assert_eq!(r.file.saves(), 0);
}

#[tokio::test]
async fn reset_of_a_group_in_one_scope_leaves_the_rest() {
    let r = rig().await;
    let w = |scope: Scope, id: &'static str, v: Value| {
        let r = &r;
        async move { r.book.write(&scope, id, v).await.unwrap() }
    };
    w(Scope::App, "term.font", Value::Int(16)).await;
    w(Scope::App, "term.bell", Value::Bool(true)).await;
    w(Scope::App, "files.depth", Value::Int(5)).await;
    w(Scope::App, "files.cache", Value::Bool(false)).await;
    w(host_scope("a"), "term.font", Value::Int(20)).await;
    w(host_scope("b"), "term.font", Value::Int(22)).await;

    // Host scope: only host a's overrides of the group.
    r.book.reset_group(&host_scope("a"), "term").await.unwrap();
    assert_eq!(value(&r, "term.font", Some("a")).await.0, Value::Int(16));
    assert_eq!(value(&r, "term.font", Some("b")).await.0, Value::Int(22));
    assert_eq!(value(&r, "term.bell", None).await.0, Value::Bool(true));

    // App scope: the group's App and device values, not other groups, not hosts.
    r.book.reset_group(&Scope::App, "term").await.unwrap();
    assert_eq!(
        value(&r, "term.font", None).await,
        (Value::Int(13), ValueSource::Default)
    );
    assert_eq!(value(&r, "term.font", Some("b")).await.0, Value::Int(22));
    assert_eq!(value(&r, "files.depth", None).await.0, Value::Int(5));
    assert_eq!(value(&r, "files.cache", None).await.0, Value::Bool(false));

    r.book.reset_group(&Scope::App, "files").await.unwrap();
    assert_eq!(value(&r, "files.depth", None).await.0, Value::Int(3));
    assert_eq!(
        value(&r, "files.cache", None).await,
        (Value::Bool(true), ValueSource::Default)
    );
    assert_eq!(r.state.setting("files.cache".into()).await.unwrap(), None);
    assert_eq!(value(&r, "term.font", Some("b")).await.0, Value::Int(22));
    assert!(matches!(
        r.book.reset_group(&Scope::App, "nope").await,
        Err(SettingsBookError::Settings(SettingsError::UnknownGroup(_)))
    ));
}

#[tokio::test]
async fn device_values_go_to_state_db_and_shared_values_to_the_file() {
    let r = rig().await;
    r.book
        .write(&Scope::App, "files.cache", Value::Bool(false))
        .await
        .unwrap();
    r.book
        .write(&Scope::App, "files.depth", Value::Int(4))
        .await
        .unwrap();
    assert_eq!(
        r.state
            .setting("files.cache".into())
            .await
            .unwrap()
            .as_deref(),
        Some("false")
    );
    assert!(r.file.contents().app.contains_key("files.depth"));
    assert!(!r.file.contents().app.contains_key("files.cache"));
    // A new book over the same stores reads both back.
    let again = SettingsBook::open(
        Registry::new(DEFS, READERS).unwrap(),
        r.file.clone(),
        r.state.clone(),
    )
    .await
    .unwrap();
    assert_eq!(
        again.get("files.cache", None).await.unwrap().0,
        Value::Bool(false)
    );
    assert_eq!(
        again.get("files.depth", None).await.unwrap().0,
        Value::Int(4)
    );
}

#[tokio::test]
async fn values_are_checked_before_anything_is_written() {
    let r = rig().await;
    for (id, v) in [
        ("term.font", Value::Int(99)),
        ("term.font", Value::Bool(true)),
        ("term.bell", Value::Opaque("[1]".into())),
        ("nope", Value::Bool(true)),
    ] {
        assert!(r.book.write(&Scope::App, id, v).await.is_err(), "{id}");
    }
    assert_eq!(r.file.saves(), 0);
}

#[tokio::test]
async fn an_unknown_id_survives_a_rewrite() {
    let file = Arc::new(MemorySettingsStore::new());
    let mut doc = SettingsDoc::default();
    doc.app
        .insert("future.thing".into(), Value::Opaque("{\"a\":[1,2]}".into()));
    doc.hosts
        .entry(host("a"))
        .or_default()
        .insert("future.other".into(), Value::Text("x".into()));
    file.change_elsewhere(doc);
    let state = Arc::new(MemoryStateStore::new());
    let book = SettingsBook::open(Registry::new(DEFS, READERS).unwrap(), file.clone(), state)
        .await
        .unwrap();
    book.write(&Scope::App, "term.font", Value::Int(14))
        .await
        .unwrap();
    book.write(&host_scope("a"), "term.bell", Value::Bool(true))
        .await
        .unwrap();
    book.reset_group(&Scope::App, "term").await.unwrap();
    let kept = file.contents();
    assert_eq!(
        kept.app.get("future.thing"),
        Some(&Value::Opaque("{\"a\":[1,2]}".into()))
    );
    assert_eq!(
        kept.hosts[&host("a")].get("future.other"),
        Some(&Value::Text("x".into()))
    );
}

#[tokio::test]
async fn a_stored_value_of_the_wrong_type_falls_back() {
    let file = Arc::new(MemorySettingsStore::new());
    let mut doc = SettingsDoc::default();
    doc.app
        .insert("term.font".into(), Value::Text("big".into()));
    file.change_elsewhere(doc);
    let book = SettingsBook::open(
        Registry::new(DEFS, READERS).unwrap(),
        file,
        Arc::new(MemoryStateStore::new()),
    )
    .await
    .unwrap();
    assert_eq!(
        book.get("term.font", None).await.unwrap(),
        (Value::Int(13), ValueSource::Default)
    );
}

#[tokio::test]
async fn a_conflicting_write_is_refused_and_the_file_is_reloaded() {
    let r = rig().await;
    r.book
        .write(&Scope::App, "term.font", Value::Int(14))
        .await
        .unwrap();
    let mut other = r.file.contents();
    other.app.insert("term.bell".into(), Value::Bool(true));
    r.file.change_elsewhere(other);
    let err = r
        .book
        .write(&Scope::App, "term.font", Value::Int(15))
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        SettingsBookError::Store(StoreError::Conflict)
    ));
    assert_eq!(
        r.file.contents().app.get("term.font"),
        Some(&Value::Int(14))
    );
    // The book now holds the other window's file, and the retry works.
    assert_eq!(value(&r, "term.bell", None).await.0, Value::Bool(true));
    r.book
        .write(&Scope::App, "term.font", Value::Int(15))
        .await
        .unwrap();
    assert_eq!(
        r.file.contents().app.get("term.bell"),
        Some(&Value::Bool(true))
    );
}

#[tokio::test]
async fn the_builtin_registry_opens() {
    let r = rig_with(Registry::builtin()).await;
    let entries = r.book.entries(None).await;
    assert_eq!(entries.len(), Registry::builtin().definitions().count());
    assert!(entries.iter().all(|e| e.source == ValueSource::Default));
}

fn legacy(key: &str, value: &str) -> LegacyEntry {
    LegacyEntry {
        key: key.into(),
        value: value.into(),
    }
}

fn all_legacy() -> Vec<LegacyEntry> {
    vec![
        legacy("tauminus.theme", "dark"),
        legacy("tauminus.keymap", "{\"tab.new\":\"Ctrl+T\"}"),
        legacy("tauminus.sidebar", "0"),
        legacy("tauminus.updates.auto", "0"),
        legacy("tauminus.updates.last", "1700000000000"),
        legacy("tauminus.vault.idleMinutes", "30"),
    ]
}

#[tokio::test]
async fn migration_keeps_every_value_and_lists_every_key_for_deletion() {
    let r = rig_with(Registry::builtin()).await;
    let entries = all_legacy();
    let report = r.book.import_legacy(&entries).await.unwrap();
    assert!(report.kept.is_empty(), "{:?}", report.kept);
    let mut keys: Vec<_> = entries.iter().map(|e| e.key.clone()).collect();
    keys.sort();
    assert_eq!(report.delete, keys);
    let book = &r.book;
    let get = |id| async move { book.get(id, None).await.unwrap().0 };
    assert_eq!(get("appearance.theme").await, Value::Text("dark".into()));
    assert_eq!(
        get("input.keymap").await,
        Value::Text("{\"tab.new\":\"Ctrl+T\"}".into())
    );
    assert_eq!(get("layout.sidebarOpen").await, Value::Bool(false));
    assert_eq!(get("updates.auto").await, Value::Bool(false));
    assert_eq!(
        get("updates.lastCheck").await,
        Value::Int(1_700_000_000_000)
    );
    assert_eq!(get("vault.idleMinutes").await, Value::Int(30));
}

#[tokio::test]
async fn migration_is_idempotent_after_a_stop_between_commit_and_key_deletion() {
    let r = rig_with(Registry::builtin()).await;
    let entries = all_legacy();
    let first = r.book.import_legacy(&entries).await.unwrap();
    // The webview stopped before it deleted the keys, and the user changed a
    // setting in the meantime. A new run reads the same keys.
    r.book
        .write(&Scope::App, "appearance.theme", Value::Text("light".into()))
        .await
        .unwrap();
    let saves = r.file.saves();
    let second = r.book.import_legacy(&entries).await.unwrap();
    assert_eq!(second, first);
    assert_eq!(r.file.saves(), saves, "nothing is written twice");
    assert_eq!(
        r.book.get("appearance.theme", None).await.unwrap().0,
        Value::Text("light".into()),
        "the user's later value survives"
    );
    // A fresh book over the same stores (a restart) agrees.
    let again = SettingsBook::open(Registry::builtin(), r.file.clone(), r.state.clone())
        .await
        .unwrap();
    assert_eq!(again.import_legacy(&entries).await.unwrap(), first);
}

#[tokio::test]
async fn a_changed_legacy_value_is_kept_and_reported() {
    let r = rig_with(Registry::builtin()).await;
    r.book.import_legacy(&all_legacy()).await.unwrap();
    let mut changed = all_legacy();
    changed[0] = legacy("tauminus.theme", "light");
    let report = r.book.import_legacy(&changed).await.unwrap();
    assert_eq!(report.kept.len(), 1);
    assert_eq!(report.kept[0].key, "tauminus.theme");
    assert!(!report.delete.contains(&"tauminus.theme".to_owned()));
    assert_eq!(report.delete.len(), 5);
    assert_eq!(
        r.book.get("appearance.theme", None).await.unwrap().0,
        Value::Text("dark".into()),
        "never overwritten"
    );
}

#[tokio::test]
async fn migration_does_not_overwrite_a_value_already_stored() {
    let r = rig_with(Registry::builtin()).await;
    r.book
        .write(&Scope::App, "appearance.theme", Value::Text("light".into()))
        .await
        .unwrap();
    r.book
        .write(&Scope::App, "layout.sidebarOpen", Value::Bool(true))
        .await
        .unwrap();
    let report = r.book.import_legacy(&all_legacy()).await.unwrap();
    let kept: Vec<_> = report.kept.iter().map(|k| k.key.as_str()).collect();
    assert_eq!(kept, ["tauminus.theme", "tauminus.sidebar"]);
    assert_eq!(
        r.book.get("appearance.theme", None).await.unwrap().0,
        Value::Text("light".into())
    );
}

#[tokio::test]
async fn an_unreadable_legacy_value_is_kept_and_reported() {
    let r = rig_with(Registry::builtin()).await;
    let report = r
        .book
        .import_legacy(&[
            legacy("tauminus.theme", "purple"),
            legacy("tauminus.other", "x"),
        ])
        .await
        .unwrap();
    assert_eq!(report.delete.len(), 0);
    assert_eq!(report.kept.len(), 2);
    assert_eq!(r.file.saves(), 0);
}

#[tokio::test]
async fn a_failed_save_deletes_nothing() {
    let r = rig_with(Registry::builtin()).await;
    let mut other = r.file.contents();
    other.app.insert("future".into(), Value::Bool(true));
    r.file.change_elsewhere(other);
    let err = r.book.import_legacy(&all_legacy()).await.unwrap_err();
    assert!(matches!(
        err,
        SettingsBookError::Store(StoreError::Conflict)
    ));
    assert_eq!(
        r.state.setting("_import.legacy".into()).await.unwrap(),
        None
    );
    // The retry commits and keeps the other window's value.
    let report = r.book.import_legacy(&all_legacy()).await.unwrap();
    assert_eq!(report.delete.len(), 6);
    assert!(r.file.contents().app.contains_key("future"));
}
