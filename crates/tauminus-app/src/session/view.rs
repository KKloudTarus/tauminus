// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The app's own view of a session: one at a time, and replaceable. A view
//! that attaches gets a checkpoint of the screen and then every byte after
//! it. The switch happens in the session's pump, between two events, so the
//! new view misses nothing and repeats nothing, and the old one hears nothing
//! more.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use tauminus_domain::agent_status::ExitCause;
use tauminus_domain::{FlowControl, SessionId, SessionMeta, TerminalSize};
use tokio::sync::{mpsc, oneshot};
use tracing::debug;

use super::screen::ScreenHistory;
use super::{Pump, SessionError, SessionManager, ShellState, lock};
use crate::ports::{KeptShells, OutputSink, SessionRecovery, Told};

/// The number of the view a session starts with. Later ones count up.
pub const FIRST_VIEW: u32 = 1;

pub(super) struct View {
    pub(super) number: u32,
    pub(super) sink: Box<dyn OutputSink>,
}

/// What view `view` has processed and the pump has not counted yet.
#[derive(Debug, Default)]
pub(super) struct Acks {
    pub(super) view: u32,
    pub(super) bytes: usize,
}

/// How a session's stream ended.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionEnd {
    /// The exit status, when the stream reported one.
    pub code: Option<u32>,
    /// The signal that ended the program, when the stream knew its number.
    /// Only the stream's follower hears it: the pane shows `code`.
    pub signal: Option<i32>,
    /// The connection went; what ran may still run on its host.
    pub lost: bool,
}

impl SessionEnd {
    /// How the program failed by itself: a status other than 0, or a signal
    /// whose number the stream gave. `None` for a clean exit, a lost link and
    /// an end that says neither, which may be an unknown one.
    pub(super) fn failure(self) -> Option<ExitCause> {
        if self.lost {
            return None;
        }
        match (self.code, self.signal) {
            (Some(0), _) | (None, None) => None,
            // The same bits the platform gave, not a made-up number.
            (Some(code), _) => Some(ExitCause::Exited {
                code: code.cast_signed(),
            }),
            (None, Some(signal)) => Some(ExitCause::Signal { signal }),
        }
    }

    pub(super) fn report(self, sink: &dyn OutputSink) {
        if self.lost {
            sink.send_lost();
        } else {
            sink.send_exit(self.code);
        }
    }
}

/// What a view that attached to a session starts from. The checkpoint, the
/// output after it and the end come through the view's sink.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachedView {
    /// Names this view in [`SessionManager::acknowledge`].
    pub view: u32,
    pub size: TerminalSize,
    /// Bytes of output the checkpoint includes: the next batch starts here.
    pub at: u64,
    /// Set when the stream had ended already.
    pub end: Option<SessionEnd>,
    /// A durable recovery warning needs an explicit display acknowledgement.
    pub recovery: bool,
    pub shell: ShellState,
    pub meta: SessionMeta,
}

/// One session a view may attach to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    pub id: SessionId,
    pub meta: SessionMeta,
    /// It goes on when the app ends.
    pub outlives: bool,
    /// The release of what keeps it, where that can become a newer one.
    pub keeper: Option<String>,
    /// Set when its stream ended.
    pub end: Option<SessionEnd>,
    /// A view has shown that end. Its own tab may still ask for it; no other
    /// has to.
    pub seen: bool,
}

pub(super) enum ViewRequest {
    /// The view missed output and wants the screen as it is now.
    Recover(oneshot::Sender<Result<(), SessionError>>),
    Attach {
        view: View,
        reply: oneshot::Sender<Result<AttachedView, SessionError>>,
    },
}

impl ViewRequest {
    /// Answers a request the pump had not read when the stream ended.
    pub(super) fn answer_ended(self, id: SessionId, ended: &Mutex<EndedSessions>) {
        match self {
            Self::Recover(reply) => {
                let _ = reply.send(Err(SessionError::NotFound(id)));
            }
            Self::Attach { view, reply } => {
                let _ = reply.send(lock(ended).show(id, &view));
            }
        }
    }
}

/// A session whose stream ended.
struct Ended {
    record: Option<RecoveryRecord>,
    /// The generated recovery warning, kept after the record is dismissed.
    warning: Option<String>,
    screen: ScreenHistory,
    at: u64,
    meta: SessionMeta,
    end: SessionEnd,
    seen: bool,
    /// Runs once the user closed it.
    untold: Option<Told>,
    /// Closed in this app run; its durable warning is restored on the next start.
    closed: bool,
    /// Orders the sessions by when they ended.
    order: u64,
}

/// Keeps all unseen exits, those that something waits to be closed for, and
/// the latest others until closed.
#[derive(Clone)]
struct RecoveryRecord {
    cleanup: Arc<dyn SessionRecovery>,
    delivered: Option<(u32, u64)>,
    acknowledged: bool,
}

struct KeptRecovery {
    kept: Arc<dyn KeptShells>,
    words: String,
}

impl SessionRecovery for KeptRecovery {
    fn warning(&self) -> Option<&str> {
        Some(&self.words)
    }

    fn dismiss(&self, id: SessionId) -> crate::ports::BoxFuture<'_, Result<(), String>> {
        let kept = Arc::clone(&self.kept);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || kept.forget_confirmed(id))
                .await
                .map_err(|error| error.to_string())?
        })
    }
}

/// Keeps all unseen exits and the latest seen ones until closed.
pub(super) struct EndedSessions {
    kept: HashMap<SessionId, Ended>,
    max_seen: usize,
    order: u64,
    /// The page now loaded, as [`SessionManager::page`] counts them.
    page: u64,
    next_recovery_view: u32,
}

impl std::fmt::Debug for EndedSessions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EndedSessions")
            .field("kept", &self.kept.len())
            .finish_non_exhaustive()
    }
}

impl EndedSessions {
    pub(super) fn new(max_seen: usize) -> Self {
        Self {
            kept: HashMap::new(),
            max_seen,
            order: 0,
            page: 0,
            next_recovery_view: FIRST_VIEW,
        }
    }

    pub(super) fn keep(
        &mut self,
        id: SessionId,
        screen: ScreenHistory,
        at: u64,
        meta: SessionMeta,
        end: SessionEnd,
        seen: bool,
    ) {
        self.order += 1;
        self.kept.insert(
            id,
            Ended {
                record: None,
                warning: None,
                screen,
                at,
                meta,
                end,
                seen,
                untold: None,
                closed: false,
                order: self.order,
            },
        );
        self.trim();
    }

    /// Forgets the oldest sessions seen past the limit. O(kept).
    fn trim(&mut self) {
        loop {
            let seen = self.kept.iter();
            let seen = seen.filter(|(_, e)| e.seen && e.untold.is_none());
            if seen.clone().count() <= self.max_seen {
                return;
            }
            let Some(oldest) = seen.min_by_key(|(_, e)| e.order).map(|(id, _)| *id) else {
                return;
            };
            self.kept.remove(&oldest);
        }
    }

    /// `untold` runs once session `id` is closed. Not once a view was given
    /// how it ended: its tab may never have been looked at.
    pub(super) fn tell_once_closed(&mut self, id: SessionId, untold: Told) {
        if let Some(ended) = self.kept.get_mut(&id) {
            ended.untold = Some(untold);
        }
    }

    pub(super) fn has_recovery(&self, id: SessionId) -> bool {
        self.kept
            .get(&id)
            .is_some_and(|ended| ended.record.is_some())
    }

    pub(super) fn close_recovery(&mut self, id: SessionId) -> bool {
        let Some(ended) = self
            .kept
            .get_mut(&id)
            .filter(|ended| ended.record.is_some())
        else {
            return false;
        };
        ended.closed = true;
        true
    }

    pub(super) fn forget(&mut self, id: SessionId) -> bool {
        if self.has_recovery(id) {
            return false;
        }
        let Some(ended) = self.kept.remove(&id) else {
            return false;
        };
        if let Some(untold) = ended.untold {
            untold();
        }
        true
    }

    /// An automatic close found this session, but cannot dismiss its warning.
    pub(super) fn close_preserving_recovery(&mut self, id: SessionId) -> bool {
        if self
            .kept
            .get(&id)
            .is_some_and(|ended| ended.record.is_some())
        {
            return true;
        }
        self.forget(id)
    }

    /// Gives `view` the last screen of `id` and how it ended. A page that
    /// went may have asked before it did. Its channel need not fail, and it
    /// must not count as having seen the end.
    fn show(&mut self, id: SessionId, view: &View) -> Result<AttachedView, SessionError> {
        if view.sink.page().is_some_and(|page| page != self.page) {
            return Err(SessionError::ViewReplaced);
        }
        let ended = self.kept.get_mut(&id).ok_or(SessionError::NotFound(id))?;
        let shell = ended.screen.shell();
        let drawn = match ended.screen.snapshot_with_above(true) {
            Ok(snapshot) => view.sink.send_screen(ended.at, snapshot),
            // Ordinary exits still count when the model cannot draw. A durable
            // recovery message must reach a view before its record can go.
            Err(_) => ended.record.is_none(),
        };
        if !drawn {
            return Err(SessionError::ViewReplaced);
        }
        if let Some(warning) = ended.warning.as_deref() {
            view.sink.send_recovery_lost(warning);
        } else {
            ended.end.report(&*view.sink);
        }
        let number = if let Some(record) = &mut ended.record {
            self.next_recovery_view = self
                .next_recovery_view
                .checked_add(1)
                .ok_or(SessionError::ViewReplaced)?;
            record.delivered = Some((self.next_recovery_view, self.page));
            self.next_recovery_view
        } else {
            ended.seen = true;
            view.number
        };
        let attached = AttachedView {
            view: number,
            size: ended.screen.size(),
            at: ended.at,
            end: Some(ended.end),
            recovery: ended.record.is_some(),
            shell,
            meta: ended.meta.clone(),
        };
        ended.closed = false;
        self.trim();
        Ok(attached)
    }

    pub(super) fn retain_recovery(
        &mut self,
        id: SessionId,
        cleanup: Arc<dyn SessionRecovery>,
        view: Option<u32>,
    ) {
        self.next_recovery_view = self.next_recovery_view.max(view.unwrap_or(FIRST_VIEW));
        let warning = cleanup.warning().map(str::to_owned);
        if let Some(ended) = self.kept.get_mut(&id) {
            ended.seen = false;
            if warning.is_some() {
                ended.warning = warning;
            }
            ended.record = Some(RecoveryRecord {
                cleanup,
                delivered: view.map(|view| (view, self.page)),
                acknowledged: false,
            });
        }
    }

    pub(super) fn acknowledges(&self, id: SessionId) -> bool {
        self.kept.contains_key(&id)
    }

    fn recovery(
        &mut self,
        id: SessionId,
        view: Option<u32>,
    ) -> Result<Option<RecoveryRecord>, SessionError> {
        let Some(ended) = self.kept.get_mut(&id) else {
            return Ok(None);
        };
        let Some(record) = ended.record.as_mut() else {
            return Ok(None);
        };
        if let Some(view) = view {
            if record.delivered != Some((view, self.page)) {
                return Ok(None);
            }
            record.acknowledged = true;
        } else {
            ended.closed = true;
            if !record.acknowledged {
                return Err(unread_recovery());
            }
        }
        Ok(Some(record.clone()))
    }

    fn dismissed(&mut self, id: SessionId, record: &RecoveryRecord, shown: bool) {
        if let Some(ended) = self.kept.get_mut(&id)
            && ended
                .record
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(&current.cleanup, &record.cleanup))
        {
            ended.record = None;
            ended.seen |= shown;
        }
        if shown {
            self.trim();
        }
    }
}

pub(super) fn unread_recovery() -> SessionError {
    SessionError::RecoveryRecord(
        "Its unread recovery warning is kept and shows again after Tauminus restarts".into(),
    )
}

pub(super) fn pending_recovery() -> SessionError {
    SessionError::RecoveryRecord("The cleanup of its recovery warning is still unresolved".into())
}

impl SessionManager {
    /// A visible pane confirms its recovery checkpoint. A failed durable
    /// dismissal leaves the record unread, so the caller can retry.
    pub async fn confirm_display(&self, id: SessionId, view: u32) -> Result<(), SessionError> {
        if !lock(&self.ended).acknowledges(id) {
            return self.acknowledge(id, view, 0);
        }
        self.dismiss_recovery(id, Some(view)).await
    }

    pub(super) async fn dismiss_recovery(
        &self,
        id: SessionId,
        view: Option<u32>,
    ) -> Result<(), SessionError> {
        let record = lock(&self.ended).recovery(id, view)?;
        if let Some(record) = record {
            record
                .cleanup
                .dismiss(id)
                .await
                .map_err(SessionError::RecoveryRecord)?;
            lock(&self.ended).dismissed(id, &record, view.is_some());
        }
        Ok(())
    }

    /// Retains durable recovery evidence until a view receives it or closes.
    pub(crate) fn keep_ended_record(
        &self,
        slot: super::SessionSlot,
        meta: SessionMeta,
        words: &str,
        end: SessionEnd,
        record: Option<Arc<dyn KeptShells>>,
    ) {
        let (id, size) = slot.into_parts();
        let mut screen = ScreenHistory::new(size);
        screen.output(words.as_bytes());
        let mut ended = lock(&self.ended);
        ended.keep(id, screen, 0, meta, end, false);
        let entry = ended.kept.get_mut(&id).expect("just inserted");
        entry.record = record.map(|kept| RecoveryRecord {
            cleanup: Arc::new(KeptRecovery {
                kept,
                words: words.to_owned(),
            }),
            delivered: None,
            acknowledged: false,
        });
        if entry.record.is_some() {
            entry.warning = Some(words.to_owned());
        }
    }
    /// Shows session `id` in a new view: `sink` gets a checkpoint, then every
    /// byte after it, then the end. The view before it gets nothing from then
    /// on, so of two that attach in a row the last one stays. A session that
    /// ended gives its last screen and its end, as often as it is asked, until
    /// it is closed. Nothing is ever started.
    ///
    /// # Errors
    /// [`SessionError::NotFound`] for an id with no session, and
    /// [`SessionError::ViewReplaced`] when a later view, or a page load, came
    /// first.
    pub async fn attach_view(
        &self,
        id: SessionId,
        sink: impl OutputSink,
    ) -> Result<AttachedView, SessionError> {
        let page = sink.page();
        let mut sink: Box<dyn OutputSink> = Box::new(sink);
        loop {
            let (requests, number) = {
                let sessions = lock(&self.sessions);
                if page.is_some_and(|page| page != self.page.load(Ordering::Relaxed)) {
                    return Err(SessionError::ViewReplaced);
                }
                let Some(entry) = sessions.get(&id) else {
                    drop(sessions);
                    return lock(&self.ended).show(
                        id,
                        &View {
                            number: FIRST_VIEW,
                            sink,
                        },
                    );
                };
                // The pump gave up without a word: nobody would answer.
                if entry.views.is_closed() {
                    return Err(SessionError::NotFound(id));
                }
                // Numbered here, so the order of the calls decides which
                // view is the newest, not the order they reach the pump.
                let number = entry.control.last_view.fetch_add(1, Ordering::Relaxed) + 1;
                (entry.views.clone(), number)
            };
            let (reply, attached) = oneshot::channel();
            let view = View { number, sink };
            match requests.send(ViewRequest::Attach { view, reply }).await {
                Ok(()) => return attached.await.map_err(|_| SessionError::NotFound(id))?,
                // The stream ended meanwhile, and the pump reads no more
                // requests: the session is among the ended by now, or closed.
                Err(mpsc::error::SendError(ViewRequest::Attach { view, .. })) => sink = view.sink,
                Err(_) => return Err(SessionError::NotFound(id)),
            }
        }
    }

    /// Requests a checkpoint on the already-open local output channel.
    pub async fn recover_local_screen(&self, id: SessionId) -> Result<(), SessionError> {
        let requests = lock(&self.sessions)
            .get(&id)
            .ok_or(SessionError::NotFound(id))?
            .views
            .clone();
        let (reply, result) = oneshot::channel();
        requests
            .send(ViewRequest::Recover(reply))
            .await
            .map_err(|_| SessionError::NotFound(id))?;
        result.await.map_err(|_| SessionError::NotFound(id))?
    }

    /// The page now loaded, for [`OutputSink::page`]. Read it as a request
    /// from the page comes in, before anything is awaited.
    pub fn page(&self) -> u64 {
        self.page.load(Ordering::Relaxed)
    }

    /// The page is going, and every view with it: each session goes on
    /// unwatched until a view attaches. A session the old page asked for that
    /// has yet to start ends as it does, since no page will know its id.
    /// Returns how many sessions run on.
    pub fn page_gone(&self) -> usize {
        let sessions = lock(&self.sessions);
        let page = self.page.fetch_add(1, Ordering::Relaxed) + 1;
        lock(&self.ended).page = page;
        for entry in sessions.values() {
            // A dead page's channel need not fail, so the pump is told.
            let control = &entry.control;
            control
                .views_gone
                .store(control.last_view.load(Ordering::Relaxed), Ordering::Relaxed);
            control.view_gone.notify_one();
        }
        sessions.len()
    }

    /// Every session a view may attach to: those running, and those that
    /// ended and were not closed yet.
    pub fn list(&self) -> Vec<SessionSummary> {
        let mut list: Vec<_> = lock(&self.sessions)
            .iter()
            .map(|(id, entry)| {
                let terminator = entry.terminator.upgrade();
                SessionSummary {
                    id: *id,
                    meta: entry.meta.clone(),
                    outlives: terminator.as_ref().is_some_and(|one| one.outlives()),
                    keeper: terminator.and_then(|one| one.keeper()),
                    end: None,
                    seen: false,
                }
            })
            .collect();
        for (id, session) in &lock(&self.ended).kept {
            if session.closed {
                continue;
            }
            // One that ended since the first look is in both.
            if !list.iter().any(|one| one.id == *id) {
                list.push(SessionSummary {
                    id: *id,
                    meta: session.meta.clone(),
                    outlives: false,
                    keeper: None,
                    end: Some(session.end),
                    // The page closes one that was seen when it loads again.
                    seen: session.seen && session.untold.is_none(),
                });
            }
        }
        list
    }
}

impl Pump {
    pub(super) fn answer_view(&mut self, request: ViewRequest) {
        match request {
            ViewRequest::Recover(reply) => {
                let _ = reply.send(self.recover_desktop());
            }
            ViewRequest::Attach { view, reply } => {
                let _ = reply.send(self.attach_view(view));
            }
        }
    }

    /// Nobody watches from here on. What was held for the view goes, and with
    /// nothing in flight the program is never paused.
    pub(super) fn drop_view(&mut self) {
        self.view = None;
        self.desktop_pending.clear();
        self.desktop_marks.clear();
        self.desktop_gapped = false;
        self.flow = FlowControl::new(self.watermarks);
    }

    pub(super) fn drop_gone_view(&mut self) {
        let gone = self.control.views_gone.load(Ordering::Relaxed);
        if self.view.as_ref().is_some_and(|view| view.number <= gone) {
            debug!(id = %self.id, "the page went; the session goes on unwatched");
            self.drop_view();
        }
    }

    fn attach_view(&mut self, view: View) -> Result<AttachedView, SessionError> {
        let newer = self
            .view
            .as_ref()
            .is_some_and(|current| current.number > view.number);
        if newer || view.number <= self.control.views_gone.load(Ordering::Relaxed) {
            return Err(SessionError::ViewReplaced);
        }
        self.drop_view();
        // The model has every byte received, a batch not yet sent included.
        // With no view the batch goes to the taps alone, once.
        self.flush();
        let (size, snapshot, shell, lacks_rows) = {
            let mut screen = lock(&self.control.screen);
            let lacks_rows = screen.lacks_rows();
            let snapshot = screen.snapshot_with_above(false);
            (screen.size(), snapshot, screen.shell(), lacks_rows)
        };
        if self.terminator.outlives() {
            view.sink.send_answered();
        }
        if self.control.away.load(Ordering::Relaxed) {
            view.sink.send_away(true);
        }
        if let Ok(snapshot) = snapshot {
            if !view.sink.send_screen(self.delivered, snapshot) {
                return Err(SessionError::ViewReplaced);
            }
        } else {
            // The view asks for the screen, is told there is none to draw, and
            // may go on from the next output, as after any other gap.
            self.desktop_gapped = true;
            view.sink.send_gap();
        }
        *lock(&self.control.acks) = Acks {
            view: view.number,
            bytes: 0,
        };
        let number = view.number;
        self.view = Some(view);
        if lacks_rows {
            // The view has the screen by now, and gets it again with them.
            self.terminator.replay();
        }
        if let Some(transfer) = &self.transfer {
            transfer.restate();
        }
        Ok(AttachedView {
            view: number,
            size,
            at: self.delivered,
            end: None,
            recovery: false,
            shell,
            meta: self.meta.clone(),
        })
    }
}
