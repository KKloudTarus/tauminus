// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use rusqlite::{Connection, ErrorCode};
use tauminus_app::state::contract::Fixture;
use tauminus_app::state::{
    DiffNoteRecord, DiffNoteSideRecord, StateError, StateStore, TabRecord, WorkspaceRecord,
    WorkspaceSet,
};

use super::files::{self, Cause};
use super::schema;
use super::{SqliteStateStore, StateOpened};

mod finished_archive_notices;
mod finished_archive_recovery;
mod finished_archive_support;
mod finished_archives;
mod recovery_matrix;
mod review_1178;
mod review_1271;
mod single_diagnosis;

#[test]
fn stale_notice_generation_preserves_an_in_place_replacement_after_restart() {
    let dir = Dir::new("notice-replaced-generation");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    let first = SqliteStateStore::open_at(&dir.0, NOW).unwrap();
    let journal = dir.0.join("state.db.quarantine");
    let first_record = fs::read(&journal).unwrap();
    drop(first);
    fs::remove_file(&journal).unwrap();
    fs::write(dir.db(), b"another damaged workspace").unwrap();
    let second = SqliteStateStore::open_at(&dir.0, NOW + 100).unwrap();
    let second_record = fs::read(&journal).unwrap();
    drop(second);
    fs::write(&journal, first_record).unwrap();
    let opened = SqliteStateStore::open_at(&dir.0, NOW + 101).unwrap();
    let shown = futures_block(opened.store.pending_notice())
        .unwrap()
        .unwrap();
    fs::write(&journal, &second_record).unwrap();
    assert!(futures_block(opened.store.dismiss_notice(shown.generation)).is_err());
    assert_eq!(fs::read(&journal).unwrap(), second_record);
    drop(opened);
    let reopened = SqliteStateStore::open_at(&dir.0, NOW + 102).unwrap();
    let unseen = futures_block(reopened.store.pending_notice())
        .unwrap()
        .unwrap();
    assert_eq!(fs::read(&journal).unwrap(), second_record);
    futures_block(reopened.store.dismiss_notice(unseen.generation)).unwrap();
    assert!(!journal.exists());
}

#[test]
fn a_dismissal_is_bound_to_record_identity_and_phase() {
    for change_phase in [false, true] {
        let dir = Dir::new("notice-identity-phase");
        fs::create_dir_all(&dir.0).unwrap();
        fs::write(dir.db(), garbage()).unwrap();
        let opened = SqliteStateStore::open_at(&dir.0, NOW).unwrap();
        let shown = futures_block(opened.store.pending_notice())
            .unwrap()
            .unwrap();
        let journal = dir.0.join("state.db.quarantine");
        let bytes = fs::read(&journal).unwrap();
        let replacement = if change_phase {
            let mut value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            value["phase"] = serde_json::json!(2);
            serde_json::to_vec(&value).unwrap()
        } else {
            fs::rename(&journal, dir.0.join("record-kept-for-identity")).unwrap();
            bytes
        };
        fs::write(&journal, &replacement).unwrap();
        assert!(futures_block(opened.store.dismiss_notice(shown.generation)).is_err());
        assert_eq!(fs::read(journal).unwrap(), replacement);
    }
}

#[cfg(unix)]
#[test]
fn an_unlink_failure_after_linking_retains_the_original_recovery_record() {
    let dir = Dir::new("linked-unlink-failure");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    let record = files::begin(&dir.0, NOW, vec![]).unwrap();
    let original = fs::read(dir.0.join("state.db.quarantine")).unwrap();
    files::MOVE_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(|from, to| {
            fs::hard_link(from, to)?;
            Err(std::io::ErrorKind::PermissionDenied.into())
        }));
    });
    let result = files::finish_renames(&dir.0, record);
    files::MOVE_HOOK.with(|hook| *hook.borrow_mut() = None);
    assert!(
        matches!(result, Err(StateError::Unavailable(_))),
        "{result:?}"
    );
    assert_eq!(
        fs::read(dir.0.join("state.db.quarantine")).unwrap(),
        original
    );
    let opened = SqliteStateStore::start_empty(&dir.0, NOW + 1).unwrap();
    assert!(opened.notice.is_some());
    assert_eq!(fs::read(preserved(&dir, "")).unwrap(), garbage());
    assert_eq!(
        opened.notice.unwrap().files,
        [format!("state.db.broken-{STAMP}")]
    );
}

#[test]
fn an_older_foreign_schema_resumes_its_phase_one_quarantine() {
    let dir = Dir::new("older-foreign-phase-one");
    fs::create_dir_all(&dir.0).unwrap();
    let mut conn = Connection::open(dir.db()).unwrap();
    schema::migrate(&mut conn, &schema::MIGRATIONS[..1]).unwrap();
    conn.execute_batch("CREATE TABLE unexpected (value TEXT)")
        .unwrap();
    drop(conn);
    let original = fs::read(dir.db()).unwrap();
    write_record(&dir, 1, &[]);
    assert!(matches!(
        files::diagnose(&dir.0),
        Ok(files::Health::Corrupt(_))
    ));
    let opened = open(&dir);
    assert!(opened.notice.is_some());
    assert_eq!(fs::read(preserved(&dir, "")).unwrap(), original);
}

#[test]
fn a_valid_older_schema_under_phase_one_is_left_for_a_normal_restart() {
    let dir = Dir::new("older-valid-phase-one");
    fs::create_dir_all(&dir.0).unwrap();
    let mut conn = Connection::open(dir.db()).unwrap();
    schema::migrate(&mut conn, &schema::MIGRATIONS[..1]).unwrap();
    drop(conn);
    let original = fs::read(dir.db()).unwrap();
    write_record(&dir, 1, &[]);
    let record = fs::read(dir.0.join("state.db.quarantine")).unwrap();
    assert!(matches!(open_err(&dir), StateError::Unavailable(_)));
    assert!(matches!(
        SqliteStateStore::start_empty(&dir.0, NOW),
        Err(StateError::Unavailable(_))
    ));
    assert_eq!(fs::read(dir.db()).unwrap(), original);
    assert_eq!(fs::read(dir.0.join("state.db.quarantine")).unwrap(), record);
}

#[test]
fn a_phase_one_record_cannot_bypass_a_newer_workspace_refusal_on_ordinary_startup() {
    let dir = Dir::new("phase-one-newer-refused");
    seeded(&dir);
    raw(&dir).pragma_update(None, "user_version", 999).unwrap();
    write_record(&dir, 1, &[]);
    let original = fs::read(dir.db()).unwrap();
    let pending = fs::read(dir.0.join("state.db.quarantine")).unwrap();
    let names = dir.names();
    let error = open_err(&dir);
    assert!(
        matches!(error, StateError::NewerVersion { found: 999, .. }),
        "{error:?}"
    );
    assert_eq!(dir.names(), names);
    assert_eq!(fs::read(dir.db()).unwrap(), original);
    assert_eq!(
        fs::read(dir.0.join("state.db.quarantine")).unwrap(),
        pending
    );
    let opened = SqliteStateStore::start_empty_after(&dir.0, NOW + 1, &error).unwrap();
    assert!(opened.notice.is_some());
    assert_eq!(fs::read(preserved(&dir, "")).unwrap(), original);
}

#[test]
fn an_old_quarantine_choice_cannot_reset_a_newer_phase_one_source() {
    let dir = Dir::new("phase-one-changed-refusal");
    seeded(&dir);
    raw(&dir).pragma_update(None, "user_version", 999).unwrap();
    write_record(&dir, 1, &[]);
    let original = fs::read(dir.db()).unwrap();
    let pending = fs::read(dir.0.join("state.db.quarantine")).unwrap();
    let names = dir.names();
    let old = StateError::Quarantine("the earlier damaged file could not be moved".into());
    let error = SqliteStateStore::start_empty_after(&dir.0, NOW, &old).unwrap_err();
    assert!(
        error.to_string().contains("recovery condition changed"),
        "{error:?}"
    );
    assert_eq!(dir.names(), names);
    assert_eq!(fs::read(dir.db()).unwrap(), original);
    assert_eq!(
        fs::read(dir.0.join("state.db.quarantine")).unwrap(),
        pending
    );
}

#[test]
fn a_newer_version_choice_cannot_clear_a_new_malformed_record_over_a_restored_database() {
    let dir = Dir::new("changed-reset-condition");
    seeded(&dir);
    let healthy = fs::read(dir.db()).unwrap();
    raw(&dir).pragma_update(None, "user_version", 999).unwrap();
    let expected = open_err(&dir);
    assert!(matches!(expected, StateError::NewerVersion { .. }));
    fs::write(dir.db(), &healthy).unwrap();
    fs::write(dir.0.join("state.db.quarantine"), b"new malformed record").unwrap();
    let names = dir.names();
    for now in [NOW, NOW + 1] {
        let error = SqliteStateStore::start_empty_after(&dir.0, now, &expected).unwrap_err();
        assert!(matches!(error, StateError::Unavailable(_)), "{error:?}");
        assert!(error.to_string().contains("restart Tauminus"));
        assert_eq!(dir.names(), names);
        assert_eq!(fs::read(dir.db()).unwrap(), healthy);
        assert_eq!(
            fs::read(dir.0.join("state.db.quarantine")).unwrap(),
            b"new malformed record"
        );
    }
    // A new launch presents the malformed-record refusal. A fresh choice
    // for that condition remains valid, including its restored database.
    let fresh = open_err(&dir);
    let opened = SqliteStateStore::start_empty_after(&dir.0, NOW + 2, &fresh).unwrap();
    assert!(opened.notice.is_some());
}

#[test]
fn a_changed_version_requires_a_new_choice_but_the_same_version_can_start_empty() {
    let dir = Dir::new("changed-version-choice");
    seeded(&dir);
    raw(&dir).pragma_update(None, "user_version", 999).unwrap();
    let expected = open_err(&dir);
    raw(&dir).pragma_update(None, "user_version", 1000).unwrap();
    let before = fs::read(dir.db()).unwrap();
    let names = dir.names();
    let error = SqliteStateStore::start_empty_after(&dir.0, NOW, &expected).unwrap_err();
    assert!(error.to_string().contains("recovery condition changed"));
    assert_eq!(dir.names(), names);
    assert_eq!(fs::read(dir.db()).unwrap(), before);
    let fresh = open_err(&dir);
    assert!(
        SqliteStateStore::start_empty_after(&dir.0, NOW, &fresh)
            .unwrap()
            .notice
            .is_some()
    );
}

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let mut suffix = [0u8; 8];
        rand::TryRng::try_fill_bytes(&mut rand::rngs::SysRng, &mut suffix).unwrap();
        let suffix = suffix.iter().fold(String::new(), |mut out, b| {
            let _ = std::fmt::Write::write_fmt(&mut out, format_args!("{b:02x}"));
            out
        });
        Self(std::env::temp_dir().join(format!("tauminus-state-{name}-{suffix}")))
    }

    fn db(&self) -> PathBuf {
        self.0.join("state.db")
    }

    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(&self.0)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const NOW: u64 = 1_796_083_200; // 2026-12-01T00:00:00Z
const STAMP: &str = "20261201T000000Z";

fn make() -> Fixture {
    let dir = Dir::new("contract");
    let opened = SqliteStateStore::open(&dir.0).unwrap();
    (Arc::new(opened.store), Box::new(dir))
}

#[cfg(target_os = "linux")]
#[test]
fn drop_releases_lock_while_duplicate_handle_remains_open() {
    let dir = Dir::new("duplicate-lock");
    let opened = SqliteStateStore::open(&dir.0).unwrap();
    let duplicate = opened.store.lock.try_clone().unwrap();
    assert!(matches!(
        SqliteStateStore::open(&dir.0),
        Err(StateError::InUse)
    ));
    drop(opened);
    let reopened = SqliteStateStore::open(&dir.0).unwrap();
    assert!(duplicate.metadata().is_ok());
    drop(reopened);
    drop(duplicate);
}

mod contract {
    use super::*;

    tauminus_app::state_store_contract_tests!(make);
}

fn empty(id: &str) -> WorkspaceSet {
    WorkspaceSet {
        workspace: workspace(id),
        tabs: vec![],
        pane_trees: vec![],
        selections: vec![],
    }
}

fn workspace(id: &str) -> WorkspaceRecord {
    WorkspaceRecord {
        id: id.into(),
        name: id.into(),
        position: 0,
        active_tab: None,
    }
}

fn tab(id: &str, workspace_id: &str) -> TabRecord {
    TabRecord {
        id: id.into(),
        workspace_id: workspace_id.into(),
        position: 0,
        host_id: Some("h".into()),
        project_id: None,
        kind: Some("terminal".into()),
        folder: None,
        title: id.into(),
        session_id: None,
    }
}

fn open(dir: &Dir) -> StateOpened {
    SqliteStateStore::open_at(&dir.0, NOW).unwrap()
}

#[test]
fn plaintext_state_schema_has_only_reviewed_fields() {
    use std::collections::BTreeSet;

    let dir = Dir::new("plaintext-schema");
    drop(SqliteStateStore::open(&dir.0).unwrap());
    let db =
        Connection::open_with_flags(dir.db(), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let mut query = db
        .prepare(
            "SELECT s.name, c.name FROM main.sqlite_schema AS s
             CROSS JOIN pragma_table_xinfo(s.name) AS c
             WHERE s.type IN ('table', 'view') AND s.name NOT GLOB 'sqlite_*'",
        )
        .unwrap();
    let fields: BTreeSet<(String, String)> = query
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();

    // Independent of the migrations. The install step token identifies a process on a host.
    let reviewed = [
        ("workspaces", "id name position active_tab"),
        (
            "tabs",
            "id workspace_id position host_id project_id folder title session_id kind",
        ),
        ("pane_trees", "tab_id tree"),
        ("device_layouts", "class layout"),
        ("device_settings", "id value"),
        ("sessions", "id host_id kind status created_ms updated_ms"),
        ("seen_marks", "session_id seq"),
        ("mappings", "session_id project_id"),
        ("inventory_cache", "host_id payload fetched_ms"),
        ("recents", "kind item used_ms"),
        // Ids and the CLI's conversation reference (#1187).
        ("agent_links", "session parent conversation"),
        (
            "diff_notes",
            "project_id id path side start_line end_line quoted body created_ms revision",
        ),
        ("project_selections", "workspace_id project_id tab_id"),
        (
            "install_runs",
            "id host_id runtime account argv argv_digest binding root started_ms
            ended_ms phase outcome why inherits_since_ms seq endpoint programs step_token
            step_sent_ms dispatched_ms recovery",
        ),
    ]
    .into_iter()
    .flat_map(|(table, columns)| {
        columns
            .split_whitespace()
            .map(move |column| (table.to_owned(), column.to_owned()))
    })
    .collect();
    assert_eq!(
        fields, reviewed,
        "review new plaintext state fields for credentials"
    );
}

fn open_err(dir: &Dir) -> StateError {
    SqliteStateStore::open_at(&dir.0, NOW).unwrap_err()
}

/// A healthy file at the current version, closed, with one workspace.
fn seeded(dir: &Dir) {
    let opened = open(dir);
    futures_block(opened.store.save_workspace(empty("w1"))).unwrap();
}

fn futures_block<T>(future: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(future)
}

fn set_version(dir: &Dir, version: i64) {
    let conn = Connection::open(dir.db()).unwrap();
    conn.pragma_update(None, "user_version", version).unwrap();
}

/// Writes a quarantine record as the store does, for restart tests.
fn write_record(dir: &Dir, phase: u8, paths: &[String]) {
    let json = serde_json::json!({ "phase": phase, "time": STAMP, "paths": paths });
    fs::write(dir.0.join("state.db.quarantine"), json.to_string()).unwrap();
}

fn preserved(dir: &Dir, suffix: &str) -> String {
    dir.0
        .join(format!("state.db.broken-{STAMP}{suffix}"))
        .display()
        .to_string()
}

fn garbage() -> Vec<u8> {
    vec![b'x'; 4096]
}

fn file_image(dir: &Dir) -> Vec<(String, Vec<u8>)> {
    dir.names()
        .into_iter()
        .filter(|name| name != "state.db.lock")
        .map(|name| {
            let bytes = fs::read(dir.0.join(&name)).unwrap();
            (name, bytes)
        })
        .collect()
}

#[test]
fn data_survives_a_reopen() {
    let dir = Dir::new("reopen");
    seeded(&dir);
    let opened = open(&dir);
    assert!(opened.notice.is_none());
    let found = futures_block(opened.store.workspaces()).unwrap();
    assert_eq!(found, [workspace("w1")]);
    let conn = Connection::open(dir.db()).unwrap();
    let mode: String = conn
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    assert_eq!(schema::version(&conn).unwrap(), schema::latest());
}

#[test]
fn panel_sizes_survive_a_restart_under_their_own_class() {
    use tauminus_app::layout::DeviceLayouts;
    use tauminus_app::state::DeviceClass;
    use tauminus_domain::inspector::Inspector;
    use tauminus_domain::sidebar::{Sidebar, SidebarForm};

    let layouts = |opened: StateOpened| {
        DeviceLayouts::new(Arc::new(opened.store), Arc::new(crate::JsonLayouts))
    };
    let rail = Sidebar::new(SidebarForm::Rail, 300.0);
    let dir = Dir::new("layout-restart");
    let before = layouts(open(&dir));
    futures_block(async {
        before
            .save_sidebar(DeviceClass::Desktop, &rail)
            .await
            .unwrap();
        before
            .save_inspector(DeviceClass::Desktop, &Inspector::new(400.0))
            .await
            .unwrap();
    });
    drop(before);

    let after = layouts(open(&dir));
    futures_block(async {
        assert_eq!(
            after.sidebar(DeviceClass::Desktop).await.unwrap(),
            Some(rail)
        );
        assert_eq!(
            after.inspector(DeviceClass::Desktop).await.unwrap(),
            Some(Inspector::new(400.0))
        );
        // Desktop sizes never reach a phone.
        assert_eq!(after.sidebar(DeviceClass::Phone).await.unwrap(), None);
        assert_eq!(after.inspector(DeviceClass::Phone).await.unwrap(), None);
    });
}

#[test]
fn a_newer_version_is_refused_in_place_and_start_empty_quarantines_it() {
    let dir = Dir::new("newer");
    seeded(&dir);
    set_version(&dir, 99);
    let before = fs::read(dir.db()).unwrap();

    let error = open_err(&dir);
    assert_eq!(
        error,
        StateError::NewerVersion {
            found: 99,
            supported: schema::latest()
        }
    );
    assert!(error.to_string().contains("99"), "{error}");
    assert_eq!(
        fs::read(dir.db()).unwrap(),
        before,
        "the main file is untouched"
    );
    assert!(
        dir.names()
            .iter()
            .all(|n| !n.contains("broken") && !n.contains("quarantine")),
        "{:?}",
        dir.names()
    );
    // A second start refuses again; the refusal changes nothing.
    assert!(matches!(open_err(&dir), StateError::NewerVersion { .. }));
    assert_eq!(fs::read(dir.db()).unwrap(), before);

    let opened = SqliteStateStore::start_empty(&dir.0, NOW).unwrap();
    let notice = opened.notice.unwrap();
    assert!(notice.files.contains(&format!("state.db.broken-{STAMP}")));
    assert_eq!(futures_block(opened.store.workspaces()).unwrap().len(), 0);
    let preserved = Connection::open(dir.0.join(format!("state.db.broken-{STAMP}"))).unwrap();
    assert_eq!(schema::version(&preserved).unwrap(), 99);
}

#[test]
fn a_corrupt_file_is_renamed_with_its_sidecars_and_the_notice_is_reported_until_it_is_dismissed() {
    let dir = Dir::new("corrupt");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    fs::write(dir.0.join("state.db-wal"), b"wal bytes").unwrap();
    fs::write(dir.0.join("state.db-shm"), b"shm bytes").unwrap();

    let opened = open(&dir);
    let notice = opened.notice.clone().expect("the quarantine is reported");
    assert_eq!(
        notice.files,
        [
            format!("state.db.broken-{STAMP}"),
            format!("state.db.broken-{STAMP}-wal"),
            format!("state.db.broken-{STAMP}-shm"),
        ]
    );
    assert_eq!(notice.folder, dir.0.display().to_string());
    assert_eq!(
        fs::read(dir.0.join(format!("state.db.broken-{STAMP}"))).unwrap(),
        garbage()
    );
    assert_eq!(
        fs::read(dir.0.join(format!("state.db.broken-{STAMP}-wal"))).unwrap(),
        b"wal bytes"
    );
    // SQLite rebuilds the shm file when it looks at a WAL, so only its
    // move is checked, not its bytes.
    assert!(dir.0.join(format!("state.db.broken-{STAMP}-shm")).exists());
    assert!(
        dir.0.join("state.db.quarantine").exists(),
        "the record stays until the notice is dismissed"
    );
    assert_eq!(futures_block(opened.store.workspaces()).unwrap().len(), 0);
    assert_eq!(
        futures_block(opened.store.pending_notice()).unwrap(),
        Some(notice.clone())
    );
    drop(opened);

    // Every start reports the notice until it is dismissed.
    let again = open(&dir);
    assert_eq!(again.notice.as_ref(), Some(&notice));
    assert_eq!(
        futures_block(again.store.pending_notice()).unwrap(),
        Some(notice)
    );
    futures_block(
        again.store.dismiss_notice(
            futures_block(again.store.pending_notice())
                .unwrap()
                .unwrap()
                .generation,
        ),
    )
    .unwrap();
    assert!(!dir.0.join("state.db.quarantine").exists());
    drop(again);
    let last = open(&dir);
    assert!(last.notice.is_none());
    assert_eq!(futures_block(last.store.pending_notice()).unwrap(), None);
}

#[test]
fn a_second_quarantine_in_the_same_second_gets_its_own_name() {
    let dir = Dir::new("twice");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    drop(open(&dir));
    fs::remove_file(dir.db()).unwrap();
    let _ = fs::remove_file(dir.0.join("state.db-wal"));
    let _ = fs::remove_file(dir.0.join("state.db-shm"));
    fs::write(dir.db(), garbage()).unwrap();
    let opened = open(&dir);
    let notice = opened.notice.unwrap();
    // The first notice was never dismissed, so both quarantines are listed.
    assert_eq!(
        notice.files,
        [
            format!("state.db.broken-{STAMP}"),
            "state.db.broken-20261201T000001Z".to_string()
        ]
    );
    assert!(dir.0.join(format!("state.db.broken-{STAMP}")).exists());
}

#[test]
fn a_file_that_fails_the_integrity_check_is_quarantined() {
    let dir = Dir::new("integrity");
    {
        let opened = open(&dir);
        futures_block(async {
            let mut set = empty("w1");
            for i in 0..300 {
                let mut t = tab(&format!("t{i}"), "w1");
                t.title = "x".repeat(500);
                set.tabs.push(t);
            }
            opened.store.save_workspace(set).await.unwrap();
        });
    }
    let mut bytes = fs::read(dir.db()).unwrap();
    assert!(bytes.len() > 4096 * 8, "{}", bytes.len());
    for byte in &mut bytes[4096 * 3..4096 * 6] {
        *byte = 0xff;
    }
    fs::write(dir.db(), bytes).unwrap();
    let _ = fs::remove_file(dir.0.join("state.db-wal"));
    let _ = fs::remove_file(dir.0.join("state.db-shm"));

    let opened = open(&dir);
    assert!(
        opened.notice.is_some(),
        "damaged pages are confirmed corruption"
    );
    assert_eq!(futures_block(opened.store.all_tabs()).unwrap().len(), 0);
    assert!(dir.0.join(format!("state.db.broken-{STAMP}")).exists());
}

#[test]
fn an_interrupted_quarantine_resumes_and_creates_no_fresh_file_before_it_ends() {
    let dir = Dir::new("resume");
    fs::create_dir_all(&dir.0).unwrap();
    // The record, the main file already moved, the WAL still in place.
    write_record(&dir, 1, &[]);
    fs::write(dir.0.join(format!("state.db.broken-{STAMP}")), garbage()).unwrap();
    fs::write(dir.0.join("state.db-wal"), b"wal bytes").unwrap();

    // The WAL's target is taken: the resume cannot finish, so the store
    // stays closed and no state.db appears beside the half-moved files.
    fs::write(dir.0.join(format!("state.db.broken-{STAMP}-wal")), b"other").unwrap();
    assert!(matches!(open_err(&dir), StateError::Quarantine(_)));
    assert!(
        !dir.db().exists(),
        "no fresh database while the record exists"
    );
    assert!(dir.0.join("state.db.quarantine").exists());
    assert_eq!(fs::read(dir.0.join("state.db-wal")).unwrap(), b"wal bytes");

    // With the target free, the resume finishes the remaining rename.
    fs::remove_file(dir.0.join(format!("state.db.broken-{STAMP}-wal"))).unwrap();
    let opened = open(&dir);
    let notice = opened.notice.expect("the resumed quarantine is reported");
    assert_eq!(
        notice.files,
        [
            format!("state.db.broken-{STAMP}"),
            format!("state.db.broken-{STAMP}-wal")
        ]
    );
    assert_eq!(
        fs::read(dir.0.join(format!("state.db.broken-{STAMP}-wal"))).unwrap(),
        b"wal bytes"
    );
    assert!(dir.db().exists());
    assert_eq!(
        futures_block(opened.store.pending_notice())
            .unwrap()
            .unwrap()
            .files,
        notice.files
    );
}

#[test]
fn a_record_with_nothing_left_to_move_still_ends_in_a_fresh_file() {
    let dir = Dir::new("resume-done");
    fs::create_dir_all(&dir.0).unwrap();
    write_record(&dir, 1, &[]);
    fs::write(dir.0.join(format!("state.db.broken-{STAMP}")), garbage()).unwrap();
    let opened = open(&dir);
    assert!(opened.notice.is_some());
    assert!(dir.db().exists());
}

#[test]
fn a_record_that_holds_no_time_keeps_the_store_closed() {
    let dir = Dir::new("bad-record");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.0.join("state.db.quarantine"), "../../etc/passwd").unwrap();
    assert!(matches!(open_err(&dir), StateError::Quarantine(_)));
    assert!(!dir.db().exists());
}

#[test]
fn a_wal_without_its_main_file_is_set_aside_with_a_notice() {
    let dir = Dir::new("orphan-wal");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.0.join("state.db-wal"), b"committed?").unwrap();
    let opened = open(&dir);
    let notice = opened.notice.unwrap();
    assert_eq!(notice.files, [format!("state.db.broken-{STAMP}-wal")]);
}

#[test]
fn a_migration_failure_on_a_healthy_file_is_not_corruption_and_shows_no_sql() {
    // The judgement itself: a failure that is not corruption, on a file that
    // passes integrity_check, is a Migration error and not a quarantine.
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE t (x)").unwrap();
    let blocked = conn
        .execute_batch("CREATE TABLE t (x); -- CREATE TABLE secret_ddl")
        .unwrap_err();
    match super::judge_migration(&conn, &blocked) {
        super::Failure::Error(StateError::Migration(text)) => {
            assert!(!text.contains("secret_ddl"), "{text}");
            assert!(!text.contains("CREATE TABLE"), "{text}");
        }
        super::Failure::Error(other) => panic!("{other:?}"),
        super::Failure::Corrupt(why) => panic!("quarantined a healthy file: {why}"),
    }
}

#[test]
fn a_version_zero_file_that_already_holds_tables_is_foreign_and_quarantined() {
    let dir = Dir::new("foreign-v0");
    fs::create_dir_all(&dir.0).unwrap();
    {
        let conn = Connection::open(dir.db()).unwrap();
        conn.execute_batch(
            "CREATE TABLE workspaces (x TEXT); INSERT INTO workspaces VALUES ('theirs');",
        )
        .unwrap();
    }
    let opened = open(&dir);
    assert!(opened.notice.is_some());
    assert_eq!(futures_block(opened.store.workspaces()).unwrap().len(), 0);
    let kept = Connection::open(dir.0.join(format!("state.db.broken-{STAMP}"))).unwrap();
    let value: String = kept
        .query_row("SELECT x FROM workspaces", [], |r| r.get(0))
        .unwrap();
    assert_eq!(value, "theirs", "nothing of theirs is lost");
}

#[cfg(unix)]
#[test]
fn a_read_only_file_is_a_retryable_error_and_stays_in_place() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = Dir::new("read-only");
    fs::create_dir_all(&dir.0).unwrap();
    // An empty file is a healthy version 0 database that must be migrated,
    // and the migration cannot write to it.
    fs::write(dir.db(), b"").unwrap();
    fs::set_permissions(dir.db(), fs::Permissions::from_mode(0o444)).unwrap();
    if fs::OpenOptions::new().write(true).open(dir.db()).is_ok() {
        return; // running as root: permissions do not apply
    }
    let error = open_err(&dir);
    assert!(
        matches!(error, StateError::Migration(_) | StateError::Unavailable(_)),
        "{error:?}"
    );
    assert!(dir.db().exists());
    assert!(
        dir.names().iter().all(|n| !n.contains("broken")),
        "{:?}",
        dir.names()
    );
    assert_eq!(fs::metadata(dir.db()).unwrap().len(), 0);
    // Once the cause is gone the next start succeeds.
    fs::set_permissions(dir.db(), fs::Permissions::from_mode(0o600)).unwrap();
    assert!(open(&dir).notice.is_none());
}

#[test]
fn only_corruption_codes_lead_to_quarantine() {
    for code in [ErrorCode::NotADatabase, ErrorCode::DatabaseCorrupt] {
        assert_eq!(files::classify(code), Cause::Corrupt, "{code:?}");
    }
    for code in [
        ErrorCode::DatabaseBusy,
        ErrorCode::DatabaseLocked,
        ErrorCode::DiskFull,
        ErrorCode::ReadOnly,
        ErrorCode::CannotOpen,
        ErrorCode::PermissionDenied,
        ErrorCode::SystemIoFailure,
        ErrorCode::OutOfMemory,
    ] {
        assert_eq!(files::classify(code), Cause::Retryable, "{code:?}");
    }
    for code in [
        ErrorCode::ConstraintViolation,
        ErrorCode::Unknown,
        ErrorCode::TooBig,
    ] {
        assert_eq!(files::classify(code), Cause::Other, "{code:?}");
    }
}

#[test]
fn a_migration_is_one_transaction_and_only_moves_forward() {
    let mut conn = Connection::open_in_memory().unwrap();
    let tables = |conn: &Connection| -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'",
            [],
            |r| r.get(0),
        )
        .unwrap()
    };
    schema::migrate(&mut conn, &["CREATE TABLE a (x)"]).unwrap();
    assert_eq!((schema::version(&conn).unwrap(), tables(&conn)), (1, 1));

    // The second step succeeds and the third fails: neither is kept.
    let failing = [
        "CREATE TABLE a (x)",
        "CREATE TABLE b (x)",
        "CREATE TABLE b (x)",
    ];
    assert!(schema::migrate(&mut conn, &failing).is_err());
    assert_eq!((schema::version(&conn).unwrap(), tables(&conn)), (1, 1));

    // Steps that already ran are not run again.
    schema::migrate(&mut conn, &["CREATE TABLE a (x)", "CREATE TABLE b (x)"]).unwrap();
    assert_eq!((schema::version(&conn).unwrap(), tables(&conn)), (2, 2));

    // A version above the steps runs nothing and lowers nothing.
    schema::migrate(&mut conn, &["CREATE TABLE a (x)"]).unwrap();
    assert_eq!(schema::version(&conn).unwrap(), 2);
}

#[test]
fn the_stamp_is_utc_time() {
    assert_eq!(files::format_stamp(0), "19700101T000000Z");
    assert_eq!(files::format_stamp(NOW), STAMP);
    assert_eq!(
        files::format_stamp(951_782_400 + 86_399),
        "20000229T235959Z"
    );
    assert_eq!(files::format_stamp(4_102_444_800), "21000101T000000Z");
}

/// The bound is 50 ms in a release build. A debug build runs SQLite's
/// bundled C at -O0 and Rust unoptimised, so it gets 2 s: the check there
/// guards against an accidental O(n^2), not against the budget.
#[test]
fn ten_thousand_tab_rows_load_within_the_budget() {
    let dir = Dir::new("ten-thousand");
    drop(open(&dir));
    {
        let mut conn = Connection::open(dir.db()).unwrap();
        let tx = conn.transaction().unwrap();
        tx.execute(
            "INSERT INTO workspaces (id, name, position) VALUES ('w1', 'w1', 0)",
            [],
        )
        .unwrap();
        {
            let mut insert = tx
                .prepare(
                    "INSERT INTO tabs (id, workspace_id, position, host_id, project_id, folder, title, session_id)
                     VALUES (?1, 'w1', ?2, 'host-1', 'project-1', '/srv/app/some/folder', ?3, NULL)",
                )
                .unwrap();
            for i in 0..10_000_i64 {
                insert
                    .execute(rusqlite::params![
                        format!("tab-{i:05}"),
                        i,
                        format!("Tab {i}")
                    ])
                    .unwrap();
            }
        }
        tx.commit().unwrap();
    }
    // The decoder the port uses, with a limit above the 2 000-tab bound: the
    // public calls refuse a file this large (checked below).
    let conn = super::connect(&dir.db()).ok().unwrap();
    let started = Instant::now();
    let tabs = super::load_tabs(&conn, None, 20_000).unwrap();
    let took = started.elapsed();
    drop(conn);
    assert_eq!(tabs.len(), 10_000);
    assert_eq!(tabs[0].id, "tab-00000");
    assert_eq!(tabs[9_999].id, "tab-09999");
    let budget = if cfg!(debug_assertions) {
        std::time::Duration::from_secs(2)
    } else {
        std::time::Duration::from_millis(50)
    };
    assert!(took < budget, "{took:?} against {budget:?}");
    let opened = open(&dir);
    assert!(matches!(
        futures_block(opened.store.all_tabs()),
        Err(StateError::Limit { max: 2_000, .. })
    ));
}

#[test]
fn the_layout_class_check_rejects_an_unknown_class_in_the_file() {
    let dir = Dir::new("class");
    drop(open(&dir));
    let conn = Connection::open(dir.db()).unwrap();
    let refused = conn.execute("INSERT INTO device_layouts VALUES ('tablet', '{}')", []);
    assert!(refused.is_err());
}

#[test]
fn a_restart_after_the_final_rename_keeps_recorded_sidecars() {
    let dir = Dir::new("after-rename");
    fs::create_dir_all(&dir.0).unwrap();
    // Phase 1 has durably recorded its moves, but not published phase 2.
    write_record(&dir, 1, &[preserved(&dir, ""), preserved(&dir, "-wal")]);
    fs::write(dir.0.join(format!("state.db.broken-{STAMP}")), garbage()).unwrap();
    fs::write(dir.0.join(format!("state.db.broken-{STAMP}-wal")), b"wal").unwrap();
    assert!(!dir.db().exists());

    let opened = open(&dir);
    let notice = opened.notice.clone().expect("the notice is pending");
    assert_eq!(
        notice.files,
        [
            format!("state.db.broken-{STAMP}"),
            format!("state.db.broken-{STAMP}-wal")
        ]
    );
    assert_eq!(futures_block(opened.store.workspaces()).unwrap().len(), 0);
    assert_eq!(
        fs::read(dir.0.join(format!("state.db.broken-{STAMP}"))).unwrap(),
        garbage()
    );
    // Read the record as JSON: a Windows path has backslashes, which the
    // record stores escaped.
    let record = fs::read_to_string(dir.0.join("state.db.quarantine")).unwrap();
    let value: serde_json::Value = serde_json::from_str(&record).unwrap();
    assert_eq!(value["phase"], 3, "{record}");
    let paths = value["paths"].as_array().expect("the record lists paths");
    assert!(paths.contains(&preserved(&dir, "-wal").into()), "{record}");
}

#[test]
fn a_restart_after_the_fresh_database_is_created_keeps_it_and_shows_the_notice() {
    let dir = Dir::new("after-create");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    {
        let opened = open(&dir);
        futures_block(opened.store.save_workspace(empty("fresh"))).unwrap();
    }
    // The process died after the fresh database was placed and before the
    // record moved to phase 3.
    write_record(&dir, 2, &[preserved(&dir, "")]);
    let opened = open(&dir);
    assert_eq!(
        opened.notice.expect("the notice is pending").files,
        [format!("state.db.broken-{STAMP}")]
    );
    assert_eq!(
        futures_block(opened.store.workspaces()).unwrap(),
        [workspace("fresh")],
        "the committed fresh database is kept"
    );
    assert!(
        fs::read_to_string(dir.0.join("state.db.quarantine"))
            .unwrap()
            .contains("\"phase\":3")
    );
}

#[test]
fn a_restart_in_phase_two_never_reuses_a_half_built_database() {
    let dir = Dir::new("half-built");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.0.join(format!("state.db.broken-{STAMP}")), garbage()).unwrap();
    write_record(&dir, 2, &[preserved(&dir, "")]);
    // Leftovers of a crashed creation, under the temporary name only.
    fs::write(dir.0.join("state.db.creating"), garbage()).unwrap();
    fs::write(dir.0.join("state.db.creating-wal"), b"half").unwrap();

    let opened = open(&dir);
    assert!(opened.notice.is_some());
    assert_eq!(futures_block(opened.store.workspaces()).unwrap().len(), 0);
    assert!(!dir.0.join("state.db.creating").exists());
    assert!(!dir.0.join("state.db.creating-wal").exists());
}

#[test]
fn a_restart_before_the_notice_is_dismissed_returns_it_with_the_files_untouched() {
    let dir = Dir::new("before-dismiss");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    fs::write(dir.0.join("state.db-wal"), b"wal bytes").unwrap();
    let first = open(&dir).notice.unwrap();
    {
        let opened = open(&dir);
        futures_block(opened.store.save_workspace(empty("after"))).unwrap();
    }
    for _ in 0..2 {
        let opened = open(&dir);
        assert_eq!(opened.notice.as_ref(), Some(&first));
        assert_eq!(
            futures_block(opened.store.workspaces()).unwrap(),
            [workspace("after")]
        );
        assert_eq!(
            fs::read(dir.0.join(format!("state.db.broken-{STAMP}"))).unwrap(),
            garbage()
        );
        assert_eq!(
            fs::read(dir.0.join(format!("state.db.broken-{STAMP}-wal"))).unwrap(),
            b"wal bytes"
        );
    }
    let opened = open(&dir);
    futures_block(
        opened.store.dismiss_notice(
            futures_block(opened.store.pending_notice())
                .unwrap()
                .unwrap()
                .generation,
        ),
    )
    .unwrap();
    drop(opened);
    assert!(open(&dir).notice.is_none());
    assert!(
        dir.names().iter().any(|n| n.contains("broken")),
        "dismissing deletes nothing"
    );
}

/// Bytes and modification time of `state.db` and its sidecars, and the
/// folder's file set.
type Snapshot = (Vec<String>, Vec<(String, Vec<u8>, std::time::SystemTime)>);

fn snapshot(dir: &Dir) -> Snapshot {
    let files = ["state.db", "state.db-wal", "state.db-shm"]
        .iter()
        .filter_map(|name| {
            let path = dir.0.join(name);
            let bytes = fs::read(&path).ok()?;
            let modified = fs::metadata(&path).ok()?.modified().ok()?;
            Some(((*name).to_string(), bytes, modified))
        })
        .collect();
    // The lock file is the store's own and is created by every open.
    let names = dir
        .names()
        .into_iter()
        .filter(|n| n != "state.db.lock")
        .collect();
    (names, files)
}

/// A crash image: a database whose version 99 lives only in an uncheckpointed
/// WAL. `copy` names the files to carry into `dir`.
fn crash_image(dir: &Dir, copy: &[&str]) {
    let source = Dir::new("crash-source");
    fs::create_dir_all(&source.0).unwrap();
    let conn = Connection::open(source.db()).unwrap();
    conn.pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get::<_, String>(0))
        .unwrap();
    conn.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    conn.execute_batch("CREATE TABLE t (x); INSERT INTO t VALUES (1);")
        .unwrap();
    conn.pragma_update(None, "user_version", 99).unwrap();
    fs::create_dir_all(&dir.0).unwrap();
    for name in copy {
        fs::copy(source.0.join(name), dir.0.join(name)).unwrap();
    }
    drop(conn);
}

fn refuse_and_compare(dir: &Dir) {
    let before = snapshot(dir);
    for _ in 0..2 {
        assert_eq!(
            open_err(dir),
            StateError::NewerVersion {
                found: 99,
                supported: schema::latest()
            }
        );
    }
    assert_eq!(
        snapshot(dir),
        before,
        "a refused file keeps its bytes, times and file set"
    );
}

#[test]
fn a_refused_newer_version_leaves_a_crash_image_untouched() {
    let dir = Dir::new("refuse-wal-shm");
    crash_image(&dir, &["state.db", "state.db-wal", "state.db-shm"]);
    assert!(dir.0.join("state.db-wal").exists());
    refuse_and_compare(&dir);
}

#[test]
fn a_refused_newer_version_in_a_wal_without_a_shm_creates_no_shm() {
    let dir = Dir::new("refuse-wal-only");
    crash_image(&dir, &["state.db", "state.db-wal"]);
    assert!(!dir.0.join("state.db-shm").exists());
    refuse_and_compare(&dir);
    assert!(!dir.0.join("state.db-shm").exists());
}

#[test]
fn a_refused_newer_version_in_a_checkpointed_file_creates_no_sidecar() {
    let dir = Dir::new("refuse-main-only");
    seeded(&dir);
    set_version(&dir, 99);
    assert_eq!(snapshot(&dir).0, ["state.db"]);
    refuse_and_compare(&dir);
    assert_eq!(snapshot(&dir).0, ["state.db"], "no sidecar appears");
}

#[test]
fn the_diagnosis_copy_is_private_and_removed() {
    let scratch = files::Scratch::new().unwrap();
    let path = scratch.0.clone();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }
    fs::write(path.join("state.db"), b"x").unwrap();
    drop(scratch);
    assert!(!path.exists());
}

fn aside(dir: &Dir, stamp: &str) -> PathBuf {
    dir.0.join(format!("state.db.quarantine.broken-{stamp}"))
}

#[test]
fn an_unusable_record_names_its_path_and_start_empty_moves_it_aside() {
    for (name, content) in [
        ("garbage", "{{ not json".to_string()),
        ("empty", String::new()),
        (
            "phase",
            r#"{"phase":9,"time":"20261201T000000Z","paths":[]}"#.into(),
        ),
        ("time", r#"{"phase":1,"time":"../../x","paths":[]}"#.into()),
    ] {
        let dir = Dir::new(&format!("bad-record-{name}"));
        seeded(&dir);
        fs::write(dir.0.join("state.db.quarantine"), &content).unwrap();
        let error = open_err(&dir);
        let StateError::Quarantine(text) = &error else {
            panic!("{name}: {error:?}")
        };
        assert!(
            text.contains("state.db.quarantine") && !text.contains(&dir.0.display().to_string()),
            "the file name, not the path: {name}: {text}"
        );

        let opened = SqliteStateStore::start_empty(&dir.0, NOW).unwrap();
        let notice = opened.notice.clone().expect("the notice is pending");
        assert!(
            notice
                .files
                .contains(&format!("state.db.quarantine.broken-{STAMP}")),
            "{name}: {notice:?}"
        );
        assert!(
            notice.files.contains(&format!("state.db.broken-{STAMP}")),
            "the old database is preserved too: {notice:?}"
        );
        assert_eq!(fs::read_to_string(aside(&dir, STAMP)).unwrap(), content);
        assert_eq!(futures_block(opened.store.workspaces()).unwrap().len(), 0);
        drop(opened);
        assert!(
            open(&dir).notice.is_some(),
            "the notice stays until dismissed"
        );
    }
}

#[test]
fn a_garbage_record_with_no_database_still_ends_in_a_notice() {
    let dir = Dir::new("bad-record-no-db");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.0.join("state.db.quarantine"), "garbage").unwrap();
    let opened = SqliteStateStore::start_empty(&dir.0, NOW).unwrap();
    assert_eq!(
        opened.notice.unwrap().files,
        [format!("state.db.quarantine.broken-{STAMP}")]
    );
}

#[test]
fn a_record_with_invalid_utf8_is_still_recoverable() {
    let dir = Dir::new("bad-record-utf8");
    seeded(&dir);
    let bytes = [0xff, 0xfe, 0xfd];
    fs::write(dir.0.join("state.db.quarantine"), bytes).unwrap();
    assert!(matches!(open_err(&dir), StateError::Quarantine(_)));
    let opened = SqliteStateStore::start_empty(&dir.0, NOW).unwrap();
    assert!(opened.notice.is_some());
    assert_eq!(fs::read(aside(&dir, STAMP)).unwrap(), bytes);
}

#[test]
fn a_phase_one_conflict_names_both_files_and_start_empty_clears_it() {
    let dir = Dir::new("both-exist");
    fs::create_dir_all(&dir.0).unwrap();
    write_record(&dir, 1, &[]);
    fs::write(dir.db(), garbage()).unwrap();
    fs::write(dir.0.join(format!("state.db.broken-{STAMP}")), b"older").unwrap();
    let error = open_err(&dir);
    let StateError::Quarantine(text) = &error else {
        panic!("{error:?}")
    };
    assert!(text.contains("state.db and state.db.broken-"), "{text}");
    assert!(!text.contains(&dir.0.display().to_string()), "{text}");
    assert!(!dir.0.join("state.db.creating").exists());

    let opened = SqliteStateStore::start_empty(&dir.0, NOW).unwrap();
    let notice = opened.notice.unwrap();
    assert!(
        notice
            .files
            .contains(&"state.db.broken-20261201T000001Z".to_string())
    );
    assert!(
        notice
            .files
            .contains(&format!("state.db.quarantine.broken-{STAMP}"))
    );
    assert_eq!(
        fs::read(dir.0.join(format!("state.db.broken-{STAMP}"))).unwrap(),
        b"older"
    );
    assert_eq!(
        fs::read(dir.0.join("state.db.broken-20261201T000001Z")).unwrap(),
        garbage()
    );
}

#[test]
fn a_restored_workspace_stops_phase_one_before_any_more_moves() {
    for reset in [false, true] {
        let dir = Dir::new("restored-during-phase-one");
        fs::create_dir_all(&dir.0).unwrap();
        write_record(&dir, 1, &[]);
        fs::write(dir.db(), garbage()).unwrap();
        let target = dir.0.join(format!("state.db.broken-{STAMP}"));
        fs::write(&target, b"conflicting older archive").unwrap();
        assert!(matches!(open_err(&dir), StateError::Quarantine(_)));

        let restored = Dir::new("restored-phase-one-source");
        seeded(&restored);
        let opened = open(&restored);
        futures_block(opened.store.put_setting("theme".into(), "dark".into())).unwrap();
        drop(opened);
        fs::copy(restored.db(), dir.db()).unwrap();
        fs::remove_file(&target).unwrap();
        let names = dir.names();
        let bytes = fs::read(dir.db()).unwrap();
        let record = fs::read(dir.0.join("state.db.quarantine")).unwrap();
        let error = if reset {
            SqliteStateStore::start_empty(&dir.0, NOW).unwrap_err()
        } else {
            open_err(&dir)
        };
        assert!(
            matches!(error, StateError::Unavailable(_)),
            "reset={reset}: {error:?}"
        );
        assert_eq!(dir.names(), names);
        assert_eq!(fs::read(dir.db()).unwrap(), bytes);
        assert_eq!(fs::read(dir.0.join("state.db.quarantine")).unwrap(), record);

        // The person restoring the database can retire the stale recovery
        // record without having to recover another newly archived copy.
        fs::remove_file(dir.0.join("state.db.quarantine")).unwrap();
        let reopened = open(&dir);
        assert_eq!(
            futures_block(reopened.store.workspaces()).unwrap(),
            [workspace("w1")]
        );
        assert_eq!(
            futures_block(reopened.store.setting("theme".into())).unwrap(),
            Some("dark".into())
        );
    }
}

#[test]
fn an_interrupted_explicit_reset_rechecks_a_healthy_phase_one_source() {
    let dir = Dir::new("healthy-reset-marker-interrupted");
    seeded(&dir);
    fs::write(dir.0.join("state.db.quarantine"), b"malformed record").unwrap();
    let bytes = fs::read(dir.db()).unwrap();
    fail_flush_number(2); // after archiving the malformed record, before any database move
    let failure = SqliteStateStore::start_empty(&dir.0, NOW).unwrap_err();
    clear_flush_hook();
    assert!(matches!(failure, StateError::Unavailable(_)));
    let names = dir.names();
    assert!(matches!(open_err(&dir), StateError::Unavailable(_)));
    assert!(matches!(
        SqliteStateStore::start_empty(&dir.0, NOW),
        Err(StateError::Unavailable(_))
    ));
    assert_eq!(dir.names(), names);
    assert_eq!(fs::read(dir.db()).unwrap(), bytes);
    assert!(!dir.0.join(format!("state.db.broken-{STAMP}")).exists());
}

#[cfg(windows)]
#[test]
fn a_locked_wal_keeps_one_phase_one_record_and_a_readable_archive_pair() {
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt;

    let dir = Dir::new("locked-wal-reset-retry");
    seeded(&dir);
    let connection = Connection::open(dir.db()).unwrap();
    connection
        .execute_batch(
            "PRAGMA journal_mode=WAL;
         PRAGMA wal_autocheckpoint=0;
         CREATE TABLE quarantine_payload (value TEXT NOT NULL);
         PRAGMA user_version=999;
         PRAGMA wal_checkpoint(TRUNCATE);",
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO quarantine_payload VALUES ('committed in WAL')",
            [],
        )
        .unwrap();
    let snapshots: Vec<_> = ["", "-wal", "-shm"]
        .into_iter()
        .map(|suffix| {
            (
                suffix,
                fs::read(dir.0.join(format!("state.db{suffix}"))).unwrap(),
            )
        })
        .collect();
    drop(connection);
    // Restore the crash image: closing SQLite normally checkpoints its WAL.
    for (suffix, bytes) in &snapshots {
        fs::write(dir.0.join(format!("state.db{suffix}")), bytes).unwrap();
    }
    let rows = |path| {
        Connection::open(path)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM quarantine_payload", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap()
    };
    let plain = Dir::new("locked-wal-main-only");
    fs::create_dir_all(&plain.0).unwrap();
    fs::write(plain.db(), &snapshots[0].1).unwrap();
    assert_eq!(rows(plain.db()), 0, "the committed row is only in the WAL");

    let held = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(dir.0.join("state.db-wal"))
        .unwrap();
    let first = SqliteStateStore::start_empty(&dir.0, NOW).unwrap_err();
    let record = fs::read(dir.0.join("state.db.quarantine")).unwrap();
    let second = SqliteStateStore::start_empty(&dir.0, NOW + 1).unwrap_err();
    let retried_record = fs::read(dir.0.join("state.db.quarantine")).unwrap();
    let record_archived = aside(&dir, STAMP).exists();
    drop(held);

    let reopened = SqliteStateStore::open_at(&dir.0, NOW + 2).unwrap();
    let files = reopened.notice.unwrap().files;
    assert_eq!(
        rows(dir.0.join(format!("state.db.broken-{STAMP}"))),
        1,
        "the archive pair reads its committed row without manual repair"
    );
    assert!(matches!(first, StateError::Unavailable(_)), "{first:?}");
    assert!(matches!(second, StateError::Unavailable(_)), "{second:?}");
    assert_eq!(retried_record, record);
    assert!(!record_archived, "the original record is not archived");
    assert!(
        files.contains(&format!("state.db.broken-{STAMP}")),
        "{files:?}"
    );
    assert!(
        files.contains(&format!("state.db.broken-{STAMP}-wal")),
        "{files:?}"
    );
}

#[test]
fn a_phase_two_record_over_a_corrupt_database_names_it_and_start_empty_clears_it() {
    let dir = Dir::new("phase-two-corrupt");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.0.join(format!("state.db.broken-{STAMP}")), b"older").unwrap();
    write_record(&dir, 2, &[preserved(&dir, "")]);
    fs::write(dir.db(), garbage()).unwrap();
    let error = open_err(&dir);
    let StateError::Quarantine(text) = &error else {
        panic!("{error:?}")
    };
    assert!(text.contains("state.db"), "{text}");
    assert!(!text.contains(&dir.0.display().to_string()), "{text}");

    let opened = SqliteStateStore::start_empty(&dir.0, NOW).unwrap();
    assert!(opened.notice.unwrap().files.len() >= 3);
    assert_eq!(futures_block(opened.store.workspaces()).unwrap().len(), 0);
}

#[test]
fn a_changed_corrupt_source_under_an_unfinished_record_requires_a_fresh_choice() {
    for phase in [1, 2] {
        let dir = Dir::new("changed-corrupt-pending");
        seeded(&dir);
        raw(&dir).pragma_update(None, "user_version", 999).unwrap();
        write_record(&dir, phase, &[]);
        let expected = open_err(&dir);
        assert!(matches!(expected, StateError::NewerVersion { .. }));
        fs::write(dir.db(), garbage()).unwrap();
        if phase == 1 {
            fs::write(preserved(&dir, ""), b"unrelated archive").unwrap();
        }
        let current = open_err(&dir);
        assert!(matches!(current, StateError::Quarantine(_)), "{current:?}");
        let journal = fs::read(dir.0.join("state.db.quarantine")).unwrap();
        let names = dir.names();
        for now in [NOW + 10, NOW + 11] {
            let error = SqliteStateStore::start_empty_after(&dir.0, now, &expected).unwrap_err();
            assert!(
                error.to_string().contains("recovery condition changed"),
                "{error:?}"
            );
            assert_eq!(dir.names(), names);
            assert_eq!(fs::read(dir.db()).unwrap(), garbage());
            assert_eq!(
                fs::read(dir.0.join("state.db.quarantine")).unwrap(),
                journal
            );
        }
        let opened = SqliteStateStore::start_empty_after(&dir.0, NOW + 12, &current).unwrap();
        assert!(opened.notice.is_some());
    }
}

#[test]
fn a_wal_destination_collision_preserves_one_readable_archive_set() {
    for already_moved in [false, true] {
        let dir = Dir::new("wal-destination-conflict");
        seeded(&dir);
        let conn = Connection::open(dir.db()).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA wal_autocheckpoint=0;
             CREATE TABLE quarantine_payload (value TEXT);
             PRAGMA user_version=999;
             PRAGMA wal_checkpoint(TRUNCATE);
             INSERT INTO quarantine_payload VALUES ('committed only in WAL');",
        )
        .unwrap();
        let snapshots: Vec<_> = ["", "-wal", "-shm"]
            .into_iter()
            .map(|suffix| {
                (
                    suffix,
                    fs::read(dir.0.join(format!("state.db{suffix}"))).unwrap(),
                )
            })
            .collect();
        drop(conn);
        for (suffix, bytes) in &snapshots {
            fs::write(dir.0.join(format!("state.db{suffix}")), bytes).unwrap();
        }
        write_record(&dir, 1, &[]);
        if already_moved {
            fs::rename(dir.db(), preserved(&dir, "")).unwrap();
        }
        let foreign = preserved(&dir, "-wal");
        fs::write(&foreign, b"unrelated WAL archive").unwrap();
        let expected = open_err(&dir);
        if !already_moved {
            assert!(dir.db().exists(), "preflight must leave the DB in place");
        }
        let opened = SqliteStateStore::start_empty_after(&dir.0, NOW + 10, &expected).unwrap();
        assert!(opened.notice.is_some());
        let archived = dir.0.join("state.db.broken-20261201T000010Z");
        let count: i64 = Connection::open(archived)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM quarantine_payload", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 1, "the matching archive names recover the WAL row");
        assert_eq!(fs::read(foreign).unwrap(), b"unrelated WAL archive");
    }
}

#[test]
fn an_unrelated_wal_without_an_active_source_is_never_paired_with_the_archive() {
    let dir = Dir::new("standalone-db-foreign-wal");
    fs::create_dir_all(&dir.0).unwrap();
    let conn = Connection::open(dir.db()).unwrap();
    conn.execute_batch(
        "CREATE TABLE quarantine_theme (theme TEXT);
         INSERT INTO quarantine_theme VALUES ('dark');
         PRAGMA user_version=999;",
    )
    .unwrap();
    drop(conn);
    let foreign = Dir::new("foreign-wal-source");
    fs::create_dir_all(&foreign.0).unwrap();
    fs::copy(dir.db(), foreign.db()).unwrap();
    let conn = Connection::open(foreign.db()).unwrap();
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA wal_autocheckpoint=0;
         UPDATE quarantine_theme SET theme='foreign';",
    )
    .unwrap();
    let wal = fs::read(foreign.0.join("state.db-wal")).unwrap();
    drop(conn);
    write_record(&dir, 1, &[]);
    let unrelated = preserved(&dir, "-wal");
    fs::write(&unrelated, &wal).unwrap();
    assert!(!dir.0.join("state.db-wal").exists());
    let expected = open_err(&dir);
    let opened = SqliteStateStore::start_empty_after(&dir.0, NOW + 10, &expected).unwrap();
    let names = opened.notice.unwrap().files;
    let archived = names
        .iter()
        .find(|name| {
            name.starts_with("state.db.broken-")
                && !name.ends_with("-wal")
                && !name.ends_with("-shm")
        })
        .unwrap();
    let theme: String = Connection::open(dir.0.join(archived))
        .unwrap()
        .query_row("SELECT theme FROM quarantine_theme", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        theme, "dark",
        "an unrelated WAL must never supply archived data"
    );
    assert_eq!(archived, "state.db.broken-20261201T000010Z");
    assert!(!names.contains(&format!("state.db.broken-{STAMP}-wal")));
    assert_eq!(
        fs::read(unrelated).unwrap(),
        wal,
        "opening the archive leaves the foreign WAL intact"
    );
}

fn partial_archive_with_distinct_wals(dir: &Dir) -> (Vec<u8>, Vec<u8>) {
    fs::create_dir_all(&dir.0).unwrap();
    let source = Connection::open(dir.db()).unwrap();
    source
        .execute_batch(
            "PRAGMA journal_mode=WAL;
         PRAGMA wal_autocheckpoint=0;
         CREATE TABLE quarantine_number (value INTEGER);
         CREATE TABLE quarantine_theme (value TEXT);
         INSERT INTO quarantine_number VALUES (1);
         INSERT INTO quarantine_theme VALUES ('dark');
         PRAGMA user_version=999;
         PRAGMA wal_checkpoint(TRUNCATE);",
        )
        .unwrap();
    let original = fs::read(dir.db()).unwrap();
    source
        .execute("UPDATE quarantine_number SET value=2", [])
        .unwrap();
    let active_wal = fs::read(dir.0.join("state.db-wal")).unwrap();
    let active_shm = fs::read(dir.0.join("state.db-shm")).unwrap();
    let foreign_dir = Dir::new("two-table-foreign-wal");
    fs::create_dir_all(&foreign_dir.0).unwrap();
    fs::write(foreign_dir.db(), &original).unwrap();
    let foreign = Connection::open(foreign_dir.db()).unwrap();
    foreign
        .execute_batch(
            "PRAGMA wal_autocheckpoint=0;
         UPDATE quarantine_theme SET value='foreign';",
        )
        .unwrap();
    let foreign_wal = fs::read(foreign_dir.0.join("state.db-wal")).unwrap();
    drop(foreign);
    drop(source);
    fs::write(dir.db(), &original).unwrap();
    fs::write(dir.0.join("state.db-wal"), active_wal).unwrap();
    fs::write(dir.0.join("state.db-shm"), active_shm).unwrap();
    fs::rename(dir.db(), preserved(dir, "")).unwrap();
    fs::write(preserved(dir, "-wal"), &foreign_wal).unwrap();
    (original, foreign_wal)
}

#[test]
fn a_legacy_interrupted_pair_is_never_presented_without_its_committed_wal() {
    let dir = Dir::new("legacy-pair-unlisted-wal");
    partial_archive_with_distinct_wals(&dir);
    fs::remove_file(preserved(&dir, "-wal")).unwrap();
    fs::rename(dir.0.join("state.db-wal"), preserved(&dir, "-wal")).unwrap();
    write_record(&dir, 1, &[]);
    let original_db = fs::read(preserved(&dir, "")).unwrap();
    let original_wal = fs::read(preserved(&dir, "-wal")).unwrap();
    let journal = fs::read(dir.0.join("state.db.quarantine")).unwrap();
    let refusal = open_err(&dir);
    match SqliteStateStore::start_empty_after(&dir.0, NOW + 10, &refusal) {
        Ok(opened) => {
            let names = opened.notice.unwrap().files;
            let database = names
                .iter()
                .find(|name| {
                    name.starts_with("state.db.broken-")
                        && !name.ends_with("-wal")
                        && !name.ends_with("-shm")
                })
                .unwrap();
            let check = Dir::new("legacy-pair-independent-check");
            fs::create_dir_all(&check.0).unwrap();
            fs::copy(dir.0.join(database), check.db()).unwrap();
            let wal = format!("{database}-wal");
            if names.contains(&wal) {
                fs::copy(dir.0.join(wal), check.0.join("state.db-wal")).unwrap();
            }
            let conn = Connection::open(check.db()).unwrap();
            let value: i64 = conn
                .query_row("SELECT value FROM quarantine_number", [], |row| row.get(0))
                .unwrap();
            assert_eq!(value, 2, "a listed database must include its committed WAL");
        }
        Err(error) => {
            let reason = error.to_string();
            assert!(
                reason.contains(&format!("state.db.broken-{STAMP}")),
                "{reason}"
            );
            assert!(
                reason.contains(&format!("state.db.broken-{STAMP}-wal")),
                "{reason}"
            );
            assert_eq!(
                fs::read(dir.0.join("state.db.quarantine")).unwrap(),
                journal
            );
        }
    }
    assert_eq!(fs::read(preserved(&dir, "")).unwrap(), original_db);
    assert_eq!(fs::read(preserved(&dir, "-wal")).unwrap(), original_wal);
}

#[test]
fn a_legacy_pair_is_named_when_a_damaged_database_has_returned() {
    let dir = Dir::new("legacy-pair-returned-database");
    partial_archive_with_distinct_wals(&dir);
    fs::remove_file(preserved(&dir, "-wal")).unwrap();
    fs::rename(dir.0.join("state.db-wal"), preserved(&dir, "-wal")).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    write_record(&dir, 1, &[]);
    let refusal = open_err(&dir);
    let names = dir.names();
    let before: Vec<_> = names
        .iter()
        .map(|name| fs::read(dir.0.join(name)).unwrap())
        .collect();
    let reason = SqliteStateStore::start_empty_after(&dir.0, NOW + 10, &refusal)
        .unwrap_err()
        .to_string();
    for suffix in ["", "-wal"] {
        assert!(
            reason.contains(&format!("state.db.broken-{STAMP}{suffix} ")),
            "{reason}"
        );
    }
    assert_eq!(dir.names(), names);
    for (name, bytes) in names.iter().zip(before) {
        assert_eq!(fs::read(dir.0.join(name)).unwrap(), bytes);
    }
    // The way out the message gives: keep the pair together elsewhere.
    let kept = Dir::new("legacy-pair-kept");
    fs::create_dir_all(&kept.0).unwrap();
    fs::rename(preserved(&dir, ""), kept.db()).unwrap();
    fs::rename(preserved(&dir, "-wal"), kept.0.join("state.db-wal")).unwrap();
    assert!(
        SqliteStateStore::open_at(&dir.0, NOW + 20)
            .unwrap()
            .notice
            .is_some()
    );
    assert_eq!(number_and_theme(kept.db()), (2, "dark".to_owned()));
}

#[test]
fn interrupted_quarantine_moves_keep_the_matching_wal_at_the_original_stamp() {
    for after_last_rename in [false, true] {
        let dir = Dir::new("interrupted-move-wal-proof");
        partial_archive_with_distinct_wals(&dir);
        fs::remove_file(preserved(&dir, "-wal")).unwrap();
        fs::rename(preserved(&dir, ""), dir.db()).unwrap();
        let record = files::begin(&dir.0, NOW, vec![]).unwrap();
        files::MOVE_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |from, to| {
                if from.file_name().unwrap() == "state.db-shm" && !after_last_rename {
                    return Err(std::io::ErrorKind::PermissionDenied.into());
                }
                fs::rename(from, to)?;
                assert!(
                    from.file_name().unwrap() != "state.db-shm",
                    "simulated crash after the last rename, before journal update"
                );
                Ok(())
            }));
        });
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            files::finish_renames(&dir.0, record)
        }));
        files::MOVE_HOOK.with(|hook| *hook.borrow_mut() = None);
        if after_last_rename {
            assert!(
                result.is_err(),
                "the simulated process ended before updating its journal"
            );
        } else {
            assert!(matches!(result.unwrap(), Err(StateError::Unavailable(_))));
        }
        let record = files::read_record(&dir.0).unwrap().unwrap();
        let resumed = files::finish_renames(&dir.0, record).unwrap();
        assert_eq!(resumed.stamp, STAMP);
        let db = Connection::open(preserved(&dir, "")).unwrap();
        let value: i64 = db
            .query_row("SELECT value FROM quarantine_number", [], |r| r.get(0))
            .unwrap();
        assert_eq!(value, 2);
    }
}

#[test]
fn a_fresh_choice_recovers_a_replaced_phase_one_source() {
    let dir = Dir::new("fresh-choice-replaced-source");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    files::begin(&dir.0, NOW, vec![]).unwrap();
    fs::rename(dir.db(), dir.0.join("original-outside-recovery")).unwrap();
    let replacement = b"a different damaged workspace";
    fs::write(dir.db(), replacement).unwrap();
    let current = open_err(&dir);
    assert!(
        current.to_string().contains("changed before"),
        "{current:?}"
    );
    let opened = SqliteStateStore::start_empty_after(&dir.0, NOW + 10, &current).unwrap();
    let notice = opened.notice.unwrap();
    assert!(
        notice
            .files
            .iter()
            .any(|name| fs::read(dir.0.join(name)).unwrap() == replacement)
    );
    drop(opened.store);
    assert!(SqliteStateStore::open_at(&dir.0, NOW + 11).is_ok());
    assert_eq!(
        fs::read(dir.0.join("original-outside-recovery")).unwrap(),
        garbage()
    );
}

#[test]
fn a_stale_version_choice_cannot_change_a_missing_database_conflict() {
    let dir = Dir::new("missing-db-stale-version-choice");
    seeded(&dir);
    raw(&dir).pragma_update(None, "user_version", 999).unwrap();
    let stale = open_err(&dir);
    fs::rename(dir.db(), dir.0.join("newer-workspace-outside-recovery")).unwrap();
    fs::write(preserved(&dir, ""), garbage()).unwrap();
    fs::write(preserved(&dir, "-wal"), b"unrelated archived WAL").unwrap();
    write_record(&dir, 1, &[preserved(&dir, "")]);
    let current = open_err(&dir);
    assert!(matches!(current, StateError::Quarantine(_)), "{current:?}");
    let before: Vec<_> = dir
        .names()
        .into_iter()
        .map(|name| {
            let bytes = fs::read(dir.0.join(&name)).unwrap();
            (name, bytes)
        })
        .collect();
    let refused = SqliteStateStore::start_empty_after(&dir.0, NOW + 10, &stale).unwrap_err();
    assert!(
        refused.to_string().contains("recovery condition changed"),
        "{refused:?}"
    );
    assert!(!dir.db().exists());
    for (name, bytes) in &before {
        assert_eq!(&fs::read(dir.0.join(name)).unwrap(), bytes);
    }
    let opened = SqliteStateStore::start_empty_after(&dir.0, NOW + 11, &current).unwrap();
    assert!(opened.notice.is_some());
    assert_eq!(
        fs::read(preserved(&dir, "-wal")).unwrap(),
        b"unrelated archived WAL"
    );
}

#[test]
fn retargeting_matches_the_recorded_pair_across_both_locations() {
    for blocked in ["state.db-shm", "state.db-wal"] {
        let dir = Dir::new("retarget-pair-across-locations");
        let (_, foreign_wal) = partial_archive_with_distinct_wals(&dir);
        fs::remove_file(preserved(&dir, "-wal")).unwrap();
        fs::rename(preserved(&dir, ""), dir.db()).unwrap();
        let record = files::begin(&dir.0, NOW, vec![]).unwrap();
        files::MOVE_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |from, to| {
                if from.file_name().unwrap() == blocked {
                    return Err(std::io::ErrorKind::PermissionDenied.into());
                }
                fs::rename(from, to)
            }));
        });
        let interrupted = files::finish_renames(&dir.0, record);
        files::MOVE_HOOK.with(|hook| *hook.borrow_mut() = None);
        assert!(matches!(interrupted, Err(StateError::Unavailable(_))));
        if blocked == "state.db-shm" {
            fs::write(dir.0.join("state.db-wal"), &foreign_wal).unwrap();
        } else {
            fs::write(dir.db(), garbage()).unwrap();
        }
        let expected = open_err(&dir);
        let opened = SqliteStateStore::start_empty_after(&dir.0, NOW + 10, &expected).unwrap();
        let names = opened.notice.unwrap().files;
        let archived = names
            .iter()
            .find(|name| {
                name.starts_with("state.db.broken-")
                    && !name.ends_with("-wal")
                    && !name.ends_with("-shm")
            })
            .unwrap();
        let db = Connection::open(dir.0.join(archived)).unwrap();
        let pair: (i64, String) = db
            .query_row(
                "SELECT quarantine_number.value, quarantine_theme.value
                 FROM quarantine_number, quarantine_theme",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(pair, (2, "dark".into()), "blocked {blocked}: {names:?}");
    }
}

#[test]
fn a_replaced_pending_wal_is_kept_separate_from_the_original_database() {
    let dir = Dir::new("replaced-pending-wal");
    let (original, foreign_wal) = partial_archive_with_distinct_wals(&dir);
    fs::remove_file(preserved(&dir, "-wal")).unwrap();
    fs::rename(preserved(&dir, ""), dir.db()).unwrap();
    let record = files::begin(&dir.0, NOW, vec![]).unwrap();
    files::MOVE_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(|from, to| {
            if from.file_name().unwrap() == "state.db-wal" {
                return Err(std::io::ErrorKind::PermissionDenied.into());
            }
            fs::rename(from, to)
        }));
    });
    let result = files::finish_renames(&dir.0, record);
    files::MOVE_HOOK.with(|hook| *hook.borrow_mut() = None);
    assert!(matches!(result, Err(StateError::Unavailable(_))));
    fs::rename(
        dir.0.join("state.db-wal"),
        dir.0.join("original-wal-outside-recovery"),
    )
    .unwrap();
    fs::write(dir.0.join("state.db-wal"), &foreign_wal).unwrap();
    let expected = open_err(&dir);
    let opened = SqliteStateStore::start_empty_after(&dir.0, NOW + 10, &expected).unwrap();
    let names = opened.notice.unwrap().files;
    let database = names
        .iter()
        .find(|name| {
            name.starts_with("state.db.broken-")
                && !name.ends_with("-wal")
                && !name.ends_with("-shm")
        })
        .unwrap();
    let conn = Connection::open(dir.0.join(database)).unwrap();
    let pair: (i64, String) = conn.query_row(
        "SELECT quarantine_number.value, quarantine_theme.value FROM quarantine_number, quarantine_theme",
        [], |row| Ok((row.get(0)?, row.get(1)?)),
    ).unwrap();
    drop(conn);
    assert_eq!(
        pair,
        (1, "dark".into()),
        "the missing original WAL cannot authorize a replacement WAL"
    );
    assert_eq!(fs::read(preserved(&dir, "")).unwrap(), original);
    assert!(
        names
            .iter()
            .filter(|name| name.ends_with("-wal"))
            .any(|name| fs::read(dir.0.join(name)).unwrap() == foreign_wal)
    );
}

#[test]
fn an_in_place_replaced_pending_wal_is_kept_separate_from_the_original_database() {
    let dir = Dir::new("inplace-replaced-pending-wal");
    let (original, foreign_wal) = partial_archive_with_distinct_wals(&dir);
    fs::remove_file(preserved(&dir, "-wal")).unwrap();
    fs::rename(preserved(&dir, ""), dir.db()).unwrap();
    let record = files::begin(&dir.0, NOW, vec![]).unwrap();
    files::MOVE_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(|from, to| {
            if from.file_name().unwrap() == "state.db-wal" {
                return Err(std::io::ErrorKind::PermissionDenied.into());
            }
            fs::rename(from, to)
        }));
    });
    let result = files::finish_renames(&dir.0, record);
    files::MOVE_HOOK.with(|hook| *hook.borrow_mut() = None);
    assert!(matches!(result, Err(StateError::Unavailable(_))));
    assert_eq!(
        fs::metadata(dir.0.join("state.db-wal")).unwrap().len(),
        foreign_wal.len() as u64
    );
    fs::write(dir.0.join("state.db-wal"), &foreign_wal).unwrap();
    let expected = open_err(&dir);
    let opened = SqliteStateStore::start_empty_after(&dir.0, NOW + 10, &expected).unwrap();
    let names = opened.notice.unwrap().files;
    let database = names
        .iter()
        .find(|name| {
            name.starts_with("state.db.broken-")
                && !name.ends_with("-wal")
                && !name.ends_with("-shm")
        })
        .unwrap();
    let conn = Connection::open(dir.0.join(database)).unwrap();
    let pair: (i64, String) = conn.query_row(
        "SELECT quarantine_number.value, quarantine_theme.value FROM quarantine_number, quarantine_theme",
        [], |row| Ok((row.get(0)?, row.get(1)?)),
    ).unwrap();
    drop(conn);
    assert_eq!(
        pair,
        (1, "dark".into()),
        "the missing original WAL cannot authorize a replacement WAL"
    );
    assert_eq!(fs::read(preserved(&dir, "")).unwrap(), original);
    assert!(
        names
            .iter()
            .filter(|name| name.ends_with("-wal"))
            .any(|name| fs::read(dir.0.join(name)).unwrap() == foreign_wal)
    );
}

#[test]
fn one_fresh_choice_keeps_a_copied_wal_separate_from_a_restored_damaged_database() {
    let dir = Dir::new("copied-wal-with-restored-damaged-db");
    partial_archive_with_distinct_wals(&dir);
    fs::remove_file(preserved(&dir, "-wal")).unwrap();
    fs::rename(preserved(&dir, ""), dir.db()).unwrap();
    let record = files::begin(&dir.0, NOW, vec![]).unwrap();
    interrupt_archive(&dir, record, "state.db-shm");
    let replacement = b"a restored damaged workspace";
    fs::write(dir.db(), replacement).unwrap();
    let refusal = open_err(&dir);
    let opened = SqliteStateStore::start_empty_after(&dir.0, NOW + 10, &refusal).unwrap();
    let names = opened.notice.unwrap().files;
    assert!(
        names
            .iter()
            .any(|name| fs::read(dir.0.join(name)).unwrap() == replacement)
    );
    let archived = names
        .iter()
        .find(|name| {
            !name.ends_with("-wal")
                && !name.ends_with("-shm")
                && dir.0.join(format!("{name}-wal")).exists()
        })
        .expect("the original database and its WAL must stay together");
    let checked = Dir::new("copied-wal-restored-db-independent-check");
    fs::create_dir_all(&checked.0).unwrap();
    fs::copy(dir.0.join(archived), checked.db()).unwrap();
    fs::copy(
        dir.0.join(format!("{archived}-wal")),
        checked.0.join("state.db-wal"),
    )
    .unwrap();
    let copy = Connection::open(checked.db()).unwrap();
    let pair: (i64, String) = copy.query_row(
        "SELECT quarantine_number.value, quarantine_theme.value FROM quarantine_number, quarantine_theme",
        [], |row| Ok((row.get(0)?, row.get(1)?)),
    ).unwrap();
    assert_eq!(pair, (2, "dark".into()));
    drop(copy);
    drop(opened.store);
    let reopened = SqliteStateStore::open_at(&dir.0, NOW + 20).unwrap();
    assert!(reopened.notice.unwrap().files.contains(archived));
}

#[test]
fn repeated_retargeting_preserves_previously_separated_file_groups() {
    for blocked in ["state.db-shm", "state.db-wal"] {
        check_retargeted_groups(blocked);
    }
}

fn interrupt_archive(dir: &Dir, record: files::Record, blocked: &'static str) {
    files::MOVE_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |from, to| {
            if from.file_name().unwrap() == blocked {
                return Err(std::io::ErrorKind::PermissionDenied.into());
            }
            fs::rename(from, to)
        }));
    });
    let interrupted = files::finish_renames(&dir.0, record);
    files::MOVE_HOOK.with(|hook| *hook.borrow_mut() = None);
    assert!(matches!(interrupted, Err(StateError::Unavailable(_))));
}

fn check_retargeted_groups(blocked: &'static str) {
    let dir = Dir::new("repeat-retarget-separate-groups");
    let (original, foreign_wal) = partial_archive_with_distinct_wals(&dir);
    fs::remove_file(preserved(&dir, "-wal")).unwrap();
    fs::rename(preserved(&dir, ""), dir.db()).unwrap();
    let first = files::begin(&dir.0, NOW, vec![]).unwrap();
    interrupt_archive(&dir, first, blocked);
    fs::write(dir.db(), &original).unwrap();
    if blocked == "state.db-shm" {
        fs::write(dir.0.join("state.db-wal"), &foreign_wal).unwrap();
    }
    fs::write(dir.0.join("unrelated-wal-outside-recovery"), &foreign_wal).unwrap();
    let previous = files::read_record(&dir.0).unwrap().unwrap();
    let second = files::retarget(&dir.0, NOW + 10, &previous, previous.paths.clone()).unwrap();
    assert_ne!(second.destinations.get(""), second.destinations.get("-wal"));
    interrupt_archive(&dir, second, "state.db-wal");
    fs::write(dir.db(), garbage()).unwrap();
    let previous = files::read_record(&dir.0).unwrap().unwrap();
    let third = files::retarget(&dir.0, NOW + 20, &previous, previous.paths.clone()).unwrap();
    let done = files::finish_renames(&dir.0, third).unwrap();
    let mut pairs = Vec::new();
    for name in &done.paths {
        if !name.contains("state.db.broken-") || name.ends_with("-wal") || name.ends_with("-shm") {
            continue;
        }
        if fs::read(name).unwrap() == garbage() {
            continue;
        }
        let db = Connection::open(name).unwrap();
        let pair: (i64, String) = db.query_row(
            "SELECT quarantine_number.value, quarantine_theme.value FROM quarantine_number, quarantine_theme",
            [], |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap();
        pairs.push(pair);
    }
    pairs.sort();
    assert_eq!(
        pairs,
        [(1, "dark".to_owned()), (2, "dark".to_owned())],
        "separate groups must not acquire each other's WAL during a later retarget: {blocked}"
    );
    assert_eq!(fs::read(preserved(&dir, "")).unwrap(), original);
    assert_eq!(
        fs::read(dir.0.join("unrelated-wal-outside-recovery")).unwrap(),
        foreign_wal
    );
    if blocked == "state.db-shm" {
        assert!(
            done.paths
                .iter()
                .filter(|name| name.ends_with("-wal"))
                .any(|name| fs::read(name).is_ok_and(|bytes| bytes == foreign_wal))
        );
    }
}

#[test]
fn every_reserved_archive_group_refuses_foreign_members() {
    for attack in ["copied-wal", "absent-wal", "wal-only-database"] {
        check_foreign_archive_member(attack);
    }
}

fn check_foreign_archive_member(attack: &str) {
    let dir = Dir::new("all-archive-groups-foreign-member");
    let (original, foreign_wal) = partial_archive_with_distinct_wals(&dir);
    fs::remove_file(preserved(&dir, "-wal")).unwrap();
    fs::rename(preserved(&dir, ""), dir.db()).unwrap();
    let first = files::begin(&dir.0, NOW, vec![]).unwrap();
    interrupt_archive(&dir, first, "state.db-shm");
    fs::write(dir.db(), &original).unwrap();
    fs::write(dir.0.join("state.db-wal"), &foreign_wal).unwrap();
    let previous = files::read_record(&dir.0).unwrap().unwrap();
    let second = files::retarget(&dir.0, NOW + 10, &previous, previous.paths.clone()).unwrap();
    interrupt_archive(&dir, second, "state.db-wal");
    let pending = files::read_record(&dir.0).unwrap().unwrap();
    let injected = match attack {
        "copied-wal" => PathBuf::from(
            pending
                .paths
                .iter()
                .find(|name| name.ends_with("-wal"))
                .unwrap(),
        ),
        "absent-wal" => dir.0.join(format!(
            "state.db.broken-{}-wal",
            pending.destinations.get("").unwrap()
        )),
        "wal-only-database" => dir.0.join(format!(
            "state.db.broken-{}",
            pending.destinations.get("-wal").unwrap()
        )),
        _ => unreachable!(),
    };
    let bytes = if attack == "wal-only-database" {
        &original
    } else {
        &foreign_wal
    };
    fs::write(&injected, bytes).unwrap();
    let journal = fs::read(dir.0.join("state.db.quarantine")).unwrap();
    let before: Vec<_> = dir
        .names()
        .into_iter()
        .map(|name| {
            let bytes = fs::read(dir.0.join(&name)).unwrap();
            (name, bytes)
        })
        .collect();
    let result = files::finish_renames(&dir.0, pending);
    assert!(
        result.is_err(),
        "{attack}: every group's identities and absent names must be checked"
    );
    assert_eq!(
        fs::read(dir.0.join("state.db.quarantine")).unwrap(),
        journal,
        "{attack}"
    );
    for (name, bytes) in before {
        assert_eq!(fs::read(dir.0.join(name)).unwrap(), bytes, "{attack}");
    }

    let expected = open_err(&dir);
    let opened = SqliteStateStore::start_empty_after(&dir.0, NOW + 20, &expected).unwrap();
    let names = opened.notice.unwrap().files;
    let mut readings = Vec::new();
    for name in &names {
        if !name.starts_with("state.db.broken-") || name.ends_with("-wal") || name.ends_with("-shm")
        {
            continue;
        }
        let connection = Connection::open(dir.0.join(name)).unwrap();
        let pair: (i64, String) = connection.query_row(
            "SELECT quarantine_number.value, quarantine_theme.value FROM quarantine_number, quarantine_theme",
            [], |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap();
        readings.push(pair);
    }
    readings.sort();
    assert_eq!(
        readings,
        [(1, "dark".to_owned()), (2, "dark".to_owned())],
        "{attack}: each listed database must be independently recoverable"
    );
    assert_eq!(
        fs::read(&injected).unwrap(),
        *bytes,
        "{attack}: reading every listed database must leave the foreign member unchanged"
    );
}

/// A database holding `(1, dark)` whose files are aside, with the record in
/// phase 2 and no fresh database yet.
fn archived_in_phase_two(dir: &Dir, with_wal: bool) -> (Vec<u8>, Vec<u8>) {
    let (original, foreign_wal) = partial_archive_with_distinct_wals(dir);
    fs::remove_file(preserved(dir, "-wal")).unwrap();
    fs::rename(preserved(dir, ""), dir.db()).unwrap();
    if !with_wal {
        fs::remove_file(dir.0.join("state.db-wal")).unwrap();
        fs::remove_file(dir.0.join("state.db-shm")).unwrap();
    }
    let record = files::begin(&dir.0, NOW, vec![]).unwrap();
    let done = files::finish_renames(&dir.0, record).unwrap();
    assert_eq!(done.phase, files::Phase::Creating);
    (original, foreign_wal)
}

fn number_and_theme(path: impl AsRef<std::path::Path>) -> (i64, String) {
    Connection::open(path)
        .unwrap()
        .query_row(
            "SELECT quarantine_number.value, quarantine_theme.value FROM quarantine_number, quarantine_theme",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
}

#[test]
fn reading_an_archive_does_not_block_a_start_once_the_fresh_database_is_in_place() {
    let dir = Dir::new("phase-two-archive-was-read");
    archived_in_phase_two(&dir, true);
    let fresh = Dir::new("phase-two-fresh-source");
    drop(open(&fresh));
    fs::copy(fresh.db(), dir.db()).unwrap();
    // Closing the last connection folds the WAL into the archived database.
    assert_eq!(
        number_and_theme(preserved(&dir, "")),
        (2, "dark".to_owned())
    );
    let opened = SqliteStateStore::open_at(&dir.0, NOW + 10).unwrap();
    let names = opened.notice.unwrap().files;
    assert!(
        names.contains(&format!("state.db.broken-{STAMP}")),
        "{names:?}"
    );
}

#[test]
fn a_wal_added_beside_a_finished_archive_is_separated_before_the_archive_is_listed() {
    let dir = Dir::new("phase-two-foreign-wal");
    let (original, foreign_wal) = archived_in_phase_two(&dir, false);
    let injected = preserved(&dir, "-wal");
    fs::write(&injected, &foreign_wal).unwrap();
    let refusal = open_err(&dir);
    assert!(matches!(refusal, StateError::Quarantine(_)), "{refusal:?}");
    assert!(!dir.db().exists());
    let opened = SqliteStateStore::start_empty_after(&dir.0, NOW + 10, &refusal).unwrap();
    let databases: Vec<_> = opened
        .notice
        .unwrap()
        .files
        .into_iter()
        .filter(|name| {
            name.starts_with("state.db.broken-")
                && !name.ends_with("-wal")
                && !name.ends_with("-shm")
        })
        .collect();
    assert_eq!(databases.len(), 1, "{databases:?}");
    assert_eq!(
        number_and_theme(dir.0.join(&databases[0])),
        (1, "dark".to_owned())
    );
    assert_eq!(fs::read(preserved(&dir, "")).unwrap(), original);
    assert_eq!(fs::read(injected).unwrap(), foreign_wal);
}

#[test]
fn a_healthy_database_written_in_place_is_not_judged_by_the_old_wal() {
    let dir = Dir::new("in-place-healthy-restoration");
    seeded(&dir);
    let healthy = fs::read(dir.db()).unwrap();
    let source = raw(&dir);
    source
        .execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; PRAGMA user_version=999;",
        )
        .unwrap();
    let wal = fs::read(dir.0.join("state.db-wal")).unwrap();
    drop(source);
    let mut damaged = healthy.clone();
    damaged.extend_from_slice(&[0; 4096]);
    fs::write(dir.db(), damaged).unwrap();
    fs::write(dir.0.join("state.db-wal"), &wal).unwrap();
    let refusal = open_err(&dir);
    assert!(
        matches!(refusal, StateError::NewerVersion { found: 999, .. }),
        "{refusal:?}"
    );
    let record = files::begin(&dir.0, NOW, vec![]).unwrap();
    interrupt_archive(&dir, record, "state.db");
    fs::write(dir.db(), &healthy).unwrap();
    let names = dir.names();
    let journal = fs::read(dir.0.join("state.db.quarantine")).unwrap();
    assert!(SqliteStateStore::start_empty_after(&dir.0, NOW + 10, &refusal).is_err());
    assert_eq!(dir.names(), names);
    assert_eq!(fs::read(dir.db()).unwrap(), healthy);
    assert_eq!(fs::read(dir.0.join("state.db-wal")).unwrap(), wal);
    assert_eq!(
        fs::read(dir.0.join("state.db.quarantine")).unwrap(),
        journal
    );
}

#[test]
fn a_healthy_restoration_without_a_wal_is_reported_as_readable_and_never_offered_for_reset() {
    let dir = Dir::new("healthy-restoration-no-wal");
    let healthy = Dir::new("healthy-restoration-source");
    drop(open(&healthy));
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    let record = files::begin(&dir.0, NOW, vec![]).unwrap();
    interrupt_archive(&dir, record, "state.db");
    fs::rename(dir.db(), dir.0.join("damaged-kept-elsewhere")).unwrap();
    fs::copy(healthy.db(), dir.db()).unwrap();
    let refusal = open_err(&dir);
    assert!(matches!(refusal, StateError::Unavailable(_)), "{refusal:?}");
    let names = dir.names();
    assert!(SqliteStateStore::start_empty_after(&dir.0, NOW + 10, &refusal).is_err());
    assert_eq!(dir.names(), names);
}

#[test]
fn an_interrupted_quarantine_does_not_adopt_a_later_wal() {
    let dir = Dir::new("late-wal-after-first-move");
    let (_, foreign_wal) = partial_archive_with_distinct_wals(&dir);
    fs::remove_file(preserved(&dir, "-wal")).unwrap();
    fs::remove_file(dir.0.join("state.db-wal")).unwrap();
    fs::rename(preserved(&dir, ""), dir.db()).unwrap();
    let record = files::begin(&dir.0, NOW, vec![]).unwrap();
    files::MOVE_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(|from, to| {
            if from.file_name().unwrap() == "state.db-shm" {
                return Err(std::io::ErrorKind::PermissionDenied.into());
            }
            fs::rename(from, to)
        }));
    });
    let interrupted = files::finish_renames(&dir.0, record);
    files::MOVE_HOOK.with(|hook| *hook.borrow_mut() = None);
    assert!(matches!(interrupted, Err(StateError::Unavailable(_))));
    fs::write(dir.0.join("state.db-wal"), &foreign_wal).unwrap();
    let record = files::read_record(&dir.0).unwrap().unwrap();
    let resumed = files::finish_renames(&dir.0, record);
    assert!(
        matches!(resumed, Err(StateError::Quarantine(_))),
        "a later WAL must not become part of the frozen move set"
    );
    assert_eq!(fs::read(dir.0.join("state.db-wal")).unwrap(), foreign_wal);
    assert!(!std::path::Path::new(&preserved(&dir, "-wal")).exists());
}

#[test]
fn retargeting_an_unrelated_shm_records_each_copied_archive_member() {
    let dir = Dir::new("retarget-recorded-db-wal-foreign-shm");
    partial_archive_with_distinct_wals(&dir);
    fs::remove_file(preserved(&dir, "-wal")).unwrap();
    fs::rename(dir.0.join("state.db-wal"), preserved(&dir, "-wal")).unwrap();
    fs::remove_file(dir.0.join("state.db-shm")).unwrap();
    fs::write(preserved(&dir, "-shm"), b"unrelated archived shm").unwrap();
    let before_db = fs::read(preserved(&dir, "")).unwrap();
    let before_wal = fs::read(preserved(&dir, "-wal")).unwrap();
    write_record(&dir, 1, &[preserved(&dir, ""), preserved(&dir, "-wal")]);
    let expected = open_err(&dir);
    let opened = SqliteStateStore::start_empty_after(&dir.0, NOW + 10, &expected).unwrap();
    let names = opened.notice.unwrap().files;
    let copied = "state.db.broken-20261201T000010Z";
    assert!(names.contains(&copied.to_owned()), "{names:?}");
    assert!(names.contains(&format!("{copied}-wal")), "{names:?}");
    let database = Connection::open(dir.0.join(copied)).unwrap();
    let value: i64 = database
        .query_row("SELECT value FROM quarantine_number", [], |r| r.get(0))
        .unwrap();
    assert_eq!(value, 2);
    drop(database);
    assert_eq!(fs::read(preserved(&dir, "")).unwrap(), before_db);
    assert_eq!(fs::read(preserved(&dir, "-wal")).unwrap(), before_wal);
}

#[test]
fn a_recorded_archive_is_isolated_from_a_foreign_wal_even_when_the_damaged_source_returns() {
    let dir = Dir::new("recorded-archive-returned-source");
    let (original, foreign_wal) = partial_archive_with_distinct_wals(&dir);
    fs::remove_file(dir.0.join("state.db-wal")).unwrap();
    fs::remove_file(dir.0.join("state.db-shm")).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    write_record(&dir, 1, &[preserved(&dir, "")]);
    let expected = open_err(&dir);
    let opened = SqliteStateStore::start_empty_after(&dir.0, NOW + 10, &expected).unwrap();
    let names = opened.notice.unwrap().files;
    assert!(
        !names.contains(&format!("state.db.broken-{STAMP}")),
        "{names:?}"
    );
    let copy = names
        .iter()
        .find(|name| {
            name.starts_with("state.db.broken-") && fs::read(dir.0.join(name)).unwrap() == original
        })
        .expect("independent recorded database copy");
    let database = Connection::open(dir.0.join(copy)).unwrap();
    let theme: String = database
        .query_row("SELECT value FROM quarantine_theme", [], |r| r.get(0))
        .unwrap();
    assert_eq!(theme, "dark");
    drop(database);
    assert_eq!(fs::read(preserved(&dir, "")).unwrap(), original);
    assert_eq!(fs::read(preserved(&dir, "-wal")).unwrap(), foreign_wal);
    assert!(
        names
            .iter()
            .any(|name| fs::read(dir.0.join(name)).unwrap() == garbage())
    );
}

#[test]
fn every_listed_database_in_a_rebuilt_partial_set_has_independent_correct_data() {
    for recorded in [false, true] {
        let dir = Dir::new("independent-partial-archive");
        let (_, foreign_wal) = partial_archive_with_distinct_wals(&dir);
        let paths = if recorded {
            vec![preserved(&dir, ""), preserved(&dir, "-wal")]
        } else {
            vec![]
        };
        write_record(&dir, 1, &paths);
        let expected = open_err(&dir);
        assert!(
            matches!(expected, StateError::Quarantine(_)),
            "{expected:?}"
        );
        // Both WALs are valid and the old journal holds no digest, so nothing
        // on disk proves which one holds the committed value.
        let names = dir.names();
        let before: Vec<_> = names
            .iter()
            .map(|name| fs::read(dir.0.join(name)).unwrap())
            .collect();
        let reason = SqliteStateStore::start_empty_after(&dir.0, NOW + 10, &expected)
            .unwrap_err()
            .to_string();
        for name in [
            format!("state.db.broken-{STAMP} "),
            format!("state.db.broken-{STAMP}-wal "),
            "state.db-wal ".to_owned(),
        ] {
            assert!(reason.contains(&name), "{reason}");
        }
        assert_eq!(dir.names(), names);
        for (name, bytes) in names.iter().zip(before) {
            assert_eq!(fs::read(dir.0.join(name)).unwrap(), bytes, "{name}");
        }
        // Once the user has moved the unrelated WAL away, the pair is known.
        let elsewhere = Dir::new("independent-partial-archive-foreign-wal");
        fs::create_dir_all(&elsewhere.0).unwrap();
        let foreign_path = elsewhere.0.join("foreign-wal");
        fs::rename(preserved(&dir, "-wal"), &foreign_path).unwrap();
        let opened = SqliteStateStore::open_at(&dir.0, NOW + 20).unwrap();
        let files = opened.notice.unwrap().files;
        let mut readings = Vec::new();
        // Read and close every advertised database in its displayed order.
        // Opening an unsafe old pair must not mutate the later recovery copy.
        for name in &files {
            if !name.starts_with("state.db.broken-")
                || name.ends_with("-wal")
                || name.ends_with("-shm")
            {
                continue;
            }
            let connection = Connection::open(dir.0.join(name)).unwrap();
            let number: i64 = connection
                .query_row("SELECT value FROM quarantine_number", [], |row| row.get(0))
                .unwrap();
            let theme: String = connection
                .query_row("SELECT value FROM quarantine_theme", [], |row| row.get(0))
                .unwrap();
            drop(connection);
            readings.push((name.clone(), number, theme));
        }
        assert_eq!(readings.len(), 1, "{readings:?}");
        assert!(
            readings
                .iter()
                .all(|(_, number, theme)| *number == 2 && theme == "dark"),
            "{readings:?}"
        );
        assert_eq!(
            fs::read(&foreign_path).unwrap(),
            foreign_wal,
            "the unrelated WAL remains byte-identical after every listed database was closed"
        );
    }
}

#[test]
fn a_recorded_partial_database_does_not_adopt_an_unrecorded_wal() {
    for recorded in [false, true] {
        let dir = Dir::new("recorded-db-unowned-wal");
        let (original, foreign_wal) = partial_archive_with_distinct_wals(&dir);
        fs::remove_file(dir.0.join("state.db-wal")).unwrap();
        fs::remove_file(dir.0.join("state.db-shm")).unwrap();
        let paths = if recorded {
            vec![preserved(&dir, "")]
        } else {
            vec![]
        };
        write_record(&dir, 1, &paths);
        let record = fs::read(dir.0.join("state.db.quarantine")).unwrap();
        let expected = open_err(&dir);
        assert!(
            matches!(expected, StateError::Quarantine(_)),
            "{expected:?}"
        );
        assert_eq!(fs::read(dir.0.join("state.db.quarantine")).unwrap(), record);
        assert_eq!(fs::read(preserved(&dir, "-wal")).unwrap(), foreign_wal);
        if recorded {
            // The journal names the database only, so the WAL is not its own.
            let opened = SqliteStateStore::start_empty_after(&dir.0, NOW + 10, &expected).unwrap();
            let names = opened.notice.unwrap().files;
            let databases: Vec<_> = names
                .iter()
                .filter(|name| {
                    name.starts_with("state.db.broken-")
                        && !name.ends_with("-wal")
                        && !name.ends_with("-shm")
                })
                .collect();
            assert_eq!(databases, ["state.db.broken-20261201T000010Z"], "{names:?}");
            assert_eq!(
                number_and_theme(dir.0.join(databases[0])),
                (1, "dark".to_owned())
            );
            assert!(!names.contains(&format!("state.db.broken-{STAMP}-wal")));
            assert_eq!(fs::read(preserved(&dir, "")).unwrap(), original);
            assert_eq!(fs::read(preserved(&dir, "-wal")).unwrap(), foreign_wal);
            continue;
        }
        let refused = SqliteStateStore::start_empty_after(&dir.0, NOW + 10, &expected).unwrap_err();
        let reason = refused.to_string();
        assert!(
            reason.contains(&format!("state.db.broken-{STAMP}")),
            "{reason}"
        );
        assert!(
            reason.contains(&format!("state.db.broken-{STAMP}-wal")),
            "{reason}"
        );
        assert_eq!(fs::read(dir.0.join("state.db.quarantine")).unwrap(), record);
        assert!(!dir.db().exists());
        assert_eq!(fs::read(preserved(&dir, "")).unwrap(), original);
        assert_eq!(fs::read(preserved(&dir, "-wal")).unwrap(), foreign_wal);
    }
}

#[test]
fn a_phase_two_restart_keeps_orphaned_sidecars_before_installing_a_database() {
    for suffixes in [vec!["-wal"], vec!["-shm"], vec!["-wal", "-shm"]] {
        let foreign = Dir::new("phase-two-foreign-wal-source");
        seeded(&foreign);
        let source = Connection::open(foreign.db()).unwrap();
        source.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; INSERT OR REPLACE INTO device_settings (id, value) VALUES ('theme', 'foreign');").unwrap();
        let wal = fs::read(foreign.0.join("state.db-wal")).unwrap();
        let shm = fs::read(foreign.0.join("state.db-shm")).unwrap();
        drop(source);
        let dir = Dir::new("phase-two-orphaned-sidecars");
        seeded(&dir);
        fs::rename(dir.db(), preserved(&dir, "")).unwrap();
        write_record(&dir, 2, &[preserved(&dir, "")]);
        let record = fs::read(dir.0.join("state.db.quarantine")).unwrap();
        let archive = fs::read(preserved(&dir, "")).unwrap();
        for suffix in &suffixes {
            fs::write(
                dir.0.join(format!("state.db{suffix}")),
                if *suffix == "-wal" { &wal } else { &shm },
            )
            .unwrap();
        }
        let names = dir.names();
        for _ in 0..2 {
            let error = open_err(&dir);
            assert!(matches!(error, StateError::Unavailable(_)), "{error:?}");
            assert!(!dir.db().exists());
            assert_eq!(dir.names(), names);
            assert_eq!(fs::read(dir.0.join("state.db.quarantine")).unwrap(), record);
            assert_eq!(fs::read(preserved(&dir, "")).unwrap(), archive);
            for suffix in &suffixes {
                assert_eq!(
                    fs::read(dir.0.join(format!("state.db{suffix}"))).unwrap(),
                    if *suffix == "-wal" { &wal } else { &shm }.as_slice()
                );
            }
        }
    }
}

#[test]
fn an_old_newer_version_choice_cannot_pair_an_owned_wal_with_a_healthy_restoration() {
    let dir = Dir::new("old-wal-healthy-restoration");
    seeded(&dir);
    let original = fs::read(dir.db()).unwrap();
    let source = raw(&dir);
    source
        .execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; PRAGMA user_version=999;",
        )
        .unwrap();
    let wal = fs::read(dir.0.join("state.db-wal")).unwrap();
    let shm = fs::read(dir.0.join("state.db-shm")).unwrap();
    drop(source);
    fs::write(dir.db(), original).unwrap();
    fs::write(dir.0.join("state.db-wal"), &wal).unwrap();
    fs::write(dir.0.join("state.db-shm"), shm).unwrap();
    let refusal = open_err(&dir);
    assert!(matches!(
        refusal,
        StateError::NewerVersion { found: 999, .. }
    ));
    files::MOVE_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(|from, to| {
            if from.file_name().unwrap() == "state.db-wal" {
                return Err(std::io::ErrorKind::PermissionDenied.into());
            }
            fs::rename(from, to)
        }));
    });
    let interrupted = SqliteStateStore::start_empty_after(&dir.0, NOW, &refusal);
    files::MOVE_HOOK.with(|hook| *hook.borrow_mut() = None);
    assert!(matches!(interrupted, Err(StateError::Unavailable(_))));
    let restored = Dir::new("independently-healthy-light-workspace");
    seeded(&restored);
    raw(&restored)
        .execute(
            "INSERT OR REPLACE INTO device_settings (id, value) VALUES ('theme', 'light')",
            [],
        )
        .unwrap();
    drop(SqliteStateStore::open_at(&restored.0, NOW).unwrap());
    let healthy = fs::read(restored.db()).unwrap();
    fs::write(dir.db(), &healthy).unwrap();
    let journal = fs::read(dir.0.join("state.db.quarantine")).unwrap();
    let names = dir.names();
    let retried = SqliteStateStore::start_empty_after(&dir.0, NOW + 10, &refusal);
    assert!(
        retried.is_err(),
        "an old choice must not move the healthy restoration"
    );
    assert_eq!(dir.names(), names);
    assert_eq!(fs::read(dir.db()).unwrap(), healthy);
    assert_eq!(fs::read(dir.0.join("state.db-wal")).unwrap(), wal);
    assert_eq!(
        fs::read(dir.0.join("state.db.quarantine")).unwrap(),
        journal
    );

    let fresh_refusal = open_err(&dir);
    let choice = SqliteStateStore::recovery_choice(&dir.0, &fresh_refusal);
    if let Ok(choice) = choice {
        assert!(
            SqliteStateStore::start_empty_for_choice(&dir.0, NOW + 20, &choice).is_err(),
            "a fresh choice must also leave an independently healthy restoration alone"
        );
    }
    assert_eq!(fs::read(dir.db()).unwrap(), healthy);
    assert_eq!(fs::read(dir.0.join("state.db-wal")).unwrap(), wal);
    assert_eq!(
        fs::read(dir.0.join("state.db.quarantine")).unwrap(),
        journal
    );

    fs::write(dir.db(), garbage()).unwrap();
    let refusal = open_err(&dir);
    let choice = SqliteStateStore::recovery_choice(&dir.0, &refusal).unwrap();
    let recovered = SqliteStateStore::start_empty_for_choice(&dir.0, NOW + 30, &choice).unwrap();
    assert!(
        recovered.notice.is_some(),
        "a damaged replacement remains recoverable"
    );
}

#[test]
fn review_a_phase_two_installed_database_never_opens_with_an_unexplained_wal() {
    let dir = Dir::new("installed-phase-two-unexplained-wal");
    seeded(&dir);
    let source = raw(&dir);
    source.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; INSERT OR REPLACE INTO device_settings (id, value) VALUES ('theme', 'foreign');").unwrap();
    let wal = fs::read(dir.0.join("state.db-wal")).unwrap();
    drop(source);
    fs::remove_file(dir.db()).unwrap();
    seeded(&dir);
    write_record(&dir, 2, &[]);
    let database = fs::read(dir.db()).unwrap();
    let journal = fs::read(dir.0.join("state.db.quarantine")).unwrap();
    fs::write(dir.0.join("state.db-wal"), &wal).unwrap();
    let result = SqliteStateStore::open_at(&dir.0, NOW + 1);
    assert!(
        result.is_err(),
        "an unexplained sidecar must not supply settings to the installed database"
    );
    assert_eq!(fs::read(dir.db()).unwrap(), database);
    assert_eq!(fs::read(dir.0.join("state.db-wal")).unwrap(), wal);
    assert_eq!(
        fs::read(dir.0.join("state.db.quarantine")).unwrap(),
        journal
    );
}

#[test]
fn review_a_phase_two_notice_never_lists_a_database_with_a_foreign_sidecar() {
    check_finished_archive_sidecar("phase-two");
}

#[test]
fn review_an_oversize_legacy_archive_is_not_copied_to_resolve_a_sidecar_collision() {
    let dir = Dir::new("oversize-legacy-archive-sidecar");
    let (_, foreign_wal) = archived_in_phase_two(&dir, false);
    let fresh = Dir::new("oversize-legacy-archive-active");
    drop(open(&fresh));
    fs::copy(fresh.db(), dir.db()).unwrap();
    write_record(&dir, 2, &[preserved(&dir, "")]);
    let oversized = files::MAX_COPY_DB_BYTES + 1;
    fs::OpenOptions::new()
        .write(true)
        .open(preserved(&dir, ""))
        .unwrap()
        .set_len(oversized)
        .unwrap();
    fs::write(preserved(&dir, "-wal"), &foreign_wal).unwrap();
    let journal = fs::read(dir.0.join("state.db.quarantine")).unwrap();
    let database = fs::read(dir.db()).unwrap();
    let archive_names: Vec<_> = dir
        .names()
        .into_iter()
        .filter(|name| name.starts_with("state.db.broken-"))
        .collect();
    let opened = SqliteStateStore::open_at(&dir.0, NOW).unwrap();
    assert_ne!(opened.notice.unwrap().warnings, Vec::<String>::new());
    assert_eq!(fs::metadata(preserved(&dir, "")).unwrap().len(), oversized);
    assert_eq!(fs::read(preserved(&dir, "-wal")).unwrap(), foreign_wal);
    assert_eq!(fs::read(dir.db()).unwrap(), database);
    let kept: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.0.join("state.db.quarantine")).unwrap()).unwrap();
    let before: serde_json::Value = serde_json::from_slice(&journal).unwrap();
    assert_eq!(kept["paths"], before["paths"]);
    assert_eq!(kept["time"], before["time"]);
    assert_eq!(kept["phase"], 3);
    let after: Vec<_> = dir
        .names()
        .into_iter()
        .filter(|name| name.starts_with("state.db.broken-"))
        .collect();
    assert_eq!(
        after, archive_names,
        "an oversize archive must never be copied"
    );
    futures_block(opened.store.put_setting("theme".into(), "light".into())).unwrap();
}

#[test]
fn review_a_phase_three_notice_never_lists_a_database_with_a_foreign_sidecar() {
    check_finished_archive_sidecar("phase-three");
}

#[test]
fn review_a_legacy_phase_two_notice_never_lists_a_database_with_a_foreign_sidecar() {
    check_finished_archive_sidecar("legacy");
}

#[test]
fn review_a_later_quarantine_never_lists_an_earlier_database_with_a_foreign_sidecar() {
    check_finished_archive_sidecar("later-quarantine");
}

#[test]
fn review_legacy_journal_naming_a_listed_database_refuses_competing_wals() {
    let dir = Dir::new("listed-database-competing-wals");
    partial_archive_with_distinct_wals(&dir);
    write_record(&dir, 1, &[preserved(&dir, "")]);
    let before = file_image(&dir);
    let refusal = open_err(&dir);
    assert!(matches!(refusal, StateError::Quarantine(_)), "{refusal:?}");
    assert_eq!(file_image(&dir), before);
    for now in [NOW + 10, NOW + 20] {
        let error = SqliteStateStore::start_empty_after(&dir.0, now, &refusal).unwrap_err();
        assert!(matches!(error, StateError::Quarantine(_)), "{error:?}");
        let reason = error.to_string();
        for name in [
            format!("state.db.broken-{STAMP}"),
            format!("state.db.broken-{STAMP}-wal"),
            "state.db-wal".into(),
            "state.db".into(),
        ] {
            assert!(reason.contains(&name), "{reason}");
        }
        assert_eq!(file_image(&dir), before);
    }
}

fn newer_phase_one_missing_wal(replacement: bool) -> Dir {
    let dir = Dir::new("newer-schema-partial-wal");
    let (_, foreign_wal) = partial_archive_with_distinct_wals(&dir);
    fs::remove_file(preserved(&dir, "-wal")).unwrap();
    fs::rename(preserved(&dir, ""), dir.db()).unwrap();
    files::begin(&dir.0, NOW, vec![]).unwrap();
    if replacement {
        fs::write(dir.0.join("state.db-wal"), &foreign_wal).unwrap();
    } else {
        fs::rename(
            dir.0.join("state.db-wal"),
            dir.0.join("original-wal-kept-elsewhere"),
        )
        .unwrap();
    }
    dir
}

#[test]
fn review_newer_schema_with_partial_archive_warns_before_consent() {
    for replacement in [false, true] {
        let dir = newer_phase_one_missing_wal(replacement);
        let refusal = open_err(&dir);
        let shown = refusal.to_string();
        assert!(
            shown.contains("Committed changes may be missing"),
            "{replacement}: {shown}"
        );
        assert!(
            shown.contains(&format!("state.db.broken-{STAMP}")),
            "{replacement}: {shown}"
        );
        assert!(
            shown.contains(&format!("state.db.broken-{STAMP}-wal")),
            "{replacement}: {shown}"
        );
        if replacement {
            assert!(shown.contains("state.db-wal"), "{replacement}: {shown}");
        }
        let choice = SqliteStateStore::recovery_choice(&dir.0, &refusal)
            .unwrap_or_else(|why| panic!("{replacement}: {why:?}"));
        let opened = SqliteStateStore::start_empty_for_choice(&dir.0, NOW + 10, &choice)
            .unwrap_or_else(|why| panic!("{replacement}: {why:?}"));
        drop(opened.store);
        for now in [NOW + 10, NOW + 20, NOW + 30] {
            let reopened = SqliteStateStore::open_at(&dir.0, now).unwrap();
            let notice = reopened.notice.unwrap();
            let shown = notice.warnings.join(" ");
            assert!(
                shown.contains("Committed changes may be missing"),
                "{replacement} at {now}: {notice:?}"
            );
            assert!(
                shown.contains(&format!("state.db.broken-{STAMP}-wal")),
                "{replacement} at {now}: {notice:?}"
            );
            for name in &notice.files {
                if name.ends_with("-wal")
                    || (name.starts_with("state.db.broken-") && !name.ends_with("-shm"))
                {
                    assert!(shown.contains(name), "{replacement} at {now}: {notice:?}");
                }
            }
            if replacement {
                assert!(
                    shown.contains("separate") && shown.contains("-wal"),
                    "{replacement}: {notice:?}"
                );
            }
            futures_block(reopened.store.put_setting("theme".into(), "light".into())).unwrap();
            drop(reopened.store);
        }
    }
}

#[test]
fn review_phase_two_legacy_journal_persists_verified_proofs_before_a_fresh_database() {
    let dir = Dir::new("phase-two-legacy-proofs");
    let (_, foreign_wal) = archived_in_phase_two(&dir, true);
    fs::remove_file(preserved(&dir, "-shm")).unwrap();
    write_record(&dir, 2, &[preserved(&dir, ""), preserved(&dir, "-wal")]);
    let first = SqliteStateStore::open_at(&dir.0, NOW + 1).unwrap();
    drop(first.store);
    fs::write(preserved(&dir, "-wal"), &foreign_wal).unwrap();
    for now in [NOW + 2, NOW + 3] {
        let opened = SqliteStateStore::open_at(&dir.0, now).unwrap();
        let shown = format!("{:?}", opened.notice.unwrap());
        assert!(
            shown.contains("Committed changes may be missing"),
            "{shown}"
        );
        assert!(
            shown.contains(&format!("state.db.broken-{STAMP}-wal")),
            "{shown}"
        );
        futures_block(opened.store.put_setting("theme".into(), "light".into())).unwrap();
        drop(opened.store);
    }
}

fn check_finished_archive_sidecar(stage: &str) {
    let dir = Dir::new("finished-archive-foreign-sidecar");
    let (_, foreign_wal) = archived_in_phase_two(&dir, false);
    let fresh = Dir::new("finished-archive-active-database");
    drop(open(&fresh));
    fs::copy(fresh.db(), dir.db()).unwrap();
    if stage == "legacy" {
        write_record(&dir, 2, &[preserved(&dir, "")]);
    } else if stage != "phase-two" {
        drop(SqliteStateStore::open_at(&dir.0, NOW + 1).unwrap());
    }
    if stage == "later-quarantine" {
        fs::write(dir.db(), garbage()).unwrap();
        drop(SqliteStateStore::open_at(&dir.0, NOW + 5).unwrap());
    }
    let injected = preserved(&dir, "-wal");
    fs::write(&injected, &foreign_wal).unwrap();
    let recovered = match SqliteStateStore::open_at(&dir.0, NOW + 10) {
        Ok(opened) => opened,
        Err(refusal) => SqliteStateStore::start_empty_after(&dir.0, NOW + 20, &refusal).unwrap(),
    };
    let notice = recovered.notice.unwrap();
    let mut readings = Vec::new();
    for name in &notice.files {
        if !name.starts_with("state.db.broken-") || name.ends_with("-wal") || name.ends_with("-shm")
        {
            continue;
        }
        let path = dir.0.join(name);
        if fs::read(&path).unwrap() == garbage() {
            continue;
        }
        readings.push(number_and_theme(path));
    }
    assert_eq!(
        readings,
        [(1, "dark".to_owned())],
        "{stage}: every listed archive must open independently with its own data"
    );
    assert_eq!(
        fs::read(injected).unwrap(),
        foreign_wal,
        "{stage}: reading the notice must leave the unrelated WAL intact"
    );
}

#[test]
fn review_a_legacy_resume_records_the_contents_of_the_unmoved_wal() {
    let dir = Dir::new("legacy-resume-in-place-wal");
    let (_, foreign_wal) = partial_archive_with_distinct_wals(&dir);
    fs::remove_file(preserved(&dir, "-wal")).unwrap();
    write_record(&dir, 1, &[]);
    let record = files::read_record(&dir.0).unwrap().unwrap();
    interrupt_archive(&dir, record, "state.db-wal");
    let journal = fs::read(dir.0.join("state.db.quarantine")).unwrap();
    let database = fs::read(preserved(&dir, "")).unwrap();
    fs::write(dir.0.join("state.db-wal"), &foreign_wal).unwrap();
    let result = SqliteStateStore::open_at(&dir.0, NOW + 10);
    assert!(
        result.is_err(),
        "the frozen legacy resume must detect an in-place WAL replacement"
    );
    assert_eq!(fs::read(dir.0.join("state.db-wal")).unwrap(), foreign_wal);
    assert_eq!(fs::read(preserved(&dir, "")).unwrap(), database);
    assert_eq!(
        fs::read(dir.0.join("state.db.quarantine")).unwrap(),
        journal
    );
}

#[test]
fn review_a_legacy_resume_keeps_the_database_and_wal_paired_after_a_collision() {
    let dir = Dir::new("legacy-resume-shm-collision");
    partial_archive_with_distinct_wals(&dir);
    fs::remove_file(preserved(&dir, "-wal")).unwrap();
    write_record(&dir, 1, &[]);
    let record = files::read_record(&dir.0).unwrap().unwrap();
    interrupt_archive(&dir, record, "state.db-wal");
    fs::write(preserved(&dir, "-shm"), b"foreign archived shm").unwrap();
    let refusal = open_err(&dir);
    let opened = SqliteStateStore::start_empty_after(&dir.0, NOW + 10, &refusal).unwrap();
    let notice = opened.notice.unwrap();
    let databases: Vec<_> = notice
        .files
        .iter()
        .filter(|name| {
            name.starts_with("state.db.broken-")
                && !name.ends_with("-wal")
                && !name.ends_with("-shm")
        })
        .collect();
    assert_eq!(
        databases.len(),
        1,
        "the legacy database must remain listed with its own WAL: {:?}",
        notice.files
    );
    assert_eq!(
        number_and_theme(dir.0.join(databases[0])),
        (2, "dark".to_owned())
    );
    assert_eq!(
        fs::read(preserved(&dir, "-shm")).unwrap(),
        b"foreign archived shm"
    );
}

#[test]
fn review_a_fresh_choice_recovers_after_both_archived_databases_are_moved_out() {
    let dir = Dir::new("moved-archive-origin-and-copy");
    let (original, foreign_wal) = partial_archive_with_distinct_wals(&dir);
    fs::remove_file(preserved(&dir, "-wal")).unwrap();
    fs::rename(preserved(&dir, ""), dir.db()).unwrap();
    let first = files::begin(&dir.0, NOW, vec![]).unwrap();
    interrupt_archive(&dir, first, "state.db-shm");
    fs::write(dir.db(), original).unwrap();
    fs::write(dir.0.join("state.db-wal"), foreign_wal).unwrap();
    let previous = files::read_record(&dir.0).unwrap().unwrap();
    let second = files::retarget(&dir.0, NOW + 10, &previous, previous.paths.clone()).unwrap();
    interrupt_archive(&dir, second, "state.db-wal");
    let pending = files::read_record(&dir.0).unwrap().unwrap();
    let copied = pending
        .paths
        .iter()
        .find(|name| !name.ends_with("-wal") && !name.ends_with("-shm"))
        .unwrap();
    assert_eq!(
        number_and_theme(preserved(&dir, "")),
        (2, "dark".to_owned())
    );
    assert_eq!(number_and_theme(copied), (2, "dark".to_owned()));
    let moved = Dir::new("archives-moved-outside-recovery");
    fs::create_dir_all(&moved.0).unwrap();
    fs::rename(preserved(&dir, ""), moved.0.join("original.db")).unwrap();
    fs::rename(copied, moved.0.join("copy.db")).unwrap();
    let before: Vec<_> = ["original.db", "copy.db"]
        .into_iter()
        .map(|name| (name, fs::read(moved.0.join(name)).unwrap()))
        .collect();
    let refusal = open_err(&dir);
    let opened = SqliteStateStore::start_empty_after(&dir.0, NOW + 20, &refusal).unwrap();
    futures_block(opened.store.put_setting("theme".into(), "usable".into())).unwrap();
    futures_block(opened.store.make_durable()).unwrap();
    assert_eq!(
        futures_block(opened.store.setting("theme".into())).unwrap(),
        Some("usable".into())
    );
    for (name, bytes) in before {
        assert_eq!(fs::read(moved.0.join(name)).unwrap(), bytes);
    }
}

#[test]
fn a_healthy_phase_two_replacement_requires_reopening_instead_of_an_old_reset_choice() {
    let dir = Dir::new("phase-two-healthy-choice");
    seeded(&dir);
    let healthy = fs::read(dir.db()).unwrap();
    raw(&dir).pragma_update(None, "user_version", 999).unwrap();
    write_record(&dir, 2, &[]);
    let expected = open_err(&dir);
    assert!(matches!(expected, StateError::NewerVersion { .. }));
    fs::write(dir.db(), &healthy).unwrap();
    let journal = fs::read(dir.0.join("state.db.quarantine")).unwrap();
    let names = dir.names();
    for now in [NOW + 10, NOW + 11] {
        let error = SqliteStateStore::start_empty_after(&dir.0, now, &expected).unwrap_err();
        assert!(matches!(error, StateError::Unavailable(_)), "{error:?}");
        assert!(error.to_string().contains("reopen"), "{error:?}");
        assert_eq!(dir.names(), names);
        assert_eq!(fs::read(dir.db()).unwrap(), healthy);
        assert_eq!(
            fs::read(dir.0.join("state.db.quarantine")).unwrap(),
            journal
        );
    }
    let reopened = open(&dir);
    assert_eq!(futures_block(reopened.store.workspaces()).unwrap().len(), 1);
}

#[test]
fn a_failed_retarget_flush_keeps_the_original_set_and_a_resumable_journal() {
    for flush in [1, 2, 3] {
        let dir = Dir::new("retarget-flush");
        fs::create_dir_all(&dir.0).unwrap();
        fs::write(dir.db(), garbage()).unwrap();
        fs::write(dir.0.join("state.db-wal"), b"remaining WAL").unwrap();
        let previous = files::begin(&dir.0, NOW, vec![]).unwrap();
        let original = fs::read(dir.0.join("state.db.quarantine")).unwrap();
        fs::rename(dir.db(), preserved(&dir, "")).unwrap();
        fs::write(preserved(&dir, "-wal"), b"foreign archive").unwrap();
        fail_flush_number(flush);
        let result = files::retarget(&dir.0, NOW + 10, &previous, vec![]);
        clear_flush_hook();
        assert!(
            matches!(result, Err(StateError::Unavailable(_))),
            "{result:?}"
        );
        assert_eq!(fs::read(preserved(&dir, "")).unwrap(), garbage());
        assert_eq!(
            fs::read(dir.0.join("state.db-wal")).unwrap(),
            b"remaining WAL"
        );
        assert_eq!(
            fs::read(preserved(&dir, "-wal")).unwrap(),
            b"foreign archive"
        );
        if flush < 3 {
            assert_eq!(
                fs::read(dir.0.join("state.db.quarantine")).unwrap(),
                original
            );
        }
        let opened = SqliteStateStore::start_empty(&dir.0, NOW + 20).unwrap();
        let notice = opened.notice.unwrap();
        let stamp = if flush < 3 {
            "20261201T000020Z"
        } else {
            "20261201T000010Z"
        };
        assert!(notice.files.contains(&format!("state.db.broken-{stamp}")));
        assert!(
            notice
                .files
                .contains(&format!("state.db.broken-{stamp}-wal"))
        );
        assert_eq!(
            fs::read(dir.0.join(format!("state.db.broken-{stamp}-wal"))).unwrap(),
            b"remaining WAL"
        );
    }
}

#[test]
fn the_notice_lists_only_names_that_exist_in_the_folder() {
    let dir = Dir::new("notice-filter");
    seeded(&dir);
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.0.join(format!("state.db.broken-{STAMP}")), garbage()).unwrap();
    write_record(
        &dir,
        3,
        &[
            preserved(&dir, ""),
            preserved(&dir, "-wal"),
            "/etc/passwd".into(),
            "../../elsewhere/secret".into(),
        ],
    );
    drop(open(&dir));
    let opened = open(&dir);
    let notice = opened.notice.unwrap();
    assert_eq!(
        notice.files,
        [
            format!("state.db.broken-{STAMP}"),
            format!("state.db.broken-{STAMP}-wal"),
        ]
    );
    assert!(
        notice.warnings.iter().any(|warning| {
            warning.contains(&format!("state.db.broken-{STAMP}-wal"))
                && warning.contains("is missing at this path")
        }),
        "{notice:?}"
    );
    assert!(
        !notice
            .files
            .iter()
            .any(|name| name.contains("passwd") || name.contains("secret"))
    );
}

#[test]
fn a_stray_creation_file_is_removed_when_no_record_exists() {
    let dir = Dir::new("stray");
    seeded(&dir);
    for suffix in ["", "-wal", "-shm"] {
        fs::write(dir.0.join(format!("state.db.creating{suffix}")), b"half").unwrap();
    }
    let opened = open(&dir);
    assert!(opened.notice.is_none());
    assert!(
        dir.names().iter().all(|n| !n.contains("creating")),
        "{:?}",
        dir.names()
    );
    assert_eq!(futures_block(opened.store.workspaces()).unwrap().len(), 1);
}

// Security and bounds.

#[cfg(unix)]
fn mode(path: &std::path::Path) -> u32 {
    use std::os::unix::fs::PermissionsExt as _;
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[cfg(unix)]
#[test]
fn the_folder_is_private_and_every_file_the_store_creates_is_0600() {
    let dir = Dir::new("modes");
    let nested = Dir(dir.0.join("a").join("b"));
    let opened = SqliteStateStore::open_at(&nested.0, NOW).unwrap();
    futures_block(opened.store.save_workspace(empty("w1"))).unwrap();
    assert_eq!(mode(&nested.0), 0o700);
    for name in ["state.db", "state.db-wal", "state.db.lock"] {
        assert_eq!(mode(&nested.0.join(name)), 0o600, "{name}");
    }
    drop(opened);

    let damaged = Dir::new("modes-quarantine");
    fs::create_dir_all(&damaged.0).unwrap();
    fs::write(damaged.db(), garbage()).unwrap();
    let opened = open(&damaged);
    assert!(opened.notice.is_some());
    for name in ["state.db", "state.db.quarantine", "state.db.lock"] {
        assert_eq!(mode(&damaged.0.join(name)), 0o600, "{name}");
    }
}

#[cfg(unix)]
#[test]
fn a_planted_link_at_a_temporary_name_never_receives_a_write() {
    use std::os::unix::fs::symlink;

    let dir = Dir::new("link-tmp");
    fs::create_dir_all(&dir.0).unwrap();
    let victim = dir.0.join("victim");
    fs::write(&victim, b"precious").unwrap();
    symlink(&victim, dir.0.join("state.db.quarantine.tmp")).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    let opened = open(&dir);
    assert!(opened.notice.is_some(), "the quarantine still ends");
    assert_eq!(fs::read(&victim).unwrap(), b"precious");
    drop(opened);

    let dir = Dir::new("link-creating");
    fs::create_dir_all(&dir.0).unwrap();
    let victim = dir.0.join("victim");
    fs::write(&victim, b"precious").unwrap();
    fs::write(dir.0.join(format!("state.db.broken-{STAMP}")), garbage()).unwrap();
    write_record(&dir, 2, &[preserved(&dir, "")]);
    symlink(&victim, dir.0.join("state.db.creating")).unwrap();
    let opened = open(&dir);
    assert!(opened.notice.is_some());
    assert_eq!(fs::read(&victim).unwrap(), b"precious");
}

#[cfg(unix)]
#[test]
fn a_link_at_a_store_name_is_refused() {
    use std::os::unix::fs::symlink;

    for name in [
        "state.db",
        "state.db.lock",
        "state.db.quarantine",
        "state.db-wal",
    ] {
        let dir = Dir::new("link-refused");
        fs::create_dir_all(&dir.0).unwrap();
        let victim = dir.0.join("victim");
        fs::write(&victim, b"precious").unwrap();
        symlink(&victim, dir.0.join(name)).unwrap();
        let error = open_err(&dir);
        assert!(
            matches!(error, StateError::Unavailable(_)),
            "{name}: {error:?}"
        );
        assert!(error.to_string().contains(name), "{error}");
        assert_eq!(fs::read(&victim).unwrap(), b"precious", "{name}");
    }
}

/// SQLite's no-follow flag refuses a link anywhere in the path. A config
/// folder below a linked one (macOS's `/var`, a linked `/home`) still opens,
/// keeps its notice in the folder as given, and refuses a link at its own
/// names.
#[cfg(unix)]
#[test]
fn a_folder_below_a_link_opens_and_still_refuses_a_link_at_its_names() {
    use std::os::unix::fs::symlink;

    let real = Dir::new("below-link-real");
    let alias = Dir::new("below-link-alias");
    fs::create_dir_all(&real.0).unwrap();
    symlink(&real.0, &alias.0).unwrap();
    let given = alias.0.join("config");
    drop(SqliteStateStore::open_at(&given, NOW).unwrap());
    assert!(real.0.join("config/state.db").is_file());
    let reopened = SqliteStateStore::open_at(&given, NOW).unwrap();
    assert!(reopened.notice.is_none());
    drop(reopened);

    // A damaged file is set aside and a fresh one made through the same path.
    fs::write(given.join("state.db"), garbage()).unwrap();
    for suffix in ["-wal", "-shm"] {
        let _ = fs::remove_file(given.join(format!("state.db{suffix}")));
    }
    let notice = SqliteStateStore::open_at(&given, NOW)
        .unwrap()
        .notice
        .unwrap();
    assert_eq!(notice.folder, given.display().to_string());
    assert!(
        real.0
            .join(format!("config/state.db.broken-{STAMP}"))
            .is_file()
    );

    let victim = real.0.join("victim");
    fs::write(&victim, b"precious").unwrap();
    let linked = alias.0.join("linked");
    fs::create_dir(&linked).unwrap();
    symlink(&victim, linked.join("state.db")).unwrap();
    assert!(matches!(
        SqliteStateStore::open_at(&linked, NOW),
        Err(StateError::Unavailable(_))
    ));
    // The open itself refuses it too, past the earlier name checks.
    assert!(super::connect(&linked.join("state.db")).is_err());
    assert_eq!(fs::read(&victim).unwrap(), b"precious");

    // A config folder that is itself a link is the user's choice and opens.
    let folder = Dir::new("linked-folder");
    symlink(real.0.join("config"), &folder.0).unwrap();
    drop(SqliteStateStore::open_at(&folder.0, NOW).unwrap());
}

#[test]
fn a_second_open_of_one_folder_is_refused_as_in_use() {
    let dir = Dir::new("lock");
    let first = open(&dir);
    assert_eq!(open_err(&dir), StateError::InUse);
    assert_eq!(
        SqliteStateStore::start_empty(&dir.0, NOW).unwrap_err(),
        StateError::InUse
    );
    let from_thread = {
        let path = dir.0.clone();
        std::thread::spawn(move || SqliteStateStore::open_at(&path, NOW).map(|_| ()))
            .join()
            .unwrap()
    };
    assert_eq!(from_thread, Err(StateError::InUse));
    drop(first);
    assert!(
        SqliteStateStore::open_at(&dir.0, NOW).is_ok(),
        "the lock is released"
    );
}

#[cfg(unix)]
#[test]
fn a_move_that_stopped_between_the_link_and_the_removal_finishes() {
    let dir = Dir::new("half-move");
    fs::create_dir_all(&dir.0).unwrap();
    write_record(&dir, 1, &[]);
    fs::write(dir.db(), garbage()).unwrap();
    fs::hard_link(dir.db(), dir.0.join(format!("state.db.broken-{STAMP}"))).unwrap();
    let opened = open(&dir);
    assert_eq!(
        opened.notice.unwrap().files,
        [format!("state.db.broken-{STAMP}")]
    );
    assert_eq!(
        fs::read(dir.0.join(format!("state.db.broken-{STAMP}"))).unwrap(),
        garbage()
    );
}

#[test]
fn a_move_never_replaces_a_file() {
    let dir = Dir::new("no-replace");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.0.join("a"), b"a").unwrap();
    fs::write(dir.0.join("b"), b"b").unwrap();
    let error = files::move_no_replace(&dir.0.join("a"), &dir.0.join("b")).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(dir.0.join("b")).unwrap(), b"b");
    files::move_no_replace(&dir.0.join("a"), &dir.0.join("c")).unwrap();
    assert!(!dir.0.join("a").exists());
    assert_eq!(fs::read(dir.0.join("c")).unwrap(), b"a");
}

fn hostile(dir: &Dir, sql: &str) {
    seeded(dir);
    let conn = Connection::open(dir.db()).unwrap();
    conn.execute_batch(sql).unwrap();
}

#[test]
fn a_file_with_a_view_a_trigger_or_an_extra_object_is_quarantined() {
    for (name, sql) in [
        ("view", "CREATE VIEW v AS SELECT 1"),
        (
            "trigger",
            "CREATE TRIGGER t AFTER INSERT ON device_settings BEGIN DELETE FROM sessions; END",
        ),
        ("table", "CREATE TABLE extra (x)"),
        (
            "index",
            "CREATE INDEX extra_index ON device_settings (value)",
        ),
    ] {
        let dir = Dir::new(&format!("hostile-{name}"));
        hostile(&dir, sql);
        let opened = open(&dir);
        assert!(opened.notice.is_some(), "{name}");
        assert_eq!(
            futures_block(opened.store.workspaces()).unwrap().len(),
            0,
            "{name}"
        );
        let kept = Connection::open(dir.0.join(format!("state.db.broken-{STAMP}"))).unwrap();
        let objects = schema::objects(&kept).unwrap();
        assert!(
            objects.iter().any(|(_, n, _)| n == "workspaces"),
            "{name}: kept whole"
        );
    }
}

#[test]
fn the_connection_is_hardened() {
    let dir = Dir::new("harden");
    drop(open(&dir));
    let conn = super::connect(&dir.db()).ok().unwrap();
    let flag = |pragma: &str| -> i64 { conn.query_row(pragma, [], |r| r.get(0)).unwrap() };
    assert_eq!(flag("PRAGMA trusted_schema"), 0);
    assert_eq!(flag("PRAGMA cell_size_check"), 1);
    assert_eq!(flag("PRAGMA foreign_keys"), 1);
    let pages = flag("PRAGMA max_page_count");
    let page_size = flag("PRAGMA page_size");
    assert_eq!(pages * page_size, schema::MAX_DB_BYTES);
    assert!(
        conn.db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_DEFENSIVE)
            .unwrap()
    );
}

#[test]
fn a_runaway_statement_is_interrupted_and_the_writer_keeps_working() {
    let dir = Dir::new("runaway");
    let opened = open(&dir);
    opened
        .store
        .set_job_budget(std::time::Duration::from_millis(200));
    let started = Instant::now();
    let result = futures_block(opened.store.run(|conn| {
        db_count(conn, "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) SELECT COUNT(*) FROM c")
    }));
    assert!(
        matches!(result, Err(StateError::Unavailable(_))),
        "{result:?}"
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    futures_block(opened.store.save_workspace(empty("after"))).unwrap();
}

fn db_count(conn: &Connection, sql: &str) -> Result<i64, StateError> {
    conn.query_row(sql, [], |r| r.get(0))
        .map_err(|e| files::state_error(&e))
}

#[test]
fn a_full_queue_fails_with_busy_at_once() {
    let dir = Dir::new("busy");
    let opened = open(&dir);
    let store = opened.store;
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let blocker = store.run(move |_| {
        started_tx.send(()).unwrap();
        let _ = release_rx.recv();
        Ok(())
    });
    started_rx.recv().unwrap();
    let queued: Vec<_> = (0..super::QUEUE_JOBS)
        .map(|i| {
            store.put_setting(
                format!("k{}", i % tauminus_app::state::MAX_SETTINGS),
                "v".into(),
            )
        })
        .collect();
    let refused = futures_block(store.put_setting("one-more".into(), "v".into()));
    assert_eq!(refused, Err(StateError::Busy));
    let refused_read = futures_block(store.workspaces());
    assert_eq!(refused_read, Err(StateError::Busy), "reads share the queue");
    release_tx.send(()).unwrap();
    futures_block(async {
        blocker.await.unwrap();
        for call in queued {
            call.await.unwrap();
        }
    });
    assert_eq!(
        futures_block(store.settings()).unwrap().len(),
        tauminus_app::state::MAX_SETTINGS
    );
}

fn raw(dir: &Dir) -> Connection {
    Connection::open(dir.db()).unwrap()
}

#[test]
fn a_value_over_its_bound_in_the_file_is_an_error_not_a_load() {
    let dir = Dir::new("over");
    seeded(&dir);
    {
        let conn = raw(&dir);
        conn.execute(
            "INSERT INTO tabs (id, workspace_id, position, title) VALUES ('t', 'w1', 0, ?1)",
            [&"x".repeat(2048)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO device_settings VALUES ('big', ?1)",
            [&"x".repeat(20_000)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pane_trees VALUES ('t', ?1)",
            [&"x".repeat(70_000)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO device_layouts VALUES ('phone', ?1)",
            [&"x".repeat(70_000)],
        )
        .unwrap();
    }
    let opened = open(&dir);
    let store = &opened.store;
    assert!(matches!(
        futures_block(store.all_tabs()),
        Err(StateError::Corrupt(_))
    ));
    assert!(matches!(
        futures_block(store.tabs("w1".into())),
        Err(StateError::Corrupt(_))
    ));
    assert!(matches!(
        futures_block(store.setting("big".into())),
        Err(StateError::Corrupt(_))
    ));
    assert!(matches!(
        futures_block(store.settings()),
        Err(StateError::Corrupt(_))
    ));
    assert!(matches!(
        futures_block(store.pane_tree("t".into())),
        Err(StateError::Corrupt(_))
    ));
    assert!(matches!(
        futures_block(store.layout(tauminus_app::state::DeviceClass::Phone)),
        Err(StateError::Corrupt(_))
    ));
}

#[test]
fn a_list_with_more_rows_than_its_cap_is_refused() {
    let dir = Dir::new("rows-over");
    seeded(&dir);
    {
        let mut conn = raw(&dir);
        let tx = conn.transaction().unwrap();
        for i in 0..=tauminus_app::state::MAX_SETTINGS {
            tx.execute(
                "INSERT INTO device_settings VALUES (?1, 'v')",
                [format!("k{i:05}")],
            )
            .unwrap();
        }
        for i in 0..=tauminus_app::state::MAX_TABS {
            tx.execute(
                "INSERT INTO tabs (id, workspace_id, position, title) VALUES (?1, 'w1', 0, 't')",
                [format!("t{i:05}")],
            )
            .unwrap();
        }
        for i in 0..=tauminus_app::state::MAX_WORKSPACES {
            tx.execute(
                "INSERT OR IGNORE INTO workspaces (id, name, position) VALUES (?1, 'n', 0)",
                [format!("w{i:03}")],
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }
    let opened = open(&dir);
    let store = &opened.store;
    assert!(matches!(
        futures_block(store.settings()),
        Err(StateError::Limit { .. })
    ));
    assert!(matches!(
        futures_block(store.all_tabs()),
        Err(StateError::Limit { .. })
    ));
    assert!(matches!(
        futures_block(store.workspaces()),
        Err(StateError::Limit { .. })
    ));
}

// Review round: identity, foreign files, admission, startup budgets.

#[cfg(unix)]
#[test]
fn an_archive_name_that_links_to_the_active_file_is_not_a_finished_move() {
    use std::os::unix::fs::symlink;

    let dir = Dir::new("archive-symlink");
    fs::create_dir_all(&dir.0).unwrap();
    write_record(&dir, 1, &[]);
    fs::write(dir.db(), garbage()).unwrap();
    let archive = dir.0.join(format!("state.db.broken-{STAMP}"));
    symlink(dir.db(), &archive).unwrap();
    let error = open_err(&dir);
    assert!(matches!(error, StateError::Quarantine(_)), "{error:?}");
    assert_eq!(
        fs::read(dir.db()).unwrap(),
        garbage(),
        "the active file stays"
    );
    assert!(
        fs::symlink_metadata(&archive)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    // A dangling link at the archive name is a collision too, not free.
    fs::remove_file(&archive).unwrap();
    symlink(dir.0.join("nowhere"), &archive).unwrap();
    assert!(matches!(open_err(&dir), StateError::Quarantine(_)));
    assert_eq!(fs::read(dir.db()).unwrap(), garbage());
}

#[test]
fn two_distinct_files_under_both_names_are_a_collision_not_a_finished_move() {
    // Platform neutral: where no hard link is made, this is the only way
    // both names can exist, and recovery must keep both.
    let dir = Dir::new("both-distinct");
    fs::create_dir_all(&dir.0).unwrap();
    write_record(&dir, 1, &[]);
    fs::write(dir.db(), garbage()).unwrap();
    fs::write(dir.0.join(format!("state.db.broken-{STAMP}")), b"older").unwrap();
    assert!(matches!(open_err(&dir), StateError::Quarantine(_)));
    assert_eq!(fs::read(dir.db()).unwrap(), garbage());
    assert_eq!(
        fs::read(dir.0.join(format!("state.db.broken-{STAMP}"))).unwrap(),
        b"older"
    );
}

#[test]
fn a_table_named_like_sqlites_own_does_not_pass_as_one() {
    let dir = Dir::new("sqlitedata");
    fs::create_dir_all(&dir.0).unwrap();
    {
        let conn = Connection::open(dir.db()).unwrap();
        conn.execute_batch(
            "CREATE TABLE sqlitedata (x TEXT); INSERT INTO sqlitedata VALUES ('theirs');",
        )
        .unwrap();
    }
    let original = fs::read(dir.db()).unwrap();
    let opened = open(&dir);
    assert!(opened.notice.is_some(), "a foreign file is quarantined");
    assert_eq!(futures_block(opened.store.workspaces()).unwrap().len(), 0);
    assert_eq!(
        fs::read(dir.0.join(format!("state.db.broken-{STAMP}"))).unwrap(),
        original,
        "the preserved copy is byte-identical to what was found"
    );
}

#[test]
fn inspecting_a_foreign_wal_database_writes_nothing_to_it() {
    // A version 0 file in WAL mode with committed frames that are not
    // checkpointed. Closing a connection would checkpoint them into the main
    // file, so the connection must be set not to.
    let dir = Dir::new("foreign-wal");
    let source = Dir::new("foreign-wal-source");
    fs::create_dir_all(&source.0).unwrap();
    fs::create_dir_all(&dir.0).unwrap();
    let conn = Connection::open(source.db()).unwrap();
    conn.pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get::<_, String>(0))
        .unwrap();
    conn.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    conn.execute_batch(
        "CREATE TABLE sqlitedata (x TEXT); INSERT INTO sqlitedata VALUES ('theirs');",
    )
    .unwrap();
    for name in ["state.db", "state.db-wal", "state.db-shm"] {
        fs::copy(source.0.join(name), dir.0.join(name)).unwrap();
    }
    drop(conn);
    let main = fs::read(dir.db()).unwrap();
    let wal = fs::read(dir.0.join("state.db-wal")).unwrap();
    assert_ne!(wal.len(), 0);

    match super::connect(&dir.db()) {
        Err(super::Failure::Corrupt(_)) => {}
        Err(super::Failure::Error(e)) => panic!("{e:?}"),
        Ok(_) => panic!("a foreign file was adopted"),
    }
    assert_eq!(
        fs::read(dir.db()).unwrap(),
        main,
        "the main file is untouched"
    );
    assert_eq!(fs::read(dir.0.join("state.db-wal")).unwrap(), wal);

    let opened = open(&dir);
    assert!(opened.notice.is_some());
    assert_eq!(
        fs::read(dir.0.join(format!("state.db.broken-{STAMP}"))).unwrap(),
        main
    );
    assert_eq!(
        fs::read(dir.0.join(format!("state.db.broken-{STAMP}-wal"))).unwrap(),
        wal
    );
}

#[test]
fn the_queue_holds_a_bounded_number_of_payload_bytes() {
    let dir = Dir::new("pending-bytes");
    let store = open(&dir).store;
    store.set_pending_budget(1024 * 1024);
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let blocker = store.run(move |_| {
        started_tx.send(()).unwrap();
        let _ = release_rx.recv();
        Ok(())
    });
    started_rx.recv().unwrap();

    let layout = "x".repeat(60_000);
    let mut queued = Vec::new();
    let mut first_busy = None;
    for i in 0..30 {
        let call = store.put_layout(tauminus_app::state::DeviceClass::Phone, layout.clone());
        // A refused call is already complete; a queued one waits for the
        // blocked writer.
        match poll_once(call) {
            Some(result) => {
                assert_eq!(result, Err(StateError::Busy));
                first_busy.get_or_insert(i);
            }
            None => queued.push(i),
        }
    }
    assert_eq!(
        first_busy,
        Some(17),
        "1 MiB holds 17 layouts of 60 000 bytes"
    );
    assert_eq!(store.pending.load(Ordering::Relaxed), 17 * 60_000);

    // A call that is alone over the budget is a limit, not a wait.
    store.set_pending_budget(1000);
    assert!(matches!(
        futures_block(store.put_layout(tauminus_app::state::DeviceClass::Desktop, layout.clone())),
        Err(StateError::Limit { .. })
    ));
    // A payload over its own bound is refused before it is queued.
    store.set_pending_budget(1024 * 1024);
    let over = "x".repeat(tauminus_app::state::MAX_LAYOUT_BYTES + 1);
    let before = store.pending.load(Ordering::Relaxed);
    assert!(matches!(
        futures_block(store.put_layout(tauminus_app::state::DeviceClass::Desktop, over)),
        Err(StateError::Limit {
            what: "device layout",
            ..
        })
    ));
    assert_eq!(store.pending.load(Ordering::Relaxed), before);

    release_tx.send(()).unwrap();
    futures_block(blocker).unwrap();
    // Drain: a call after the queue empties is admitted again.
    futures_block(store.workspaces()).unwrap();
    assert_eq!(store.pending.load(Ordering::Relaxed), 0);
    futures_block(store.put_layout(tauminus_app::state::DeviceClass::Desktop, layout)).unwrap();
}

/// Polls a future once: its output if it is already complete.
fn poll_once<T>(mut call: tauminus_app::ports::BoxFuture<'_, T>) -> Option<T> {
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    match call.as_mut().poll(&mut context) {
        std::task::Poll::Ready(value) => Some(value),
        std::task::Poll::Pending => None,
    }
}

fn sparse(path: &std::path::Path, len: u64) {
    fs::File::create(path).unwrap().set_len(len).unwrap();
}

#[test]
fn an_oversize_database_is_neither_copied_nor_read_and_start_empty_renames_it() {
    let dir = Dir::new("oversize-db");
    fs::create_dir_all(&dir.0).unwrap();
    let size = files::MAX_COPY_DB_BYTES + 1;
    sparse(&dir.db(), size);
    let error = open_err(&dir);
    assert_eq!(
        error,
        StateError::TooLarge {
            file: "state.db".into(),
            bytes: size,
            max: files::MAX_COPY_DB_BYTES
        }
    );
    assert_eq!(fs::metadata(dir.db()).unwrap().len(), size, "left in place");
    assert!(
        dir.names().iter().all(|n| !n.contains("broken")),
        "{:?}",
        dir.names()
    );

    let opened = SqliteStateStore::start_empty(&dir.0, NOW).unwrap();
    assert!(opened.notice.is_some());
    assert_eq!(
        fs::metadata(dir.0.join(format!("state.db.broken-{STAMP}")))
            .unwrap()
            .len(),
        size,
        "set aside by renaming, not read"
    );
}

#[test]
fn an_oversize_wal_is_refused_unread_and_start_empty_sets_it_aside() {
    let dir = Dir::new("oversize-wal");
    seeded(&dir);
    let size = files::MAX_COPY_WAL_BYTES + 1;
    sparse(&dir.0.join("state.db-wal"), size);
    let before = fs::read(dir.db()).unwrap();
    assert!(matches!(
        open_err(&dir),
        StateError::TooLarge { ref file, .. } if file == "state.db-wal"
    ));
    assert_eq!(fs::read(dir.db()).unwrap(), before);
    assert_eq!(
        fs::metadata(dir.0.join("state.db-wal")).unwrap().len(),
        size
    );

    let opened = SqliteStateStore::start_empty(&dir.0, NOW).unwrap();
    assert_eq!(opened.notice.unwrap().files.len(), 2);
    assert_eq!(
        fs::metadata(dir.0.join(format!("state.db.broken-{STAMP}-wal")))
            .unwrap()
            .len(),
        size
    );
}

#[test]
fn an_oversize_quarantine_record_is_not_read_and_start_empty_moves_it_aside() {
    let dir = Dir::new("oversize-record");
    fs::create_dir_all(&dir.0).unwrap();
    let size = files::MAX_RECORD_BYTES + 1;
    sparse(&dir.0.join("state.db.quarantine"), size);
    assert!(matches!(
        open_err(&dir),
        StateError::TooLarge { ref file, .. } if file == "state.db.quarantine"
    ));
    assert!(!dir.db().exists());
    let opened = SqliteStateStore::start_empty(&dir.0, NOW).unwrap();
    assert!(
        opened
            .notice
            .unwrap()
            .files
            .contains(&format!("state.db.quarantine.broken-{STAMP}"))
    );
    assert_eq!(fs::metadata(aside(&dir, STAMP)).unwrap().len(), size);
}

#[test]
fn a_record_keeps_only_its_latest_paths() {
    let dir = Dir::new("record-cap");
    fs::create_dir_all(&dir.0).unwrap();
    let paths: Vec<String> = (0..100)
        .map(|i| format!("/x/state.db.broken-{i}"))
        .collect();
    let record = files::Record {
        phase: files::Phase::Creating,
        stamp: STAMP.into(),
        paths,
        planned: std::collections::BTreeMap::default(),
        wal_digest: None,
        groups: std::collections::BTreeMap::default(),
        frozen: false,
        destinations: std::collections::BTreeMap::default(),
        warnings: std::collections::BTreeMap::default(),
        unlisted_skipped: std::collections::BTreeMap::default(),
        journal_proofs: std::collections::BTreeMap::default(),
    };
    files::notice_pending(&dir.0, record).unwrap();
    let read = files::read_record(&dir.0).unwrap().unwrap();
    assert_eq!(read.paths.len(), 64);
    assert_eq!(read.paths.last().unwrap(), "/x/state.db.broken-99");
    assert_eq!(read.paths[0], "/x/state.db.broken-36");
}

// Review round three: WAL budget, lookup charges, directory flush.

fn long_id(i: usize) -> String {
    format!("{i:0>256}")
}

/// The largest accepted write: 2 000 tabs, every field at its limit, each
/// with a full 64 KiB pane tree, in one `save_workspace`.
fn max_replacement() -> (WorkspaceRecord, Vec<TabRecord>, Vec<(String, String)>) {
    let workspace = WorkspaceRecord {
        id: "w".repeat(256),
        name: "n".repeat(1024),
        position: 0,
        active_tab: None,
    };
    let tabs: Vec<TabRecord> = (0..tauminus_app::state::MAX_TABS)
        .map(|i| TabRecord {
            id: long_id(i),
            workspace_id: workspace.id.clone(),
            position: u32::try_from(i).unwrap(),
            host_id: Some("h".repeat(256)),
            project_id: Some("p".repeat(256)),
            kind: Some("k".repeat(256)),
            folder: Some("f".repeat(4096)),
            title: "t".repeat(1024),
            session_id: Some("s".repeat(256)),
        })
        .collect();
    let trees = tabs
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let filler = char::from(b'a' + u8::try_from(i % 26).unwrap());
            (
                t.id.clone(),
                filler
                    .to_string()
                    .repeat(tauminus_app::state::MAX_PANE_TREE_BYTES),
            )
        })
        .collect();
    (workspace, tabs, trees)
}

#[test]
fn the_wal_a_maximum_write_leaves_after_an_unclean_exit_is_within_the_startup_budget() {
    let dir = Dir::new("max-write");
    let crashed = Dir::new("max-write-crash");
    let (workspace, tabs, trees) = max_replacement();
    let store = open(&dir).store;
    futures_block(store.save_workspace(WorkspaceSet {
        workspace: workspace.clone(),
        tabs: tabs.clone(),
        pane_trees: trees.clone(),
        selections: vec![],
    }))
    .unwrap();

    // An unclean exit: the files as they are while the store is open, with
    // the WAL the write left and nothing checkpointed or closed.
    fs::create_dir_all(&crashed.0).unwrap();
    for name in ["state.db", "state.db-wal", "state.db-shm"] {
        if dir.0.join(name).exists() {
            fs::copy(dir.0.join(name), crashed.0.join(name)).unwrap();
        }
    }
    drop(store);
    let wal = fs::metadata(crashed.0.join("state.db-wal")).unwrap().len();
    assert!(
        wal > 100 * 1024 * 1024,
        "the write did leave a large WAL: {wal}"
    );
    assert!(
        wal < files::MAX_COPY_WAL_BYTES,
        "{wal} against {}",
        files::MAX_COPY_WAL_BYTES
    );

    let reopened = open(&crashed);
    assert!(reopened.notice.is_none(), "healthy, not quarantined");
    let loaded = futures_block(reopened.store.all_tabs()).unwrap();
    assert_eq!(loaded.len(), tauminus_app::state::MAX_TABS);
    assert_eq!(loaded[0], tabs[0]);
    assert_eq!(
        futures_block(reopened.store.pane_tree(tabs[1999].id.clone())).unwrap(),
        Some(trees[1999].1.clone())
    );
}

#[test]
fn the_wal_budget_follows_from_the_write_bounds() {
    let worst = files::WORST_TRANSACTION_BYTES;
    assert_eq!(worst, 2_000 * (65_536 + 5 * 256 + 4_096 + 1_024));
    assert_eq!(files::MAX_COPY_WAL_BYTES, 2 * worst + 32 * 1024 * 1024);
}

#[test]
fn keys_of_reads_and_deletes_are_charged_to_the_pending_budget() {
    let dir = Dir::new("lookup-charge");
    let store = open(&dir).store;
    store.set_pending_budget(1024);
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let blocker = store.run(move |_| {
        started_tx.send(()).unwrap();
        let _ = release_rx.recv();
        Ok(())
    });
    started_rx.recv().unwrap();

    let key = "k".repeat(256);
    let mut first_busy = None;
    for i in 0..8 {
        let outcome = if i % 2 == 0 {
            poll_once(store.setting(key.clone())).map(|r| r.map(drop))
        } else {
            poll_once(store.delete_setting(key.clone())).map(|r| r.map(drop))
        };
        if let Some(result) = outcome {
            assert_eq!(result, Err(StateError::Busy));
            first_busy.get_or_insert(i);
        }
    }
    assert_eq!(first_busy, Some(4), "1 024 bytes hold four 256-byte keys");
    assert_eq!(store.pending.load(Ordering::Relaxed), 1024);

    let over = "k".repeat(257);
    let before = store.pending.load(Ordering::Relaxed);
    for result in [
        poll_once(store.setting(over.clone())).unwrap().map(drop),
        poll_once(store.delete_setting(over.clone()))
            .unwrap()
            .map(drop),
        poll_once(store.pane_tree(over.clone())).unwrap().map(drop),
        poll_once(store.recents(over)).unwrap().map(drop),
    ] {
        assert!(
            matches!(result, Err(StateError::Limit { .. })),
            "{result:?}"
        );
    }
    assert_eq!(
        store.pending.load(Ordering::Relaxed),
        before,
        "refused calls are not queued"
    );

    release_tx.send(()).unwrap();
    futures_block(blocker).unwrap();
    futures_block(store.workspaces()).unwrap();
    assert_eq!(store.pending.load(Ordering::Relaxed), 0);
}

fn fail_flush_number(n: usize) {
    let mut calls = 0;
    files::FLUSH_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |_| {
            calls += 1;
            if calls == n {
                Err(std::io::Error::other("injected flush failure"))
            } else {
                Ok(())
            }
        }));
    });
}

/// Every flush fails until the hook is cleared.
fn fail_every_flush() {
    files::FLUSH_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(|_| {
            Err(std::io::Error::other("injected flush failure"))
        }));
    });
}

/// Fails the flushes whose numbers (1-based, counted from now) are listed.
fn fail_flush_numbers(numbers: &'static [usize]) {
    let mut calls = 0;
    files::FLUSH_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |_| {
            calls += 1;
            if numbers.contains(&calls) {
                Err(std::io::Error::other("injected flush failure"))
            } else {
                Ok(())
            }
        }));
    });
}

fn clear_flush_hook() {
    files::FLUSH_HOOK.with(|hook| *hook.borrow_mut() = None);
}

#[test]
fn a_pending_notice_flush_failure_does_not_authorize_replacing_saved_state() {
    let dir = Dir::new("healthy-pending-flush");
    seeded(&dir);
    let opened = open(&dir);
    futures_block(opened.store.put_setting("theme".into(), "dark".into())).unwrap();
    drop(opened);
    write_record(&dir, 3, &[]);
    let names = dir.names();
    fail_flush_number(1);
    let error = open_err(&dir);
    clear_flush_hook();
    assert!(matches!(error, StateError::Unavailable(_)), "{error:?}");
    assert_eq!(dir.names(), names);
    let reopened = open(&dir);
    assert_eq!(
        futures_block(reopened.store.setting("theme".into())).unwrap(),
        Some("dark".into())
    );
    assert_eq!(
        futures_block(reopened.store.workspaces()).unwrap(),
        [workspace("w1")]
    );
}

#[test]
fn start_empty_does_not_bypass_a_temporary_resume_failure() {
    let dir = Dir::new("healthy-resume-flush");
    seeded(&dir);
    write_record(&dir, 2, &[]);
    let names = dir.names();
    fail_flush_number(1);
    let error = SqliteStateStore::start_empty(&dir.0, NOW).unwrap_err();
    clear_flush_hook();
    assert!(matches!(error, StateError::Unavailable(_)), "{error:?}");
    assert_eq!(
        dir.names(),
        names,
        "a temporary flush error must not archive the record or database"
    );
    let reopened = open(&dir);
    assert_eq!(
        futures_block(reopened.store.workspaces()).unwrap(),
        [workspace("w1")]
    );
}

#[test]
fn start_empty_refuses_a_workspace_that_can_be_opened_again() {
    let dir = Dir::new("healthy-reset-refused");
    seeded(&dir);
    write_record(&dir, 3, &[]);
    let names = dir.names();
    let error = SqliteStateStore::start_empty(&dir.0, NOW).unwrap_err();
    assert!(matches!(error, StateError::Unavailable(_)), "{error:?}");
    assert_eq!(dir.names(), names);
    let reopened = open(&dir);
    assert_eq!(
        futures_block(reopened.store.workspaces()).unwrap(),
        [workspace("w1")]
    );
}

#[test]
fn a_recovery_record_write_failure_is_retryable_and_keeps_saved_state() {
    let dir = Dir::new("healthy-record-write");
    seeded(&dir);
    write_record(&dir, 2, &[]);
    let temporary = dir.0.join("state.db.quarantine.tmp");
    fs::create_dir(&temporary).unwrap();
    let error = open_err(&dir);
    assert!(matches!(error, StateError::Unavailable(_)), "{error:?}");
    assert!(dir.names().iter().all(|name| !name.contains("broken")));
    fs::remove_dir(temporary).unwrap();
    let reopened = open(&dir);
    assert_eq!(
        futures_block(reopened.store.workspaces()).unwrap(),
        [workspace("w1")]
    );
}

#[test]
fn a_failed_flush_before_the_moves_stops_the_quarantine_in_phase_one() {
    let dir = Dir::new("flush-first");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    fail_flush_number(1); // after the record is written, before any move
    let error = open_err(&dir);
    clear_flush_hook();
    assert!(matches!(error, StateError::Unavailable(_)), "{error:?}");
    assert_eq!(fs::read(dir.db()).unwrap(), garbage(), "nothing moved");
    let record = fs::read_to_string(dir.0.join("state.db.quarantine")).unwrap();
    assert!(record.contains("\"phase\":1"), "{record}");
    assert!(dir.names().iter().all(|n| !n.contains("broken")));
    // The next start resumes from the record.
    let opened = open(&dir);
    assert!(opened.notice.is_some());
    assert_eq!(
        fs::read(dir.0.join(format!("state.db.broken-{STAMP}"))).unwrap(),
        garbage()
    );
}

#[test]
fn a_failed_flush_after_the_moves_keeps_the_record_in_phase_one() {
    let dir = Dir::new("flush-second");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    fail_flush_number(3); // after the renames, before the record says so
    let error = open_err(&dir);
    clear_flush_hook();
    assert!(matches!(error, StateError::Unavailable(_)), "{error:?}");
    let record = fs::read_to_string(dir.0.join("state.db.quarantine")).unwrap();
    assert!(record.contains("\"phase\":1"), "{record}");
    assert!(
        !dir.db().exists(),
        "no fresh database before the record advances"
    );
    let opened = open(&dir);
    assert!(opened.notice.is_some());
    assert_eq!(
        fs::read(dir.0.join(format!("state.db.broken-{STAMP}"))).unwrap(),
        garbage()
    );
}

#[test]
fn a_failed_flush_after_the_fresh_database_keeps_the_record_in_phase_two() {
    let dir = Dir::new("flush-third");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    fail_flush_number(6); // writing the phase 3 record
    let error = open_err(&dir);
    clear_flush_hook();
    assert!(matches!(error, StateError::Unavailable(_)), "{error:?}");
    let opened = open(&dir);
    assert!(opened.notice.is_some(), "the restart reaches the notice");
}

#[test]
fn a_flush_the_platform_does_not_support_is_skipped() {
    let dir = Dir::new("flush-unsupported");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    files::FLUSH_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(|_| Err(std::io::ErrorKind::Unsupported.into())));
    });
    let result = SqliteStateStore::open_at(&dir.0, NOW);
    clear_flush_hook();
    assert!(result.unwrap().notice.is_some());
}

#[test]
fn a_failed_flush_when_dismissing_is_reported() {
    let dir = Dir::new("flush-dismiss");
    fs::create_dir_all(&dir.0).unwrap();
    write_record(&dir, 3, &[]);
    let generation = files::pending_notice(&dir.0).unwrap().unwrap().generation;
    fail_flush_number(1);
    let error = files::done(&dir.0, &generation).unwrap_err();
    clear_flush_hook();
    assert!(matches!(error, StateError::Unavailable(_)));
    files::done(&dir.0, &generation).unwrap();
}

// Review round four.

#[test]
fn sqlites_own_objects_do_not_make_a_healthy_file_look_tampered() {
    let dir = Dir::new("analyze");
    seeded(&dir);
    {
        let conn = raw(&dir);
        conn.execute_batch("ANALYZE").unwrap();
        let stat: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'sqlite_stat1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stat, 1, "ANALYZE made sqlite_stat1");
    }
    let opened = open(&dir);
    assert!(opened.notice.is_none(), "not quarantined");
    assert_eq!(futures_block(opened.store.workspaces()).unwrap().len(), 1);
    drop(opened);
    // A user table that only starts like SQLite's is still foreign.
    raw(&dir)
        .execute_batch("CREATE TABLE sqlitedata (x)")
        .unwrap();
    assert!(open(&dir).notice.is_some());
}

#[test]
fn a_negative_schema_version_is_foreign_and_quarantined() {
    let dir = Dir::new("negative");
    seeded(&dir);
    set_version(&dir, -5);
    let original = fs::read(dir.db()).unwrap();
    match super::connect(&dir.db()) {
        Err(super::Failure::Corrupt(_)) => {}
        Err(super::Failure::Error(e)) => panic!("{e:?}"),
        Ok(_) => panic!("a negative version was adopted"),
    }
    assert_eq!(
        fs::read(dir.db()).unwrap(),
        original,
        "connect wrote nothing"
    );
    let opened = open(&dir);
    assert!(opened.notice.is_some());
    assert_eq!(
        fs::read(dir.0.join(format!("state.db.broken-{STAMP}"))).unwrap(),
        original
    );
}

#[test]
fn connect_refuses_a_newer_version_without_writing() {
    let dir = Dir::new("connect-newer");
    seeded(&dir);
    set_version(&dir, 99);
    // Opening a WAL-mode file creates its -wal and -shm even to read, which
    // is why the diagnosis works on a copy; the guarantee here is that the
    // main file is not written.
    let main = || {
        let meta = fs::metadata(dir.db()).unwrap();
        (fs::read(dir.db()).unwrap(), meta.modified().unwrap())
    };
    let before = main();
    match super::connect(&dir.db()) {
        Err(super::Failure::Error(StateError::NewerVersion { found, supported })) => {
            assert_eq!((found, supported), (99, schema::latest()));
        }
        Err(super::Failure::Corrupt(why)) => panic!("wrong refusal: {why}"),
        Err(super::Failure::Error(other)) => panic!("wrong refusal: {other:?}"),
        Ok(_) => panic!("a newer file was opened for use"),
    }
    assert_eq!(
        main(),
        before,
        "the main file's bytes and time are unchanged"
    );
}

#[test]
fn a_failed_migration_leaves_the_main_file_byte_identical() {
    let dir = Dir::new("migration-bytes");
    fs::create_dir_all(&dir.0).unwrap();
    {
        // A healthy version 0 file with no objects, not an empty one.
        let conn = Connection::open(dir.db()).unwrap();
        conn.execute_batch("CREATE TABLE t (x); DROP TABLE t; VACUUM;")
            .unwrap();
    }
    let before = fs::read(dir.db()).unwrap();
    assert_ne!(before.len(), 0);
    let failing = ["CREATE TABLE a (x)", "CREATE TABLE a (x)"];
    match super::connect_with(&dir.db(), &failing) {
        Err(super::Failure::Error(StateError::Migration(_))) => {}
        Err(super::Failure::Error(other)) => panic!("{other:?}"),
        Err(super::Failure::Corrupt(why)) => panic!("quarantined a healthy file: {why}"),
        Ok(_) => panic!("the migration cannot succeed"),
    }
    assert_eq!(
        fs::read(dir.db()).unwrap(),
        before,
        "the header was not rewritten"
    );
    assert_eq!(snapshot(&dir).0, ["state.db"], "no WAL or shm appeared");
    // The same file migrates normally afterwards and ends in WAL mode.
    let conn = super::connect(&dir.db()).ok().unwrap();
    let mode: String = conn
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
}

#[test]
fn a_failed_migration_on_a_file_in_wal_mode_leaves_it_and_its_wal_untouched() {
    // A healthy version 0 file already in WAL mode, with committed frames
    // that are not checkpointed: closing a connection would fold them into
    // the main file.
    let dir = Dir::new("migration-wal");
    let source = Dir::new("migration-wal-source");
    fs::create_dir_all(&source.0).unwrap();
    fs::create_dir_all(&dir.0).unwrap();
    let conn = Connection::open(source.db()).unwrap();
    conn.pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get::<_, String>(0))
        .unwrap();
    conn.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    conn.execute_batch("CREATE TABLE t (x); INSERT INTO t VALUES (1); DROP TABLE t;")
        .unwrap();
    for name in ["state.db", "state.db-wal", "state.db-shm"] {
        fs::copy(source.0.join(name), dir.0.join(name)).unwrap();
    }
    drop(conn);
    let main = fs::read(dir.db()).unwrap();
    let wal = fs::read(dir.0.join("state.db-wal")).unwrap();
    assert_ne!(wal.len(), 0, "committed frames wait in the WAL");

    let failing = ["CREATE TABLE a (x)", "CREATE TABLE a (x)"];
    match super::connect_with(&dir.db(), &failing) {
        Err(super::Failure::Error(StateError::Migration(_))) => {}
        Err(super::Failure::Error(other)) => panic!("{other:?}"),
        Err(super::Failure::Corrupt(why)) => panic!("quarantined a healthy file: {why}"),
        Ok(_) => panic!("the migration cannot succeed"),
    }
    assert_eq!(
        fs::read(dir.db()).unwrap(),
        main,
        "the main file is untouched"
    );
    assert_eq!(
        fs::read(dir.0.join("state.db-wal")).unwrap(),
        wal,
        "so is the WAL"
    );
}

#[test]
fn a_migration_that_commits_before_a_failed_schema_check_keeps_its_wal_and_is_quarantined_whole() {
    // A WAL-mode version 0 file with committed frames. The injected step
    // commits a table the schema does not have, so the migration succeeds
    // and the schema check fails.
    let dir = Dir::new("commit-then-verify");
    let source = Dir::new("commit-then-verify-source");
    fs::create_dir_all(&source.0).unwrap();
    fs::create_dir_all(&dir.0).unwrap();
    let conn = Connection::open(source.db()).unwrap();
    conn.pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get::<_, String>(0))
        .unwrap();
    conn.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    conn.execute_batch("CREATE TABLE t (x); DROP TABLE t;")
        .unwrap();
    for name in ["state.db", "state.db-wal", "state.db-shm"] {
        fs::copy(source.0.join(name), dir.0.join(name)).unwrap();
    }
    drop(conn);
    let main = fs::read(dir.db()).unwrap();
    let wal_before = fs::metadata(dir.0.join("state.db-wal")).unwrap().len();

    match super::connect_with(&dir.db(), &["CREATE TABLE odd (x)"]) {
        Err(super::Failure::Corrupt(_)) => {}
        Err(super::Failure::Error(other)) => panic!("{other:?}"),
        Ok(_) => panic!("the schema check passed"),
    }
    assert_eq!(
        fs::read(dir.db()).unwrap(),
        main,
        "closing did not checkpoint the committed migration into the main file"
    );
    assert!(
        fs::metadata(dir.0.join("state.db-wal")).unwrap().len() > wal_before,
        "the migration's frames wait in the WAL"
    );

    // The file now has the migrated schema; the next start quarantines the
    // database with its WAL.
    let opened = open(&dir);
    assert!(opened.notice.is_some());
    assert_eq!(
        fs::read(dir.0.join(format!("state.db.broken-{STAMP}"))).unwrap(),
        main
    );
    assert!(dir.0.join(format!("state.db.broken-{STAMP}-wal")).exists());
}

#[test]
fn a_restart_flushes_before_the_first_move_and_moves_nothing_if_it_fails() {
    let dir = Dir::new("flush-restart");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    fs::write(dir.0.join("state.db-wal"), b"wal bytes").unwrap();
    // First start: the flush after the marker's rename fails, so the marker
    // is visible and not known durable.
    fail_flush_number(1);
    assert!(matches!(open_err(&dir), StateError::Unavailable(_)));
    clear_flush_hook();

    // Restart: the flush fails again. The resume must not move anything.
    fail_every_flush();
    let error = open_err(&dir);
    clear_flush_hook();
    assert!(matches!(error, StateError::Unavailable(_)), "{error:?}");
    assert_eq!(
        fs::read(dir.db()).unwrap(),
        garbage(),
        "state.db did not move"
    );
    assert_eq!(fs::read(dir.0.join("state.db-wal")).unwrap(), b"wal bytes");
    assert!(
        dir.names().iter().all(|n| !n.contains("broken")),
        "{:?}",
        dir.names()
    );
    let record = fs::read_to_string(dir.0.join("state.db.quarantine")).unwrap();
    assert!(record.contains("\"phase\":1"), "{record}");

    // Once the flush works the resume moves the whole set.
    let opened = open(&dir);
    assert_eq!(opened.notice.unwrap().files.len(), 2);
    assert_eq!(
        fs::read(dir.0.join(format!("state.db.broken-{STAMP}-wal"))).unwrap(),
        b"wal bytes"
    );
}

#[test]
fn a_phase_two_restart_flushes_before_a_fresh_database_appears() {
    let dir = Dir::new("flush-phase-two");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.0.join(format!("state.db.broken-{STAMP}")), garbage()).unwrap();
    write_record(&dir, 2, &[preserved(&dir, "")]);
    fail_every_flush();
    let error = open_err(&dir);
    clear_flush_hook();
    assert!(matches!(error, StateError::Unavailable(_)), "{error:?}");
    assert!(
        !dir.db().exists(),
        "no fresh database before the record is durable"
    );
    assert!(!dir.0.join("state.db.creating").exists());
    assert!(open(&dir).notice.is_some());
}

#[test]
fn a_phase_three_restart_shows_the_notice_only_after_the_flush() {
    let dir = Dir::new("flush-phase-three");
    fs::create_dir_all(&dir.0).unwrap();
    drop(open(&dir));
    fs::write(dir.0.join(format!("state.db.broken-{STAMP}")), garbage()).unwrap();
    write_record(&dir, 3, &[preserved(&dir, "")]);
    fail_every_flush();
    let error = open_err(&dir);
    clear_flush_hook();
    assert!(matches!(error, StateError::Unavailable(_)), "{error:?}");
    assert!(open(&dir).notice.is_some());
}

#[test]
fn start_empty_after_a_failed_post_move_flush_lists_every_archived_file() {
    let dir = Dir::new("reset-after-moves");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    fs::write(dir.0.join("state.db-wal"), b"wal bytes").unwrap();
    // Phase 1 moves the database and the WAL, then the flush after the
    // moves fails: the record still lists nothing.
    fail_flush_number(3);
    assert!(matches!(open_err(&dir), StateError::Unavailable(_)));
    clear_flush_hook();
    assert!(!dir.db().exists());
    assert!(dir.0.join(format!("state.db.broken-{STAMP}")).exists());

    // A temporary resume error must stop Start empty too. Once it clears,
    // a retry resumes the same record and names every file already moved.
    fail_flush_number(1);
    let refused = SqliteStateStore::start_empty(&dir.0, NOW).unwrap_err();
    clear_flush_hook();
    assert!(matches!(refused, StateError::Unavailable(_)));
    assert!(!aside(&dir, STAMP).exists(), "the durable record is kept");
    let opened = SqliteStateStore::start_empty(&dir.0, NOW).unwrap();
    let notice = opened.notice.expect("the notice is pending");
    for name in [
        format!("state.db.broken-{STAMP}"),
        format!("state.db.broken-{STAMP}-wal"),
    ] {
        assert!(
            notice.files.contains(&name),
            "{name} missing from {notice:?}"
        );
    }
    assert_eq!(
        fs::read(dir.0.join(format!("state.db.broken-{STAMP}"))).unwrap(),
        garbage()
    );
    assert_eq!(
        fs::read(dir.0.join(format!("state.db.broken-{STAMP}-wal"))).unwrap(),
        b"wal bytes"
    );
    assert_eq!(futures_block(opened.store.workspaces()).unwrap().len(), 0);
}

#[test]
fn start_empty_with_nothing_moved_yet_moves_the_files_and_lists_them() {
    let dir = Dir::new("reset-before-moves");
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    fs::write(dir.0.join("state.db-wal"), b"wal bytes").unwrap();
    fail_flush_number(1); // the marker is written, nothing moved
    assert!(matches!(open_err(&dir), StateError::Unavailable(_)));
    clear_flush_hook();
    assert!(dir.db().exists());

    fail_flush_number(1); // the resume inside start_empty fails before any move
    let refused = SqliteStateStore::start_empty(&dir.0, NOW).unwrap_err();
    clear_flush_hook();
    assert!(matches!(refused, StateError::Unavailable(_)));
    assert!(dir.db().exists(), "the retryable failure moved nothing");
    let opened = SqliteStateStore::start_empty(&dir.0, NOW).unwrap();
    let notice = opened.notice.unwrap();
    assert_eq!(notice.files.len(), 2, "{notice:?}");
    assert_eq!(
        fs::read(dir.0.join(format!("state.db.broken-{STAMP}-wal"))).unwrap(),
        b"wal bytes",
        "the files at their original names were moved, not left unreferenced"
    );
    assert_eq!(futures_block(opened.store.workspaces()).unwrap().len(), 0);
}

/// The barrier runs after the writes queued before it: once it returns, the
/// main file alone (copied without its WAL, as after a power loss that kept
/// only synced pages) holds the marker and the value.
#[tokio::test]
async fn make_durable_puts_earlier_writes_into_the_main_file() {
    let dir = Dir::new("durable");
    let opened = SqliteStateStore::open(&dir.0).unwrap();
    let store = opened.store;
    let value = store.put_setting("vault.idleMinutes".into(), "1".into());
    let marker = store.put_setting("_import.legacy".into(), "k\tdigest\n".into());
    let barrier = store.make_durable();
    value.await.unwrap();
    marker.await.unwrap();
    barrier.await.unwrap();
    let copy = Dir::new("durable-copy");
    fs::create_dir_all(&copy.0).unwrap();
    fs::copy(dir.db(), copy.db()).unwrap();
    assert!(!copy.db().with_extension("db-wal").exists());
    let conn = Connection::open(copy.db()).unwrap();
    let rows: Vec<(String, String)> = conn
        .prepare("SELECT id, value FROM device_settings ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        rows,
        [
            ("_import.legacy".to_owned(), "k\tdigest\n".to_owned()),
            ("vault.idleMinutes".to_owned(), "1".to_owned())
        ]
    );
}

#[test]
fn a_flush_error_while_start_empty_archives_the_marker_never_leaves_a_silent_blank_database() {
    // Phase 1 moved the database and the WAL; the record does not list them.
    // A conflicting file makes the resume require a new marker. Inject a
    // pair of flush failures across two explicit reset attempts. Each I/O
    // failure stops its attempt; the next normal open must refuse or name
    // every preserved file, never silently open an empty database.
    let pairs: [&'static [usize]; 12] = [
        &[1, 2],
        &[1, 3],
        &[1, 4],
        &[1, 5],
        &[2, 3],
        &[2, 4],
        &[2, 5],
        &[3, 4],
        &[3, 5],
        &[3, 6],
        &[4, 5],
        &[4, 6],
    ];
    for pair in pairs {
        let dir = Dir::new("marker-move");
        fs::create_dir_all(&dir.0).unwrap();
        fs::write(dir.db(), garbage()).unwrap();
        fs::write(dir.0.join("state.db-wal"), b"wal bytes").unwrap();
        fail_flush_number(3);
        assert!(matches!(open_err(&dir), StateError::Unavailable(_)));
        clear_flush_hook();

        fs::write(dir.db(), b"a second damaged database").unwrap();
        fail_flush_numbers(pair);
        let reset = SqliteStateStore::start_empty(&dir.0, NOW);
        drop(reset);
        drop(SqliteStateStore::start_empty(&dir.0, NOW));
        clear_flush_hook();

        match SqliteStateStore::open_at(&dir.0, NOW) {
            Err(_) => {}
            Ok(opened) => {
                let notice = opened
                    .notice
                    .unwrap_or_else(|| panic!("{pair:?}: a silent open"));
                // A returned active database gives the earlier set independent
                // names. Require the same preserved bytes in the notice, rather
                // than advertising the original DB beside a possibly foreign WAL.
                let shown: Vec<_> = notice
                    .files
                    .iter()
                    .map(|name| fs::read(dir.0.join(name)).unwrap())
                    .collect();
                for bytes in [garbage().clone(), b"wal bytes".to_vec()] {
                    assert!(shown.contains(&bytes), "{pair:?}: {notice:?}");
                }
            }
        }
        assert_eq!(
            fs::read(dir.0.join(format!("state.db.broken-{STAMP}"))).unwrap(),
            garbage(),
            "{pair:?}"
        );
        assert_eq!(
            fs::read(dir.0.join(format!("state.db.broken-{STAMP}-wal"))).unwrap(),
            b"wal bytes",
            "{pair:?}"
        );
    }
}

#[test]
fn a_recovery_record_with_too_many_paths_is_unreadable_and_start_empty_handles_it() {
    let dir = Dir::new("many-paths");
    fs::create_dir_all(&dir.0).unwrap();
    let paths: Vec<String> = (0..20_000)
        .map(|i| format!("/x/state.db.broken-{i}"))
        .collect();
    let json = serde_json::json!({ "phase": 3, "time": STAMP, "paths": paths });
    fs::write(dir.0.join("state.db.quarantine"), json.to_string()).unwrap();
    assert!(matches!(open_err(&dir), StateError::Quarantine(_)));
    let opened = SqliteStateStore::start_empty(&dir.0, NOW).unwrap();
    let notice = opened.notice.unwrap();
    assert!(notice.files.len() <= 4, "{}", notice.files.len());
    assert!(
        notice
            .files
            .contains(&format!("state.db.quarantine.broken-{STAMP}"))
    );
}

#[test]
fn a_version_1_file_moves_to_version_2_with_its_workspaces() {
    let dir = Dir::new("v1-to-v2");
    fs::create_dir_all(&dir.0).unwrap();
    {
        // A file a version 1 build left: its schema and nothing newer.
        let mut conn = Connection::open(dir.db()).unwrap();
        schema::migrate(&mut conn, &schema::MIGRATIONS[..1]).unwrap();
        assert_eq!(schema::version(&conn).unwrap(), 1);
        conn.execute_batch(
            "INSERT INTO workspaces (id, name, position, active_tab) VALUES ('w1', 'Main', 0, 't1');
             INSERT INTO tabs (id, workspace_id, position, title) VALUES ('t1', 'w1', 0, 'Shell');
             INSERT INTO pane_trees (tab_id, tree) VALUES ('t1', '{}');",
        )
        .unwrap();
    }
    let opened = open(&dir);
    let store = opened.store;
    let workspaces = futures_block(store.workspaces()).unwrap();
    assert_eq!(workspaces.len(), 1);
    assert_eq!(workspaces[0].active_tab.as_deref(), Some("t1"));
    assert_eq!(futures_block(store.tabs("w1".into())).unwrap().len(), 1);
    assert_eq!(
        futures_block(store.pane_tree("t1".into()))
            .unwrap()
            .as_deref(),
        Some("{}")
    );
    assert_eq!(
        futures_block(store.project_selections("w1".into()))
            .unwrap()
            .len(),
        0
    );
    drop(store);
    let conn = Connection::open(dir.db()).unwrap();
    assert_eq!(schema::version(&conn).unwrap(), schema::latest());
}

#[test]
fn a_version_2_file_puts_its_tabs_in_home_on_this_computer_as_terminals() {
    let dir = Dir::new("v2-to-v3");
    fs::create_dir_all(&dir.0).unwrap();
    {
        let mut conn = Connection::open(dir.db()).unwrap();
        schema::migrate(&mut conn, &schema::MIGRATIONS[..2]).unwrap();
        conn.execute_batch(
            "INSERT INTO workspaces (id, name, position) VALUES ('w1', 'Main', 0);
             INSERT INTO tabs (id, workspace_id, position, host_id, title)
                 VALUES ('local', 'w1', 0, NULL, 'Shell'), ('ssh', 'w1', 1, 'h1', 'web');
             INSERT INTO tabs (id, workspace_id, position, host_id, project_id, title)
                 VALUES ('placed', 'w1', 2, 'h1', 'api', 'api');",
        )
        .unwrap();
    }
    let store = open(&dir).store;
    let tabs = futures_block(store.tabs("w1".into())).unwrap();
    assert_eq!(tabs.len(), 3);
    for tab in &tabs[..2] {
        assert_eq!(tab.host_id, None, "{}", tab.id);
        assert_eq!(tab.project_id.as_deref(), Some("home"), "{}", tab.id);
        assert_eq!(tab.kind.as_deref(), Some("terminal"), "{}", tab.id);
    }
    // A tab that had a project keeps it and its host, and becomes a terminal.
    let placed = &tabs[2];
    assert_eq!(placed.id, "placed");
    assert_eq!(placed.host_id.as_deref(), Some("h1"));
    assert_eq!(placed.project_id.as_deref(), Some("api"));
    assert_eq!(placed.kind.as_deref(), Some("terminal"));
}

#[test]
fn a_version_2_file_without_tabs_moves_to_version_3() {
    let dir = Dir::new("v2-empty");
    fs::create_dir_all(&dir.0).unwrap();
    {
        let mut conn = Connection::open(dir.db()).unwrap();
        schema::migrate(&mut conn, &schema::MIGRATIONS[..2]).unwrap();
        conn.execute_batch("INSERT INTO workspaces (id, name, position) VALUES ('w1', 'Main', 0);")
            .unwrap();
    }
    let store = open(&dir).store;
    assert_eq!(futures_block(store.tabs("w1".into())).unwrap(), Vec::new());
    let conn = Connection::open(dir.db()).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, schema::latest());
}

#[test]
fn a_version_3_file_forgets_the_titles_it_saved_as_no_tab_was_renamed() {
    let dir = Dir::new("v3-to-v4");
    fs::create_dir_all(&dir.0).unwrap();
    {
        // As a version 3 build saved them: each title the label of what ran
        // in the tab's focused pane, never a name the user gave.
        let mut conn = Connection::open(dir.db()).unwrap();
        schema::migrate(&mut conn, &schema::MIGRATIONS[..3]).unwrap();
        conn.execute_batch(
            "INSERT INTO workspaces (id, name, position) VALUES ('w1', 'Main', 0);
             INSERT INTO tabs (id, workspace_id, position, host_id, project_id, kind, title)
                 VALUES ('local', 'w1', 0, NULL, 'home', 'terminal', 'Terminal'),
                        ('host', 'w1', 1, 'h1', 'api', 'terminal', 'web (old label)'),
                        ('typed', 'w1', 2, NULL, 'home', 'terminal',
                            'SSH connection typed in by hand'),
                        ('saved', 'w1', 3, NULL, 'home', 'terminal', 'Saved host');",
        )
        .unwrap();
    }
    let store = open(&dir).store;
    let tabs = futures_block(store.tabs("w1".into())).unwrap();
    assert_eq!(
        tabs.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
        ["local", "host", "typed", "saved"]
    );
    assert!(tabs.iter().all(|tab| tab.title.is_empty()), "{tabs:?}");
    drop(store);

    // Once: a name given after the step stays across a reopen.
    let conn = Connection::open(dir.db()).unwrap();
    conn.execute("UPDATE tabs SET title = 'build' WHERE id = 'local'", [])
        .unwrap();
    drop(conn);
    let store = open(&dir).store;
    let tabs = futures_block(store.tabs("w1".into())).unwrap();
    assert_eq!(tabs[0].title, "build");
}

#[test]
fn the_open_tree_branches_survive_a_restart() {
    use tauminus_app::layout::DeviceLayouts;
    use tauminus_app::state::DeviceClass;
    use tauminus_domain::tree::{OpenBranches, TreeNode};
    use tauminus_domain::{HostRef, ProjectId};

    let dir = Dir::new("tree-restart");
    let saved = OpenBranches::new(
        false,
        false,
        vec![
            TreeNode::Host(HostRef::Local),
            TreeNode::Project(ProjectId::parse("api").unwrap()),
        ],
    )
    .unwrap();
    {
        let opened = open(&dir);
        let layouts = DeviceLayouts::new(Arc::new(opened.store), Arc::new(crate::JsonLayouts));
        futures_block(layouts.save_open_branches(DeviceClass::Desktop, &saved)).unwrap();
    }
    let opened = open(&dir);
    let layouts = DeviceLayouts::new(Arc::new(opened.store), Arc::new(crate::JsonLayouts));
    assert_eq!(
        futures_block(layouts.open_branches(DeviceClass::Desktop)).unwrap(),
        saved
    );
}

#[test]
fn recents_past_the_cap_or_their_bounds_still_read_and_a_note_trims_them() {
    use tauminus_app::recents::{PROJECT_KIND, Recents};
    use tauminus_app::state::{MAX_PATH_BYTES, MAX_RECENTS_PER_KIND};
    use tauminus_domain::ProjectId;

    let dir = Dir::new("recents-over");
    seeded(&dir);
    {
        // Written by hand or by a newer build: one row more than a read allows.
        let conn = raw(&dir);
        for n in 0..=MAX_RECENTS_PER_KIND {
            conn.execute(
                "INSERT INTO recents (kind, item, used_ms) VALUES (?1, ?2, ?3)",
                rusqlite::params![
                    PROJECT_KIND,
                    format!("p{n}"),
                    100 + i64::try_from(n).unwrap()
                ],
            )
            .unwrap();
        }
    }
    {
        // And one item past its bound, newest of all.
        let conn = raw(&dir);
        conn.execute(
            "INSERT INTO recents (kind, item, used_ms) VALUES (?1, ?2, 1000000)",
            rusqlite::params![PROJECT_KIND, "x".repeat(MAX_PATH_BYTES + 1)],
        )
        .unwrap();
    }
    let store: Arc<dyn StateStore> = Arc::new(open(&dir).store);
    let recents = Recents::new(Arc::clone(&store));
    // The read skips the long row and stops at the cap: the newest 50.
    let before = futures_block(recents.projects()).unwrap();
    assert_eq!(before.len(), MAX_RECENTS_PER_KIND);
    assert_eq!(before[0].as_str(), format!("p{MAX_RECENTS_PER_KIND}"));
    futures_block(recents.note_project(&ProjectId::parse("api").unwrap())).unwrap();
    let kept = futures_block(recents.projects()).unwrap();
    assert_eq!(kept.len(), MAX_RECENTS_PER_KIND);
    assert_eq!(kept[0].as_str(), "api");
    // The note trimmed the table back to the cap.
    let rows: i64 = raw(&dir)
        .query_row("SELECT COUNT(*) FROM recents", [], |r| r.get(0))
        .unwrap();
    assert_eq!(usize::try_from(rows).unwrap(), MAX_RECENTS_PER_KIND);
}

/// The rows of the install runs an older build kept, with one column, in their stored order.
/// Nothing in this build reads them, so a migration is checked on the file itself.
fn install_runs(dir: &Dir, column: &str) -> Vec<(String, Option<String>)> {
    let conn = raw(dir);
    let sql = format!("SELECT id, CAST({column} AS TEXT) FROM install_runs ORDER BY seq");
    let mut statement = conn.prepare(&sql).unwrap();
    statement
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn old_run(value: Option<&str>) -> Vec<(String, Option<String>)> {
    vec![("old".into(), value.map(str::to_owned))]
}

#[test]
fn a_version_4_file_gains_the_install_runs_table_and_keeps_its_data() {
    let dir = Dir::new("v4-to-v5");
    fs::create_dir_all(&dir.0).unwrap();
    {
        let mut conn = Connection::open(dir.db()).unwrap();
        schema::migrate(&mut conn, &schema::MIGRATIONS[..4]).unwrap();
        conn.execute_batch("INSERT INTO workspaces (id, name, position) VALUES ('w1', 'Main', 0);")
            .unwrap();
    }
    let opened = open(&dir);
    let store = opened.store;
    assert_eq!(futures_block(store.workspaces()).unwrap().len(), 1);
    drop(store);
    assert_eq!(install_runs(&dir, "id"), []);
}

#[test]
fn deleting_a_host_removes_the_runs_an_older_build_kept_for_it_and_no_others() {
    let dir = Dir::new("install-run-delete");
    drop(open(&dir));
    for (id, host) in [("a", "ssh:web"), ("b", "ssh:db"), ("c", "ssh:web")] {
        raw(&dir)
            .execute(
                "INSERT INTO install_runs (id, host_id, runtime, account, argv, argv_digest,
                    root, started_ms, phase)
                 VALUES (?1, ?2, 'old', 'deploy (uid 1000)', '[]', 'd', 1, 1, 'held')",
                [id, host],
            )
            .unwrap();
    }
    let opened = open(&dir);
    let delete = || futures_block(opened.store.delete_install_runs("ssh:web".into())).unwrap();
    assert_eq!((delete(), delete()), (2, 0));
    drop(opened.store);
    assert_eq!(
        install_runs(&dir, "host_id"),
        [("b".into(), Some("ssh:db".into()))]
    );
}

#[test]
fn a_version_6_file_gains_inherits_since_ms_and_keeps_its_install_runs() {
    let dir = Dir::new("v6-to-v7");
    fs::create_dir_all(&dir.0).unwrap();
    {
        let mut conn = Connection::open(dir.db()).unwrap();
        schema::migrate(&mut conn, &schema::MIGRATIONS[..6]).unwrap();
        assert_eq!(schema::version(&conn).unwrap(), 6);
        // A row as version 6 wrote it: no column for the inherited time yet.
        conn.execute_batch(
            "INSERT INTO install_runs (id, host_id, runtime, account, argv, argv_digest, binding,
                root, started_ms, ended_ms, phase, outcome, why)
             VALUES ('old', 'h1', 'old', 'deploy (uid 1000)', '[]', 'd', 'b1', 1, 1700000000000,
                1700000000500, 'held', 'interrupted', 'cancelled');",
        )
        .unwrap();
    }
    drop(open(&dir));
    // The old row reads as having inherited nothing.
    assert_eq!(install_runs(&dir, "why"), old_run(Some("cancelled")));
    assert_eq!(install_runs(&dir, "inherits_since_ms"), old_run(None));
    assert_eq!(schema::version(&raw(&dir)).unwrap(), schema::latest());
}

#[test]
fn a_version_7_file_orders_its_open_runs_by_start() {
    let dir = Dir::new("v7-to-v8");
    fs::create_dir_all(&dir.0).unwrap();
    {
        let mut conn = Connection::open(dir.db()).unwrap();
        schema::migrate(&mut conn, &schema::MIGRATIONS[..7]).unwrap();
        for (id, started) in [("late", 2_000), ("early", 1_000)] {
            conn.execute(
                "INSERT INTO install_runs (id, host_id, runtime, account, argv, argv_digest,
                    binding, root, started_ms, phase)
                 VALUES (?1, 'h1', 'old', 'deploy (uid 1000)', '[]', 'd', 'b1', 1, ?2, 'held')",
                rusqlite::params![id, started],
            )
            .unwrap();
        }
    }
    drop(open(&dir));
    let ids: Vec<String> = install_runs(&dir, "seq").into_iter().map(|r| r.0).collect();
    assert_eq!(ids, ["early", "late"]);
}

#[test]
fn a_version_8_file_gains_the_endpoint_column_and_old_rows_read_it_empty() {
    let dir = Dir::new("v8-to-v9");
    fs::create_dir_all(&dir.0).unwrap();
    {
        let mut conn = Connection::open(dir.db()).unwrap();
        schema::migrate(&mut conn, &schema::MIGRATIONS[..8]).unwrap();
        conn.execute_batch(
            "INSERT INTO install_runs (id, host_id, runtime, account, argv, argv_digest, binding,
                root, started_ms, phase, seq)
             VALUES ('old', 'h1', 'old', 'deploy (uid 1000)', '[]', 'd', 'b1', 1, 1700000000000,
                'running', 1);",
        )
        .unwrap();
    }
    drop(open(&dir));
    assert_eq!(install_runs(&dir, "endpoint"), old_run(Some("")));
}

#[test]
fn a_version_9_file_gains_programs_and_old_rows_read_it_empty() {
    let dir = Dir::new("v9-to-v10");
    fs::create_dir_all(&dir.0).unwrap();
    {
        let mut conn = Connection::open(dir.db()).unwrap();
        schema::migrate(&mut conn, &schema::MIGRATIONS[..9]).unwrap();
        // A row as version 9 wrote it: no column for the programs yet.
        conn.execute_batch(
            "INSERT INTO install_runs (id, host_id, runtime, account, argv, argv_digest, binding,
                root, started_ms, phase, seq, endpoint)
             VALUES ('old', 'h1', 'old', 'deploy (uid 1000)', '[]', 'd', 'b1', 1, 1700000000000,
                'held', 1, 'ops@web.example:22');",
        )
        .unwrap();
    }
    drop(open(&dir));
    assert_eq!(install_runs(&dir, "programs"), old_run(Some("")));
}

#[test]
fn a_version_10_file_reads_programs_and_gains_no_step() {
    let dir = Dir::new("v10-to-v12");
    fs::create_dir_all(&dir.0).unwrap();
    {
        let mut conn = Connection::open(dir.db()).unwrap();
        schema::migrate(&mut conn, &schema::MIGRATIONS[..10]).unwrap();
        conn.execute_batch(
            "INSERT INTO install_runs (id, host_id, runtime, account, argv, argv_digest, binding,
                root, started_ms, phase, seq, endpoint, programs)
             VALUES ('old', 'h1', 'old', 'deploy (uid 1000)', '[]', 'd', 'b1', 1, 1700000000000,
                'held', 1, 'ops@web.example:22', 'dnf|dnf5');",
        )
        .unwrap();
    }
    drop(open(&dir));
    assert_eq!(install_runs(&dir, "programs"), old_run(Some("dnf|dnf5")));
    assert_eq!(install_runs(&dir, "step_token"), old_run(Some("")));
    assert_eq!(install_runs(&dir, "step_sent_ms"), old_run(None));
    assert_eq!(install_runs(&dir, "dispatched_ms"), old_run(None));
}

#[test]
fn a_version_11_file_drops_the_unmarked_flag_and_keeps_its_rows() {
    let dir = Dir::new("v11-to-v12");
    fs::create_dir_all(&dir.0).unwrap();
    {
        let mut conn = Connection::open(dir.db()).unwrap();
        schema::migrate(&mut conn, &schema::MIGRATIONS[..11]).unwrap();
        conn.execute_batch(
            "INSERT INTO install_runs (id, host_id, runtime, account, argv, argv_digest, binding,
                root, started_ms, phase, seq, endpoint, programs, unmarked)
             VALUES ('old', 'h1', 'old', 'deploy (uid 1000)', '[]', 'd', 'b1', 1, 1700000000000,
                'held', 1, 'ops@web.example:22', 'dnf|dnf5', 1);",
        )
        .unwrap();
    }
    drop(open(&dir));
    assert_eq!(install_runs(&dir, "programs"), old_run(Some("dnf|dnf5")));
    assert_eq!(install_runs(&dir, "step_token"), old_run(Some("")));
}

#[test]
fn a_version_13_file_swaps_elevate_for_recovery_and_old_rows_read_it_empty() {
    let dir = Dir::new("v13-to-v14");
    fs::create_dir_all(&dir.0).unwrap();
    {
        let mut conn = Connection::open(dir.db()).unwrap();
        schema::migrate(&mut conn, &schema::MIGRATIONS[..13]).unwrap();
        conn.execute_batch(
            "INSERT INTO install_runs (id, host_id, runtime, account, argv, argv_digest, binding,
                root, started_ms, phase, seq, endpoint, programs, step_token, elevate)
             VALUES ('old', 'h1', 'old', 'deploy (uid 1000)', '[]', 'd', 'b1', 1, 1700000000000,
                'held', 1, 'ops@web.example:22', 'dnf|dnf5', '0123456789abcdef0123456789abcdef',
                '/usr/bin/sudo|/usr/bin/env');",
        )
        .unwrap();
    }
    drop(open(&dir));
    assert_eq!(install_runs(&dir, "recovery"), old_run(Some("")));
    assert_eq!(
        install_runs(&dir, "step_token"),
        old_run(Some("0123456789abcdef0123456789abcdef"))
    );
}

#[test]
fn a_version_14_file_gains_project_diff_notes_and_keeps_its_settings() {
    let dir = Dir::new("v14-to-v15");
    fs::create_dir_all(&dir.0).unwrap();
    {
        let mut conn = Connection::open(dir.db()).unwrap();
        schema::migrate(&mut conn, &schema::MIGRATIONS[..14]).unwrap();
        conn.execute(
            "INSERT INTO device_settings (id, value) VALUES ('theme', 'dark')",
            [],
        )
        .unwrap();
    }

    let opened = open(&dir);
    assert!(opened.notice.is_none());
    assert_eq!(
        futures_block(opened.store.setting("theme".into()))
            .unwrap()
            .as_deref(),
        Some("dark")
    );
    assert_eq!(
        futures_block(opened.store.list_diff_notes("project".into())).unwrap(),
        Vec::<DiffNoteRecord>::new()
    );
    let note = DiffNoteRecord {
        id: "note".into(),
        project_id: "project".into(),
        path: "src/lib.rs".into(),
        side: DiffNoteSideRecord::Old,
        start_line: 2,
        end_line: 3,
        quoted: "first\nsecond".into(),
        body: "Keep these lines".into(),
        created_ms: 42,
        revision: 1,
    };
    futures_block(opened.store.upsert_diff_note(note.clone())).unwrap();
    drop(opened);

    let reopened = open(&dir);
    assert_eq!(
        futures_block(reopened.store.list_diff_notes("project".into())).unwrap(),
        [note]
    );
    drop(reopened);
    assert_eq!(
        schema::version(&Connection::open(dir.db()).unwrap()).unwrap(),
        schema::latest()
    );
}

#[test]
fn a_version_15_file_gains_agent_links_and_keeps_its_settings() {
    let dir = Dir::new("v15-to-v16");
    fs::create_dir_all(&dir.0).unwrap();
    {
        let mut conn = Connection::open(dir.db()).unwrap();
        schema::migrate(&mut conn, &schema::MIGRATIONS[..15]).unwrap();
        conn.execute_batch(
            "INSERT INTO device_settings (id, value) VALUES ('theme', 'dark');
             INSERT INTO diff_notes (project_id, id, path, side, start_line, end_line, quoted,
                body, created_ms) VALUES ('p', 'n', 'src/lib.rs', 1, 2, 3, '', 'Keep', 42);",
        )
        .unwrap();
    }

    let opened = open(&dir);
    assert!(opened.notice.is_none());
    assert_eq!(
        futures_block(opened.store.setting("theme".into()))
            .unwrap()
            .as_deref(),
        Some("dark")
    );
    assert_eq!(
        futures_block(opened.store.list_diff_notes("p".into()))
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        futures_block(opened.store.agent_links()).unwrap(),
        Vec::<tauminus_app::state::AgentLinkRecord>::new()
    );
    let link = tauminus_app::state::AgentLinkRecord {
        session: "0123456789abcdef0123456789abcdef".into(),
        parent: None,
        conversation: Some("conv".into()),
    };
    futures_block(opened.store.put_agent_link(link.clone())).unwrap();
    drop(opened);

    assert_eq!(
        futures_block(open(&dir).store.agent_links()).unwrap(),
        [link]
    );
}

#[test]
fn listing_tampered_diff_notes_reports_corruption() {
    let dir = Dir::new("tampered-diff-notes");
    let opened = open(&dir);
    let conn = Connection::open(dir.db()).unwrap();
    for (project, path, body) in [
        ("oversized", "src/lib.rs", "é".repeat(2049)),
        ("combined", "src/lib.rs", "é".repeat(2048)),
        ("invalid", "src/\nlib.rs", "Review this".into()),
    ] {
        conn.execute(
            "INSERT INTO diff_notes (project_id, id, path, side, start_line, end_line, quoted, body, created_ms)
             VALUES (?1, 'note', ?2, 0, 1, 1, '', ?3, 0)",
            [project, path, body.as_str()],
        )
        .unwrap();
        let result = futures_block(opened.store.list_diff_notes(project.into()));
        assert!(
            matches!(result, Err(StateError::Corrupt(_))),
            "{project}: {result:?}"
        );
    }
}

#[test]
fn retiring_legacy_modes_preserves_arguments_and_local_selection() {
    let dir = Dir::new("agent-mode-upgrade");
    let state = open(&dir);
    for id in [
        "agents.mode.local",
        "agents.mode.host.lab",
        "agents.arguments",
        "agents.yolo.local.v1",
    ] {
        futures_block(state.store.put_setting(id.into(), "full-access".into())).unwrap();
    }
    drop(state);
    let state = open(&dir);
    for id in ["agents.mode.local", "agents.mode.host.lab"] {
        assert_eq!(futures_block(state.store.setting(id.into())).unwrap(), None);
    }
    for id in ["agents.arguments", "agents.yolo.local.v1"] {
        assert_eq!(
            futures_block(state.store.setting(id.into())).unwrap(),
            Some("full-access".into())
        );
    }
}
