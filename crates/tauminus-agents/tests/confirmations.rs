// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! A confirmation answers the question it was asked for and no other
//! (spec 9.1), from the bytes of the pane to the write.

use std::sync::Arc;
use std::time::Duration;

use tauminus_agents::{AgentScreens, RuleBook};
use tauminus_app::agents::{AgentSessions, InputConfirmation, StartRequest};
use tauminus_app::ports::{
    OutputSink, SinkClosed, TerminalEvent, TerminalInput, TerminalStream, Terminator,
};
use tauminus_app::{SessionConfig, SessionManager};
use tauminus_domain::agent_gate::Refusal;
use tauminus_domain::agent_launch::{AgentCli, AgentMode, LaunchToken};
use tauminus_domain::agent_status::HostTime;
use tauminus_domain::{HostRef, SessionId, SessionMeta, TerminalSize};
use tokio::runtime::Handle;
use tokio::sync::mpsc;

struct Quiet;

impl Terminator for Quiet {
    fn terminate(&self) {}
}

impl OutputSink for Quiet {
    fn send_output(&self, _: u64, _: Vec<u8>) -> Result<(), SinkClosed> {
        Ok(())
    }
    fn send_exit(&self, _: Option<u32>) {}
}

/// An agent started from the app in an 80 x 24 pane.
struct Agent {
    sessions: Arc<SessionManager>,
    agents: Arc<AgentSessions>,
    id: SessionId,
    output: mpsc::Sender<TerminalEvent>,
    input: mpsc::Receiver<TerminalInput>,
}

impl Agent {
    async fn start(cli: AgentCli) -> Self {
        let sessions = Arc::new(SessionManager::new(SessionConfig::default()));
        let agents = Arc::new(AgentSessions::new(Arc::clone(&sessions), || HostTime(1)));
        let screens = AgentScreens::new(RuleBook::built_in(), Handle::current());
        let token = LaunchToken::from_bytes([1; 16]);
        let key = agents.reserve_plain(&HostRef::Local, &token);
        let request = StartRequest {
            host: HostRef::Local,
            cli,
            mode: AgentMode::Normal,
            args: vec![],
            project: None,
            folder: None,
            executable: None,
        };
        let key = agents
            .record_plain(request, key, token, None, None)
            .unwrap();
        let (sink, handle) = agents.sink(Quiet);
        let (output, events) = mpsc::channel(8);
        let (send, input) = mpsc::channel(8);
        let stream = TerminalStream {
            input: send,
            events,
            terminator: Box::new(Quiet),
        };
        let meta = SessionMeta {
            agent: true,
            ..SessionMeta::local()
        };
        let id = sessions.attach(sessions.reserve().unwrap(), stream, sink, meta);
        handle.set(id).unwrap();
        let size = TerminalSize::new(80, 24).unwrap();
        agents
            .stream_started(&key, id, &handle, &screens, size)
            .unwrap();
        Self {
            sessions,
            agents,
            id,
            output,
            input,
        }
    }

    async fn shows(&self, screen: &str) {
        let output = TerminalEvent::Output(screen.as_bytes().to_vec());
        self.output.send(output).await.unwrap();
    }

    async fn resized(&self, cols: u16) {
        let size = TerminalSize::new(cols, 24).unwrap();
        self.output
            .send(TerminalEvent::Resized(size))
            .await
            .unwrap();
    }

    fn offered(&self) -> InputConfirmation {
        let refused = self.agents.gate_input(self.id, None).unwrap_err();
        assert_eq!(refused.skip.refusal, Refusal::NeedsInput);
        refused.confirmation.unwrap()
    }

    /// What the program got of a confirmed `y`, or why it got nothing.
    async fn answers(&mut self, offer: &InputConfirmation) -> Result<TerminalInput, Refusal> {
        let write = self
            .agents
            .write_input(self.id, "y".into(), Some(offer), Vec::new());
        tokio::pin!(write);
        let sent = tokio::select! {
            biased;
            refused = &mut write => {
                assert!(self.input.try_recv().is_err());
                return Err(refused.unwrap().unwrap_err().skip.refusal);
            }
            sent = self.input.recv() => sent.unwrap(),
        };
        let sent = sent.at_writer().map(|(input, _)| input);
        match write.await.unwrap() {
            Ok(()) => Ok(sent.unwrap()),
            Err(refused) => {
                assert!(sent.is_none(), "refused, yet written");
                Err(refused.skip.refusal)
            }
        }
    }
}

async fn wait(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

const NUMBERED: &str = "│ ● 1. Yes, allow once\r\n│   2. No (esc)";
const NUMBERED_NO: &str = "│   1. Yes, allow once\r\n│ ● 2. No (esc)";

fn gemini(command: &str, answers: &str, seconds: u32) -> String {
    format!(
        "\x1b[2J\x1b[H│ Allow execution of: {command}?\r\n{answers}\x1b[24;1HElapsed: {seconds}"
    )
}

fn codex(command: &str) -> String {
    format!(
        "\x1b]2;[ . ] Action Required | {command}\x07\x1b[2J\x1b[H\
         Would you like to run the following command?\r\n\r\n  $ {command}\r\n\r\n\
         › 1. Yes, proceed (y)\r\n  2. No, and tell Codex what to do differently (esc)\r\n\r\n\
         Press enter to confirm or esc to cancel"
    )
}

/// How another question takes the place of the confirmed one.
#[derive(Debug, Clone, Copy)]
enum Replaced {
    /// This long after the first question came, and answered this long after.
    After(u64, u64),
    AfterResize,
    /// With the confirmed write already on its way to the program.
    AtTheWriter,
}

#[tokio::test(start_paused = true)]
async fn a_confirmation_never_answers_another_question() {
    use Replaced::{After, AfterResize, AtTheWriter};
    let gemini = |command: &str| gemini(command, NUMBERED, 1);
    let clis: [(AgentCli, &dyn Fn(&str) -> String); 2] =
        [(AgentCli::GeminiCli, &gemini), (AgentCli::Codex, &codex)];
    for (cli, ask) in clis {
        for how in [
            After(200, 6200),
            After(200, 0),
            After(2000, 0),
            After(2000, 50),
            After(2000, 200),
            After(2000, 6200),
            AfterResize,
            AtTheWriter,
        ] {
            let mut agent = Agent::start(cli).await;
            agent.shows(&ask("ping")).await;
            wait(if let After(200, _) = how { 200 } else { 2000 }).await;
            let offer = agent.offered();
            match how {
                After(_, later) => {
                    agent.shows(&ask("date")).await;
                    wait(later.max(1)).await;
                }
                AfterResize => {
                    agent.resized(60).await;
                    agent.shows(&ask("date")).await;
                    wait(6200).await;
                }
                AtTheWriter => {
                    let write =
                        agent
                            .agents
                            .write_input(agent.id, "y".into(), Some(&offer), Vec::new());
                    tokio::pin!(write);
                    let sent = tokio::select! {
                        biased;
                        early = &mut write => panic!("{early:?}"),
                        sent = agent.input.recv() => sent.unwrap(),
                    };
                    agent
                        .output
                        .send(TerminalEvent::Output(ask("date").into_bytes()))
                        .await
                        .unwrap();
                    wait(1).await;
                    assert!(sent.at_writer().is_none(), "{cli:?} {how:?}");
                    let refused = write.await.unwrap().unwrap_err();
                    assert_eq!(refused.skip.refusal, Refusal::Changed, "{cli:?} {how:?}");
                }
            }
            assert_eq!(
                agent.answers(&offer).await.err(),
                Some(Refusal::Changed),
                "{cli:?} {how:?}"
            );
            // The question that shows now has its own confirmation.
            let next = agent.offered();
            assert_ne!(next, offer);
            assert!(agent.answers(&next).await.is_ok(), "{cli:?} {how:?}");
            agent.sessions.close(agent.id).unwrap();
        }
    }
}

#[tokio::test(start_paused = true)]
async fn an_unchanged_question_takes_its_confirmation_once() {
    for redraw in [
        None,
        Some(gemini("ping", NUMBERED, 2)),
        Some(gemini("ping", NUMBERED_NO, 2)),
    ] {
        for resized in [false, true] {
            let mut agent = Agent::start(AgentCli::GeminiCli).await;
            agent.shows(&gemini("ping", NUMBERED, 1)).await;
            wait(200).await;
            let offer = agent.offered();
            if resized {
                agent.resized(60).await;
            }
            if let Some(redraw) = &redraw {
                agent.shows(redraw).await;
            }
            wait(1000).await;
            let sent = agent.answers(&offer).await;
            assert!(
                matches!(&sent, Ok(TerminalInput::Text(text)) if text == "y"),
                "{redraw:?} {resized}: {sent:?}"
            );
            assert_eq!(agent.answers(&offer).await.err(), Some(Refusal::Changed));
            agent.sessions.close(agent.id).unwrap();
        }
    }
}
