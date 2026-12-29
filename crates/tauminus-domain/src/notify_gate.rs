// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Device-local notification decisions (spec 17). Callers supply monotonic elapsed time.
use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use crate::agent_status::TurnResult;
use crate::{ProjectId, SessionId, SessionKey};

/// Wait for a result to settle before disturbing the user.
pub const HOLD: Duration = Duration::from_millis(1500);
const INTERVAL: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Notice {
    NeedsInput,
    /// A Done: the turn ended Completed or Unconfirmed.
    Completed,
    /// The turn failed, or the agent stopped unexpectedly.
    Failed,
}

/// The notice a turn that ended with `result` asks for; none for the cancel
/// the user asked for.
#[must_use]
pub const fn result_notice(result: TurnResult) -> Option<Notice> {
    match result {
        TurnResult::Completed | TurnResult::Unconfirmed => Some(Notice::Completed),
        TurnResult::Failed | TurnResult::Interrupted => Some(Notice::Failed),
        TurnResult::Cancelled => None,
    }
}

/// What a notice is about, in the one gate for both kinds of agent.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum NoticeKey {
    /// An agent started from the app.
    Managed(SessionKey),
    /// A run found in an ordinary terminal, named by its pane's session, so
    /// the pane on show is known before its run is.
    Observed(SessionId),
}

impl Notice {
    #[must_use]
    pub const fn setting(self) -> &'static str {
        match self {
            Self::NeedsInput => "notify.input",
            Self::Completed => "notify.completed",
            Self::Failed => "notify.failed",
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::NeedsInput => "Needs input",
            Self::Completed => "Done",
            Self::Failed => "Failed",
        }
    }
}

#[derive(Debug, Default)]
struct Session {
    pending: Option<(Duration, Notice)>,
    last: Option<Duration>,
    muted: bool,
    cancelled: bool,
}

/// Holds at most one candidate per session. Project deadlines expire in insertion order.
#[derive(Debug, Default)]
pub struct NotifyGate {
    sessions: HashMap<NoticeKey, Session>,
    projects: HashMap<ProjectId, Duration>,
    expiry: VecDeque<(Duration, ProjectId)>,
    shown: Option<NoticeKey>,
}

impl NotifyGate {
    pub fn shown(&mut self, key: Option<NoticeKey>) {
        if let Some(key) = &key {
            self.seen(key);
        }
        self.shown = key;
    }

    pub fn seen(&mut self, key: &NoticeKey) {
        if let Some(s) = self.sessions.get_mut(key) {
            s.pending = None;
        }
    }

    pub fn cancel(&mut self, key: &NoticeKey) {
        let s = self.sessions.entry(key.clone()).or_default();
        s.cancelled = true;
        s.pending = None;
    }

    pub fn working(&mut self, key: &NoticeKey) {
        if let Some(s) = self.sessions.get_mut(key) {
            s.cancelled = false;
            s.pending = None;
        }
    }

    #[must_use]
    pub fn is_muted(&self, key: &NoticeKey) -> bool {
        self.sessions.get(key).is_some_and(|session| session.muted)
    }

    pub fn mute(&mut self, key: &NoticeKey, muted: bool) {
        let s = self.sessions.entry(key.clone()).or_default();
        s.muted = muted;
        if muted {
            s.pending = None;
        }
    }

    /// A new run may follow in the same terminal. Keep the pane on show
    /// and its delivery deadline, but discard anything the old run queued.
    pub fn remove(&mut self, key: &NoticeKey) {
        if matches!(key, NoticeKey::Observed(_))
            && let Some(s) = self.sessions.get_mut(key)
            && s.last.is_some()
        {
            *s = Session {
                last: s.last,
                ..Session::default()
            };
            return;
        }
        self.sessions.remove(key);
    }

    /// When the last delivery stops suppressing notices in this session.
    #[must_use]
    pub fn cooldown(&self, key: &NoticeKey) -> Option<Duration> {
        Some(self.sessions.get(key)?.last?.saturating_add(INTERVAL))
    }

    /// Retire only the deadline the timer was set for. A replacement run
    /// can already have a pending result or a later delivery.
    pub fn expire(&mut self, key: &NoticeKey, deadline: Duration) {
        if self.cooldown(key) == Some(deadline)
            && let Some(s) = self.sessions.get_mut(key)
        {
            s.last = None;
            if s.pending.is_none() && !s.muted && !s.cancelled {
                self.sessions.remove(key);
            }
        }
    }

    /// Returns the candidate deadline: Done waits for [`HOLD`], the others are
    /// due at once. A repeated status is filtered by the event source.
    pub fn report(&mut self, now: Duration, key: &NoticeKey, kind: Notice) -> Option<Duration> {
        let s = self.sessions.entry(key.clone()).or_default();
        s.pending = None;
        if s.muted || s.cancelled || self.shown.as_ref() == Some(key) {
            return None;
        }
        let due = if kind == Notice::Completed {
            now.saturating_add(HOLD)
        } else {
            now
        };
        s.pending = Some((due, kind));
        Some(due)
    }

    /// A stale row can become current again after the original deadline.
    #[must_use]
    pub fn pending(&self, key: &NoticeKey) -> Option<(Duration, Notice)> {
        self.sessions.get(key)?.pending
    }

    /// Resolve the currently pending report, rechecking settings at dispatch.
    pub fn take(
        &mut self,
        now: Duration,
        key: &NoticeKey,
        project: Option<&ProjectId>,
        enabled: impl FnOnce(Notice) -> bool,
    ) -> Option<Notice> {
        let s = self.sessions.get_mut(key)?;
        let (due, kind) = s.pending?;
        if now < due {
            return None;
        }
        s.pending = None;
        if self.shown.as_ref() == Some(key) || s.muted || s.cancelled || !enabled(kind) {
            return None;
        }
        // Each successful dispatch enqueues at most one deadline. Retire at most one
        // here too, even when a burst of projects expired at the same instant.
        if let Some((until, id)) = self.expiry.pop_front_if(|(until, _)| *until <= now)
            && self.projects.get(&id) == Some(&until)
        {
            self.projects.remove(&id);
        }
        if s.last
            .is_some_and(|last| now.saturating_sub(last) < INTERVAL)
            || project
                .and_then(|id| self.projects.get(id))
                .is_some_and(|until| now < *until)
        {
            return None;
        }
        s.last = Some(now);
        if let Some(id) = project {
            let until = now.saturating_add(INTERVAL);
            self.projects.insert(id.clone(), until);
            self.expiry.push_back((until, id.clone()));
        }
        Some(kind)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_launch::LaunchToken;
    use crate::{HostRef, RuntimeId, RuntimeInstance, SessionKey};
    fn key(id: &str) -> NoticeKey {
        NoticeKey::Managed(SessionKey::new(
            HostRef::Local,
            RuntimeInstance::plain_agent(&LaunchToken::from_bytes([1; 16])),
            RuntimeId::parse(id).unwrap(),
        ))
    }

    #[test]
    fn done_waits_and_the_other_notices_are_due_at_once() {
        let mut gate = NotifyGate::default();
        let now = Duration::from_secs(1);
        for (kind, due) in [
            (Notice::NeedsInput, now),
            (Notice::Failed, now),
            (Notice::Completed, now + HOLD),
        ] {
            let pane = NoticeKey::Observed(SessionId::new(1));
            assert_eq!(gate.report(now, &pane, kind), Some(due), "{kind:?}");
        }
    }

    #[test]
    fn every_result_but_a_cancel_asks_for_a_notice() {
        use TurnResult::{Cancelled, Completed, Failed, Interrupted, Unconfirmed};
        for (result, notice) in [
            (Completed, Some(Notice::Completed)),
            (Unconfirmed, Some(Notice::Completed)),
            (Failed, Some(Notice::Failed)),
            (Interrupted, Some(Notice::Failed)),
            (Cancelled, None),
        ] {
            assert_eq!(result_notice(result), notice, "{result:?}");
        }
    }

    /// The pane on show is told of nothing, also after a run in it ended.
    #[test]
    fn a_removed_run_leaves_the_shown_pane_shown() {
        let mut gate = NotifyGate::default();
        let pane = NoticeKey::Observed(SessionId::new(1));
        gate.shown(Some(pane.clone()));
        gate.remove(&pane);
        assert_eq!(gate.report(Duration::ZERO, &pane, Notice::NeedsInput), None);
    }

    #[test]
    fn removing_a_run_discards_pending_work_but_keeps_its_original_deadline() {
        let mut gate = NotifyGate::default();
        let pane = NoticeKey::Observed(SessionId::new(1));
        gate.report(Duration::ZERO, &pane, Notice::NeedsInput);
        assert_eq!(
            gate.take(Duration::ZERO, &pane, None, |_| true),
            Some(Notice::NeedsInput)
        );
        gate.report(
            INTERVAL.checked_sub(HOLD).unwrap(),
            &pane,
            Notice::Completed,
        );
        gate.remove(&pane);
        assert_eq!(gate.cooldown(&pane), Some(INTERVAL));
        assert_eq!(gate.take(INTERVAL, &pane, None, |_| true), None);
        gate.expire(&pane, INTERVAL);
        assert!(!gate.sessions.contains_key(&pane));
    }

    #[test]
    fn expiry_preserves_a_pending_notice_and_a_renewed_deadline() {
        let mut gate = NotifyGate::default();
        let pane = NoticeKey::Observed(SessionId::new(1));
        gate.report(Duration::ZERO, &pane, Notice::Failed);
        assert_eq!(
            gate.take(Duration::ZERO, &pane, None, |_| true),
            Some(Notice::Failed)
        );
        gate.remove(&pane);
        gate.report(
            INTERVAL.checked_sub(HOLD).unwrap(),
            &pane,
            Notice::Completed,
        );
        gate.expire(&pane, INTERVAL);
        assert_eq!(
            gate.take(INTERVAL, &pane, None, |_| true),
            Some(Notice::Completed)
        );
        gate.remove(&pane);
        gate.expire(&pane, INTERVAL);
        assert_eq!(gate.cooldown(&pane), Some(INTERVAL * 2));
    }

    #[test]
    fn a_new_turn_seen_focus_and_cancel_each_discard_a_held_result() {
        let key = key("1");
        let before_hold = HOLD.checked_sub(Duration::from_millis(1)).unwrap();
        for interrupt in 0..4 {
            let mut gate = NotifyGate::default();
            assert_eq!(
                gate.report(Duration::ZERO, &key, Notice::Completed),
                Some(HOLD)
            );
            assert_eq!(gate.take(before_hold, &key, None, |_| true), None);
            match interrupt {
                0 => gate.working(&key),
                1 => gate.seen(&key),
                2 => {
                    gate.shown(Some(key.clone()));
                    gate.shown(None);
                }
                _ => gate.cancel(&key),
            }
            assert_eq!(gate.take(HOLD, &key, None, |_| true), None);
        }
    }

    #[test]
    fn renewing_a_project_in_a_backlog_keeps_its_new_deadline() {
        let mut gate = NotifyGate::default();
        let target = ProjectId::parse("project-63").unwrap();
        let send =
            |gate: &mut NotifyGate, now, session: &NoticeKey, project: Option<&ProjectId>| {
                gate.report(now, session, Notice::NeedsInput);
                gate.take(now, session, project, |_| true)
            };
        for i in 0..64 {
            let id = ProjectId::parse(&format!("project-{i}")).unwrap();
            assert!(send(&mut gate, Duration::ZERO, &key(&i.to_string()), Some(&id)).is_some());
        }
        assert!(send(&mut gate, INTERVAL, &key("renew"), Some(&target)).is_some());
        // Exactly one retired and one added on renewal. The old deadline is still queued.
        assert_eq!(gate.expiry.len(), 64);
        let before = INTERVAL + Duration::from_secs(4);
        for _ in 0..63 {
            assert_eq!(send(&mut gate, before, &key("other"), Some(&target)), None);
        }
        assert_eq!(gate.expiry.len(), 1);
        assert_eq!(gate.projects.get(&target), Some(&(INTERVAL * 2)));
        assert!(send(&mut gate, INTERVAL * 2, &key("other"), Some(&target)).is_some());
    }

    #[test]
    fn focus_mute_preferences_and_session_and_project_cooldowns_apply_at_delivery() {
        let mut gate = NotifyGate::default();
        let a = key("1");
        let b = key("2");
        let p = ProjectId::parse("my-project").unwrap();
        gate.shown(Some(a.clone()));
        assert_eq!(gate.report(Duration::ZERO, &a, Notice::NeedsInput), None);
        gate.shown(None);
        gate.mute(&a, true);
        assert_eq!(gate.report(Duration::ZERO, &a, Notice::Failed), None);
        gate.mute(&a, false);
        for (key, time, enabled, expected) in [
            (&a, 0, false, false),
            (&a, 0, true, true),
            (&a, 3, true, false),
            (&b, 3, true, false),
            (&b, 5, true, true),
        ] {
            let now = Duration::from_secs(time);
            gate.report(now, key, Notice::NeedsInput);
            assert_eq!(
                gate.take(now, key, Some(&p), |_| enabled).is_some(),
                expected
            );
        }
    }
}
