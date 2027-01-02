// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use tauminus_domain::agent_call_wire::{ENDPOINT_VARIABLE, HELPER_VARIABLE, SESSION_VARIABLE};
use tauminus_domain::{LocalShell, SessionId, SessionMeta, TerminalSize};

use crate::agents::AgentSessions;
use crate::ports::{
    FoundShell, HeldNote, KeptSession, KeptShells, KeptState, OutputSink, PtyLauncher, ScreenModel,
    ShellFinder, StreamFollower,
};
use crate::session::{SessionEnd, SessionError, SessionManager};

/// A shell asked for by path that is not one This computer offers.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0} is not a shell found on this computer")]
pub struct UnknownShell(pub String);

type Follower = Arc<dyn StreamFollower>;
type Rejoin = dyn Fn(SessionId, Option<Follower>) -> Option<Follower> + Send + Sync;

/// What a local terminal is told so that `tauminus` works in it (#1187).
pub struct CallSetup {
    /// Where the app listens, when it can.
    pub endpoint: Option<String>,
    /// The verified helper, when this build has one. Blocks.
    pub helper: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    /// Where a terminal starts that no folder is asked for.
    pub home: Option<String>,
    /// Let a reattached local agent reclaim its private launch files.
    pub rejoin: Option<Arc<Rejoin>>,
}

impl std::fmt::Debug for CallSetup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CallSetup").finish_non_exhaustive()
    }
}

/// Opens local shell sessions.
#[derive(Clone)]
pub struct LocalShells {
    launcher: Arc<dyn PtyLauncher>,
    sessions: Arc<SessionManager>,
    finder: Option<Arc<dyn ShellFinder>>,
    calls: Option<Arc<CallSetup>>,
    /// The folder each terminal of this run was started in.
    folders: Arc<Mutex<HashMap<SessionId, String>>>,
}

impl std::fmt::Debug for LocalShells {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalShells").finish_non_exhaustive()
    }
}

impl LocalShells {
    pub fn new(launcher: Arc<dyn PtyLauncher>, sessions: Arc<SessionManager>) -> Self {
        Self {
            launcher,
            sessions,
            finder: None,
            calls: None,
            folders: Arc::default(),
        }
    }

    /// Tells every terminal it starts what `tauminus` needs.
    #[must_use]
    pub fn with_calls(mut self, calls: CallSetup) -> Self {
        self.calls = Some(Arc::new(calls));
        self
    }

    /// The folder session `id` was started in, if this run of the app started
    /// it. Calls read their limits there, wherever the program went since.
    pub fn launch_folder(&self, id: SessionId) -> Option<String> {
        let folders = self.folders.lock().unwrap_or_else(PoisonError::into_inner);
        folders.get(&id).cloned()
    }

    /// `shell` with the variables that name session `id` and the app.
    fn told(&self, id: SessionId, shell: &LocalShell) -> LocalShell {
        let mut shell = shell.clone();
        let Some(calls) = &self.calls else {
            return shell;
        };
        let mut tell = |name: &str, value: String| shell.env.push((name.to_owned(), value));
        tell(SESSION_VARIABLE, id.hex());
        if let Some(endpoint) = &calls.endpoint {
            tell(ENDPOINT_VARIABLE, endpoint.clone());
        }
        if let Some(helper) = (calls.helper)() {
            tell(HELPER_VARIABLE, helper);
        }
        shell
    }

    fn remember(&self, id: SessionId, shell: &LocalShell) {
        let folder = match &shell.cwd {
            Some(cwd) => cwd.to_str().map(str::to_owned),
            None => self.calls.as_ref().and_then(|calls| calls.home.clone()),
        };
        if let Some(folder) = folder {
            let mut folders = self.folders.lock().unwrap_or_else(PoisonError::into_inner);
            folders.insert(id, folder);
        }
    }

    /// Offers the shells `finder` finds. Without one only the default shell
    /// starts, and [`shells`](Self::shells) is empty.
    #[must_use]
    pub fn with_finder(mut self, finder: Arc<dyn ShellFinder>) -> Self {
        self.finder = Some(finder);
        self
    }

    /// The shells a new terminal may start: the default first. Looks at the
    /// file system, so async callers run it on a blocking thread.
    pub fn shells(&self) -> Vec<FoundShell> {
        self.finder.as_ref().map(|f| f.shells()).unwrap_or_default()
    }

    /// `base` started with the shell at `path` instead of the default one,
    /// for one session only (spec 7.2-R4). `None` and the default shell's
    /// path leave `base` as it is. Only a shell [`shells`](Self::shells)
    /// lists is started: a path from the view is never run as given.
    ///
    /// # Errors
    /// [`UnknownShell`] when `path` is not a listed shell.
    pub fn with_shell(
        &self,
        base: LocalShell,
        path: Option<&str>,
    ) -> Result<LocalShell, UnknownShell> {
        let Some(path) = path else { return Ok(base) };
        let found = self
            .shells()
            .into_iter()
            .find(|shell| shell.path == path)
            .ok_or_else(|| UnknownShell(path.to_owned()))?;
        if found.default {
            return Ok(base);
        }
        Ok(LocalShell {
            program: Some(found.path),
            args: found.args,
            ..base
        })
    }

    /// Starts the executable and argv chosen by the native agent planner, as
    /// session `id`.
    pub fn launch_agent(
        &self,
        id: SessionId,
        process: &LocalShell,
        size: TerminalSize,
        note: &HeldNote,
    ) -> Result<crate::ports::TerminalStream, SessionError> {
        let stream = self
            .launcher
            .launch_kept(id, &self.told(id, process), size, note)
            .map_err(SessionError::Launch)?;
        self.remember(id, process);
        Ok(stream)
    }

    /// Where its sessions are.
    #[must_use]
    pub fn sessions(&self) -> &SessionManager {
        &self.sessions
    }

    /// Goes on with the shells from before this run of the app, and lists
    /// those that are over so their tabs can say how they ended. The agents
    /// among them are in `agents` again. Blocks, on a blocking thread of a tokio runtime.
    ///
    /// A session that cannot be reached is shown as such and never started
    /// again: it may still run. `false` when discovery failed or omitted
    /// records, so that an incomplete search is not taken for absence.
    pub fn restore(
        &self,
        kept: &Arc<dyn KeptShells>,
        agents: Option<(&Arc<AgentSessions>, &dyn ScreenModel)>,
    ) -> bool {
        let (found, complete) = match kept.listing() {
            Ok(found) => found,
            Err(why) => {
                tracing::warn!(%why, "the kept sessions could not be listed");
                return false;
            }
        };
        let (silent, here): (Vec<_>, Vec<_>) =
            (found.into_iter()).partition(|one| one.state == KeptState::Unreachable);
        for one in here {
            self.restore_one(Arc::clone(kept), one, agents);
        }
        // Each is given its time to answer, and the window waits for the last.
        let runtime = tokio::runtime::Handle::current();
        std::thread::scope(|scope| {
            for one in silent {
                let runtime = &runtime;
                let kept = Arc::clone(kept);
                scope.spawn(move || {
                    let _runtime = runtime.enter();
                    self.restore_one(kept, one, agents);
                });
            }
        });
        complete
    }

    fn restore_one(
        &self,
        kept: Arc<dyn KeptShells>,
        KeptSession { id, state }: KeptSession,
        agents: Option<(&Arc<AgentSessions>, &dyn ScreenModel)>,
    ) {
        let slot = match self.sessions.reserve_as(id) {
            Ok(slot) => slot,
            // A later look finds those that this run opened too.
            Err(SessionError::Here(_)) => return,
            Err(error) => {
                tracing::warn!(%id, %error, "a kept session is not shown");
                return;
            }
        };
        let meta = SessionMeta::local();
        let orphan;
        let (words, code, lost) = match state {
            KeptState::Here | KeptState::Unreachable => match kept.attach(id) {
                Ok((note, size, stream)) => {
                    let meta = SessionMeta {
                        agent: note.agent.is_some(),
                        ..meta
                    };
                    let slot = slot.with_size(size);
                    let back = note.agent.as_ref().zip(agents);
                    let back = back.and_then(|(agent, (list, screens))| {
                        let back = list.returning(agent, &tauminus_domain::HostRef::Local);
                        let back = back.inspect_err(|error| {
                            tracing::warn!(%id, %error, "a kept agent is not in the list");
                        });
                        Some((back.ok()?, list, screens))
                    });
                    let follower = back.as_ref().map(|(one, ..)| Arc::clone(&one.follower));
                    let follower = if meta.agent
                        && let Some(rejoin) =
                            self.calls.as_ref().and_then(|calls| calls.rejoin.as_ref())
                    {
                        rejoin(id, follower)
                    } else {
                        follower
                    };
                    self.sessions.attach_kept(slot, stream, meta, follower);
                    if let Some((one, list, screens)) = back {
                        list.returned(&one, id, screens, size, &self.sessions);
                    }
                    return;
                }
                Err(why) => {
                    tracing::warn!(%id, %why, "a kept session could not be reached");
                    let words = "This session does not answer. It may still run.";
                    (words, None, true)
                }
            },
            KeptState::Ended { code } => {
                ("This session ended while Tauminus was closed.", code, false)
            }
            KeptState::Lost { restarted: true } => (
                "This session ended because the computer restarted.",
                None,
                true,
            ),
            KeptState::Orphaned { pid } => {
                orphan = crate::held::orphan_words(pid);
                (&*orphan, None, true)
            }
            KeptState::Unreadable => (
                "This session was lost. Its program may still run; its state could not be checked.",
                None,
                true,
            ),
            KeptState::Lost { restarted: false } => (
                "This session was lost: the process that kept it is gone.",
                None,
                true,
            ),
        };
        let record = match state {
            KeptState::Orphaned { .. }
            | KeptState::Unreadable
            | KeptState::Lost { restarted: false } => Some(kept),
            KeptState::Here | KeptState::Unreachable => None,
            KeptState::Ended { .. } | KeptState::Lost { restarted: true } => {
                kept.forget(id);
                None
            }
        };
        self.sessions.keep_ended_record(
            slot,
            meta,
            words,
            SessionEnd {
                code,
                signal: None,
                lost,
            },
            record,
        );
    }

    /// Starts a local shell and streams its output to `sink` until it exits.
    ///
    /// Launching a process blocks for the length of a fork and exec, so async
    /// callers should run this on a blocking thread. Must run inside a tokio
    /// runtime, which blocking threads spawned by tokio are.
    pub fn open(
        &self,
        shell: &LocalShell,
        size: TerminalSize,
        sink: impl OutputSink,
    ) -> Result<SessionId, SessionError> {
        let slot = self.sessions.reserve()?;
        let told = self.told(slot.id(), shell);
        let stream = self
            .launcher
            .launch_kept(slot.id(), &told, size, &HeldNote::default())
            .map_err(SessionError::Launch)?;
        self.remember(slot.id(), shell);
        Ok(self
            .sessions
            .attach(slot.with_size(size), stream, sink, SessionMeta::local()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::SessionConfig;

    struct DurableLost(std::sync::atomic::AtomicBool, KeptState);

    struct PartialLost(DurableLost);

    struct UnreliableLost {
        record: DurableLost,
        refusals: std::sync::atomic::AtomicUsize,
    }
    impl KeptShells for UnreliableLost {
        fn list(&self) -> Result<Vec<KeptSession>, String> {
            self.record.list()
        }
        fn attach(
            &self,
            _: SessionId,
        ) -> Result<(HeldNote, TerminalSize, crate::ports::TerminalStream), String> {
            unreachable!()
        }
        fn forget(&self, id: SessionId) {
            self.record.forget(id);
        }
        fn forget_confirmed(&self, id: SessionId) -> Result<(), String> {
            if self
                .refusals
                .try_update(
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                    |left| left.checked_sub(1),
                )
                .is_ok()
            {
                return Err("the helper could not remove the record".into());
            }
            self.forget(id);
            Ok(())
        }
        fn set_looks(&self, _: &crate::held::Looks) {}
        fn release(&self) -> Result<tauminus_domain::hold::Upgrade, String> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn failed_display_or_close_cleanup_is_not_accepted_and_can_be_retried_after_restart() {
        for close in [false, true] {
            let record: Arc<dyn KeptShells> = Arc::new(UnreliableLost {
                record: DurableLost(
                    std::sync::atomic::AtomicBool::new(true),
                    KeptState::Orphaned { pid: Some(4711) },
                ),
                refusals: std::sync::atomic::AtomicUsize::new(if close { 2 } else { 1 }),
            });
            let id = SessionId::new(4711);
            let app = shells();
            assert!(app.restore(&record, None));
            let attached = app
                .sessions
                .attach_view(id, RecoveryView(true, None))
                .await
                .unwrap();
            let result = if close {
                assert!(matches!(
                    app.sessions.confirm_display(id, attached.view).await,
                    Err(SessionError::RecoveryRecord(_))
                ));
                app.sessions.close_and_wait(id).await
            } else {
                app.sessions.confirm_display(id, attached.view).await
            };
            assert!(matches!(result, Err(SessionError::RecoveryRecord(_))));
            if close {
                assert_eq!(app.sessions.list(), []);
            } else {
                assert!(!app.sessions.list()[0].seen);
            }
            assert_eq!(record.list().unwrap().len(), 1);
            drop(app);
            let app = shells();
            assert!(app.restore(&record, None));
            let attached = app
                .sessions
                .attach_view(id, RecoveryView(true, None))
                .await
                .unwrap();
            if close {
                app.sessions
                    .confirm_display(id, attached.view)
                    .await
                    .unwrap();
                app.sessions.close_and_wait(id).await.unwrap();
                assert_eq!(app.sessions.list().len(), 0);
            } else {
                app.sessions
                    .confirm_display(id, attached.view)
                    .await
                    .unwrap();
                assert!(app.sessions.list()[0].seen);
            }
            assert_eq!(record.list().unwrap().len(), 0);
        }
    }
    impl KeptShells for PartialLost {
        fn list(&self) -> Result<Vec<KeptSession>, String> {
            self.0.list()
        }
        fn listing(&self) -> Result<(Vec<KeptSession>, bool), String> {
            Ok((self.list()?, false))
        }
        fn attach(
            &self,
            _: SessionId,
        ) -> Result<(HeldNote, TerminalSize, crate::ports::TerminalStream), String> {
            unreachable!()
        }
        fn forget(&self, id: SessionId) {
            self.0.forget(id);
        }
        fn set_looks(&self, _: &crate::held::Looks) {}
        fn release(&self) -> Result<tauminus_domain::hold::Upgrade, String> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn a_partial_listing_restores_known_warnings_without_claiming_discovery_is_complete() {
        let record: Arc<dyn KeptShells> = Arc::new(PartialLost(DurableLost(
            std::sync::atomic::AtomicBool::new(true),
            KeptState::Orphaned { pid: Some(4711) },
        )));
        let app = shells();
        for _ in 0..2 {
            assert!(!app.restore(&record, None));
            assert_eq!(app.sessions.list().len(), 1);
            assert_eq!(record.list().unwrap().len(), 1);
        }
    }

    impl KeptShells for DurableLost {
        fn list(&self) -> Result<Vec<KeptSession>, String> {
            Ok(if self.0.load(std::sync::atomic::Ordering::SeqCst) {
                vec![KeptSession {
                    id: SessionId::new(4711),
                    state: self.1,
                }]
            } else {
                vec![]
            })
        }
        fn attach(
            &self,
            _: SessionId,
        ) -> Result<(HeldNote, TerminalSize, crate::ports::TerminalStream), String> {
            unreachable!()
        }
        fn forget(&self, _: SessionId) {
            self.0.store(false, std::sync::atomic::Ordering::SeqCst);
        }
        fn set_looks(&self, _: &crate::held::Looks) {}
        fn release(&self) -> Result<tauminus_domain::hold::Upgrade, String> {
            unreachable!()
        }
    }

    struct RecoveryView(bool, Option<u64>);
    impl OutputSink for RecoveryView {
        fn page(&self) -> Option<u64> {
            self.1
        }
        fn send_output(&self, _: u64, _: Vec<u8>) -> Result<(), crate::ports::SinkClosed> {
            Ok(())
        }
        fn send_exit(&self, _: Option<u32>) {}
        fn send_screen(&self, _: u64, snapshot: crate::ScreenSnapshot) -> bool {
            let expected: serde_json::Value = serde_json::from_str(include_str!(
                "../../../ci/fixtures/terminal/lost-session-recovery.json"
            ))
            .unwrap();
            assert_eq!(
                serde_json::json!({
                    "size": { "cols": snapshot.size.cols(), "rows": snapshot.size.rows() },
                    "contents": snapshot.contents,
                }),
                expected
            );
            assert!(snapshot.contents.contains("This session was lost"));
            assert!(snapshot.contents.contains("4711"));
            assert!(snapshot.contents.contains("still runs"));
            self.0
        }
    }

    struct ForegroundView;
    impl OutputSink for ForegroundView {
        fn send_output(&self, _: u64, _: Vec<u8>) -> Result<(), crate::ports::SinkClosed> {
            Ok(())
        }
        fn send_exit(&self, _: Option<u32>) {}
        fn send_screen(&self, _: u64, _: crate::ScreenSnapshot) -> bool {
            true
        }
    }

    #[tokio::test]
    async fn an_unopened_lost_tab_retains_its_record_across_app_restarts() {
        let record: Arc<dyn KeptShells> = Arc::new(DurableLost(
            std::sync::atomic::AtomicBool::new(true),
            KeptState::Orphaned { pid: Some(4711) },
        ));
        for _ in 0..2 {
            let app = shells();
            assert!(app.restore(&record, None));
            let foreground = app.sessions.reserve().unwrap();
            let foreground_id = foreground.id();
            app.sessions.keep_ended(
                foreground,
                SessionMeta::local(),
                "foreground",
                SessionEnd::default(),
                None,
            );
            app.sessions
                .attach_view(foreground_id, ForegroundView)
                .await
                .unwrap();
            app.sessions
                .attach_view(SessionId::new(4711), RecoveryView(true, None))
                .await
                .unwrap();
            assert_eq!(record.list().unwrap().len(), 1);
            assert!(
                !app.sessions
                    .list()
                    .iter()
                    .find(|one| one.id == SessionId::new(4711))
                    .unwrap()
                    .seen
            );
            drop(app);
            assert_eq!(record.list().unwrap().len(), 1);
        }
        let app = shells();
        assert!(app.restore(&record, None));
        let id = SessionId::new(4711);
        assert!(
            app.sessions
                .attach_view(id, RecoveryView(false, None))
                .await
                .is_err()
        );
        assert_eq!(record.list().unwrap().len(), 1);
        let stale_page = app.sessions.page();
        app.sessions.page_gone();
        assert!(
            app.sessions
                .attach_view(id, RecoveryView(true, Some(stale_page)))
                .await
                .is_err()
        );
        assert_eq!(record.list().unwrap().len(), 1);
        let shown = app
            .sessions
            .attach_view(id, RecoveryView(true, None))
            .await
            .unwrap();
        assert!(shown.end.unwrap().lost);
        assert!(shown.recovery);
        assert_eq!(record.list().unwrap().len(), 1);
        app.sessions.confirm_display(id, shown.view).await.unwrap();
        assert!(
            !app.sessions
                .attach_view(id, RecoveryView(true, None))
                .await
                .unwrap()
                .recovery
        );
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !record.list().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    struct RawRecord(std::sync::atomic::AtomicBool);

    impl KeptShells for RawRecord {
        fn list(&self) -> Result<Vec<KeptSession>, String> {
            if !self.0.load(std::sync::atomic::Ordering::SeqCst) {
                return Ok(Vec::new());
            }
            Ok(crate::held_host::kept_sessions(&format!(
                r#"{{"id":"{:032x}","state":"lost","restarted":false}}"#,
                4711_u128
            )))
        }
        fn attach(
            &self,
            _: SessionId,
        ) -> Result<(HeldNote, TerminalSize, crate::ports::TerminalStream), String> {
            unreachable!()
        }
        fn forget(&self, _: SessionId) {
            self.0.store(false, std::sync::atomic::Ordering::SeqCst);
        }
        fn set_looks(&self, _: &crate::held::Looks) {}
        fn release(&self) -> Result<tauminus_domain::hold::Upgrade, String> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn an_unreadable_record_says_the_program_may_still_run() {
        struct WarningView(Arc<Mutex<Option<String>>>);
        impl OutputSink for WarningView {
            fn send_output(&self, _: u64, _: Vec<u8>) -> Result<(), crate::ports::SinkClosed> {
                Ok(())
            }
            fn send_exit(&self, _: Option<u32>) {}
            fn send_screen(&self, _: u64, _: crate::ScreenSnapshot) -> bool {
                true
            }
            fn send_recovery_lost(&self, warning: &str) {
                *self.0.lock().unwrap() = Some(warning.to_owned());
            }
        }
        let record: Arc<dyn KeptShells> =
            Arc::new(RawRecord(std::sync::atomic::AtomicBool::new(true)));
        let app = shells();
        assert!(app.restore(&record, None));
        let words = Arc::new(Mutex::new(None));
        app.sessions
            .attach_view(SessionId::new(4711), WarningView(Arc::clone(&words)))
            .await
            .unwrap();
        let words = words.lock().unwrap();
        let words = words.as_deref().expect("generated recovery warning");
        assert!(words.contains("may still run"), "{words}");
        assert!(!words.contains("still runs"), "{words}");
        assert_eq!(record.list().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_restored_local_loss_reports_its_generated_warning_separately() {
        struct WarningView(Arc<Mutex<Option<String>>>);
        impl OutputSink for WarningView {
            fn send_output(&self, _: u64, _: Vec<u8>) -> Result<(), crate::ports::SinkClosed> {
                Ok(())
            }
            fn send_exit(&self, _: Option<u32>) {}
            fn send_screen(&self, _: u64, _: crate::ScreenSnapshot) -> bool {
                true
            }
            fn send_recovery_lost(&self, warning: &str) {
                *self.0.lock().unwrap() = Some(warning.to_owned());
            }
        }
        for pid in [Some(4711), None] {
            let record: Arc<dyn KeptShells> = Arc::new(DurableLost(
                std::sync::atomic::AtomicBool::new(true),
                KeptState::Orphaned { pid },
            ));
            let app = shells();
            assert!(app.restore(&record, None));
            let words = Arc::new(Mutex::new(None));
            app.sessions
                .attach_view(SessionId::new(4711), WarningView(Arc::clone(&words)))
                .await
                .unwrap();
            let words = words.lock().unwrap();
            let words = words.as_deref().expect("generated recovery warning");
            if pid.is_some() {
                assert!(words.contains("still runs (process 4711)"));
            } else {
                assert!(words.contains("still runs"));
                assert!(!words.contains("(process "));
            }
            assert_eq!(record.list().unwrap().len(), 1);
        }
    }

    struct RecordedWarning {
        warnings: Vec<String>,
        lost: usize,
        exited: Vec<Option<u32>>,
    }
    impl OutputSink for Arc<Mutex<RecordedWarning>> {
        fn send_output(&self, _: u64, _: Vec<u8>) -> Result<(), crate::ports::SinkClosed> {
            Ok(())
        }
        fn send_exit(&self, code: Option<u32>) {
            self.lock().unwrap().exited.push(code);
        }
        fn send_lost(&self) {
            self.lock().unwrap().lost += 1;
        }
        fn send_recovery_lost(&self, warning: &str) {
            self.lock().unwrap().warnings.push(warning.to_owned());
        }
        fn send_screen(&self, _: u64, snapshot: crate::ScreenSnapshot) -> bool {
            assert!(snapshot.contents.contains("4711"));
            true
        }
    }

    #[tokio::test]
    async fn a_confirmed_warning_keeps_its_process_detail_when_the_view_reattaches() {
        let record: Arc<dyn KeptShells> = Arc::new(DurableLost(
            std::sync::atomic::AtomicBool::new(true),
            KeptState::Orphaned { pid: Some(4711) },
        ));
        let app = shells();
        assert!(app.restore(&record, None));
        let id = SessionId::new(4711);
        let view = Arc::new(Mutex::new(RecordedWarning {
            warnings: Vec::new(),
            lost: 0,
            exited: Vec::new(),
        }));
        let first = app
            .sessions
            .attach_view(id, Arc::clone(&view))
            .await
            .unwrap();
        assert!(first.recovery);
        assert!(view.lock().unwrap().warnings[0].contains("(process 4711)"));
        app.sessions.confirm_display(id, first.view).await.unwrap();
        assert_eq!(record.list().unwrap().len(), 0);
        let second = app
            .sessions
            .attach_view(id, Arc::clone(&view))
            .await
            .unwrap();
        assert!(!second.recovery);
        let (warnings, lost, exited) = {
            let shown = view.lock().unwrap();
            (shown.warnings.clone(), shown.lost, shown.exited.clone())
        };
        assert_eq!(warnings.len(), 2);
        assert!(warnings[1].contains("(process 4711)"), "{warnings:?}");
        assert_eq!(lost, 0);
        assert_eq!(exited, []);
        app.sessions.close_and_wait(id).await.unwrap();
        assert!(matches!(
            app.sessions.attach_view(id, Arc::clone(&view)).await,
            Err(SessionError::NotFound(gone)) if gone == id
        ));
    }

    #[tokio::test]
    async fn only_the_current_page_and_view_can_confirm_a_recovery_warning() {
        let record: Arc<dyn KeptShells> = Arc::new(DurableLost(
            std::sync::atomic::AtomicBool::new(true),
            KeptState::Orphaned { pid: Some(4711) },
        ));
        let app = shells();
        assert!(app.restore(&record, None));
        let id = SessionId::new(4711);
        let first = app
            .sessions
            .attach_view(id, RecoveryView(true, None))
            .await
            .unwrap();
        let second = app
            .sessions
            .attach_view(id, RecoveryView(true, None))
            .await
            .unwrap();
        assert_ne!(first.view, second.view);
        app.sessions.confirm_display(id, first.view).await.unwrap();
        app.sessions.acknowledge(id, second.view, 1).unwrap();
        assert!(!app.sessions.list()[0].seen);
        assert_eq!(record.list().unwrap().len(), 1);
        app.sessions.page_gone();
        app.sessions.confirm_display(id, second.view).await.unwrap();
        assert!(!app.sessions.list()[0].seen);
        let current = app
            .sessions
            .attach_view(id, RecoveryView(true, Some(app.sessions.page())))
            .await
            .unwrap();
        app.sessions
            .confirm_display(id, current.view)
            .await
            .unwrap();
        assert!(app.sessions.list()[0].seen);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !record.list().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn closing_an_unopened_lost_tab_keeps_its_record_until_displayed() {
        let record: Arc<dyn KeptShells> = Arc::new(DurableLost(
            std::sync::atomic::AtomicBool::new(true),
            KeptState::Orphaned { pid: Some(4711) },
        ));
        let app = shells();
        assert!(app.restore(&record, None));
        let id = SessionId::new(4711);
        assert!(matches!(
            app.sessions.close(id),
            Err(SessionError::RecoveryRecord(_))
        ));
        assert_eq!(record.list().unwrap().len(), 1);
        drop(app);
        let app = shells();
        assert!(app.restore(&record, None));
        let attached = app
            .sessions
            .attach_view(id, RecoveryView(true, None))
            .await
            .unwrap();
        app.sessions
            .confirm_display(id, attached.view)
            .await
            .unwrap();
        app.sessions.close(id).unwrap();
        assert_eq!(record.list().unwrap(), []);
    }

    #[test]
    fn closing_an_unread_lost_tab_without_a_runtime_keeps_its_record() {
        let record: Arc<dyn KeptShells> = Arc::new(DurableLost(
            std::sync::atomic::AtomicBool::new(true),
            KeptState::Orphaned { pid: Some(4711) },
        ));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let app = shells();
        runtime.block_on(async {
            assert!(app.restore(&record, None));
        });
        assert!(tokio::runtime::Handle::try_current().is_err());
        assert!(matches!(
            app.sessions.close(SessionId::new(4711)),
            Err(SessionError::RecoveryRecord(_))
        ));
        assert_eq!(record.list().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_lost_program_without_a_known_pid_also_retains_its_record() {
        for state in [
            KeptState::Orphaned { pid: None },
            KeptState::Lost { restarted: false },
        ] {
            let record: Arc<dyn KeptShells> =
                Arc::new(DurableLost(std::sync::atomic::AtomicBool::new(true), state));
            let app = shells();
            assert!(app.restore(&record, None));
            drop(app);
            assert_eq!(record.list().unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn a_known_exit_or_computer_restart_still_releases_its_record_immediately() {
        for state in [
            KeptState::Ended { code: Some(0) },
            KeptState::Lost { restarted: true },
        ] {
            let record: Arc<dyn KeptShells> =
                Arc::new(DurableLost(std::sync::atomic::AtomicBool::new(true), state));
            let app = shells();
            assert!(app.restore(&record, None));
            assert_eq!(record.list().unwrap().len(), 0);
        }
    }

    struct Unused;

    impl PtyLauncher for Unused {
        fn launch(
            &self,
            _: &LocalShell,
            _: TerminalSize,
        ) -> Result<crate::ports::TerminalStream, crate::ports::LaunchError> {
            unreachable!("no shell is started")
        }
    }

    struct Found(Vec<FoundShell>);

    impl ShellFinder for Found {
        fn shells(&self) -> Vec<FoundShell> {
            self.0.clone()
        }
    }

    fn shell(path: &str, default: bool) -> FoundShell {
        FoundShell {
            path: path.to_owned(),
            name: path.rsplit('/').next().unwrap_or(path).to_owned(),
            default,
            args: vec!["-l".to_owned()],
        }
    }

    fn shells() -> LocalShells {
        LocalShells::new(
            Arc::new(Unused),
            Arc::new(SessionManager::new(SessionConfig::default())),
        )
        .with_finder(Arc::new(Found(vec![
            shell("/bin/zsh", true),
            shell("/bin/bash", false),
        ])))
    }

    fn in_folder() -> LocalShell {
        LocalShell {
            cwd: Some("/srv/api".into()),
            ..LocalShell::default()
        }
    }

    #[test]
    fn a_picked_shell_starts_in_the_same_folder_with_its_arguments() {
        let picked = shells().with_shell(in_folder(), Some("/bin/bash")).unwrap();
        assert_eq!(picked.program.as_deref(), Some("/bin/bash"));
        assert_eq!(picked.args, ["-l"]);
        assert_eq!(picked.cwd, in_folder().cwd);
    }

    #[test]
    fn no_pick_and_the_default_shell_start_as_before() {
        assert_eq!(shells().with_shell(in_folder(), None).unwrap(), in_folder());
        assert_eq!(
            shells().with_shell(in_folder(), Some("/bin/zsh")).unwrap(),
            in_folder()
        );
    }

    /// Keeps what each launch was given, and starts nothing.
    #[derive(Default)]
    struct Record(Mutex<Vec<LocalShell>>);

    impl PtyLauncher for Record {
        fn launch(
            &self,
            shell: &LocalShell,
            _: TerminalSize,
        ) -> Result<crate::ports::TerminalStream, crate::ports::LaunchError> {
            self.0.lock().unwrap().push(shell.clone());
            let (input, _) = tokio::sync::mpsc::channel(1);
            let (_, events) = tokio::sync::mpsc::channel(1);
            Ok(crate::ports::TerminalStream {
                input,
                events,
                terminator: Box::new(Ended),
            })
        }
    }

    struct Ended;

    impl crate::ports::Terminator for Ended {
        fn terminate(&self) {}
        fn kill(&self) {}
    }

    struct Silent;

    impl OutputSink for Silent {
        fn send_output(&self, _: u64, _: Vec<u8>) -> Result<(), crate::ports::SinkClosed> {
            Ok(())
        }

        fn send_exit(&self, _: Option<u32>) {}
    }

    fn told_shells(
        endpoint: Option<&str>,
        helper: Option<&str>,
    ) -> (LocalShells, Arc<Record>, Arc<SessionManager>) {
        let record = Arc::new(Record::default());
        let sessions = Arc::new(SessionManager::new(SessionConfig::default()));
        let helper = helper.map(str::to_owned);
        let shells = LocalShells::new(
            Arc::clone(&record) as Arc<dyn PtyLauncher>,
            Arc::clone(&sessions),
        )
        .with_calls(CallSetup {
            endpoint: endpoint.map(str::to_owned),
            helper: Arc::new(move || helper.clone()),
            home: Some("/home/me".into()),
            rejoin: None,
        });
        (shells, record, sessions)
    }

    fn pairs(env: &[(&str, &str)]) -> Vec<(String, String)> {
        env.iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[tokio::test]
    async fn every_terminal_is_told_its_session_the_endpoint_and_the_helper() {
        let (shells, record, sessions) = told_shells(Some("/run/a.sock"), Some("/bin/tauminus"));
        let size = TerminalSize::new(80, 24).unwrap();
        let shell = LocalShell {
            env: pairs(&[("OWN", "1"), ("TAUMINUS_SESSION", "old")]),
            ..in_folder()
        };
        let opened = shells.open(&shell, size, Silent).unwrap();
        let slot = sessions.reserve().unwrap();
        let agent = slot.id();
        shells
            .launch_agent(agent, &LocalShell::default(), size, &HeldNote::default())
            .unwrap();
        let given = record.0.lock().unwrap();
        // The session is named as a holder names it, and ours come last.
        let held = tauminus_domain::hold::HeldId::from_bytes(opened.get().to_be_bytes());
        assert_eq!(held.to_string(), opened.hex());
        let mut want = shell.env.clone();
        want.extend(pairs(&[
            ("TAUMINUS_SESSION", &opened.hex()),
            ("TAUMINUS_ENDPOINT", "/run/a.sock"),
            ("TAUMINUS_HELPER", "/bin/tauminus"),
        ]));
        assert_eq!(given[0].env, want);
        assert_eq!(given[0].cwd, shell.cwd);
        assert_eq!(
            given[1].env[0],
            ("TAUMINUS_SESSION".to_owned(), agent.hex())
        );
        assert_eq!(shells.launch_folder(opened).as_deref(), Some("/srv/api"));
        assert_eq!(shells.launch_folder(agent).as_deref(), Some("/home/me"));
        assert_eq!(shells.launch_folder(SessionId::new(1)), None);
    }

    #[tokio::test]
    async fn a_terminal_opens_without_an_endpoint_or_a_helper() {
        let (shells, record, _) = told_shells(None, None);
        let size = TerminalSize::new(80, 24).unwrap();
        let id = shells.open(&in_folder(), size, Silent).unwrap();
        assert_eq!(
            record.0.lock().unwrap()[0].env,
            pairs(&[("TAUMINUS_SESSION", &id.hex())])
        );
    }

    #[test]
    fn a_path_that_is_not_a_found_shell_is_refused() {
        for path in ["/usr/bin/python3", "/bin/bash -c id", "bash", ""] {
            assert_eq!(
                shells().with_shell(in_folder(), Some(path)),
                Err(UnknownShell(path.to_owned())),
                "{path}"
            );
        }
        // Without a finder nothing but the default starts.
        let bare = LocalShells::new(
            Arc::new(Unused),
            Arc::new(SessionManager::new(SessionConfig::default())),
        );
        assert_eq!(bare.shells(), []);
        assert!(bare.with_shell(in_folder(), Some("/bin/bash")).is_err());
    }
}
