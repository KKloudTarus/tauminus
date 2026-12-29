// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared helpers for finished archive recovery tests.
use super::recovery_matrix::informed_partial_choice::pending_without_original_wal;
use super::*;
use std::path::Path;

pub(super) fn journal(dir: &Dir) -> PathBuf {
    dir.0.join("state.db.quarantine")
}

pub(super) fn value(dir: &Dir) -> serde_json::Value {
    serde_json::from_slice(&fs::read(journal(dir)).unwrap()).unwrap()
}

pub(super) fn put(dir: &Dir, v: &serde_json::Value) {
    fs::write(journal(dir), serde_json::to_vec(v).unwrap()).unwrap();
}

pub(super) fn to_main(dir: &Dir, phase: u8) {
    let v = value(dir);
    put(
        dir,
        &serde_json::json!({"phase":phase,"time":v["time"],"paths":v["paths"]}),
    );
}

pub(super) fn open_or_choice(tag: &str, dir: &Dir, now: u64) -> StateOpened {
    match SqliteStateStore::open_at(&dir.0, now) {
        Ok(opened) => opened,
        Err(error) => {
            let choice = SqliteStateStore::recovery_choice(&dir.0, &error)
                .unwrap_or_else(|e| panic!("{tag}: choice after {error:?}: {e:?}"));
            SqliteStateStore::start_empty_for_choice(&dir.0, now, &choice)
                .unwrap_or_else(|e| panic!("{tag}: reset after {error:?}: {e:?}"))
        }
    }
}

pub(super) fn claims_missing(warning: &str, name: &str) -> bool {
    warning
        .split(" is missing at this path")
        .next()
        .filter(|_| warning.contains(" is missing at this path"))
        .and_then(|before| before.rsplit("the preserved file ").next())
        .is_some_and(|names| names.split(" and ").any(|listed| listed == name))
}

/// Opens, saves, and checks that every listed missing name and saved warning
/// is still reported and that existing listed archive files are unchanged.
pub(super) fn go_notice(
    tag: &str,
    dir: &Dir,
    now: u64,
) -> (bool, tauminus_app::state::QuarantineNotice) {
    let before = match fs::read(journal(dir)) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            serde_json::json!({"phase":3,"time":STAMP,"paths":[],"warnings":{}})
        }
        Err(error) => panic!("{tag}: {error}"),
    };
    let listed: Vec<(PathBuf, Vec<u8>)> = before["paths"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| {
            let path = PathBuf::from(p.as_str().unwrap());
            let bytes = fs::read(&path).ok()?;
            Some((path, bytes))
        })
        .collect();
    let opened = match SqliteStateStore::open_at(&dir.0, now) {
        Ok(opened) => (opened, true),
        Err(error) => {
            let choice = SqliteStateStore::recovery_choice(&dir.0, &error)
                .unwrap_or_else(|e| panic!("{tag}: choice after {error:?}: {e:?}"));
            let opened = SqliteStateStore::start_empty_for_choice(&dir.0, now, &choice)
                .unwrap_or_else(|e| panic!("{tag}: reset after {error:?}: {e:?}"));
            (opened, false)
        }
    };
    let (opened, direct) = opened;
    futures_block(opened.store.put_setting("review".into(), "saved".into())).unwrap();
    let notice = opened.notice.expect("undismissed recovery notice");
    for path in before["paths"].as_array().unwrap() {
        let path = Path::new(path.as_str().unwrap());
        let name = path.file_name().unwrap().to_str().unwrap();
        let pending_destination = before["phase"] == 1
            && before["time"]
                .as_str()
                .is_some_and(|stamp| name.starts_with(&format!("state.db.broken-{stamp}")));
        if pending_destination {
            continue;
        }
        if path.exists() {
            assert!(
                !notice
                    .warnings
                    .iter()
                    .any(|warning| claims_missing(warning, name)),
                "{tag}: restored name still reported missing: {name}: {notice:?}"
            );
        } else {
            assert!(
                notice.files.iter().any(|file| file == name),
                "{tag}: missing expected name {name}: {notice:?}"
            );
            assert!(
                notice
                    .warnings
                    .iter()
                    .any(|warning| claims_missing(warning, name)),
                "{tag}: no missing warning for {name}: {notice:?}"
            );
        }
    }
    if let Some(warnings) = before["warnings"].as_object() {
        for warning in warnings.values().filter_map(|value| {
            value
                .as_str()
                .or_else(|| value.get("text").and_then(|text| text.as_str()))
        }) {
            if warning.contains("is missing at this path") {
                continue;
            }
            assert!(
                notice
                    .warnings
                    .iter()
                    .any(|current| current.contains(warning)),
                "{tag}: saved warning lost: {warning}: {notice:?}"
            );
        }
    }
    for (path, bytes) in listed {
        assert_eq!(
            fs::read(&path).ok().as_deref(),
            Some(bytes.as_slice()),
            "{tag}: listed archive file changed: {}",
            path.display()
        );
    }
    drop(opened.store);
    (direct, notice)
}

pub(super) fn go(tag: &str, dir: &Dir, now: u64) -> bool {
    go_notice(tag, dir, now).0
}

pub(super) fn dismiss_ends_notice(tag: &str, dir: &Dir, now: u64) {
    let opened = open_or_choice(tag, dir, now);
    let notice = opened.notice.expect("notice before dismissal");
    futures_block(opened.store.put_setting("review".into(), "dismiss".into())).unwrap();
    futures_block(opened.store.dismiss_notice(notice.generation)).unwrap();
    assert!(
        futures_block(opened.store.pending_notice())
            .unwrap()
            .is_none(),
        "{tag}: notice survived dismissal"
    );
    drop(opened.store);
    let reopened = open_or_choice(tag, dir, now + 1);
    assert!(
        reopened.notice.is_none(),
        "{tag}: notice returned after dismissal"
    );
}

pub(super) fn damaged(name: &str) -> Dir {
    let dir = Dir::new(name);
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.db(), garbage()).unwrap();
    drop(SqliteStateStore::open_at(&dir.0, NOW).unwrap());
    dir
}

pub(super) fn has_doubt(notice: &tauminus_app::state::QuarantineNotice, name: &str) -> bool {
    notice.warnings.iter().any(|warning| {
        warning.contains(name)
            && (warning.contains("Committed changes may be missing")
                || warning.contains("could not be verified")
                || warning.contains("missing at this path"))
    })
}

pub(super) fn assert_well_named(tag: &str, notice: &tauminus_app::state::QuarantineNotice) {
    for warning in &notice.warnings {
        assert!(
            !warning.contains("missing:  ") && !warning.contains("missing: could"),
            "{tag}: blank missing warning: {warning:?}"
        );
        assert!(
            !warning.ends_with(
                ": could not be verified. Keep the surviving files together for recovery."
            ) || warning.contains(".broken-"),
            "{tag}: warning without a name: {warning:?}"
        );
    }
}

pub(super) fn partial() -> Dir {
    let dir = pending_without_original_wal(Some(false));
    let e = open_err(&dir);
    let c = SqliteStateStore::recovery_choice(&dir.0, &e).unwrap();
    drop(SqliteStateStore::start_empty_for_choice(&dir.0, NOW + 10, &c).unwrap());
    dir
}

pub(super) fn partial_db(dir: &Dir) -> PathBuf {
    let v = value(dir);
    let (s, _) = v["groups"]
        .as_object()
        .unwrap()
        .iter()
        .find(|(_, g)| !g[0].is_null() && !g[0]["incomplete"].is_null())
        .unwrap();
    dir.0.join(format!("state.db.broken-{s}"))
}
