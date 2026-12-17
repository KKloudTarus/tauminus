// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! One private, launch-scoped receiver for the CLI's documented `Stop` and
//! `UserPromptSubmit` hooks.
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::File;
use std::os::unix::fs::MetadataExt as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{UnixListener, UnixStream};

use tauminus_app::{PromptDigest, PromptDigester};

#[derive(Clone)]
pub(super) struct Receipt {
    pub ancestors: Vec<(u32, String)>,
    pub conversation: String,
    pub prompt: String,
    pub cwd: PathBuf,
    pub transcript: PathBuf,
    pub assistant: [u8; 32],
}

pub(super) struct Stop {
    _dir: tempfile::TempDir,
    task: tokio::task::JoinHandle<()>,
    receipt: Arc<Mutex<Receipts>>,
}

// A UserPromptSubmit report: the CLI starts a turn for a submitted prompt.
struct Start {
    conversation: String,
    prompt: Option<String>,
    // The digest of the prompt's text, never the text.
    text: Option<PromptDigest>,
    cwd: PathBuf,
    transcript: PathBuf,
}

// A start report whose content could not be read in time is still a start.
enum Hook {
    Start(Option<Start>),
    Stop(Receipt),
}

#[derive(Default)]
struct Receipts {
    handoff: Vec<Receipt>,
    latest: Option<Receipt>,
    // A replay may arrive during any later submission on this socket.
    seen: HashMap<String, [u8; 32]>,
}

impl Receipts {
    // `ChatInput` pairs starts and Stops by prompt id.
    fn start(&mut self, value: Option<Start>, expected: &str, input: &tauminus_app::ChatInput) {
        let Some(value) = value else {
            // An unread start is still a start, without an id or a text.
            input.prompt_started(None, None);
            return;
        };
        if value.conversation != expected
            || self.latest.as_ref().is_some_and(|previous| {
                previous.cwd != value.cwd || previous.transcript != value.transcript
            })
        {
            input.invalidate_raw_turn();
        }
        input.prompt_started(value.prompt.as_deref(), value.text);
    }

    fn record(&mut self, mut value: Receipt, expected: &str, input: &tauminus_app::ChatInput) {
        if value.conversation != expected {
            input.invalidate_raw_turn();
        }
        if let Some(previous) = &self.latest {
            if previous.cwd != value.cwd || previous.transcript != value.transcript {
                input.invalidate_raw_turn();
            }
            // An inspection of the live CLI must authenticate every contributing
            // callback, including an earlier Stop received during an overlap.
            value
                .ancestors
                .retain(|owner| previous.ancestors.contains(owner));
        }
        if let Some(assistant) = self.seen.get(&value.prompt) {
            if assistant != &value.assistant {
                input.invalidate_raw_turn();
            }
            // A replay contributes provenance, but no extra submitted prompt.
            if let Some(original) = self.handoff.iter_mut().find(|r| r.prompt == value.prompt) {
                original
                    .ancestors
                    .retain(|owner| value.ancestors.contains(owner));
            }
            self.latest = Some(value);
            input.replay_stop();
            return;
        }
        // Refuse further evidence if this launch exhausts its replay ledger.
        if self.seen.len() >= 65_536 {
            input.invalidate_raw_turn();
            return;
        }
        self.seen.insert(value.prompt.clone(), value.assistant);
        if self.handoff.len() <= tauminus_app::CHAT_TURN_LIMIT {
            self.handoff.push(value.clone());
        }
        input.prompt_stopped(&value.prompt);
        self.latest = Some(value);
    }
}

impl Drop for Stop {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(super) fn process(pid: u32) -> Option<(u32, String)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let fields: Vec<_> = stat.rsplit_once(')')?.1.split_ascii_whitespace().collect();
    Some((fields.get(1)?.parse().ok()?, fields.get(19)?.to_string()))
}

impl Stop {
    pub(super) fn install(
        raw: &mut tauminus_domain::LocalShell,
        input: Arc<tauminus_app::ChatInput>,
        conversation: String,
    ) -> Option<Self> {
        let curl = File::open("/usr/bin/curl").ok()?;
        let dir = tempfile::Builder::new()
            .prefix("tauminus-chat-")
            .tempdir_in("/tmp")
            .ok()?;
        let socket = dir.path().join("stop.sock");
        let listener = UnixListener::bind(&socket).ok()?;
        // Fixed system helper, no shell expansion of user data or URLs. All
        // event bytes go to the private Unix socket. No model request is made.
        let hook = |path: &str| {
            let command = format!(
                "exec /usr/bin/curl -q --silent --max-time 2 --noproxy '*' --unix-socket '{}' --data-binary @- http://localhost/{path}",
                socket.display()
            );
            serde_json::json!([{"hooks":[{"type":"command","command":command,"timeout":3}]}])
        };
        // The receiver answers 204 with no body, so the hook adds no context
        // to a submitted prompt.
        let options =
            serde_json::json!({"hooks":{"Stop":hook("stop"),"UserPromptSubmit":hook("start")}});
        raw.args
            .extend(["--settings".to_owned(), options.to_string()]);
        let receipt = Arc::new(Mutex::new(Receipts::default()));
        let store = Arc::clone(&receipt);
        let task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut start = false;
                let received = tokio::time::timeout(
                    Duration::from_secs(2),
                    receive(&mut stream, &curl, &mut start),
                )
                .await;
                {
                    let mut stored = store.lock().unwrap_or_else(PoisonError::into_inner);
                    match received {
                        Ok(Some(Hook::Start(value))) => stored.start(value, &conversation, &input),
                        Ok(Some(Hook::Stop(stop))) => stored.record(stop, &conversation, &input),
                        // The CLI's own start report: notes wait for the next Stop.
                        _ if start => stored.start(None, &conversation, &input),
                        _ => input.invalidate_raw_turn(),
                    }
                }
                let _ = stream
                    .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                    .await;
            }
        });
        Some(Self {
            _dir: dir,
            task,
            receipt,
        })
    }

    pub(super) fn raw_turn(
        &self,
        input: &tauminus_app::ChatInput,
        verify: impl FnOnce(&Receipt) -> bool,
    ) -> Option<u64> {
        let stored = self.receipt.lock().unwrap_or_else(PoisonError::into_inner);
        let epoch = input.raw_turn()?;
        match &stored.latest {
            None if epoch == 0 => Some(epoch),
            Some(receipt) if verify(receipt) => Some(epoch),
            _ => None,
        }
    }

    pub(super) fn receipts(&self) -> Vec<Receipt> {
        self.receipt
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .handoff
            .clone()
    }
}

#[derive(Deserialize)]
struct Event {
    hook_event_name: String,
    session_id: String,
    prompt_id: Option<String>,
    prompt: Option<String>,
    cwd: PathBuf,
    transcript_path: PathBuf,
    last_assistant_message: Option<String>,
}

const BODY_LIMIT: usize = 128 * 1024;

// Stands for the content of a string left out, before the index of its digest,
// as parsed and as written in JSON.
const LEFT_OUT: &str = "\u{0}long:";
const LEFT_OUT_JSON: &str = "\\u0000long:";

enum Escape {
    Start,
    Unit { value: u16, digits: u8 },
}

// The content of the open string, decoded as it is read, so a string left
// out still has its digest.
#[derive(Default)]
struct Decoded {
    digester: PromptDigester,
    // An unfinished UTF-8 scalar.
    utf8: Vec<u8>,
    escape: Option<Escape>,
    // A high surrogate waiting for its low half.
    high: Option<u16>,
    broken: bool,
}

impl Decoded {
    fn push(&mut self, byte: u8) {
        if self.broken {
            return;
        }
        match self.escape.take() {
            Some(Escape::Start) => {
                let ch = match byte {
                    b'"' => '"',
                    b'\\' => '\\',
                    b'/' => '/',
                    b'b' => '\u{8}',
                    b'f' => '\u{c}',
                    b'n' => '\n',
                    b'r' => '\r',
                    b't' => '\t',
                    b'u' => {
                        self.escape = Some(Escape::Unit {
                            value: 0,
                            digits: 0,
                        });
                        return;
                    }
                    _ => {
                        self.broken = true;
                        return;
                    }
                };
                self.scalar(ch);
            }
            Some(Escape::Unit { value, digits }) => {
                let Some(digit) = char::from(byte)
                    .to_digit(16)
                    .and_then(|d| u16::try_from(d).ok())
                else {
                    self.broken = true;
                    return;
                };
                let value = value << 4 | digit;
                if digits < 3 {
                    self.escape = Some(Escape::Unit {
                        value,
                        digits: digits + 1,
                    });
                } else {
                    self.unit(value);
                }
            }
            None if byte == b'\\' => self.escape = Some(Escape::Start),
            None => {
                self.utf8.push(byte);
                match std::str::from_utf8(&self.utf8) {
                    Ok(text) => {
                        let ch = text.chars().next();
                        self.utf8.clear();
                        if let Some(ch) = ch {
                            self.scalar(ch);
                        }
                    }
                    Err(error) if error.error_len().is_none() && self.utf8.len() < 4 => {}
                    Err(_) => self.broken = true,
                }
            }
        }
    }

    fn unit(&mut self, unit: u16) {
        match (self.high.take(), unit) {
            (Some(high), 0xdc00..=0xdfff) => {
                let scalar =
                    0x10000 + ((u32::from(high) - 0xd800) << 10) + (u32::from(unit) - 0xdc00);
                match char::from_u32(scalar) {
                    Some(ch) => self.digester.push(ch),
                    None => self.broken = true,
                }
            }
            (None, 0xd800..=0xdbff) => self.high = Some(unit),
            (Some(_), _) | (None, 0xdc00..=0xdfff) => self.broken = true,
            (None, _) => match char::from_u32(u32::from(unit)) {
                Some(ch) => self.scalar(ch),
                None => self.broken = true,
            },
        }
    }

    fn scalar(&mut self, ch: char) {
        if self.high.is_some() {
            self.broken = true;
        } else {
            self.digester.push(ch);
        }
    }

    fn finish(self) -> Option<PromptDigest> {
        (!self.broken && self.utf8.is_empty() && self.escape.is_none() && self.high.is_none())
            .then(|| self.digester.finish())
    }
}

// Copies a JSON document, leaving out the content of every string longer than
// `LONG` bytes. Its place keeps an index into the digests of those strings.
// The document stays valid. An open string may pass `BODY_LIMIT` by up to
// `LONG` bytes until it is left out.
#[derive(Default)]
struct ShortStrings {
    json: Vec<u8>,
    // Where the open string's content starts, and whether it is left out.
    string: Option<(usize, bool)>,
    escaped: bool,
    decoded: Decoded,
    left_out: Vec<Option<PromptDigest>>,
}

impl ShortStrings {
    const LONG: usize = 8 * 1024;

    fn push(&mut self, bytes: &[u8]) -> Option<()> {
        for &byte in bytes {
            self.push_byte(byte);
            // Every byte counts, inside a string or not, and so does a
            // left-out string's marker.
            if self.json.len() > BODY_LIMIT + Self::LONG {
                return None;
            }
        }
        Some(())
    }

    fn push_byte(&mut self, byte: u8) {
        let Some((start, left_out)) = &mut self.string else {
            if byte == b'"' {
                self.string = Some((self.json.len() + 1, false));
                self.decoded = Decoded::default();
            }
            self.json.push(byte);
            return;
        };
        let closes = !self.escaped && byte == b'"';
        self.escaped = !self.escaped && byte == b'\\';
        if closes {
            if *left_out {
                let index = self.left_out.len();
                self.left_out
                    .push(std::mem::take(&mut self.decoded).finish());
                self.json
                    .extend_from_slice(format!("{LEFT_OUT_JSON}{index}").as_bytes());
            }
            self.string = None;
            self.json.push(byte);
            return;
        }
        self.decoded.push(byte);
        if !*left_out {
            self.json.push(byte);
            if self.json.len() - *start > Self::LONG {
                self.json.truncate(*start);
                *left_out = true;
            }
        }
    }

    fn finish(self) -> Option<(Vec<u8>, Vec<Option<PromptDigest>>)> {
        (self.string.is_none() && self.json.len() <= BODY_LIMIT)
            .then_some((self.json, self.left_out))
    }
}

// A start's prompt can be any size, and its start needs only the short
// fields and the prompt's digest. A Stop's body is read whole.
async fn read_body(
    io: &mut BufReader<&mut UnixStream>,
    length: usize,
    start: bool,
) -> Option<(Vec<u8>, Vec<Option<PromptDigest>>)> {
    if !start {
        if length > BODY_LIMIT {
            return None;
        }
        let mut bytes = vec![0; length];
        io.read_exact(&mut bytes).await.ok()?;
        return Some((bytes, Vec::new()));
    }
    let mut body = io.take(u64::try_from(length).ok()?);
    let mut short = ShortStrings::default();
    let mut chunk = vec![0; 16 * 1024];
    let mut read = 0;
    while read < length {
        let count = body.read(&mut chunk).await.ok()?;
        if count == 0 {
            return None;
        }
        short.push(&chunk[..count])?;
        read += count;
    }
    short.finish()
}

// Sets `start` once an authenticated helper has begun a start report.
async fn receive(stream: &mut UnixStream, curl: &File, start: &mut bool) -> Option<Hook> {
    let pid = u32::try_from(stream.peer_cred().ok()?.pid()?).ok()?;
    let actual = std::fs::metadata(format!("/proc/{pid}/exe")).ok()?;
    let executable = curl.metadata().ok()?;
    if (actual.dev(), actual.ino()) != (executable.dev(), executable.ino()) {
        return None;
    }
    let mut ancestors = Vec::new();
    let mut current = pid;
    // The CLI launches the hook directly or via its command shell.
    for _ in 0..4 {
        let (parent, ticks) = process(current)?;
        ancestors.push((current, ticks));
        if parent <= 1 {
            break;
        }
        current = parent;
    }
    let mut io = BufReader::new(stream);
    let mut head = String::new();
    let mut content = None;
    for index in 0..24 {
        head.clear();
        if (&mut io).take(2049).read_line(&mut head).await.ok()? == 0 || head.len() > 2048 {
            return None;
        }
        if index == 0 {
            match head.as_str() {
                "POST /stop HTTP/1.1\r\n" => {}
                "POST /start HTTP/1.1\r\n" => *start = true,
                _ => return None,
            }
        }
        if head == "\r\n" {
            break;
        }
        if let Some((key, val)) = head.split_once(':')
            && key.eq_ignore_ascii_case("Content-Length")
        {
            if content.is_some() {
                return None;
            }
            content = Some(val.trim().parse::<usize>().ok()?);
        }
    }
    let length = content?;
    if head != "\r\n" {
        return None;
    }
    let (bytes, left_out) = read_body(&mut io, length, *start).await?;
    let e: Event = serde_json::from_slice(&bytes).ok()?;
    let text = prompt_text(e.prompt.as_deref(), &left_out);
    if !tauminus_agents::launch::is_conversation_uuid(&e.session_id)
        || (e.hook_event_name == "Stop") == *start
    {
        return None;
    }
    let prompt = e
        .prompt_id
        .filter(|id| tauminus_agents::launch::is_conversation_uuid(id));
    match e.hook_event_name.as_str() {
        "UserPromptSubmit" => Some(Hook::Start(Some(Start {
            conversation: e.session_id,
            prompt,
            text,
            cwd: e.cwd,
            transcript: e.transcript_path,
        }))),
        "Stop" => {
            let assistant = e.last_assistant_message.filter(|m| !m.is_empty())?;
            Some(Hook::Stop(Receipt {
                ancestors,
                conversation: e.session_id,
                prompt: prompt?,
                cwd: e.cwd,
                transcript: e.transcript_path,
                assistant: Sha256::digest(assistant.as_bytes()).into(),
            }))
        }
        _ => None,
    }
}

// The digest of a start's prompt text, if it could be read.
fn prompt_text(prompt: Option<&str>, left_out: &[Option<PromptDigest>]) -> Option<PromptDigest> {
    let prompt = prompt?;
    match prompt.strip_prefix(LEFT_OUT) {
        Some(index) => left_out
            .get(index.parse::<usize>().ok()?)
            .copied()
            .flatten(),
        None => Some(PromptDigester::digest(prompt.chars())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONVERSATION: &str = "4f8a2b8e-58c1-4b5e-9d55-2f6b8a1c0d11";
    const FIRST: &str = "0b6f7f0e-3a9c-4c4e-8f1d-6a2d5e7c9b10";
    const SECOND: &str = "7c1e9a54-2d3b-4f6a-9e8c-1b5d0a3f6e22";

    fn start(prompt: Option<&str>) -> Start {
        Start {
            conversation: CONVERSATION.into(),
            prompt: prompt.map(Into::into),
            text: None,
            cwd: "/project".into(),
            transcript: "/transcript.jsonl".into(),
        }
    }

    fn stop(prompt: &str) -> Receipt {
        Receipt {
            ancestors: Vec::new(),
            conversation: CONVERSATION.into(),
            prompt: prompt.into(),
            cwd: "/project".into(),
            transcript: "/transcript.jsonl".into(),
            assistant: [1; 32],
        }
    }

    const THIRD: &str = "2a7d4c1b-9e8f-4a3b-8c6d-5e4f3a2b1c33";

    #[test]
    fn a_late_stop_never_ends_a_later_turn() {
        // Either start may have no prompt id, and the later one may be unread.
        let later = || [Some(start(Some(SECOND))), Some(start(None)), None];
        for first in [Some(FIRST), None] {
            for (index, later) in later().into_iter().enumerate() {
                let input = tauminus_app::ChatInput::default();
                let mut receipts = Receipts::default();
                receipts.start(Some(start(first)), CONVERSATION, &input);
                receipts.start(later, CONVERSATION, &input);
                receipts.record(stop(FIRST), CONVERSATION, &input);
                assert!(input.raw_turn().is_none(), "{first:?} {index}");
                if first.is_some() {
                    // A replayed start for the first prompt reports no new turn.
                    receipts.start(Some(start(first)), CONVERSATION, &input);
                }
                // A duplicated Stop settles nothing more.
                receipts.record(stop(FIRST), CONVERSATION, &input);
                assert!(input.raw_turn().is_none(), "{first:?} {index}");
                receipts.record(stop(SECOND), CONVERSATION, &input);
                assert!(input.raw_turn().is_some(), "{first:?} {index}");
            }
        }
    }

    #[test]
    fn a_late_stop_for_a_start_without_an_id_never_settles_a_later_prompt() {
        // A without an id, B with one, B stops, C starts, then A's late Stop
        // arrives. `chat_input::turn_tests` covers C's Enter before its start.
        let input = tauminus_app::ChatInput::default();
        let mut receipts = Receipts::default();
        receipts.start(Some(start(None)), CONVERSATION, &input);
        receipts.start(Some(start(Some(SECOND))), CONVERSATION, &input);
        receipts.record(stop(SECOND), CONVERSATION, &input);
        assert!(input.raw_turn().is_some());
        receipts.start(Some(start(Some(THIRD))), CONVERSATION, &input);
        receipts.record(stop(FIRST), CONVERSATION, &input);
        assert!(input.raw_turn().is_none(), "C is still running");
        receipts.record(stop(THIRD), CONVERSATION, &input);
        assert!(input.raw_turn().is_some());
    }

    #[test]
    fn a_late_stop_for_an_unread_prompt_never_ends_an_identified_turn() {
        let input = tauminus_app::ChatInput::default();
        let mut receipts = Receipts::default();
        receipts.start(None, CONVERSATION, &input);
        receipts.start(Some(start(Some(SECOND))), CONVERSATION, &input);
        receipts.record(stop(FIRST), CONVERSATION, &input);
        assert!(input.raw_turn().is_none());
        receipts.record(stop(SECOND), CONVERSATION, &input);
        assert!(input.raw_turn().is_some());
    }

    #[test]
    fn a_long_prompt_keeps_the_start_fields() {
        let prompt = format!("{}\\\"{}", "x".repeat(200_000), "\\u00e9".repeat(5_000));
        let event = serde_json::json!({
            "hook_event_name": "UserPromptSubmit",
            "session_id": CONVERSATION,
            "prompt_id": FIRST,
            "cwd": "/project",
            "transcript_path": "/transcript.jsonl",
            "prompt": prompt,
        })
        .to_string();
        let mut short = ShortStrings::default();
        for chunk in event.as_bytes().chunks(4093) {
            short.push(chunk).unwrap();
        }
        let (json, left_out) = short.finish().unwrap();
        assert!(json.len() < 1024);
        let event: Event = serde_json::from_slice(&json).unwrap();
        assert_eq!(event.prompt_id.as_deref(), Some(FIRST));
        assert_eq!(event.cwd, PathBuf::from("/project"));
        // The prompt left out keeps the digest of its decoded text.
        assert_eq!(
            prompt_text(event.prompt.as_deref(), &left_out),
            Some(PromptDigester::digest(prompt.chars()))
        );
        // A long string after nearly BODY_LIMIT of short ones is left out.
        let near = vec!["y".repeat(1024); 120];
        let fits = serde_json::to_string(&(near, "z".repeat(BODY_LIMIT))).unwrap();
        let mut short = ShortStrings::default();
        short.push(fits.as_bytes()).unwrap();
        assert!(short.finish().is_some());
        // Too many short strings still exceed the limit.
        let many = serde_json::to_string(&vec!["y".repeat(1024); 256]).unwrap();
        assert!(ShortStrings::default().push(many.as_bytes()).is_none());
        // So do bytes outside strings, and the markers of left-out strings.
        let mut digits = b"[".to_vec();
        digits.extend_from_slice(&b"1,".repeat(BODY_LIMIT));
        assert!(ShortStrings::default().push(&digits).is_none());
        let long = format!("\"{}\",", "x".repeat(ShortStrings::LONG + 1));
        let mut short = ShortStrings::default();
        let bounded = (0..20_000).try_for_each(|_| short.push(long.as_bytes()));
        assert!(bounded.is_none());
        assert!(short.json.len() <= BODY_LIMIT + ShortStrings::LONG + LEFT_OUT_JSON.len() + 8);
    }

    #[test]
    fn a_left_out_prompt_keeps_the_digest_of_its_decoded_text() {
        // Escapes decode as JSON defines them. A lone surrogate is no text.
        let long = "x".repeat(ShortStrings::LONG);
        for (escaped, text) in [
            (r"\ud83d\ude00\u00e9\n\t\/", Some("😀é\n\t/")),
            (r"\ud83d", None),
            (r"\ude00x", None),
        ] {
            let body = format!(r#"{{"prompt":"{long}{escaped}","n":1}}"#);
            let mut short = ShortStrings::default();
            short.push(body.as_bytes()).unwrap();
            let (json, left_out) = short.finish().unwrap();
            let value: serde_json::Value = serde_json::from_slice(&json).unwrap();
            assert_eq!(value["n"], 1);
            assert_eq!(
                prompt_text(value["prompt"].as_str(), &left_out),
                text.map(|text| PromptDigester::digest(long.chars().chain(text.chars()))),
                "{escaped}"
            );
        }
    }

    #[test]
    fn a_start_from_another_conversation_invalidates() {
        let input = tauminus_app::ChatInput::default();
        let mut receipts = Receipts::default();
        receipts.start(Some(start(Some(FIRST))), FIRST, &input);
        receipts.record(stop(FIRST), CONVERSATION, &input);
        assert!(input.raw_turn().is_none());
    }
}
