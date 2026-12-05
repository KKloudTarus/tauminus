// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, Ordering};

use tauminus_app::ports::{AgentTmuxCreated, FoundAgent, InventoryError};
use tauminus_domain::{HostId, PaneId, RuntimeId, RuntimeInstance};

use super::*;

/// An inventory that answers from a table.
#[derive(Default)]
struct Inventory {
    found: Mutex<HashMap<AgentCli, FoundAgent>>,
    broken: Mutex<Option<InventoryError>>,
}

impl AgentInventory for Inventory {
    fn find<'a>(
        &'a self,
        _host: &'a HostRef,
        cli: AgentCli,
    ) -> BoxFuture<'a, Result<Option<FoundAgent>, InventoryError>> {
        let broken = self.broken.lock().unwrap().clone();
        let found = self.found.lock().unwrap().get(&cli).cloned();
        Box::pin(async move { broken.map_or(Ok(found), Err) })
    }

    fn refresh<'a>(
        &'a self,
        host: &'a HostRef,
        cli: AgentCli,
    ) -> BoxFuture<'a, Result<Option<FoundAgent>, InventoryError>> {
        self.find(host, cli)
    }
}

/// What the host's tmux does: counts sessions up from `$1` like a server
/// does, and records what it was asked.
#[derive(Default)]
struct Tmux {
    next: AtomicU8,
    starts: Mutex<Vec<(HostRef, AgentTmuxStart)>>,
    keys: Mutex<Vec<(SessionKey, Option<PaneId>, CancelKey)>>,
    discards: Mutex<Vec<SessionKey>>,
    answer: Mutex<Option<AgentRuntimeError>>,
    /// Makes the session on this host whatever host was asked.
    elsewhere: Mutex<Option<HostRef>>,
    /// The sessions the host holds, by the token each was made with.
    made: Mutex<Vec<(LaunchToken, AgentTmuxCreated)>>,
    /// The next starts make their session and answer that the reply is lost.
    lose_reply: Mutex<bool>,
    /// The host cannot be asked to look for a session.
    lookup_fails: Mutex<bool>,
    finds: Mutex<usize>,
}

impl AgentTmux for Tmux {
    fn start<'a>(
        &'a self,
        host: &'a HostRef,
        start: &'a AgentTmuxStart,
    ) -> BoxFuture<'a, Result<AgentTmuxCreated, AgentRuntimeError>> {
        self.starts
            .lock()
            .unwrap()
            .push((host.clone(), start.clone()));
        let failed = self.answer.lock().unwrap().clone();
        let id = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        let on = self
            .elsewhere
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| host.clone());
        let lost = *self.lose_reply.lock().unwrap();
        let session = start.session.clone();
        Box::pin(async move {
            if let Some(error) = failed {
                return Err(error);
            }
            let created = AgentTmuxCreated {
                key: SessionKey::new(
                    on,
                    RuntimeInstance::tmux(4242, 1_700_000_000),
                    RuntimeId::parse(&format!("${id}")).unwrap(),
                ),
                witness: 1_700_000_100,
                pane: Some(PaneId(7)),
            };
            self.made.lock().unwrap().push((session, created.clone()));
            if lost {
                return Err(AgentRuntimeError::MayExist("reply lost".into()));
            }
            Ok(created)
        })
    }

    fn find<'a>(
        &'a self,
        _host: &'a HostRef,
        session: &'a LaunchToken,
    ) -> BoxFuture<'a, Result<Option<AgentTmuxCreated>, AgentRuntimeError>> {
        *self.finds.lock().unwrap() += 1;
        let failed = *self.lookup_fails.lock().unwrap();
        let found = self
            .made
            .lock()
            .unwrap()
            .iter()
            .find(|(token, _)| token == session)
            .map(|(_, created)| created.clone());
        Box::pin(async move {
            if failed {
                return Err(AgentRuntimeError::Unavailable("not connected".into()));
            }
            Ok(found)
        })
    }

    fn send_key<'a>(
        &'a self,
        session: &'a SessionKey,
        pane: Option<PaneId>,
        key: CancelKey,
    ) -> BoxFuture<'a, Result<(), AgentRuntimeError>> {
        self.keys.lock().unwrap().push((session.clone(), pane, key));
        let failed = self.answer.lock().unwrap().clone();
        Box::pin(async move { failed.map_or(Ok(()), Err) })
    }

    fn discard<'a>(
        &'a self,
        session: &'a SessionKey,
    ) -> BoxFuture<'a, Result<(), AgentRuntimeError>> {
        self.discards.lock().unwrap().push(session.clone());
        Box::pin(async { Ok(()) })
    }
}

struct World {
    runtime: TmuxAgentRuntime,
    inventory: Arc<Inventory>,
    tmux: Arc<Tmux>,
}

/// Tokens count up from 1: `0101...` for the first, `0202...` for the second.
fn world() -> World {
    let inventory = Arc::new(Inventory::default());
    for (cli, path) in [
        (AgentCli::ClaudeCode, "/home/dev/.local/bin/claude"),
        (AgentCli::Codex, "/usr/bin/codex"),
        (AgentCli::OpenCode, "/usr/bin/opencode"),
    ] {
        inventory.found.lock().unwrap().insert(
            cli,
            FoundAgent {
                executable: path.into(),
                version: None,
            },
        );
    }
    let tmux = Arc::new(Tmux::default());
    let counter = AtomicU8::new(0);
    let runtime = TmuxAgentRuntime::with_entropy(
        Arc::clone(&inventory) as Arc<dyn AgentInventory>,
        Arc::clone(&tmux) as Arc<dyn AgentTmux>,
        move || Some([counter.fetch_add(1, Ordering::Relaxed) + 1; 16]),
    );
    World {
        runtime,
        inventory,
        tmux,
    }
}

fn web() -> HostRef {
    HostRef::Saved(HostId::parse("web-1").unwrap())
}

fn start(cli: AgentCli, args: &[&str]) -> AgentStart {
    AgentStart {
        host: web(),
        cli,
        args: args.iter().map(|&a| a.to_owned()).collect(),
        folder: Some("/srv/web".into()),
        executable: None,
        resume: None,
    }
}

#[tokio::test]
async fn a_start_passes_the_plan_as_words_and_answers_with_the_key_the_host_gave() {
    let world = world();
    // Words a shell or tmux would read as more than one: they stay one each.
    let args = ["--model", "opus 4; rm -rf /", "$(touch x)", "it's", "*", ""];
    let started = world
        .runtime
        .start(&start(AgentCli::ClaudeCode, &args))
        .await
        .unwrap();

    let starts = world.tmux.starts.lock().unwrap();
    let [(host, sent)] = starts.as_slice() else {
        panic!("one start expected, got {starts:?}");
    };
    assert_eq!(host, &web());
    // The third random draw is the conversation's UUID, with the version and
    // variant bits of a version 4 UUID set on it.
    let conversation = "03030303-0303-4303-8303-030303030303";
    let mut planned = vec![
        "/home/dev/.local/bin/claude",
        "--permission-mode",
        "default",
        "--session-id",
        conversation,
    ];
    planned.extend(args);
    assert_eq!(sent.argv, planned);
    assert_eq!(
        started.conversation.as_ref().map(AgentRef::as_str),
        Some(conversation)
    );
    assert_eq!(sent.folder.as_deref(), Some("/srv/web"));
    // The tokens are the ones the launch carries, and the name is a label
    // made from the session's.
    assert_eq!(sent.agent.as_str(), "01".repeat(16));
    assert_eq!(sent.session.as_str(), "02".repeat(16));
    assert_eq!(sent.name.as_str(), "tauminus-agent-02020202");
    // The key is the host's: its server and the id it gave, not the name.
    assert_eq!(started.agent, sent.agent);
    // The pane the host made the agent's is kept for the cancel.
    assert_eq!(started.pane, Some(PaneId(7)));
    assert_eq!(started.key.runtime_id.as_str(), "$1");
    assert_eq!(started.key.instance.as_str(), "tmux:4242:1700000000");
    assert_eq!(started.key.host, web());
}

#[tokio::test]
async fn two_starts_of_one_agent_are_two_sessions_with_their_own_tokens() {
    let world = world();
    let first = world
        .runtime
        .start(&start(AgentCli::Codex, &[]))
        .await
        .unwrap();
    let second = world
        .runtime
        .start(&start(AgentCli::Codex, &[]))
        .await
        .unwrap();
    assert_ne!(first.key, second.key);
    assert_ne!(first.agent, second.agent);
    let starts = world.tmux.starts.lock().unwrap();
    assert_ne!(starts[0].1.name, starts[1].1.name);
    assert_ne!(starts[0].1.session, starts[1].1.session);
}

#[tokio::test]
async fn an_argument_that_turns_approvals_off_starts_nothing() {
    let world = world();
    for (cli, args) in [
        (
            AgentCli::ClaudeCode,
            &["--dangerously-skip-permissions"][..],
        ),
        (AgentCli::ClaudeCode, &["--permission-mode", "plan"]),
        (AgentCli::Codex, &["--yolo"]),
        (AgentCli::Codex, &["-c", "approval_policy=never"]),
    ] {
        let error = world.runtime.start(&start(cli, args)).await.unwrap_err();
        assert!(matches!(error, AgentRuntimeError::Failed(_)), "{error:?}");
    }
    assert!(world.tmux.starts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_agent_the_host_lacks_or_an_inventory_that_cannot_say_is_unavailable() {
    let world = world();
    let error = world
        .runtime
        .start(&start(AgentCli::GeminiCli, &[]))
        .await
        .unwrap_err();
    assert_eq!(
        error,
        AgentRuntimeError::Unavailable("Gemini CLI is not installed on this host".into())
    );
    *world.inventory.broken.lock().unwrap() = Some(InventoryError("never checked".into()));
    let error = world
        .runtime
        .start(&start(AgentCli::Codex, &[]))
        .await
        .unwrap_err();
    assert!(
        matches!(&error, AgentRuntimeError::Unavailable(why) if why.contains("never checked")),
        "{error:?}"
    );
    assert!(world.tmux.starts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_custom_command_runs_the_executable_the_user_gave() {
    let world = world();
    let mut request = start(AgentCli::Custom, &["--flag"]);
    request.executable = Some("/opt/agent/run".into());
    world.runtime.start(&request).await.unwrap();
    assert_eq!(
        world.tmux.starts.lock().unwrap()[0].1.argv,
        ["/opt/agent/run", "--flag"]
    );
}

#[tokio::test]
async fn what_the_host_cannot_do_reaches_the_caller_as_it_is() {
    let world = world();
    for error in [
        AgentRuntimeError::Unavailable("the host is not connected".into()),
        AgentRuntimeError::Failed("tmux did not create the session".into()),
    ] {
        *world.tmux.answer.lock().unwrap() = Some(error.clone());
        assert_eq!(
            world
                .runtime
                .start(&start(AgentCli::Codex, &[]))
                .await
                .unwrap_err(),
            error
        );
    }
}

#[tokio::test]
async fn a_session_the_host_made_elsewhere_is_never_taken_for_this_one() {
    let world = world();
    *world.tmux.elsewhere.lock().unwrap() = Some(HostRef::Saved(HostId::parse("db-1").unwrap()));
    let error = world
        .runtime
        .start(&start(AgentCli::Codex, &[]))
        .await
        .unwrap_err();
    assert!(matches!(error, AgentRuntimeError::Failed(_)), "{error:?}");
}

#[tokio::test]
async fn without_random_numbers_or_with_a_repeated_one_nothing_starts() {
    let tmux = Arc::new(Tmux::default());
    let inventory = Arc::new(Inventory::default());
    for entropy in [
        Box::new(|| None) as Box<dyn Fn() -> Option<[u8; 16]> + Send + Sync>,
        Box::new(|| Some([7; 16])),
    ] {
        let runtime = TmuxAgentRuntime::with_entropy(
            Arc::clone(&inventory) as Arc<dyn AgentInventory>,
            Arc::clone(&tmux) as Arc<dyn AgentTmux>,
            entropy,
        );
        let error = runtime
            .start(&start(AgentCli::Codex, &[]))
            .await
            .unwrap_err();
        assert!(matches!(error, AgentRuntimeError::Failed(_)), "{error:?}");
    }
    assert!(tmux.starts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_resume_names_the_conversation_for_the_agents_that_take_one() {
    let world = world();
    let uuid = "11111111-1111-4111-8111-111111111111";
    let id = AgentRef::parse(uuid).unwrap();
    for (cli, words) in [
        (AgentCli::ClaudeCode, ["--resume", uuid]),
        (AgentCli::Codex, ["resume", uuid]),
    ] {
        let mut request = start(cli, &[]);
        request.resume = Some(id.clone());
        let started = world.runtime.start(&request).await.unwrap();
        let starts = world.tmux.starts.lock().unwrap();
        let argv = &starts.last().unwrap().1.argv;
        assert_eq!(&argv[argv.len() - 2..], words, "{cli}");
        // A resume gives the conversation no new id, and names the old one.
        assert!(!argv.iter().any(|word| word == "--session-id"), "{cli}");
        assert_eq!(started.conversation, Some(id.clone()), "{cli}");
    }
    let before = world.tmux.starts.lock().unwrap().len();
    // An agent with no resume starts nothing: a new conversation is not a
    // resumed one.
    let mut request = start(AgentCli::OpenCode, &[]);
    request.resume = Some(id);
    assert!(matches!(
        world.runtime.start(&request).await,
        Err(AgentRuntimeError::Unavailable(_))
    ));
    // An id that reads as a flag, or that is not a UUID for the agent that
    // resumes by UUID, never reaches the command line.
    for bad in [
        "--dangerously-skip-permissions",
        "abc-123",
        "11111111-1111-4111-8111-11111111111",
        "11111111-1111-4111-8111-1111111111111",
        "11111111-1111-4111-8111-11111111111G",
        "11111111-1111-4111-8111-11111111111A",
        "11111111-1111-4111-8111-111111111111; rm -rf /",
        "$(touch x)",
    ] {
        let mut request = start(AgentCli::ClaudeCode, &[]);
        request.resume = Some(AgentRef::parse(bad).unwrap());
        assert!(
            matches!(
                world.runtime.start(&request).await,
                Err(AgentRuntimeError::Failed(_))
            ),
            "{bad}"
        );
    }
    assert_eq!(world.tmux.starts.lock().unwrap().len(), before);
}

/// Claude Code's new conversation gets a UUID the launch chose; the others
/// give none, since nothing verified says what theirs will be.
#[tokio::test]
async fn only_a_new_claude_code_conversation_gets_an_id_at_launch() {
    let world = world();
    for cli in [AgentCli::Codex, AgentCli::OpenCode] {
        let started = world.runtime.start(&start(cli, &[])).await.unwrap();
        assert_eq!(started.conversation, None, "{cli}");
        let starts = world.tmux.starts.lock().unwrap();
        assert!(
            !starts
                .last()
                .unwrap()
                .1
                .argv
                .iter()
                .any(|w| w == "--session-id")
        );
    }
    let first = world
        .runtime
        .start(&start(AgentCli::ClaudeCode, &[]))
        .await
        .unwrap();
    let second = world
        .runtime
        .start(&start(AgentCli::ClaudeCode, &[]))
        .await
        .unwrap();
    let (first, second) = (first.conversation.unwrap(), second.conversation.unwrap());
    assert_ne!(first, second);
    for id in [first, second] {
        assert!(is_conversation_uuid(id.as_str()));
        // Version 4, variant 1.
        assert_eq!(&id.as_str()[14..15], "4");
        assert!(matches!(&id.as_str()[19..20], "8" | "9" | "a" | "b"));
    }
    // A user argument cannot set the id: the launch's own would be undone.
    let error = world
        .runtime
        .start(&start(AgentCli::ClaudeCode, &["--session-id", "x"]))
        .await;
    assert!(
        matches!(error, Err(AgentRuntimeError::Failed(_))),
        "{error:?}"
    );
}

fn key() -> SessionKey {
    SessionKey::new(
        web(),
        RuntimeInstance::tmux(4242, 1_700_000_000),
        RuntimeId::parse("$3").unwrap(),
    )
}

#[tokio::test]
async fn a_cancel_sends_escape_by_the_key_to_the_agents_that_stop_on_it() {
    let world = world();
    for cli in [
        AgentCli::ClaudeCode,
        AgentCli::Codex,
        AgentCli::OpenCode,
        AgentCli::GeminiCli,
    ] {
        world
            .runtime
            .cancel(&key(), Some(cli), Some(PaneId(7)))
            .await
            .unwrap();
    }
    let keys = world.tmux.keys.lock().unwrap();
    assert_eq!(keys.len(), 4);
    // Each key goes to the pane the start gave, and to that session only.
    assert!(
        keys.iter()
            .all(|(session, pane, key)| session == &self::key()
                && *pane == Some(PaneId(7))
                && *key == CancelKey::Escape)
    );
}

#[tokio::test]
async fn a_cancel_of_an_agent_with_no_known_cancel_key_sends_nothing() {
    let world = world();
    for cli in [Some(AgentCli::Custom), None] {
        assert!(matches!(
            world.runtime.cancel(&key(), cli, Some(PaneId(7))).await,
            Err(AgentRuntimeError::Unavailable(_))
        ));
    }
    assert!(world.tmux.keys.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_cancel_of_a_session_the_host_no_longer_holds_is_not_found() {
    let world = world();
    *world.tmux.answer.lock().unwrap() = Some(AgentRuntimeError::NotFound);
    assert_eq!(
        world
            .runtime
            .cancel(&key(), Some(AgentCli::ClaudeCode), Some(PaneId(7)))
            .await,
        Err(AgentRuntimeError::NotFound)
    );
}

#[tokio::test]
async fn a_discard_ends_the_session_the_key_names() {
    let world = world();
    world.runtime.discard(&key()).await.unwrap();
    assert_eq!(*world.tmux.discards.lock().unwrap(), [key()]);
}

/// The case the review named: tmux starts the agent, the reply is lost and the
/// lookup fails. A retry must settle that start before it starts another.
#[tokio::test]
async fn a_lost_reply_with_a_failed_lookup_is_settled_by_the_retry_and_starts_one_agent() {
    let world = world();
    *world.tmux.lose_reply.lock().unwrap() = true;
    *world.tmux.lookup_fails.lock().unwrap() = true;
    let first = world.runtime.start(&start(AgentCli::Codex, &[])).await;
    assert!(
        matches!(first, Err(AgentRuntimeError::MayExist(_))),
        "{first:?}"
    );
    assert_eq!(world.tmux.starts.lock().unwrap().len(), 1);

    // The host still cannot be asked: nothing is started, and it says so.
    let again = world.runtime.start(&start(AgentCli::Codex, &[])).await;
    assert!(
        matches!(again, Err(AgentRuntimeError::MayExist(_))),
        "{again:?}"
    );
    assert_eq!(world.tmux.starts.lock().unwrap().len(), 1);

    // The link is back: the retry finds the session by the first attempt's
    // token and adopts it, with that attempt's launch key.
    *world.tmux.lookup_fails.lock().unwrap() = false;
    *world.tmux.lose_reply.lock().unwrap() = false;
    let adopted = world
        .runtime
        .start(&start(AgentCli::Codex, &[]))
        .await
        .unwrap();
    {
        let starts = world.tmux.starts.lock().unwrap();
        assert_eq!(starts.len(), 1, "exactly one agent was started");
        assert_eq!(adopted.agent, starts[0].1.agent);
    }
    assert_eq!(adopted.key.runtime_id.as_str(), "$1");
    assert_eq!(adopted.pane, Some(PaneId(7)));

    // The attempt is settled: the next start is a new one.
    let next = world
        .runtime
        .start(&start(AgentCli::Codex, &[]))
        .await
        .unwrap();
    assert_ne!(next.key, adopted.key);
    assert_eq!(world.tmux.starts.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn a_retry_whose_listing_finds_no_session_starts_fresh_and_drops_the_attempt() {
    let world = world();
    *world.tmux.lose_reply.lock().unwrap() = true;
    *world.tmux.lookup_fails.lock().unwrap() = true;
    assert!(
        world
            .runtime
            .start(&start(AgentCli::Codex, &[]))
            .await
            .is_err()
    );
    // The session never existed: the host lists and none carries the token.
    world.tmux.made.lock().unwrap().clear();
    *world.tmux.lookup_fails.lock().unwrap() = false;
    *world.tmux.lose_reply.lock().unwrap() = false;
    let started = world
        .runtime
        .start(&start(AgentCli::Codex, &[]))
        .await
        .unwrap();
    let starts = world.tmux.starts.lock().unwrap();
    assert_eq!(starts.len(), 2);
    assert_ne!(starts[0].1.session, starts[1].1.session);
    assert_eq!(started.agent, starts[1].1.agent);
    assert!(world.runtime.pending().is_empty());
}

#[tokio::test]
async fn an_unconfirmed_start_is_not_taken_for_another_kind_of_start() {
    let world = world();
    *world.tmux.lose_reply.lock().unwrap() = true;
    *world.tmux.lookup_fails.lock().unwrap() = true;
    assert!(
        world
            .runtime
            .start(&start(AgentCli::Codex, &[]))
            .await
            .is_err()
    );
    *world.tmux.lose_reply.lock().unwrap() = false;
    // Another agent, other arguments and another folder are other starts: they
    // start without asking about the first, which stays unsettled.
    world
        .runtime
        .start(&start(AgentCli::ClaudeCode, &[]))
        .await
        .unwrap();
    world
        .runtime
        .start(&start(AgentCli::Codex, &["--model", "x"]))
        .await
        .unwrap();
    let mut elsewhere = start(AgentCli::Codex, &[]);
    elsewhere.folder = Some("/srv/other".into());
    world.runtime.start(&elsewhere).await.unwrap();
    assert_eq!(world.tmux.starts.lock().unwrap().len(), 4);
    assert_eq!(*world.tmux.finds.lock().unwrap(), 0);
    assert_eq!(world.runtime.pending().len(), 1);
}

#[tokio::test]
async fn the_unconfirmed_starts_are_bounded_and_a_removed_host_drops_its_own() {
    let world = world();
    *world.tmux.lose_reply.lock().unwrap() = true;
    *world.tmux.lookup_fails.lock().unwrap() = true;
    for n in 0..MAX_PENDING {
        let flag = format!("--n{n}");
        let error = world.runtime.start(&start(AgentCli::Codex, &[&flag])).await;
        assert!(matches!(error, Err(AgentRuntimeError::MayExist(_))));
    }
    let before = world.tmux.starts.lock().unwrap().len();
    let refused = world
        .runtime
        .start(&start(AgentCli::Codex, &["--more"]))
        .await;
    assert!(
        matches!(refused, Err(AgentRuntimeError::Failed(_))),
        "{refused:?}"
    );
    assert_eq!(world.tmux.starts.lock().unwrap().len(), before);

    world
        .runtime
        .host_removed(&HostRef::Saved(HostId::parse("db-9").unwrap()));
    assert_eq!(world.runtime.pending().len(), MAX_PENDING);
    world.runtime.host_removed(&web());
    assert!(world.runtime.pending().is_empty());
}

/// Through the use case: a start that errors makes no row, and the retry that
/// adopts the session makes exactly one.
#[tokio::test]
async fn a_lost_reply_then_a_reconnect_and_a_retry_leave_one_session_and_one_row() {
    use tauminus_app::agents::{AgentSessions, StartRequest};
    use tauminus_app::{SessionConfig, SessionManager};
    use tauminus_domain::agent_status::HostTime;

    let world = world();
    let tmux = Arc::clone(&world.tmux);
    let sessions = AgentSessions::new(
        Arc::new(world.runtime),
        Arc::new(SessionManager::new(SessionConfig::default())),
        || HostTime(1),
    );
    let request = StartRequest {
        host: web(),
        cli: AgentCli::Codex,
        args: Vec::new(),
        project: None,
        folder: Some("/srv/web".into()),
        executable: None,
    };
    *tmux.lose_reply.lock().unwrap() = true;
    *tmux.lookup_fails.lock().unwrap() = true;
    assert!(sessions.start(request.clone()).await.is_err());
    assert_eq!(sessions.rows(), [], "no row for a start nobody confirmed");
    // The lookup still fails on the retry: nothing is started.
    assert!(sessions.start(request.clone()).await.is_err());
    assert_eq!(tmux.starts.lock().unwrap().len(), 1);
    assert_eq!(sessions.rows(), []);
    // Reconnected: the retry adopts the session the first start made.
    *tmux.lookup_fails.lock().unwrap() = false;
    let key = sessions.start(request).await.unwrap();
    assert_eq!(tmux.starts.lock().unwrap().len(), 1);
    assert_eq!(tmux.made.lock().unwrap().len(), 1);
    let rows = sessions.rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].key, key);
}
