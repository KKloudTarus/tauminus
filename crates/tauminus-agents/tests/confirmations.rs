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
    fn start(cli: AgentCli) -> Self {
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

    async fn resized(&self, cols: u16, rows: u16) {
        let size = TerminalSize::new(cols, rows).unwrap();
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

/// The screens of two questions, `rows` on an empty screen, that one could take
/// for the same: where the active dialog, its answers or its rows end is not
/// certain, or the command is not where the answers are.
fn lookalikes() -> Vec<(AgentCli, String, String)> {
    let title = "\x1b]2;[ . ] Action Required\x07";
    let command = |cli, rows: &str| {
        let screen = |command: &str| {
            let title = if cli == AgentCli::Codex { title } else { "" };
            format!("{title}\x1b[2J\x1b[H{}", rows.replace("{}", command))
        };
        (cli, screen("ping"), screen("date"))
    };
    let two = |before: &str, after: &str| {
        let screen = |rows: &str| format!("\x1b[2J\x1b[H{rows}\r\n{NUMBERED}");
        (AgentCli::GeminiCli, screen(before), screen(after))
    };
    let gemini = |rows: &str| command(AgentCli::GeminiCli, rows);
    let old = "│ Previous question?\r\n│ 1. Yes\r\n";
    let codex = "Would you like to run the following command?\r\n  $ {}\r\n\
                 › 1. Yes, proceed (y)\r\n  2. No (esc)\r\nPress enter to confirm or esc to cancel";
    let claude = "Bash command\r\n  {}\r\nDo you want to proceed?\r\n\
                  ❯ 1. Yes\r\n  2. No\r\nEsc to cancel · Tab to amend";
    let opencode = "┃ △ Permission required\r\n┃ $ {}\r\n┃ Allow once   Reject";
    vec![
        // An earlier box above a dialog that has none, or has other answers.
        command(AgentCli::Codex, &format!("{old}\r\n{codex}")),
        command(AgentCli::Codex, &format!("{old}Allow command? {{}} [y/n]")),
        command(AgentCli::ClaudeCode, &format!("{old}\r\n{claude}")),
        command(AgentCli::OpenCode, &format!("{old}\r\n{opencode}")),
        gemini(&format!(
            "│ Do you want to proceed?\r\n{NUMBERED}\r\n\r\n{{}}\r\n[y/n]"
        )),
        gemini(&format!(
            "│ Do you want to proceed?\r\n{NUMBERED}\r\n╰──╯\r\n│ {{}}\r\n│ ● Approve\r\n│   Reject"
        )),
        // The command among the answers, around them or outside the box.
        gemini(
            "│ Do you want to proceed?\r\n│ Allow execution of: {}\r\n│ ● Yes, allow once\r\n│   No",
        ),
        gemini("│ Do you want to proceed?\r\n│ No such file: {}\r\n│   Yes\r\n│ ● No"),
        gemini("│ Do you want to proceed?\r\n│ ● 1. Yes, allow {}\r\n│   2. No"),
        gemini("│ Do you want to proceed?\r\n│ ● 1. Yes\r\n│   2. No\r\n│ Command: {}"),
        gemini(&format!(
            "$ {{}}\r\n│ Do you want to proceed?\r\n{NUMBERED}"
        )),
        gemini(&format!(
            "│ Do you want to proceed?\r\n{NUMBERED}\r\n\r\nCommand: {{}}"
        )),
        // The same words, but not the same command.
        two(
            "│ Allow execution of: rm a b",
            "│ Allow execution of: rm a\r\n│ b",
        ),
        two(
            "│ Allow execution of: echo 'a b'",
            "│ Allow execution of: echo 'a  b'",
        ),
        two(
            "│ Allow execution of: tee\r\n│ no",
            "│ Allow execution of: tee\r\n│ > no",
        ),
        two(
            "│ Allow execution of: tee\r\n│ > no",
            "│ Allow execution of: tee\r\n│ >> no",
        ),
        two(
            "$ kill 1\r\n│ Allow execution?",
            "$ kill 2\r\n│ Allow execution?",
        ),
    ]
}

#[tokio::test(start_paused = true)]
async fn a_confirmation_never_answers_another_question() {
    use Replaced::{After, AfterResize, AtTheWriter};
    let mut questions = lookalikes();
    questions.push((
        AgentCli::GeminiCli,
        gemini("node first.js", NUMBERED, 1),
        gemini("node first.js --verbose", NUMBERED, 1),
    ));
    questions.extend([
        (AgentCli::Codex, codex("ping"), codex("date")),
        (
            AgentCli::GeminiCli,
            gemini("ping", NUMBERED, 1),
            gemini("date", NUMBERED, 1),
        ),
    ]);
    for (cli, first, second) in questions {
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
            check_replacement(cli, &first, &second, how).await;
        }
    }
}

async fn check_replacement(cli: AgentCli, first: &str, second: &str, how: Replaced) {
    use Replaced::{After, AfterResize, AtTheWriter};
    let mut agent = Agent::start(cli);
    agent.shows(first).await;
    wait(if let After(200, _) = how { 200 } else { 2000 }).await;
    let offer = agent.offered();
    match how {
        After(_, later) => {
            agent.shows(second).await;
            wait(later.max(1)).await;
        }
        AfterResize => {
            agent.resized(60, 24).await;
            agent.shows(second).await;
            wait(6200).await;
        }
        AtTheWriter => {
            let write = agent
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
                .send(TerminalEvent::Output(second.as_bytes().to_vec()))
                .await
                .unwrap();
            wait(1).await;
            assert!(sent.at_writer().is_none(), "{cli:?} {how:?} {second:?}");
            let refused = write.await.unwrap().unwrap_err();
            assert_eq!(
                refused.skip.refusal,
                Refusal::Changed,
                "{cli:?} {how:?} {second:?}"
            );
        }
    }
    assert_eq!(
        agent.answers(&offer).await.err(),
        Some(Refusal::Changed),
        "{cli:?} {how:?} {second:?}"
    );
    // The question that shows now has its own confirmation.
    let next = agent.offered();
    assert_ne!(next, offer);
    assert!(
        matches!(agent.answers(&next).await, Ok(TerminalInput::Text(text)) if text == "y"),
        "{cli:?} {how:?} {second:?}"
    );
    let again = agent.answers(&next).await.err();
    assert_eq!(again, Some(Refusal::Changed), "{cli:?} {how:?} {second:?}");
    agent.sessions.close(agent.id).unwrap();
}

async fn changed(first: &str, second: &str, how: Replaced) {
    check_replacement(AgentCli::Codex, first, second, how).await;
}

#[tokio::test(start_paused = true)]
async fn the_last_glyph_counts_even_before_the_next_output() {
    for how in [Replaced::After(2000, 6200), Replaced::AtTheWriter] {
        for (before, after) in [("a", "b"), ("日", "月"), ("e", "e\u{301}")] {
            let draw = |end: &str| format!("{}\x1b[3;7H{end}", codex("cmd"));
            changed(&draw(before), &draw(after), how).await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_queued_write_checks_the_last_glyph_at_its_destination() {
    let draw = |col| format!("{}\x1b[3;{col}Hx", codex("cmd"));
    changed(&draw(8), &draw(9), Replaced::AtTheWriter).await;
}

#[tokio::test(start_paused = true)]
async fn a_printed_space_is_not_an_erased_cell() {
    for how in [Replaced::After(2000, 6200), Replaced::AtTheWriter] {
        changed(&codex("cmd"), &codex("cmd "), how).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_literal_mark_in_a_command_never_moves_as_a_selection() {
    let draw = |rows: &str| {
        format!(
            "\x1b[2J\x1b[H│ Allow execution of: cat <<EOF\r\n{rows}\r\n│ EOF\r\n│ 1. Yes\r\n│ 2. No"
        )
    };
    for how in [Replaced::AtTheWriter, Replaced::After(2000, 6200)] {
        check_replacement(
            AgentCli::GeminiCli,
            &draw(NUMBERED),
            &draw(NUMBERED_NO),
            how,
        )
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_border_or_timer_can_be_literal_text() {
    let draw =
        |tail: &str| format!("\x1b[2J\x1b[H│ Allow execution of: ping?\r\n{NUMBERED}\r\n{tail}\r");
    for how in [Replaced::After(2000, 6200), Replaced::AtTheWriter] {
        for (before, after) in [
            ("Elapsed: 01", "Elapsed: 02"),
            ("╰──╯", "╰───╯"),
            ("│ a │", "│ a  │"),
        ] {
            check_replacement(AgentCli::GeminiCli, &draw(before), &draw(after), how).await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn another_buffer_or_wrap_is_a_different_display() {
    let first = codex("cmd");
    for how in [Replaced::AtTheWriter, Replaced::After(2000, 6200)] {
        changed(&first, &format!("\x1b[?1049h{first}"), how).await;
        let row = "a".repeat(80);
        changed(
            &codex(&format!("\r\n{row}b")),
            &codex(&format!("\r\n{row}\r\nb")),
            how,
        )
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_partial_sequence_does_not_grant_a_confirmation() {
    for partial in [b"\x1b[".as_slice(), b"\xe6\x97"] {
        let mut agent = Agent::start(AgentCli::Codex);
        agent.shows(&codex("cmd")).await;
        wait(2000).await;
        let offer = agent.offered();
        agent
            .output
            .send(TerminalEvent::Output(partial.to_vec()))
            .await
            .unwrap();
        wait(1).await;
        assert_eq!(agent.answers(&offer).await.err(), Some(Refusal::Changed));
        assert!(
            agent
                .agents
                .gate_input(agent.id, None)
                .unwrap_err()
                .confirmation
                .is_none()
        );
        agent.sessions.close(agent.id).unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn moving_between_the_recorded_answers_keeps_the_confirmation() {
    for (cli, screen, mark, last) in [
        (
            AgentCli::Codex,
            include_str!("fixtures/codex/permission.screen"),
            "›",
            "3. No",
        ),
        (
            AgentCli::ClaudeCode,
            include_str!("fixtures/claude-code/permission.screen"),
            "❯",
            "4. No",
        ),
    ] {
        let mut lines = screen.lines().skip(1);
        let title = lines.next().unwrap().strip_prefix("title: ").unwrap();
        let rows = lines.skip(1).collect::<Vec<_>>().join("\r\n");
        let first = format!("\x1b]2;{title}\x07\x1b[2J\x1b[H{rows}");
        let second = first
            .replace(&format!("{mark} 1. Yes"), "  1. Yes")
            .replace(&format!("  {last}"), &format!("{mark} {last}"));
        assert_ne!(first, second);
        let mut agent = Agent::start(cli);
        agent.resized(200, 50).await;
        agent.shows(&first).await;
        wait(2000).await;
        let offer = agent.offered();
        agent.shows(&second).await;
        wait(1000).await;
        assert_eq!(offer, agent.offered(), "{cli:?}");
        assert!(
            matches!(agent.answers(&offer).await, Ok(TerminalInput::Text(text)) if text == "y")
        );
        assert_eq!(agent.answers(&offer).await.err(), Some(Refusal::Changed));
        agent.sessions.close(agent.id).unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn a_redrawn_border_or_elapsed_time_needs_a_fresh_confirmation() {
    check_replacement(
        AgentCli::GeminiCli,
        &drawn(80, 0),
        &drawn(60, 0),
        Replaced::AfterResize,
    )
    .await;
    for answers in [NUMBERED, NUMBERED_NO] {
        check_replacement(
            AgentCli::GeminiCli,
            &gemini("ping", NUMBERED, 1),
            &gemini("ping", answers, 2),
            Replaced::AtTheWriter,
        )
        .await;
    }
}

/// The dialog as Gemini draws it, as wide as the pane.
fn drawn(cols: usize, selected: usize) -> String {
    let width = cols - 4;
    let rule = "─".repeat(cols - 2);
    let mark = |answer| if answer == selected { '●' } else { ' ' };
    let rows = [
        "?  Shell ping".to_owned(),
        String::new(),
        "Allow execution of: 'ping'?".to_owned(),
        format!("{} Yes, allow once", mark(0)),
        format!("{} No (esc)", mark(1)),
    ];
    let rows = rows.map(|row| format!("│ {row:width$} │\r\n")).concat();
    format!("\x1b[2J\x1b[H> run ping\r\n╭{rule}╮\r\n{rows}╰{rule}╯\r\n\r\n~/work  sandbox")
}

#[tokio::test(start_paused = true)]
async fn an_unchanged_question_takes_its_confirmation_once() {
    let first = gemini("ping", NUMBERED, 1);
    let mut cases = Vec::new();
    for redraw in [
        String::new(),
        gemini("ping", NUMBERED, 1),
        gemini("ping", NUMBERED_NO, 1),
    ] {
        for cols in [None, Some(60)] {
            cases.push((AgentCli::GeminiCli, first.clone(), cols, redraw.clone()));
        }
    }
    cases.push((AgentCli::GeminiCli, drawn(80, 0), None, drawn(80, 1)));
    // A cursor control commits the held glyph without changing the picture.
    cases.push((AgentCli::Codex, codex("cmd"), None, "\x1b[?25h".into()));
    // OpenCode highlights a button in place (recordings/opencode-answer).
    let buttons = |yes: u8, no: u8| {
        format!(
            "\x1b[2J\x1b[H  ┃  △ Permission required\r\n  ┃  $ ping\r\n  ┃\r\n  ┃  \
         \x1b[{yes}m Allow once \x1b[0m  Always allow  \x1b[{no}m Reject \x1b[0m\r\n  ┃  \
         ctrl+f fullscreen  ⇆ select  enter confirm\r\n  ┃"
        )
    };
    cases.push((AgentCli::OpenCode, buttons(44, 40), None, buttons(40, 44)));
    for (cli, first, _) in lookalikes() {
        for cols in [None, Some(60)] {
            cases.push((cli, first.clone(), cols, first.clone()));
        }
    }
    for (cli, first, cols, redraw) in cases {
        let mut agent = Agent::start(cli);
        agent.shows(&first).await;
        wait(200).await;
        let offer = agent.offered();
        if let Some(cols) = cols {
            agent.resized(cols, 24).await;
        }
        agent.shows(&redraw).await;
        wait(1000).await;
        let sent = agent.answers(&offer).await;
        assert!(
            matches!(&sent, Ok(TerminalInput::Text(text)) if text == "y"),
            "{first:?} {cols:?} {redraw:?}: {sent:?}"
        );
        assert_eq!(agent.answers(&offer).await.err(), Some(Refusal::Changed));
        agent.sessions.close(agent.id).unwrap();
    }
}
