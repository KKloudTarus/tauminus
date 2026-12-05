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
        Box::pin(async move {
            if let Some(error) = failed {
                return Err(error);
            }
            Ok(AgentTmuxCreated {
                key: SessionKey::new(
                    on,
                    RuntimeInstance::tmux(4242, 1_700_000_000),
                    RuntimeId::parse(&format!("${id}")).unwrap(),
                ),
                witness: 1_700_000_100,
                pane: Some(PaneId(7)),
            })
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
    let mut planned = vec![
        "/home/dev/.local/bin/claude",
        "--permission-mode",
        "default",
    ];
    planned.extend(args);
    assert_eq!(sent.argv, planned);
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
    let id = AgentRef::parse("abc-123").unwrap();
    for (cli, words) in [
        (AgentCli::ClaudeCode, ["--resume", "abc-123"]),
        (AgentCli::Codex, ["resume", "abc-123"]),
    ] {
        let mut request = start(cli, &[]);
        request.resume = Some(id.clone());
        world.runtime.start(&request).await.unwrap();
        let starts = world.tmux.starts.lock().unwrap();
        let argv = &starts.last().unwrap().1.argv;
        assert_eq!(&argv[argv.len() - 2..], words, "{cli}");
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
    // An id that reads as a flag is refused.
    let mut request = start(AgentCli::ClaudeCode, &[]);
    request.resume = Some(AgentRef::parse("--dangerously-skip-permissions").unwrap());
    assert!(matches!(
        world.runtime.start(&request).await,
        Err(AgentRuntimeError::Failed(_))
    ));
    assert_eq!(world.tmux.starts.lock().unwrap().len(), before);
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
