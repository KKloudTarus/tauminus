// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! `LaunchGuard` against a broker and a helper played by the test: what a
//! guarded launch asks, what it is refused with, and when the broker stops.
//! The clock is paused and every wait is on a channel or a predicate.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use tauminus_domain::agent_launch::LaunchToken;
use tauminus_domain::{HostId, HostRef, RuntimeId, RuntimeInstance, SessionKey};

use super::fakes::{Channels, Helper, Peer, Policy};
use crate::guard_broker::launch::{LaunchGuard, LinkIncarnations};
use crate::guard_broker::{Availability, GuardBroker, GuardDeps, Unavailable};
use crate::ports::{AgentRuntimeError, AgentStarted};

fn host() -> HostId {
    HostId::parse("web").unwrap()
}

struct Links(AtomicU64);

impl LinkIncarnations for Links {
    fn incarnation(&self, _host: &HostId) -> Option<u64> {
        match self.0.load(Ordering::SeqCst) {
            0 => None,
            n => Some(n),
        }
    }
}

struct Rig {
    broker: Arc<GuardBroker>,
    channels: Arc<Channels>,
    helper: Arc<Helper>,
    guard: Arc<LaunchGuard>,
}

fn rig(hook_in_plan: bool) -> Rig {
    let channels = Channels::new();
    let helper = Helper::ok();
    let broker = GuardBroker::new(
        GuardDeps {
            transport: Arc::clone(&channels) as _,
            policy: Policy::at(1) as _,
            helper: Arc::clone(&helper) as _,
            jitter: Arc::new(|| 0.5),
            stable: Duration::from_secs(10),
        },
        0,
    );
    let guard = LaunchGuard::new(
        Arc::clone(&broker),
        Arc::new(Links(AtomicU64::new(1))),
        hook_in_plan,
    );
    Rig {
        broker,
        channels,
        helper,
        guard,
    }
}

fn session(n: u8) -> SessionKey {
    SessionKey::new(
        HostRef::Saved(host()),
        RuntimeInstance::tmux(4242, 1_700_000_000),
        RuntimeId::parse(&format!("${n}")).unwrap(),
    )
}

fn agent(n: u8) -> String {
    LaunchToken::from_bytes([n; 16]).to_string()
}

fn started(n: u8) -> AgentStarted {
    AgentStarted {
        key: session(n),
        agent: LaunchToken::from_bytes([n; 16]),
        conversation: None,
        pane: None,
    }
}

async fn until(ready: impl Fn() -> bool) {
    for _ in 0..10_000 {
        if ready() {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("never became true");
}

/// Answers the broker's `register` frame for the agent.
async fn accept(peer: &mut Peer, agent: &str) {
    let frame = peer.recv().await;
    assert_eq!(frame["type"], "register");
    assert_eq!(frame["agent"], agent);
    peer.send(&format!(r#"{{"type":"registered","agent":"{agent}"}}"#))
        .await;
}

/// A launch that is admitted: the helper answers the handshake.
async fn admitted(rig: &Rig, peer: &mut Peer) -> crate::guard_broker::Admission {
    let guard = Arc::clone(&rig.guard);
    let task = tokio::spawn(async move { guard.admit(&host()).await });
    peer.handshake(1).await;
    task.await.unwrap().expect("admitted")
}

/// A guarded launch of `n` that the broker takes: start, register, answer.
async fn launch(rig: &Rig, peer: &mut Peer, n: u8) {
    let admission = admitted(rig, peer).await;
    let guard = Arc::clone(&rig.guard);
    let id = agent(n);
    let task = tokio::spawn(async move {
        guard
            .launched(admission, session(n), &id, "Claude Code")
            .await
    });
    accept(peer, &agent(n)).await;
    task.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_refusal_carries_the_reason_of_the_broker() {
    let reasons = [
        Unavailable::WindowsHost,
        Unavailable::NotInstalled,
        Unavailable::TooOld {
            have: "0.0.1".into(),
            need: "0.1.0".into(),
        },
        Unavailable::NoExec,
    ];
    for reason in reasons {
        let rig = rig(true);
        *rig.helper.0.lock().unwrap_or_else(PoisonError::into_inner) = Err(reason.clone());
        let _peer = rig.channels.add(16);
        let refused = rig.guard.admit(&host()).await.expect_err("refused");
        assert_eq!(refused, reason.message(), "{reason:?}");
        // A refused launch holds nothing: no broker keeps running for it.
        assert_eq!(rig.broker.state(&host()), None, "{reason:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_live_broker_without_the_hook_refuses_and_stops() {
    let rig = rig(false);
    let mut peer = rig.channels.add(16);
    let guard = Arc::clone(&rig.guard);
    let task = tokio::spawn(async move { guard.admit(&host()).await });
    peer.handshake(1).await;
    let refused = task.await.unwrap().expect_err("refused");
    assert!(refused.contains("pre-tool hook"), "{refused}");
    until(|| rig.broker.state(&host()).is_none()).await;
    until(|| peer.terminated()).await;
}

#[tokio::test(start_paused = true)]
async fn a_host_without_a_link_is_refused_before_anything_starts() {
    let rig = rig(true);
    let guard = LaunchGuard::new(
        Arc::clone(&rig.broker),
        Arc::new(Links(AtomicU64::new(0))),
        true,
    );
    let refused = guard.admit(&host()).await.expect_err("refused");
    assert_eq!(refused, Unavailable::NoLink.message());
    assert_eq!(rig.channels.opens.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn the_last_session_to_end_stops_the_broker() {
    let rig = rig(true);
    let mut peer = rig.channels.add(16);
    launch(&rig, &mut peer, 1).await;
    launch_second(&rig, &mut peer, 2).await;
    assert!(matches!(
        rig.broker.availability(&host()),
        Availability::Live(_)
    ));

    rig.guard.session_ended(&session(1));
    let frame = peer.recv().await;
    assert_eq!(frame["type"], "unregister");
    assert_eq!(frame["agent"], agent(1));
    assert!(!peer.terminated(), "another session still uses the broker");

    rig.guard.session_ended(&session(2));
    until(|| rig.broker.state(&host()).is_none()).await;
    until(|| peer.terminated()).await;
}

/// A second launch on a broker that is live: no handshake.
async fn launch_second(rig: &Rig, peer: &mut Peer, n: u8) {
    let admission = rig
        .guard
        .admit(&host())
        .await
        .expect("admitted on a live broker");
    let guard = Arc::clone(&rig.guard);
    let id = agent(n);
    let task = tokio::spawn(async move {
        guard
            .launched(admission, session(n), &id, "Claude Code")
            .await
    });
    accept(peer, &agent(n)).await;
    task.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_start_in_flight_keeps_the_broker_when_an_older_session_ends() {
    let rig = rig(true);
    let mut peer = rig.channels.add(16);
    launch(&rig, &mut peer, 1).await;
    let pending = rig.guard.admit(&host()).await.expect("admitted");

    rig.guard.session_ended(&session(1));
    let frame = peer.recv().await;
    assert_eq!(frame["type"], "unregister");
    assert!(!peer.terminated(), "the start in flight holds the broker");

    // That start fails: the broker has no user left.
    drop(pending);
    until(|| rig.broker.state(&host()).is_none()).await;
    until(|| peer.terminated()).await;
}

#[tokio::test(start_paused = true)]
async fn a_failed_start_gives_the_broker_back() {
    let rig = rig(true);
    let mut peer = rig.channels.add(16);
    let guard = Arc::clone(&rig.guard);
    let task = tokio::spawn(async move {
        guard
            .start_guarded(&host(), "Claude Code", async {
                Err(AgentRuntimeError::Failed("tmux said no".into()))
            })
            .await
    });
    peer.handshake(1).await;
    let error = task.await.unwrap().expect_err("the start failed");
    assert!(matches!(error, AgentRuntimeError::Failed(_)), "{error:?}");
    until(|| rig.broker.state(&host()).is_none()).await;
    until(|| peer.terminated()).await;
}

#[tokio::test(start_paused = true)]
async fn start_guarded_registers_the_agent_it_started() {
    let rig = rig(true);
    let mut peer = rig.channels.add(16);
    let guard = Arc::clone(&rig.guard);
    let task = tokio::spawn(async move {
        guard
            .start_guarded(&host(), "Claude Code", async { Ok(started(7)) })
            .await
    });
    peer.handshake(1).await;
    accept(&mut peer, &agent(7)).await;
    let got = task.await.unwrap().expect("started");
    assert_eq!(got.key, session(7));
}

#[tokio::test(start_paused = true)]
async fn a_removed_host_stops_its_broker_and_forgets_its_sessions() {
    let rig = rig(true);
    let mut peer = rig.channels.add(16);
    launch(&rig, &mut peer, 1).await;
    rig.guard.host_removed(&host());
    until(|| rig.broker.state(&host()).is_none()).await;
    until(|| peer.terminated()).await;
    // The ledger is empty: a later end of the same session is a no-op.
    rig.guard.session_ended(&session(1));
}

#[tokio::test(start_paused = true)]
async fn a_rebuilt_list_drops_only_sessions_it_showed() {
    let rig = rig(true);
    let mut peer = rig.channels.add(16);
    launch(&rig, &mut peer, 1).await;
    let none = HashSet::new();

    // Not shown yet: the use case may not have recorded it.
    rig.guard.reconcile(&none);
    assert!(rig.broker.state(&host()).is_some());

    let shown: HashSet<SessionKey> = [session(1)].into();
    rig.guard.reconcile(&shown);
    rig.guard.reconcile(&none);
    until(|| rig.broker.state(&host()).is_none()).await;
    until(|| peer.terminated()).await;
}

#[tokio::test(start_paused = true)]
async fn past_the_cap_a_launch_is_refused() {
    let rig = rig(true);
    let _peer = rig.channels.add(16);
    let mut held = Vec::new();
    // Each admit that is not finished holds a place; the broker never answers,
    // so these waits end by their own deadline.
    for _ in 0..crate::guard_broker::launch::MAX_TRACKED {
        let guard = Arc::clone(&rig.guard);
        held.push(tokio::spawn(async move { guard.admit(&host()).await }));
    }
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    let refused = rig.guard.admit(&host()).await.expect_err("past the cap");
    assert!(refused.contains("Too many"), "{refused}");
    drop(held);
}
