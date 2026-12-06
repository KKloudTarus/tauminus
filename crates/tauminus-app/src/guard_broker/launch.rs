// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The launch side of the guard (ADR 0038, ADR 0045; spec 27-R4, 27-R6): what
//! a launch on a guarded host asks of the broker, and how the broker's life is
//! tied to the sessions that use it.
//!
//! # State of one host
//!
//! ```text
//! no broker --admit--> starting --> live (hook in the plan) --launched--> in use
//!                         |            \--> refused (hook not in the plan yet)
//!                         \--> refused with the broker's reason
//! in use --session ended, others remain--> in use (the agent is unregistered)
//! in use --last session ended--> no broker (the channel closes)
//! any --host removed--> no broker
//! refused, nothing else holds the broker --> no broker
//! ```
//!
//! # Invariants
//!
//! 1. A guarded launch is admitted only when the broker of the host is
//!    [`Availability::Live`] on the current policy and the launch plan carries
//!    the pre-tool hook. Anything else refuses with fixed text: the broker's
//!    own reason, or the hook's absence. The check is never skipped for a CLI
//!    that does not need a hook, because nothing else would hold its commands.
//! 2. The broker is started by a launch the user asked for and by nothing else.
//!    A refused launch that nothing else holds the broker for stops it again.
//! 3. A broker stops when the last session that used it ends or the host is
//!    removed. A start in flight (`pending`) counts as a user of the broker, so
//!    the end of an older session does not close the channel under it.
//! 4. The ledger is bounded by [`MAX_TRACKED`]: past it a launch is refused.
//!
//! O(1) per admit and per end, plus an O([`MAX_TRACKED`]) scan of the ledger
//! to count a host's users.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tauminus_domain::{HostId, SessionKey};

use super::Unavailable;
use super::hub::{Availability, LiveInfo};
use super::run::{GuardBroker, RegisterError};
use crate::agents::{AgentChange, AgentList, ListEvent};
use crate::ports::{AgentRuntimeError, AgentStarted};

/// Guarded sessions tracked at once, over every host.
pub const MAX_TRACKED: usize = 256;

/// How long an admit waits for a broker that is starting.
pub const START_WAIT: Duration = Duration::from_secs(3);

const POLL: Duration = Duration::from_millis(50);

/// Why a launch cannot carry the hook yet: the broker is live and the plan has
/// no hook to give it. Removed with the launch plan's hook (`M6-06`).
const NO_HOOK: &str = "The guard is running on this host, but the launch cannot carry its pre-tool hook yet, so agents stay unavailable here.";

const TOO_MANY: &str = "Too many guarded agent sessions are open. End one to start another.";

/// The link incarnation of a saved host, as `HostLinks` numbers it.
pub trait LinkIncarnations: Send + Sync + 'static {
    /// `None` for a host without a link entry.
    fn incarnation(&self, host: &HostId) -> Option<u64>;
}

struct Tracked {
    host: HostId,
    incarnation: u64,
    agent: String,
    /// The list of sessions has shown this one. A rebuilt list drops only a
    /// session it showed before: one that `launched` tracked a moment before
    /// the use case recorded it is not in the list yet.
    seen: bool,
}

#[derive(Default)]
struct Ledger {
    sessions: HashMap<SessionKey, Tracked>,
    /// Admitted launches that have not finished, by host.
    pending: HashMap<HostId, usize>,
}

impl Ledger {
    fn users(&self, host: &HostId) -> usize {
        self.sessions.values().filter(|s| &s.host == host).count()
            + self.pending.get(host).copied().unwrap_or(0)
    }

    /// An admitted launch of `host` has finished or failed.
    fn give_back(&mut self, host: &HostId) {
        if let Some(count) = self.pending.get_mut(host) {
            *count -= 1;
            if *count == 0 {
                self.pending.remove(host);
            }
        }
    }

    fn total(&self) -> usize {
        self.sessions.len() + self.pending.values().sum::<usize>()
    }
}

/// What a guarded launch asks, and ends, on the broker of its host.
pub struct LaunchGuard {
    broker: Arc<GuardBroker>,
    links: Arc<dyn LinkIncarnations>,
    hook_in_plan: bool,
    ledger: Mutex<Ledger>,
}

impl std::fmt::Debug for LaunchGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LaunchGuard").finish_non_exhaustive()
    }
}

/// A launch the broker admitted. Dropping it unfinished (the start failed)
/// gives its place back, and stops the broker if nothing else holds it.
pub struct Admission {
    guard: Arc<LaunchGuard>,
    host: HostId,
    incarnation: u64,
    info: LiveInfo,
    open: bool,
}

impl std::fmt::Debug for Admission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Admission")
            .field("host", &self.host)
            .finish_non_exhaustive()
    }
}

impl Admission {
    /// The run, socket and spool the hook is written with.
    #[must_use]
    pub fn info(&self) -> &LiveInfo {
        &self.info
    }
}

impl Drop for Admission {
    fn drop(&mut self) {
        if self.open {
            self.guard
                .release(&self.host, self.incarnation, /* ended */ None);
        }
    }
}

impl LaunchGuard {
    /// `hook_in_plan` is false until the launch plan writes the pre-tool hook:
    /// a live broker is then not enough to start an agent.
    #[must_use]
    pub fn new(
        broker: Arc<GuardBroker>,
        links: Arc<dyn LinkIncarnations>,
        hook_in_plan: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            broker,
            links,
            hook_in_plan,
            ledger: Mutex::default(),
        })
    }

    fn ledger(&self) -> std::sync::MutexGuard<'_, Ledger> {
        self.ledger.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Asks for the broker of `host`: starts it, waits up to [`START_WAIT`] for
    /// it to leave `Starting`, and admits the launch only on the terms of
    /// invariant 1.
    ///
    /// # Errors
    /// The sentence to show the user.
    pub async fn admit(self: &Arc<Self>, host: &HostId) -> Result<Admission, String> {
        let Some(incarnation) = self.links.incarnation(host) else {
            return Err(Unavailable::NoLink.message());
        };
        {
            let mut ledger = self.ledger();
            if ledger.total() >= MAX_TRACKED {
                return Err(TOO_MANY.to_owned());
            }
            *ledger.pending.entry(host.clone()).or_insert(0) += 1;
        }
        // From here the place is held: a refusal below gives it back.
        let mut admission = Admission {
            guard: Arc::clone(self),
            host: host.clone(),
            incarnation,
            info: LiveInfo {
                run: 0,
                socket: String::new(),
                spool: String::new(),
            },
            open: true,
        };
        let _ = self.broker.start(host, incarnation);
        let mut waited = Duration::ZERO;
        let verdict = loop {
            match self.broker.availability(host) {
                Availability::Unavailable(Unavailable::Starting) if waited < START_WAIT => {
                    tokio::time::sleep(POLL).await;
                    waited += POLL;
                }
                other => break other,
            }
        };
        match verdict {
            Availability::Live(info) if self.hook_in_plan => {
                admission.info = info;
                Ok(admission)
            }
            Availability::Live(_) => Err(NO_HOOK.to_owned()),
            // The broker is stopped with this refusal, so "starting it again"
            // would be untrue: the launch says what to do instead.
            Availability::Unavailable(Unavailable::BrokerLost(why)) => Err(format!(
                "The guard on this host could not start ({why}). Start the agent again when the host is connected."
            )),
            Availability::Unavailable(why) => Err(why.message()),
        }
    }

    /// Runs a launch on a guarded host: admits it, runs `start`, and gives the
    /// session to the broker. A start that fails gives its place back. A
    /// registration the broker refuses after a good start is not an error of
    /// the launch: the session exists and cannot be hidden, and the broker
    /// denies what an agent it does not know holds.
    ///
    /// # Errors
    /// [`AgentRuntimeError::Unavailable`] with the refusal text, or the error
    /// `start` gave.
    pub async fn start_guarded(
        self: &Arc<Self>,
        host: &HostId,
        name: &str,
        start: impl Future<Output = Result<AgentStarted, AgentRuntimeError>>,
    ) -> Result<AgentStarted, AgentRuntimeError> {
        let admission = self
            .admit(host)
            .await
            .map_err(AgentRuntimeError::Unavailable)?;
        let started = start.await?;
        let _ = self
            .launched(admission, started.key.clone(), started.agent.as_str(), name)
            .await;
        Ok(started)
    }

    /// The start succeeded: the session belongs to the broker now, and its
    /// agent is registered with it. A refused registration leaves the session
    /// tracked (it exists), and the broker denies what an unregistered agent
    /// holds.
    ///
    /// # Errors
    /// [`RegisterError`] when the broker did not take the agent.
    pub async fn launched(
        &self,
        mut admission: Admission,
        session: SessionKey,
        agent: &str,
        name: &str,
    ) -> Result<(), RegisterError> {
        {
            let mut ledger = self.ledger();
            ledger.give_back(&admission.host);
            ledger.sessions.insert(
                session,
                Tracked {
                    host: admission.host.clone(),
                    incarnation: admission.incarnation,
                    agent: agent.to_owned(),
                    seen: false,
                },
            );
        }
        admission.open = false;
        self.broker
            .register(&admission.host, agent, None, name)
            .await
    }

    /// The runtime confirmed `session` is gone.
    pub fn session_ended(&self, session: &SessionKey) {
        self.end(|key| key == session);
    }

    /// The list was rebuilt and names `keep`: a tracked session that the list
    /// showed before and does not name is gone, and one it names is now seen.
    pub fn reconcile(&self, keep: &HashSet<SessionKey>) {
        let gone: Vec<SessionKey> = {
            let mut ledger = self.ledger();
            ledger
                .sessions
                .iter_mut()
                .filter_map(|(key, tracked)| {
                    if keep.contains(key) {
                        tracked.seen = true;
                        None
                    } else {
                        tracked.seen.then(|| key.clone())
                    }
                })
                .collect()
        };
        self.end(|key| gone.contains(key));
    }

    /// The list shows `session`.
    pub fn shown(&self, session: &SessionKey) {
        if let Some(tracked) = self.ledger().sessions.get_mut(session) {
            tracked.seen = true;
        }
    }

    /// A link of `host` was removed: the broker of the incarnation its tracked
    /// sessions used stops, and those sessions are forgotten. A broker a newer
    /// link started stays (`stop` ignores an entry of a later incarnation), and
    /// a host with no tracked session has none to stop here: a refused launch
    /// stops its own.
    pub fn host_removed(&self, host: &HostId) {
        let mut ledger = self.ledger();
        let newest = ledger
            .sessions
            .values()
            .filter(|tracked| &tracked.host == host)
            .map(|tracked| tracked.incarnation)
            .max();
        ledger.sessions.retain(|_, tracked| &tracked.host != host);
        // Under the ledger's lock, as in `release`.
        if let Some(incarnation) = newest {
            let _ = self.broker.stop(host, Some(incarnation));
        }
    }

    fn end(&self, gone: impl Fn(&SessionKey) -> bool) {
        let removed: Vec<Tracked> = {
            let mut ledger = self.ledger();
            let keys: Vec<SessionKey> = ledger
                .sessions
                .keys()
                .filter(|key| gone(key))
                .cloned()
                .collect();
            keys.iter()
                .filter_map(|key| ledger.sessions.remove(key))
                .collect()
        };
        for tracked in removed {
            self.release(&tracked.host, tracked.incarnation, Some(&tracked.agent));
        }
    }

    /// Gives a user of the broker back: the last one stops it, another one
    /// keeps it and takes the agent off it.
    fn release(&self, host: &HostId, incarnation: u64, ended: Option<&str>) {
        let mut ledger = self.ledger();
        if ended.is_none() {
            ledger.give_back(host);
        }
        if ledger.users(host) == 0 {
            // Stopped under the ledger's lock, so an admit cannot count itself
            // a user between this decision and the stop, and then find its
            // broker gone. `GuardBroker::stop` is synchronous and takes only the
            // hub's lock; the hub and the host's task never call into the
            // ledger, so the two locks are always taken in this order.
            let _ = self.broker.stop(host, Some(incarnation));
        } else if let Some(agent) = ended {
            drop(ledger);
            self.broker.unregister(host, agent);
        }
    }

    /// Follows the list of agent sessions until it ends: a removed row ends its
    /// session, and a list that was rebuilt ends the sessions it showed and no longer names.
    pub async fn follow(self: Arc<Self>, mut list: AgentList) {
        while let Some(event) = list.next().await {
            match event {
                ListEvent::Rows(rows) => {
                    let keep: HashSet<SessionKey> = rows.into_iter().map(|row| row.key).collect();
                    self.reconcile(&keep);
                }
                ListEvent::Change(AgentChange::Removed(key)) => self.session_ended(&key),
                ListEvent::Change(AgentChange::Row(row)) => self.shown(&row.key),
            }
        }
    }
}
