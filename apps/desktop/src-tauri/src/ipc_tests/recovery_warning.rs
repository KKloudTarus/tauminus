// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use tauminus_app::ports::{
    HeldNote, KeptSession, KeptShells, KeptState, OutputSink, SinkClosed, TerminalStream,
};
use tauminus_app::{LocalShells, SessionManager};
use tauminus_domain::{SessionId, TerminalSize};
use tauri::Manager as _;

struct Record {
    present: AtomicBool,
    refusals: AtomicU32,
}

impl KeptShells for Record {
    fn list(&self) -> Result<Vec<KeptSession>, String> {
        Ok(if self.present.load(Ordering::SeqCst) {
            vec![KeptSession {
                id: SessionId::new(4711),
                state: KeptState::Orphaned { pid: Some(4711) },
            }]
        } else {
            Vec::new()
        })
    }
    fn attach(&self, _: SessionId) -> Result<(HeldNote, TerminalSize, TerminalStream), String> {
        unreachable!()
    }
    fn forget(&self, _: SessionId) {
        self.present.store(false, Ordering::SeqCst);
    }
    fn forget_confirmed(&self, id: SessionId) -> Result<(), String> {
        if self
            .refusals
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            })
            .is_ok()
        {
            return Err("the helper could not remove the record".into());
        }
        self.forget(id);
        Ok(())
    }
    fn set_looks(&self, _: &tauminus_app::held::Looks) {}
    fn release(&self) -> Result<tauminus_domain::hold::Upgrade, String> {
        Err("unused".into())
    }
}

struct View;
impl OutputSink for View {
    fn send_output(&self, _: u64, _: Vec<u8>) -> Result<(), SinkClosed> {
        Ok(())
    }
    fn send_exit(&self, _: Option<u32>) {}
    fn send_screen(&self, _: u64, screen: tauminus_app::ScreenSnapshot) -> bool {
        assert!(screen.contents.contains("4711"));
        true
    }
}

#[test]
fn native_display_and_close_report_cleanup_failure_and_allow_retry() {
    let (app, _scratch) = super::app("recovery-cleanup-failure");
    let record = Arc::new(Record {
        present: AtomicBool::new(true),
        refusals: AtomicU32::new(2),
    });
    let kept: Arc<dyn KeptShells> = record.clone();
    let sessions = app.state::<Arc<SessionManager>>();
    let id = SessionId::new(4711);
    let attached = tauri::async_runtime::block_on(async {
        assert!(app.state::<LocalShells>().restore(&kept, None));
        sessions.attach_view(id, View).await.unwrap()
    });
    assert!(attached.recovery);
    let native_attached = super::call(
        &app,
        "session_attach",
        serde_json::json!({
            "id": id.hex(), "kind": "local", "onOutput": "__CHANNEL__:52", "onExit": "__CHANNEL__:53"
        }),
    )
    .unwrap();
    assert_eq!(native_attached["recovery"], true);
    let confirm =
        serde_json::json!({ "id": id.hex(), "view": native_attached["view"], "bytes": 0 });
    let refused = super::call(&app, "session_acknowledge", confirm.clone()).unwrap_err();
    assert_eq!(refused["code"], "unavailable");
    assert!(record.present.load(Ordering::SeqCst));
    assert!(!sessions.list()[0].seen);
    let refused =
        super::call(&app, "session_close", serde_json::json!({"id": id.hex()})).unwrap_err();
    assert_eq!(refused["code"], "unavailable");
    assert_eq!(sessions.list().len(), 0);
    assert!(record.present.load(Ordering::SeqCst));
    super::call(&app, "session_acknowledge", confirm).unwrap();
    assert!(!record.present.load(Ordering::SeqCst));
    assert_eq!(sessions.list().len(), 0);
    super::call(&app, "session_close", serde_json::json!({"id": id.hex()})).unwrap();
    assert_eq!(sessions.list().len(), 0);
}

#[test]
fn automatic_close_keeps_an_unread_warning_until_explicit_dismissal() {
    let (app, _scratch) = super::app("automatic-recovery-close");
    let record = Arc::new(Record {
        present: AtomicBool::new(true),
        refusals: AtomicU32::new(0),
    });
    let kept: Arc<dyn KeptShells> = record.clone();
    let sessions = app.state::<Arc<SessionManager>>();
    let id = SessionId::new(4711);
    tauri::async_runtime::block_on(async {
        assert!(app.state::<LocalShells>().restore(&kept, None));
    });
    super::call(
        &app,
        "session_close",
        serde_json::json!({"id": id.hex(), "preserveRecovery": true}),
    )
    .unwrap();
    assert!(record.present.load(Ordering::SeqCst));
    assert_eq!(sessions.list().len(), 1);
    assert!(!sessions.list()[0].seen);
    let refused =
        super::call(&app, "session_close", serde_json::json!({"id": id.hex()})).unwrap_err();
    assert_eq!(refused["code"], "recovery_kept");
    assert!(record.present.load(Ordering::SeqCst));
    assert_eq!(sessions.list().len(), 0);
    let attached = super::call(
        &app,
        "session_attach",
        serde_json::json!({
            "id": id.hex(), "kind": "local", "onOutput": "__CHANNEL__:54", "onExit": "__CHANNEL__:55"
        }),
    )
    .unwrap();
    assert_eq!(attached["recovery"], true);
    assert!(record.present.load(Ordering::SeqCst));
    super::call(
        &app,
        "session_acknowledge",
        serde_json::json!({"id": id.hex(), "view": attached["view"], "bytes": 0}),
    )
    .unwrap();
    assert!(!record.present.load(Ordering::SeqCst));
    super::call(&app, "session_close", serde_json::json!({"id": id.hex()})).unwrap();
    assert_eq!(sessions.list().len(), 0);
}
